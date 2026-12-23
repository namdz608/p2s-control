//! Port of server/models/printer-state.model.mjs. Output must stay JSON-compatible with it.
use serde_json::{json, Map, Value};

const BLOCKED: [&str; 3] = ["__proto__", "constructor", "prototype"];

/// P2S sends deltas: objects merge recursively, arrays are replaced whole.
pub fn merge_report(base: &mut Value, delta: &Value) {
    if !base.is_object() {
        *base = Value::Object(Map::new());
    }
    let (Some(target), Some(changes)) = (base.as_object_mut(), delta.as_object()) else {
        return;
    };
    for (key, value) in changes {
        if BLOCKED.contains(&key.as_str()) {
            continue;
        }
        match value {
            Value::Object(_) => merge_report(target.entry(key.clone()).or_insert(Value::Null), value),
            Value::Array(items) => {
                let copied = items.iter().map(clean).collect();
                target.insert(key.clone(), Value::Array(copied));
            }
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

fn clean(value: &Value) -> Value {
    if !value.is_object() {
        return value.clone();
    }
    let mut result = Value::Null;
    merge_report(&mut result, value);
    result
}

/// JavaScript `Number(value)` for the types P2S sends, with null for anything not finite.
pub fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) if s.is_empty() => None,
        Value::String(s) if s.trim().is_empty() => Some(0.0),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|n| n.is_finite()),
        _ => None,
    }
}

