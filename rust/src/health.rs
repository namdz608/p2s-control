//! Printer fault codes and the read-only health report.
use crate::command::is_resting;
use crate::printer_state::number;
use serde_json::{json, Value};

const RECOVERABLE: [&str; 2] = ["0300400C", "0300110000020002"];

fn uint32(value: &Value) -> Option<u32> {
    let digits = value.as_str().is_none_or(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    let number = number(value).filter(|n| digits && !value.is_boolean() && n.fract() == 0.0)?;
    (0.0..=f64::from(u32::MAX)).contains(&number).then_some(number as u32)
}

pub fn printer_faults(state: &Value) -> Vec<Value> {
    let mut faults: Vec<Value> = Vec::new();
    let mut add = |kind: &str, code: String, severity: &str, title: String| {
        if faults.iter().any(|f| f["kind"] == kind && f["code"] == code) {
            return;
        }
        let url = format!("https://e.bambulab.com/?e={code}");
        faults.push(json!({
            "kind": kind, "code": code, "severity": severity, "title": title, "url": url,
            "description": "Xem hướng dẫn Bambu hoặc kiểm tra thông báo trên màn hình máy in.",
        }));
    };
    if let Some(code) = uint32(&state["printError"]).filter(|code| *code != 0) {
        add("print", format!("{code:08X}"), "error", "Lỗi tác vụ in".into());
    }
    for item in state["hms"].as_array().into_iter().flatten() {
        let (Some(attr), Some(code)) = (uint32(&item["attr"]), uint32(&item["code"])) else {
            continue;
        };
        let severity = match code >> 16 {
            1 | 2 => "error",
            4 => "info",
            _ => "warning",
        };
        let module = match attr >> 24 {
            3 => "Bộ điều khiển chuyển động",
            5 => "Bo mạch chính",
            7 => "AMS",
            8 => "Đầu in",
            12 => "Camera",
            _ => "Máy in",
        };
        add("hms", format!("{attr:08X}{code:08X}"), severity, format!("HMS · {module}"));
    }
    faults
}

pub fn has_error(faults: &[Value]) -> bool {
    faults.iter().any(|fault| fault["severity"] == "error")
}

pub fn blocking_maintenance_fault(state: &Value) -> bool {
    printer_faults(state)
        .iter()
        .any(|f| f["severity"] == "error" && !RECOVERABLE.contains(&f["code"].as_str().unwrap_or("")))
}

pub fn inspect_printer(state: &Value, faults: Vec<Value>) -> Value {
    let live = state["fresh"] == true;
    let fresh = live && state["healthFresh"] != false;
    let known = |field: &str| state["fieldFresh"][field] != false;
    let status = state["status"].as_str().unwrap_or("UNKNOWN");
    let maintaining = state["maintenance"]["active"] == true;
    let mut checks: Vec<Value> = Vec::new();
    let mut add = |id: &str, title: &str, status: &str, message: &str| {
        checks.push(json!({ "id": id, "title": title, "status": status, "message": message }));
    };

    let configured = state["connection"] != "unconfigured";
    let (result, message) = match configured {
        true => ("pass", "Đã lưu cấu hình máy in."),
        false => ("fail", "Thêm IP, serial và Access Code trong Kết nối máy in."),
    };
    add("config", "Cấu hình máy in", result, message);

    if state["connection"] == "connected" {
        add("connection", "Kết nối MQTT", "pass", "Đã kết nối đến máy in.");
    } else {
        let message = state["message"].as_str().filter(|m| !m.is_empty());
        let message = message.unwrap_or("Kiểm tra mạng, LAN Only và Developer Mode.");
        add("connection", "Kết nối MQTT", "fail", message);
    }

    let (result, message) = match fresh {
        true => ("pass", "Đang nhận trạng thái mới từ máy in."),
        false => ("unknown", "Chưa có dữ liệu mới; chưa thể kết luận tình trạng máy."),
    };
    add("telemetry", "Dữ liệu từ máy in", result, message);

    let counted = format!("Máy đang báo {} lỗi/cảnh báo.", faults.len());
    let (result, message) = match () {
        () if !fresh => ("unknown", "Các mã bên dưới là dữ liệu gần nhất, cần kiểm tra lại kết nối."),
        () if has_error(&faults) => ("fail", counted.as_str()),
        () if !faults.is_empty() => ("warning", counted.as_str()),
        () => ("pass", "Không có lỗi in hoặc cảnh báo HMS trong dữ liệu hiện tại."),
    };
    add("faults", "Lỗi in và cảnh báo HMS", result, message);

    let card = state["sdcard"] == true;
    let result = match () {
        () if !live || !known("sdcard") => "unknown",
        () if card => "pass",
        () => "warning",
    };
    let message = match card {
        true => "Máy đã nhận thẻ nhớ.",
        false => "Chưa xác nhận thẻ nhớ. Kiểm tra thẻ trước khi gửi tệp in.",
    };
    add("storage", "Thẻ nhớ", result, message);

    let result = match () {
        () if !fresh => "unknown",
        () if is_resting(status) && !maintaining => "pass",
        () => "warning",
    };
    let current = format!("Trạng thái hiện tại: {status}.");
    let message = match () {
        () if maintaining => state["maintenance"]["message"].as_str().unwrap_or(""),
        () if is_resting(status) => "Máy đang rảnh.",
        () => &current,
    };
    add("activity", "Tác vụ trên máy", result, message);

    let sensors =
        [("nozzle", "Nhiệt độ đầu phun", "nozzle_temper"), ("bed", "Nhiệt độ bàn in", "bed_temper")];
    for (id, title, field) in sensors {
        let value = &state[id]["current"];
        let result = if live && known(field) && value.is_number() { "pass" } else { "unknown" };
        let message = match value.is_number() {
            true => format!("{value}°C · chỉ đọc cảm biến, không gia nhiệt thử."),
            false => "Máy chưa cung cấp giá trị cảm biến.".into(),
        };
        add(id, title, result, &message);
    }

    let any = |wanted: &[&str]| checks.iter().any(|c| wanted.contains(&c["status"].as_str().unwrap_or("")));
    let overall = match () {
        () if !fresh => "unknown",
        () if any(&["fail"]) => "error",
        () if any(&["warning", "unknown"]) => "warning",
        () => "ok",
    };
    json!({ "status": overall, "lastReport": state["lastReport"], "checks": checks, "faults": faults })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faults_are_deduplicated_and_malformed_entries_ignored() {
        let item = json!({ "attr": 0x0300_1100u32, "code": 0x0002_0002 });
        let state =
            json!({ "printError": 0x0300_400C, "hms": [item, item, null, { "attr": -1, "code": 1 }] });
        let faults = printer_faults(&state);
        let codes: Vec<_> = faults.iter().map(|f| f["code"].as_str().unwrap()).collect();
        assert_eq!(codes, ["0300400C", "0300110000020002"]);
        assert!(has_error(&faults) && !blocking_maintenance_fault(&state));
        assert!(printer_faults(&json!({ "printError": 0, "hms": [] })).is_empty());
    }

    #[test]
    fn stale_data_is_never_healthy() {
        let mut state = json!({
            "connection": "connected", "fresh": true, "healthFresh": true, "status": "IDLE", "sdcard": true,
            "nozzle": { "current": 24 }, "bed": { "current": 24 }, "maintenance": { "active": false },
        });
        assert_eq!(inspect_printer(&state, vec![])["status"], "ok");
        state["healthFresh"] = json!(false);
        assert_eq!(inspect_printer(&state, vec![])["status"], "unknown");
    }
}
