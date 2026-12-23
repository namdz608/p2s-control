//! Builds the only MQTT commands the web app may send. There is no raw G-code input.
use crate::error::{AppError, Result};
use serde_json::{json, Value};

pub fn is_busy(status: &str) -> bool {
    matches!(status, "RUNNING" | "PAUSE" | "PREPARE" | "SLICING")
}

pub fn is_resting(status: &str) -> bool {
    matches!(status, "IDLE" | "FINISH" | "FAILED")
}

/// JavaScript Number.isInteger: 220 and 220.0 are both whole numbers.
pub fn whole(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_f64().filter(|n| n.fract() == 0.0 && n.abs() < 9e15).map(|n| n as i64))
}

fn bounded(value: &Value, low: i64, high: i64) -> Result<i64> {
    whole(value)
        .filter(|n| (low..=high).contains(n))
        .ok_or_else(|| AppError::bad(format!("Giá trị phải là số nguyên từ {low} đến {high}.")))
}

fn require(condition: bool, error: AppError) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(error)
    }
}

fn calibration_bits(options: &Value) -> Result<i64> {
    let invalid = || AppError::bad("Các mục hiệu chuẩn không hợp lệ.");
    let mut bits = 0;
    for (key, value) in options.as_object().ok_or_else(invalid)? {
        let bit = match key.as_str() {
            "bedLeveling" => 2,
            "vibration" => 4,
            "motorNoise" => 8,
            _ => return Err(invalid()),
        };
        if value.as_bool().ok_or_else(invalid)? {
            bits += bit;
        }
    }
    require(bits != 0, AppError::bad("Chọn ít nhất một mục hiệu chuẩn."))?;
    Ok(bits)
}

pub fn make_command(input: &Value, sequence: u64, status: &str) -> Result<Value> {
    let sequence = sequence.to_string();
    let print = |command: &str| json!({ "print": { "sequence_id": sequence, "command": command } });
    let with = |command: &str, key: &str, value: Value| {
        let mut payload = print(command);
        payload["print"][key] = value;
        payload
    };
    let confirmed = input["confirmed"] == true;
    let kind = input["type"].as_str().unwrap_or("");
    match kind {
        "calibration" => {
            require(confirmed, AppError::bad("Cần xác nhận chạy hiệu chuẩn."))?;
            require(is_resting(status), AppError::conflict("Chỉ chạy hiệu chuẩn khi máy đang rảnh."))?;
            Ok(with("calibration", "option", json!(calibration_bits(&input["options"])?)))
        }
        "systemCheck" => {
            require(confirmed, AppError::bad("Cần xác nhận kiểm tra toàn hệ thống."))?;
            let busy = AppError::conflict("Chỉ kiểm tra toàn hệ thống khi máy đang rảnh.");
            require(is_resting(status), busy)?;
            Ok(with("calibration", "option", json!(2 + 4 + 8)))
        }
        "pause" => {
            require(status == "RUNNING", AppError::conflict("Chỉ tạm dừng khi máy đang in."))?;
            Ok(print("pause"))
        }
        "resume" => {
            require(status == "PAUSE", AppError::conflict("Chỉ tiếp tục khi máy đang tạm dừng."))?;
            Ok(print("resume"))
        }
        "stop" => {
            require(is_busy(status), AppError::conflict("Máy hiện không có tác vụ để dừng."))?;
            Ok(print("stop"))
        }
        "amsAutoRefill" => {
            let enabled = input["value"].as_bool();
            let enabled =
                enabled.ok_or_else(|| AppError::bad("Trạng thái tự chuyển cuộn phải là bật hoặc tắt."))?;
            Ok(with("print_option", "auto_switch_filament", json!(enabled)))
        }
        "light" => {
            let on = input["value"].as_bool().ok_or_else(|| AppError::bad("Trạng thái đèn không hợp lệ."))?;
            Ok(json!({ "system": {
                "sequence_id": sequence,
                "command": "ledctrl",
                "led_node": "chamber_light",
                "led_mode": if on { "on" } else { "off" },
                "led_on_time": 500,
                "led_off_time": 500,
                "loop_times": 0,
                "interval_time": 0,
            }}))
        }
        "speed" => {
            require(is_busy(status), AppError::conflict("Đổi tốc độ khi máy có tác vụ in."))?;
            Ok(with("print_speed", "param", json!(bounded(&input["value"], 1, 4)?.to_string())))
        }
        "nozzle" | "bed" => {
            let (code, limit) = if kind == "nozzle" { ("M104", 300) } else { ("M140", 110) };
            let value = bounded(&input["value"], 0, limit)?;
            let allowed = value == 0 || confirmed || input.get("confirmed").is_none();
            require(allowed, AppError::bad("Cần xác nhận thay đổi nhiệt độ."))?;
            Ok(with("gcode_line", "param", json!(format!("{code} S{value}\n"))))
        }
        _ => Err(AppError::bad("Lệnh không được hỗ trợ.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_validate_input_and_refuse_raw_gcode() {
        let make = |input: Value, status: &str| make_command(&input, 9, status);
        let nozzle = make(json!({ "type": "nozzle", "value": 210 }), "IDLE").unwrap();
        assert_eq!(
            nozzle["print"],
            json!({ "sequence_id": "9", "command": "gcode_line", "param": "M104 S210\n" })
        );
        assert_eq!(make(json!({ "type": "speed", "value": 2 }), "RUNNING").unwrap()["print"]["param"], "2");
        assert_eq!(
            make(json!({ "type": "light", "value": true }), "IDLE").unwrap()["system"]["led_mode"],
            "on"
        );
        for (input, status) in [
            (json!({ "type": "nozzle", "value": 301 }), "IDLE"),
            (json!({ "type": "nozzle", "value": 210, "confirmed": false }), "IDLE"),
            (json!({ "type": "bed", "value": "60\nG28" }), "IDLE"),
            (json!({ "type": "speed", "value": 5 }), "RUNNING"),
            (json!({ "type": "resume" }), "RUNNING"),
            (json!({ "type": "stop" }), "IDLE"),
            (json!({ "type": "gcode", "value": "G28" }), "IDLE"),
            (json!({}), "IDLE"),
        ] {
            assert!(make(input.clone(), status).is_err(), "{input}");
        }
    }

    #[test]
    fn calibration_needs_confirmation_idle_printer_and_known_options() {
        let input = |options: Value| json!({ "type": "calibration", "confirmed": true, "options": options });
        let chosen = input(json!({ "bedLeveling": true, "vibration": true, "motorNoise": false }));
        assert_eq!(make_command(&chosen, 1, "IDLE").unwrap()["print"]["option"], 6);
        assert_eq!(make_command(&chosen, 1, "RUNNING").unwrap_err().status, 409);
        for options in [json!({}), json!({ "bits": true }), json!({ "vibration": 1 }), json!([]), Value::Null]
        {
            assert_eq!(make_command(&input(options), 1, "IDLE").unwrap_err().status, 400);
        }
    }
}