/// Emit whole numbers without a fraction, as JSON.stringify does.
pub fn js_number(value: Option<f64>) -> Value {
    match value {
        None => Value::Null,
        Some(n) if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 => json!(n as i64),
        Some(n) => json!(n),
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "undefined".into(),
        other => other.to_string(),
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn non_empty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Extruder {
    pub loaded: bool,
    pub direction: i64,
    pub busy: bool,
    pub source: Option<String>,
    pub ams: i64,
    pub slot: i64,
}

/// `snow` is the slot feeding now. `ams.tray_now` can be stale on P2S.
pub fn read_extruder(state: &Value, info: &Value) -> Option<Extruder> {
    let state = state.as_i64().filter(|s| s & 15 == 1)?;
    let entry = items(info).iter().find(|e| e["id"].as_i64() == Some(0))?;
    let (bits, snow) = (entry["info"].as_i64()?, entry["snow"].as_i64()?);
    let (ams, slot) = ((snow >> 8) & 255, snow & 255);
    Some(Extruder {
        loaded: bits & 2 != 0,
        direction: (bits >> 11) & 3,
        busy: state & (1 << 19) != 0,
        source: match (ams, slot) {
            (_, 255) => None,
            (254.., _) => Some("external".into()),
            _ => Some(format!("{ams}:{slot}")),
        },
        ams,
        slot,
    })
}

pub fn active_filament(
    vir_slot: &Value,
    vt_tray: &Value,
    units: &Value,
    extruder: Option<&Extruder>,
    tray_now: Option<i64>,
) -> Value {
    let (ams, slot, external) = match extruder {
        Some(e) if !e.loaded || e.source.is_none() => return Value::Null,
        Some(e) => (e.ams, e.slot, e.source.as_deref() == Some("external")),
        None => match tray_now {
            None | Some(255) => return Value::Null,
            Some(254) => (255, 0, true),
            Some(n) if (128..136).contains(&n) => (n, 0, false),
            Some(n) => (n / 4, n % 4, false),
        },
    };
    let id = |item: &Value| number(&item["id"]);
    if external {
        let single = std::slice::from_ref(vir_slot);
        let slots = vir_slot.as_array().map_or(single, Vec::as_slice);
        let tray = slots
            .iter()
            .find(|t| id(t) == Some(ams as f64))
            .or_else(|| slots.iter().find(|t| matches!(id(t), Some(n) if n == 254.0 || n == 255.0)))
            .unwrap_or(vt_tray);
        return json!({ "source": "external", "type": tray["tray_type"].as_str().unwrap_or("") });
    }
    items(units)
        .iter()
        .find(|u| id(u) == Some(ams as f64))
        .and_then(|u| items(&u["trays"]).iter().find(|t| id(t) == Some(slot as f64)))
        .map_or(Value::Null, |t| {
            json!({ "source": "ams", "amsId": ams, "trayId": slot, "type": t["type"].as_str().unwrap_or("") })
        })
}

#[derive(Debug, Clone, PartialEq)]
pub enum RefillReport {
    Chains(Vec<Value>),
    Masks(Vec<Value>),
}

/// None means the printer has not reported groups; an empty list means it reported none.
pub fn ams_refill_report(print: &Value) -> Option<RefillReport> {
    if let Some(chains) = print["RefillInfo"].as_array() {
        return Some(RefillReport::Chains(chains.clone()));
    }
    let info = items(&print["device"]["extruder"]["info"]);
    if let Some(extruder) = info.iter().find(|e| e["id"].as_i64() == Some(0)) {
        return Some(RefillReport::Masks(items(&extruder["filam_bak"]).to_vec()));
    }
    print["filam_bak"].as_array().map(|m| RefillReport::Masks(m.clone()))
}

fn ams_refill_groups(report: Option<&RefillReport>, units: &[Value]) -> Value {
    let Some(report) = report else {
        return Value::Null;
    };
    let whole = |v: &Value| number(v).filter(|n| n.fract() == 0.0).map(|n| n as i64);
    let slots: Vec<(i64, i64)> = units
        .iter()
        .flat_map(|u| items(&u["trays"]).iter().map(move |t| (whole(&u["id"]), whole(&t["id"]))))
        .filter_map(|(a, t)| Some((a?, t?)))
        .filter(|(a, t)| (0..=255).contains(a) && (0..4).contains(t))
        .collect();
    let groups: Vec<Vec<(i64, i64)>> = match report {
        RefillReport::Chains(chains) => chains
            .iter()
            .map(|chain| {
                let mut group = Vec::new();
                for spool in items(&chain["spool"]) {
                    let position = spool["pos"].as_i64();
                    let slot = slots.iter().find(|(a, t)| Some(a * 256 + t) == position);
                    if let Some(slot) = slot.filter(|s| !group.contains(*s)) {
                        group.push(*slot);
                    }
                }
                group
            })
            .collect(),
        // One bitmask per group. AMS HT starts at bit 16.
        RefillReport::Masks(masks) => {
            let mut seen = Vec::new();
            for mask in masks.iter().filter_map(Value::as_i64) {
                if (-0x8000_0000..=0xffff_ffff).contains(&mask) && !seen.contains(&mask) {
                    seen.push(mask);
                }
            }
            seen.iter()
                .map(|mask| {
                    let set = |&(a, t): &(i64, i64)| match a {
                        0..=3 => mask & (1 << (a * 4 + t)) != 0,
                        128..=135 if t == 0 => mask & (1 << (a - 112)) != 0,
                        _ => false,
                    };
                    slots.iter().copied().filter(set).collect()
                })
                .collect()
        }
    };
    groups
        .into_iter()
        .filter(|g| g.len() > 1)
        .map(|g| g.into_iter().map(|(a, t)| json!({ "amsId": a, "trayId": t })).collect::<Value>())
        .collect()
}

fn usb_space(source: &Value) -> Option<Value> {
    let total = number(&source["tl_external_total_kb"])?;
    let free = number(&source["tl_external_free_kb"])?;
    if total <= 0.0 || free < 0.0 || free > total {
        return None;
    }
    let bytes = |kb: f64| js_number(Some((kb * 1024.0).round()));
    Some(json!({ "totalBytes": bytes(total), "freeBytes": bytes(free) }))
}

fn tray_color(value: &Value) -> String {
    match value.as_str() {
        Some(c) if c.len() == 8 && c.bytes().all(|b| b.is_ascii_hexdigit()) => format!("#{}", &c[..6]),
        _ => "#70777d".into(),
    }
}

pub fn summarize(raw: &Value, refill: Option<&RefillReport>) -> Value {
    let p = &raw["print"];
    let n = |value: &Value| js_number(number(value));
    let ams: Vec<Value> = items(&p["ams"]["ams"])
        .iter()
        .map(|unit| {
            let trays: Vec<Value> = items(&unit["tray"])
                .iter()
                .map(|tray| {
                    let kind = non_empty(&tray["tray_type"]);
                    json!({
                        "id": text(&tray["id"]),
                        "type": kind.unwrap_or(""),
                        "name": non_empty(&tray["tray_sub_brands"]).or(kind).unwrap_or("Trống"),
                        "color": tray_color(&tray["tray_color"]),
                        "remaining": js_number(number(&tray["remain"]).filter(|r| *r >= 0.0)),
                        "weight": n(&tray["tray_weight"]),
                        "nozzleMin": n(&tray["nozzle_temp_min"]),
                        "nozzleMax": n(&tray["nozzle_temp_max"]),
                    })
                })
                .collect();
            json!({
                "id": text(&unit["id"]),
                "humidity": n(&unit["humidity_raw"]),
                "humidityLevel": n(&unit["humidity"]),
                "temperature": n(&unit["temp"]),
                "trays": trays,
            })
        })
        .collect();
    let ctc = &p["device"]["ctc"]["info"]["temp"];
    let chamber = if ctc.is_null() { &p["chamber_temper"] } else { ctc };
    let light = items(&p["lights_report"]).iter().find(|i| i["node"] == "chamber_light");
    let hms: Vec<Value> = items(&p["hms"])
        .iter()
        .filter(|item| item.is_object())
        .map(|item| json!({ "attr": item["attr"], "code": item["code"] }))
        .collect();
    let groups = ams_refill_groups(refill, &ams);
    json!({
        "status": p["gcode_state"].as_str().unwrap_or("UNKNOWN"),
        "task": non_empty(&p["subtask_name"]),
        "activeFile": p["gcode_file"].as_str(),
        "progress": n(&p["mc_percent"]),
        "remaining": n(&p["mc_remaining_time"]),
        "layer": n(&p["layer_num"]),
        "totalLayers": n(&p["total_layer_num"]),
        "nozzle": { "current": n(&p["nozzle_temper"]), "target": n(&p["nozzle_target_temper"]) },
        "bed": { "current": n(&p["bed_temper"]), "target": n(&p["bed_target_temper"]) },
        "chamber": n(chamber),
        "speed": n(&p["spd_lvl"]),
        "wifi": p["wifi_signal"].as_str(),
        "light": light.is_some_and(|i| i["mode"] == "on"),
        "sdcard": p["sdcard"].as_bool(),
        "usbSpace": usb_space(&p["ipcam"]).or_else(|| usb_space(&p["device"]["cam"])),
        "printError": n(&p["print_error"]),
        "hms": hms,
        "ams": ams,
        "amsRefillGroups": groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(raw: &Value) -> Value {
        summarize(raw, ams_refill_report(&raw["print"]).as_ref())["amsRefillGroups"].clone()
    }

    fn four_trays() -> Value {
        json!([{ "id": "0", "tray": [{ "id": "0" }, { "id": "1" }, { "id": "2" }, { "id": "3" }] }])
    }

    #[test]
    fn refill_groups_follow_printer_masks() {
        let mut raw = json!({ "print": {
            "ams": { "ams": four_trays() },
            "device": { "extruder": { "info": [{ "id": 0, "filam_bak": [5] }] } },
        }});
        assert_eq!(groups(&raw), json!([[{ "amsId": 0, "trayId": 0 }, { "amsId": 0, "trayId": 2 }]]));
        let delta =
            json!({ "print": { "device": { "extruder": { "info": [{ "id": 0, "filam_bak": [9] }] } } } });
        merge_report(&mut raw, &delta);
        assert_eq!(groups(&raw), json!([[{ "amsId": 0, "trayId": 0 }, { "amsId": 0, "trayId": 3 }]]));
        merge_report(&mut raw, &json!({ "print": { "device": { "extruder": { "info": [{ "id": 0 }] } } } }));
        assert_eq!(groups(&raw), json!([]));
        assert_eq!(groups(&json!({})), Value::Null);
    }

    #[test]
    fn refill_groups_include_ams_ht_and_keep_chain_order() {
        let mut units = four_trays();
        units.as_array_mut().unwrap().push(json!({ "id": "128", "tray": [{ "id": "0" }] }));
        let masks = json!({ "print": { "ams": { "ams": units }, "filam_bak": [0x10001] } });
        assert_eq!(groups(&masks), json!([[{ "amsId": 0, "trayId": 0 }, { "amsId": 128, "trayId": 0 }]]));
        let chains = json!({ "print": {
            "ams": { "ams": units },
            "RefillInfo": [{ "spool": [{ "pos": 32768 }, { "pos": 3 }] }],
        }});
        assert_eq!(groups(&chains), json!([[{ "amsId": 128, "trayId": 0 }, { "amsId": 0, "trayId": 3 }]]));
    }

    #[test]
    fn external_spool_wins_over_stale_tray_now() {
        // Values reported by the real P2S on 2026-12-23 while tray_now still said A1.
        let info = json!([{ "id": 0, "info": 74, "snow": 65280 }]);
        let extruder = read_extruder(&json!(1), &info).unwrap();
        assert!(extruder.loaded && !extruder.busy);
        assert_eq!(extruder.source.as_deref(), Some("external"));
        let virtual_slot = json!([{ "id": "255", "tray_type": "PLA" }]);
        let filament = active_filament(&virtual_slot, &Value::Null, &json!([]), Some(&extruder), Some(0));
        assert_eq!(filament, json!({ "source": "external", "type": "PLA" }));
    }

    #[test]
    fn active_filament_reads_ams_slot_and_unloaded_state() {
        let units =
            json!([{ "id": "0", "trays": [{ "id": "0", "type": "PLA" }, { "id": "1", "type": "PETG" }] }]);
        let at = |info: i64, snow: i64| {
            read_extruder(&json!(1), &json!([{ "id": 0, "info": info, "snow": snow }])).unwrap()
        };
        let read = |e: Option<&Extruder>, tray| active_filament(&Value::Null, &Value::Null, &units, e, tray);
        let petg = json!({ "source": "ams", "amsId": 0, "trayId": 1, "type": "PETG" });
        assert_eq!(read(Some(&at(74, 1)), Some(0)), petg);
        assert_eq!(read(Some(&at(72, 0)), Some(0)), Value::Null);
        assert_eq!(read(None, Some(1)), petg);
        assert_eq!(read(None, Some(255)), Value::Null);
    }

    #[test]
    fn merge_replaces_arrays_and_blocks_prototype_keys() {
        let mut raw = json!({ "print": { "a": { "x": 1 }, "list": [1, 2] } });
        merge_report(
            &mut raw,
            &json!({ "print": { "a": { "y": 2 }, "list": [{ "__proto__": 1, "z": 3 }] }, "constructor": {} }),
        );
        assert_eq!(raw, json!({ "print": { "a": { "x": 1, "y": 2 }, "list": [{ "z": 3 }] } }));
    }

    #[test]
    fn summary_matches_node_values() {
        let state = summarize(
            &json!({ "print": {
                "nozzle_temper": 220.0, "bed_temper": "55.5",
                "ams": { "ams": [{ "id": "0", "tray": [{ "id": "0", "tray_type": "PLA", "tray_color": "FA6644FF", "remain": -1 }] }] },
                "ipcam": { "tl_external_total_kb": "1048576", "tl_external_free_kb": 524288 },
            }}),
            None,
        );
        assert_eq!(state["status"], "UNKNOWN");
        assert_eq!(state["nozzle"], json!({ "current": 220, "target": null }));
        assert_eq!(state["bed"]["current"], json!(55.5));
        assert_eq!(state["ams"][0]["trays"][0]["color"], "#FA6644");
        assert_eq!(state["ams"][0]["trays"][0]["remaining"], Value::Null);
        assert_eq!(state["usbSpace"], json!({ "totalBytes": 1073741824i64, "freeBytes": 536870912i64 }));
    }
}
