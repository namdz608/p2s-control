//! Builds the print job only when the plate, the trays and the printer state agree.
use crate::command::{is_resting, whole};
use crate::error::{AppError, Result};
use crate::printer_state::number;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::LazyLock;

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn color(value: &Value) -> Option<String> {
    let value = value.as_str()?;
    let hex = value.strip_prefix('#')?;
    let valid = matches!(hex.len(), 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    valid.then(|| value[..7].to_uppercase())
}

fn check_tray(filament: &Value, slot: i64, state: &Value, manual: bool) -> Result<()> {
    let id = &filament["id"];
    let same = |item: &&Value, wanted: i64| number(&item["id"]) == Some(wanted as f64);
    let unit = list(&state["ams"]).iter().find(|unit| same(unit, slot.div_euclid(4)));
    let tray = unit.and_then(|unit| list(&unit["trays"]).iter().find(|tray| same(tray, slot % 4)));
    let tray = tray.ok_or_else(|| {
        AppError::bad(format!("Khay AMS chọn cho filament {id} không có trong dữ liệu máy."))
    })?;
    if manual {
        return Ok(());
    }
    let (loaded, wanted) = (text(&tray["type"]), text(&filament["type"]));
    if loaded.is_empty() {
        return Err(AppError::bad(format!("Chọn khay AMS có vật liệu cho filament {id}.")));
    }
    if loaded.to_uppercase() != wanted.to_uppercase() {
        let message = format!("Filament {id} cần {wanted}; khay chọn đang chứa {loaded}.");
        return Err(AppError::bad(message));
    }
    if let (Some(expected), Some(actual)) = (color(&filament["color"]), color(&tray["color"])) {
        if expected != actual {
            let (ams, position) = (slot / 4 + 1, slot % 4 + 1);
            return Err(AppError::bad(format!("Filament {id} cần màu {expected}; khay AMS {ams} · A{position} đang khai báo màu {actual}. Chọn khay đúng màu hoặc sửa khai báo vật liệu trên máy in.")));
        }
    }
    Ok(())
}

pub fn build_print_request(project: &Value, input: &Value, state: &Value) -> Result<Value> {
    if input["confirmed"] != true {
        return Err(AppError::bad("Xác nhận tệp đã slice đúng P2S và bàn in đã sẵn sàng."));
    }
    if !is_resting(text(&state["status"])) {
        return Err(AppError::conflict("Máy đang bận hoặc chưa có trạng thái sẵn sàng."));
    }
    if state["sdcard"] != true {
        return Err(AppError::conflict("Chưa xác nhận được thẻ nhớ trong máy in."));
    }
    let wanted = whole(&input["plate"]).filter(|_| input["plate"].is_number());
    let plate = list(&project["plates"]).iter().find(|p| wanted.is_some() && whole(&p["number"]) == wanted);
    let plate = plate.ok_or_else(|| AppError::bad("Plate không có trong tệp in."))?;
    let use_ams = input["useAms"].as_bool().ok_or_else(|| AppError::bad("Chọn nguồn vật liệu."))?;
    let manual = match input.get("mappingMode").map(Value::as_str) {
        None | Some(Some("auto")) => false,
        Some(Some("manual")) => true,
        _ => return Err(AppError::bad("Cách chọn khay không hợp lệ.")),
    };
    let timelapse = match input.get("timelapse") {
        None => false,
        Some(choice) => choice.as_bool().ok_or_else(|| AppError::bad("Chọn bật hoặc tắt quay timelapse."))?,
    };
    let filaments = list(&plate["filaments"]);
    let mut mapping = Vec::new();
    if use_ams {
        let count = plate["filamentCount"].as_u64().unwrap_or(0) as usize;
        let slots: Option<Vec<i64>> = input["mapping"].as_array().and_then(|slots| {
            slots.iter().map(|s| whole(s).filter(|n| s.is_number() && (-1..=253).contains(n))).collect()
        });
        mapping = slots
            .filter(|slots| slots.len() == count)
            .ok_or_else(|| AppError::bad(format!("Bảng AMS cần đủ {count} vị trí của dự án.")))?;
        for filament in filaments {
            let index = filament["id"].as_u64().unwrap_or(0) as usize;
            let slot = index.checked_sub(1).and_then(|i| mapping.get(i)).copied().unwrap_or(-1);
            check_tray(filament, slot, state, manual)?;
        }
    } else if filaments.len() > 1 {
        return Err(AppError::bad("Plate nhiều vật liệu cần chọn AMS và ánh xạ khay."));
    }
    Ok(json!({ "print": {
        "command": "project_file",
        "param": format!("Metadata/plate_{}.gcode", plate["number"]),
        "url": format!("ftp:///{}.gcode.3mf", text(&project["id"])),
        "subtask_name": project["name"],
        "use_ams": use_ams,
        "ams_mapping": mapping,
        "bed_type": "auto",
        "bed_leveling": true,
        // Bambu Studio mode On, which requests leveling before every print.
        "auto_bed_leveling": 1,
        "flow_cali": true,
        "vibration_cali": true,
        "layer_inspect": false,
        "timelapse": timelapse,
        "profile_id": "0",
        "project_id": "0",
        "subtask_id": "0",
        "task_id": "0",
    }}))
}

/// Picks trays without asking: by an AMS1… suffix in the name, else only an unambiguous match.
pub fn automatic_print_input(
    project: &Value,
    plate: &Value,
    state: &Value,
    timelapse: Option<&Value>,
) -> Result<Value> {
    static SUFFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|[-_\s])AMS(\d+)(?:$|[-_\s])").unwrap());
    let trays: Vec<(i64, &Value)> = list(&state["ams"])
        .iter()
        .flat_map(|unit| list(&unit["trays"]).iter().map(move |tray| (unit, tray)))
        .filter(|(_, tray)| !text(&tray["type"]).is_empty())
        .filter_map(|(unit, tray)| {
            Some((number(&unit["id"])? as i64 * 4 + number(&tray["id"])? as i64, tray))
        })
        .collect();
    let name = text(&project["name"]);
    let filaments = list(&plate["filaments"]);
    let named: Option<i64> = SUFFIX.captures(name).and_then(|c| c[1].parse().ok());
    let mut mapping = vec![-1; plate["filamentCount"].as_u64().unwrap_or(0) as usize];
    for filament in filaments {
        let kind = text(&filament["type"]).to_uppercase();
        let mut candidates = trays.clone();
        candidates.retain(|(_, tray)| text(&tray["type"]).to_uppercase() == kind);
        if let Some(named) = named.filter(|_| filaments.len() == 1) {
            candidates.retain(|(slot, _)| *slot == named - 1);
        } else if candidates.len() > 1 && !text(&filament["color"]).is_empty() {
            let wanted = color(&filament["color"]);
            candidates.retain(|(_, tray)| color(&tray["color"]) == wanted);
        }
        let index = filament["id"].as_u64().unwrap_or(0) as usize;
        match (candidates.as_slice(), index.checked_sub(1).and_then(|i| mapping.get_mut(i))) {
            ([(slot, _)], Some(target)) => *target = *slot,
            _ => {
                return Err(AppError::bad(format!("“{name}” · Plate {}: chưa xác định được khay AMS cho filament {index}. Đặt hậu tố AMS1, AMS2… theo khay hoặc dùng In riêng để chọn vật liệu.", plate["number"])))
            }
        }
    }
    let mut input =
        json!({ "plate": plate["number"], "useAms": true, "mapping": mapping, "confirmed": true });
    if let Some(choice) = timelapse {
        input["timelapse"] = choice.clone();
    }
    build_print_request(project, &input, state)?;
    Ok(input)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> Value {
        json!({ "id": "ab", "name": "Vỏ hộp", "plates": [{ "number": 1, "filamentCount": 2, "filaments": [
            { "id": 2, "type": "PLA", "color": "#FA6644" }] }] })
    }
    fn state() -> Value {
        json!({ "status": "IDLE", "sdcard": true, "ams": [{ "id": "0", "trays": [
            { "id": "0", "type": "PLA", "color": "#FA6644" }, { "id": "1", "type": "PETG", "color": "#FA6644" },
            { "id": "2", "type": "PLA", "color": "#000000" }, { "id": "3", "type": "" }] }] })
    }
    fn input(slot: i64) -> Value {
        json!({ "confirmed": true, "plate": 1, "useAms": true, "mapping": [-1, slot] })
    }
    fn refused(change: impl Fn(&mut Value, &mut Value)) -> AppError {
        let (mut input, mut state) = (input(0), state());
        change(&mut input, &mut state);
        build_print_request(&project(), &input, &state).unwrap_err()
    }

    #[test]
    fn builds_a_job_for_a_matching_tray() {
        let request = build_print_request(&project(), &input(0), &state()).unwrap();
        let print = &request["print"];
        assert_eq!(print["param"], "Metadata/plate_1.gcode");
        assert_eq!(print["url"], "ftp:///ab.gcode.3mf");
        assert_eq!(print["ams_mapping"], json!([-1, 0]));
        assert_eq!((&print["bed_leveling"], &print["auto_bed_leveling"]), (&json!(true), &json!(1)));
    }

    #[test]
    fn refuses_unsafe_or_mismatched_jobs() {
        assert_eq!(refused(|i, _| i["confirmed"] = json!(false)).status, 400);
        for status in ["RUNNING", "UNKNOWN"] {
            assert_eq!(refused(|_, s| s["status"] = json!(status)).status, 409);
        }
        assert_eq!(refused(|_, s| s["sdcard"] = Value::Null).status, 409);
        assert!(refused(|i, _| i["plate"] = json!(2)).message.contains("Plate"));
        assert!(refused(|i, _| i["mapping"] = json!([0])).message.contains("2 vị trí"));
        assert!(refused(|i, _| i["mapping"] = json!([0, 254])).message.contains("2 vị trí"));
        assert!(refused(|i, _| i["mapping"] = json!([-1, 1])).message.contains("PETG"));
        assert!(refused(|i, _| i["mapping"] = json!([-1, 2])).message.contains("#000000"));
        assert!(refused(|i, _| i["mapping"] = json!([-1, 3])).message.contains("có vật liệu"));
        assert!(refused(|i, _| i["mapping"] = json!([-1, -1])).message.contains("không có trong"));
        assert!(refused(|i, _| i["mappingMode"] = json!("x")).message.contains("không hợp lệ"));
        let mut manual = input(1);
        manual["mappingMode"] = json!("manual");
        assert!(build_print_request(&project(), &manual, &state()).is_ok());
    }

    #[test]
    fn asks_for_a_timelapse_only_when_requested() {
        let single = |choice: Option<Value>| {
            let mut input = input(0);
            if let Some(choice) = choice {
                input["timelapse"] = choice;
            }
            build_print_request(&project(), &input, &state()).map(|r| r["print"]["timelapse"].clone())
        };
        assert_eq!(single(Some(json!(true))).unwrap(), true);
        assert_eq!(single(Some(json!(false))).unwrap(), false);
        assert_eq!(single(None).unwrap(), false);
        assert!(single(Some(json!("true"))).unwrap_err().message.contains("timelapse"));
        assert!(single(Some(Value::Null)).is_err());
        let (project, state) = (project(), state());
        let queued =
            |choice: Value| automatic_print_input(&project, &project["plates"][0], &state, Some(&choice));
        assert_eq!(queued(json!(true)).unwrap()["timelapse"], true);
        assert!(queued(json!("yes")).unwrap_err().message.contains("timelapse"));
    }

    #[test]
    fn automatic_choice_must_be_unambiguous() {
        let choose = |name: &str, state: &Value| {
            let mut project = project();
            project["name"] = json!(name);
            automatic_print_input(&project, &project["plates"][0], state, None).map(|i| i["mapping"].clone())
        };
        assert_eq!(choose("Vỏ", &state()).unwrap(), json!([-1, 0]));
        assert_eq!(choose("Vỏ-AMS1", &state()).unwrap(), json!([-1, 0]));
        assert!(choose("Vỏ AMS2", &state()).is_err());
        let mut twins = state();
        twins["ams"][0]["trays"][2]["color"] = json!("#FA6644");
        assert!(choose("Vỏ", &twins).unwrap_err().message.contains("AMS1, AMS2"));
    }
}
