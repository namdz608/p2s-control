//! Tracks a calibration from the request to an outcome the printer itself reported.
use crate::command::is_busy;
use crate::printer::{iso_now, Inner};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub struct Maintenance {
    status: &'static str,
    message: &'static str,
    sequence: String,
    started_at: Option<String>,
    updated_at: Option<String>,
    pub deadline: Option<Instant>,
    observed_run: bool,
    observed_file: bool,
}

impl Default for Maintenance {
    fn default() -> Self {
        Self {
            status: "idle",
            message: "Chưa chạy hiệu chuẩn trong phiên này.",
            sequence: String::new(),
            started_at: None,
            updated_at: None,
            deadline: None,
            observed_run: false,
            observed_file: false,
        }
    }
}

impl Maintenance {
    pub fn active(&self) -> bool {
        matches!(self.status, "awaiting_start" | "running" | "uncertain")
    }
    pub fn running(&self) -> bool {
        self.status == "running"
    }
    pub fn snapshot(&self) -> Value {
        let mut state = json!({ "status": self.status, "message": self.message, "active": self.active() });
        if let Some(started) = &self.started_at {
            state["sequence"] = json!(self.sequence);
            state["startedAt"] = json!(started);
            state["updatedAt"] = json!(self.updated_at);
        }
        state
    }
}

impl Inner {
    fn set_maintenance(&mut self, status: &'static str, message: &'static str) {
        let state = &mut self.maintenance;
        state.deadline = (status == "awaiting_start").then(|| Instant::now() + Duration::from_secs(60));
        state.status = status;
        state.message = message;
        state.updated_at = Some(iso_now());
        self.event(message, if matches!(status, "failed" | "uncertain") { "error" } else { "info" });
    }

    pub fn begin_maintenance(&mut self, sequence: &str) {
        self.maintenance =
            Maintenance { sequence: sequence.into(), started_at: Some(iso_now()), ..Maintenance::default() };
        let message = "Đã gửi yêu cầu hiệu chuẩn. Đang chờ máy xác nhận bắt đầu.";
        self.set_maintenance("awaiting_start", message);
    }

    pub fn maintenance_uncertain(&mut self) {
        if self.maintenance.active() {
            self.set_maintenance("uncertain", "Chưa xác nhận được hiệu chuẩn. Kiểm tra trực tiếp máy rồi kết nối lại để đọc trạng thái; không gửi lại khi máy đang chạy.");
        }
    }

    pub fn maintenance_disconnected(&mut self) {
        self.maintenance.deadline = None;
        if self.maintenance.active() {
            self.set_maintenance(
                "interrupted",
                "Mất phiên theo dõi hiệu chuẩn. Kết nối lại để đọc trạng thái thực tế trên máy.",
            );
        }
    }

    pub fn observe_maintenance(&mut self, reply: &Value) {
        if !self.maintenance.active() || !reply.is_object() {
            return;
        }
        let refused = matches!(reply["result"].as_str(), Some("fail" | "failed"));
        let ours = reply["command"] == "calibration"
            && crate::printer::sequence_of(reply) == self.maintenance.sequence;
        if ours && refused {
            self.set_maintenance(
                "failed",
                "Máy từ chối hiệu chuẩn. Kiểm tra Developer Mode, firmware và lỗi trên màn hình máy.",
            );
            return;
        }
        if !["gcode_state", "gcode_file", "print_error"].iter().any(|key| reply.get(key).is_some()) {
            return;
        }
        // A filename left over from an earlier run proves nothing about this one.
        self.maintenance.observed_file |= reply.get("gcode_file").is_some();
        let state = &self.raw["print"];
        let status = state["gcode_state"].as_str().unwrap_or("").to_string();
        let calibration = self.maintenance.observed_file
            && state["gcode_file"].as_str().is_some_and(|file| file.contains("auto_cali_for_user"));
        let failed = status == "FAILED" || state["print_error"].as_f64().is_some_and(|code| code != 0.0);
        if self.maintenance.observed_run && !calibration {
            if self.maintenance.status != "uncertain" {
                self.maintenance_uncertain();
            }
        } else if is_busy(&status) && calibration && self.maintenance.status != "running" {
            self.maintenance.observed_run = true;
            let message = "Máy đã xác nhận đang chạy hiệu chuẩn. Theo dõi trực tiếp máy.";
            self.set_maintenance("running", message);
        } else if self.maintenance.observed_run && reply.get("gcode_state").is_some() {
            if failed {
                let message = "Hiệu chuẩn bị dừng hoặc có lỗi. Kiểm tra màn hình máy.";
                self.set_maintenance("failed", message);
            } else if matches!(status.as_str(), "FINISH" | "IDLE") {
                let message = "Máy đã kết thúc hiệu chuẩn. Kiểm tra kết quả trên màn hình máy.";
                self.set_maintenance("completed", message);
            }
        }
    }
}
