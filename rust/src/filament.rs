//! Guided filament operations: change, purge, retract, unload and moving a stuck nozzle to the door.
//!
//! Every step waits for the printer to report the previous one. When a report is missing or
//! contradicts the plan the operation becomes `uncertain` and sends nothing more.
use crate::command::{is_resting, make_command, whole};
use crate::error::{AppError, Result};
use crate::files::random;
use crate::health::{has_error, printer_faults};
use crate::printer::{sequence_of, Inner, Outgoing, Printer};
use crate::printer_state::Extruder;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const TELEMETRY: [&str; 3] = ["ams_status", "extruder_state", "extruder_info"];
const DOOR_SWEEP: &str = "G90\nG1 Z200 F1200\nG1 X128 Y40 F6000\nG1 Z120 F800\nG1 X70 F2400\nG1 X186 F2400\nG1 X128 F2400\nG1 Y70 F2400\nG1 Y40 F2400\n";

#[derive(Clone, Copy, Default, PartialEq)]
struct Target {
    ams: i64,
    slot: i64,
    target: i64,
}

pub struct Filament {
    status: &'static str,
    message: Option<String>,
    pub deadline: Option<Instant>,
    id: Option<String>,
    mode: Option<&'static str>,
    source: Option<String>,
    old_temp: Option<i64>,
    new_temp: Option<i64>,
    temperature: Option<i64>,
    last_verified: Option<&'static str>,
    target: Target,
    old_source: Option<String>,
    packet: Value,
    accepted: bool,
    observed_action: bool,
    observed_temperature: bool,
    observed_source: bool,
    observed_ams: bool,
    after_cooling: &'static str,
    cooling_message: Option<String>,
    heat_seen: bool,
    move_sent: bool,
    previous_target: i64,
    context_lost: bool,
    /// File and job id of the paused print, or None when the printer was idle.
    job: Option<(Value, Value)>,
    after_restore: (&'static str, String),
    restore_needs_proof: bool,
}

impl Default for Filament {
    fn default() -> Self {
        Self {
            status: "idle",
            message: None,
            deadline: None,
            id: None,
            mode: None,
            source: None,
            old_temp: None,
            new_temp: None,
            temperature: None,
            last_verified: None,
            target: Target::default(),
            old_source: None,
            packet: Value::Null,
            accepted: false,
            observed_action: false,
            observed_temperature: false,
            observed_source: false,
            observed_ams: false,
            after_cooling: "cancelled",
            cooling_message: None,
            heat_seen: false,
            move_sent: false,
            previous_target: 0,
            context_lost: false,
            job: None,
            after_restore: ("cancelled", String::new()),
            restore_needs_proof: false,
        }
    }
}

impl Filament {
    pub fn active(&self) -> bool {
        !matches!(self.status, "idle" | "completed" | "cancelled")
    }
    pub fn uncertain(&self) -> bool {
        self.status == "uncertain"
    }
    fn purging(&self) -> bool {
        matches!(self.mode, Some("purge" | "retract"))
    }
    fn holds_new(&self, extruder: &Extruder) -> bool {
        extruder.loaded
            && extruder.source == self.source
            && (self.source.as_deref() != Some("external") || extruder.ams == self.target.ams)
    }
}

fn in_motion(status: &str) -> bool {
    matches!(
        status,
        "pushing_old"
            | "unloading"
            | "loading"
            | "pushing_new"
            | "unloading_spool"
            | "pushing_purge"
            | "retracting_purge"
            | "moving_clear"
    )
}

fn default_message(status: &str) -> &'static str {
    match status {
        "idle" => "Chọn cuộn mới để bắt đầu.",
        "heating_old" => "Đang nung đầu phun cho sợi cũ.",
        "ready_old" => "Đã đủ nhiệt. Kiểm tra đầu phun ở trên máng xả rồi bấm Đẩy sợi cũ.",
        "pushing_old" => "Đang chờ máy xác nhận đã đẩy sợi cũ.",
        "verify_old" => "Kiểm tra nhựa cũ đã ra khỏi đầu phun rồi xác nhận để rút sợi cũ.",
        "unloading" => "Đang rút sợi cũ. Với cuộn ngoài, làm theo hướng dẫn trên màn hình máy.",
        "waiting_external" => "Đưa sợi mới từ cuộn ngoài vào ống PTFE rồi xác nhận để máy nạp.",
        "waiting_ams_swap" => "Thay cuộn trong khay AMS đã chọn rồi xác nhận để máy nạp.",
        "loading" => "Đang nạp sợi mới. Với cuộn ngoài, làm theo hướng dẫn trên màn hình máy.",
        "verify_new" => "Kiểm tra nhựa mới ra đều rồi bấm Hoàn tất. Có thể đẩy thêm nếu còn lẫn màu cũ.",
        "heating_new" => "Đang nung đầu phun để đẩy thêm sợi mới.",
        "ready_new" => "Đã đủ nhiệt. Kiểm tra đầu phun ở trên máng xả rồi bấm Đẩy sợi mới.",
        "pushing_new" => "Đang chờ máy xác nhận đã đẩy thêm sợi mới.",
        "awaiting_purge_heat" => "Đã gửi yêu cầu. Đang chờ P2S xác nhận nhiệt độ mục tiêu.",
        "heating_purge" => "P2S đã nhận nhiệt độ mục tiêu. Đang nung đầu phun.",
        "ready_purge" => "Đã đủ nhiệt. Kiểm tra đầu phun ở trên máng xả qua camera trước khi thao tác.",
        "pushing_purge" => "Đang chờ máy báo kết thúc nhịp đùn.",
        "retracting_purge" => "Đang chờ máy báo kết thúc nhịp lùi sợi.",
        "restoring_purge" => "Đang trả nhiệt độ mục tiêu về mức trước khi nung.",
        "awaiting_clear_heat" => "Đã gửi yêu cầu nung. Đang chờ P2S xác nhận nhiệt độ.",
        "heating_clear" => "Đang nung đầu phun. Đủ nhiệt sẽ đưa đầu phun ra cửa và di chuyển quanh đó.",
        "moving_clear" => "Đầu phun đã đủ nhiệt. Đang đưa ra cửa.",
        "heating_unload" => "Đang nung đầu phun để rút sợi đang kẹp.",
        "ready_unload" => "Đã đủ nhiệt. Kiểm tra đầu phun ở trên máng xả rồi bấm Unload cuộn.",
        "unloading_spool" => "Đang rút sợi về khay. Với cuộn ngoài, làm theo hướng dẫn trên màn hình máy.",
        "parked_clear" => {
            "Đầu phun đã ra phía cửa và vẫn đang nóng. Kéo nhựa cũ, rồi bấm Kết thúc để tắt gia nhiệt."
        }
        "cooling" => "Đang chờ máy xác nhận đã tắt gia nhiệt.",
        "completed" => "Đã hoàn tất đổi filament.",
        "cancelled" => "Đã kết thúc thao tác đổi filament.",
        _ => "Chưa xác nhận được trạng thái. Kiểm tra trực tiếp trên P2S trước khi kết thúc thao tác.",
    }
}

fn verified_step(status: &str) -> Option<&'static str> {
    Some(match status {
        "ready_old" => "Đầu phun đủ nhiệt cho sợi cũ",
        "verify_old" => "Đầu đùn đã dừng đẩy sợi cũ",
        "unloading" => "Đã xác nhận nhựa cũ ra",
        "waiting_external" | "waiting_ams_swap" | "loading" => "Đã rút sợi cũ",
        "verify_new" => "Đã nạp sợi mới",
        "ready_new" => "Đầu phun đủ nhiệt để đẩy thêm",
        "ready_purge" => "Đầu phun đủ nhiệt để đùn",
        "ready_unload" => "Đầu phun đủ nhiệt để unload cuộn",
        "unloading_spool" => "Đã gửi lệnh rút sợi",
        _ => return None,
    })
}

fn step_timeout(status: &str) -> Duration {
    Duration::from_secs(match status {
        "awaiting_purge_heat" | "pushing_purge" | "retracting_purge" | "awaiting_clear_heat" => 15,
        "restoring_purge" => 20,
        "moving_clear" => 45,
        "ready_purge" => 60,
        "heating_clear" => 240,
        _ => 180,
    })
}

fn print_temperature(value: &Value) -> Result<i64> {
    whole(value)
        .filter(|t| (170..=300).contains(t))
        .ok_or_else(|| AppError::bad("Nhập nhiệt độ từ 170 đến 300 °C."))
}

fn equals(value: &Value, expected: i64) -> bool {
    value.as_f64() == Some(expected as f64)
}

fn near(value: &Value, target: i64) -> bool {
    value.as_f64().is_some_and(|current| (current - target as f64).abs() <= 3.0)
}

fn purge_hot(value: &Value, target: i64) -> bool {
    near(value, target) && value.as_f64().is_some_and(|current| current >= 170.0)
}

/// The busy bit stays set during this stalled AMS step. Motor direction is checked separately.
fn paused_pullback(raw: &Value) -> bool {
    raw["gcode_state"] == "PAUSE"
        && equals(&raw["print_error"], 0x0700_8004)
        && equals(&raw["ams_status"], 0x104)
}

fn purge_faults(state: &Value, stalled: bool) -> bool {
    printer_faults(state).iter().any(|fault| {
        let code = fault["code"].as_str().unwrap_or("");
        let pullback = code == "07008004"
            || (code.len() == 16
                && code.ends_with("0000020011")
                && matches!(&code[..6], "070020" | "070021" | "070022" | "070023"));
        fault["severity"] == "error" && code != "0300110000020002" && !(stalled && pullback)
    })
}

fn ams_state(raw: &Value) -> i64 {
    raw["ams_status"].as_i64().unwrap_or(0) >> 8
}

fn text_id(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_string)
}

fn resolve_target(source: Option<&str>, raw: &Value) -> Result<Target> {
    if source == Some("external") {
        let single = std::slice::from_ref(&raw["vir_slot"]);
        let trays = raw["vir_slot"].as_array().map_or(single, Vec::as_slice);
        let known = |id: &str| trays.iter().any(|tray| text_id(&tray["id"]) == id);
        let ams = if !known("255") && known("254") { 254 } else { 255 };
        return Ok(Target { ams, slot: 0, target: ams });
    }
    let parsed = source.and_then(|s| s.split_once(':')).and_then(|(ams, slot)| {
        let (ams_id, slot_id) = (ams.parse::<i64>().ok()?, slot.parse::<i64>().ok()?);
        // Only the canonical spelling, so "00:0" or "+1:0" cannot name a tray.
        let canonical = ams_id.to_string() == ams && slot_id.to_string() == slot;
        let exists = (0..16).contains(&ams_id) && (0..4).contains(&slot_id)
            || (128..=135).contains(&ams_id) && slot_id == 0;
        (canonical && exists).then_some((ams_id, slot_id))
    });
    let declared = |(ams, slot): &(i64, i64)| {
        let units = raw["ams"]["ams"].as_array().into_iter().flatten();
        let unit = units.into_iter().find(|unit| text_id(&unit["id"]) == ams.to_string());
        unit.and_then(|unit| unit["tray"].as_array()).is_some_and(|trays| {
            trays.iter().any(|t| {
                text_id(&t["id"]) == slot.to_string()
                    && t["tray_type"].as_str().is_some_and(|k| !k.is_empty())
            })
        })
    };
    let (ams, slot) = parsed
        .filter(declared)
        .ok_or_else(|| AppError::bad("Chọn khay AMS đã khai báo vật liệu hoặc chọn cuộn ngoài."))?;
    Ok(Target { ams, slot, target: if ams < 16 { ams * 4 + slot } else { ams } })
}

fn new_id() -> Result<String> {
    let mut b = random::<16>().map_err(|_| AppError::new("Không tạo được thao tác.", 500))?;
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h = hex::encode(b);
    Ok(format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]))
}

#[derive(Clone, Copy)]
struct Idle {
    faults: bool,
    purge: bool,
    clear: bool,
    stalled_pullback: bool,
}

const IDLE: Idle = Idle { faults: true, purge: false, clear: false, stalled_pullback: true };
const IGNORE_FAULTS: Idle = Idle { faults: false, ..IDLE };
const CLEAR: Idle = Idle { clear: true, ..IGNORE_FAULTS };
const PURGE: Idle = Idle { purge: true, ..IDLE };
const PURGE_IGNORE_FAULTS: Idle = Idle { faults: false, ..PURGE };

type Step = Result<Option<Outgoing>>;

impl Inner {
    pub fn filament_snapshot(&self) -> Value {
        let f = &self.filament;
        let extruder = self.extruder();
        let mut state = json!({
            "status": f.status,
            "active": f.active(),
            "message": f.message.as_deref().unwrap_or_else(|| default_message(f.status)),
            "loaded": extruder.as_ref().map(|e| e.loaded),
            "currentSource": extruder.and_then(|e| e.source),
            "pausedPullback": paused_pullback(&self.raw["print"]),
        });
        for (key, value) in [
            ("id", json!(f.id)),
            ("mode", json!(f.mode)),
            ("source", json!(f.source)),
            ("oldTemp", json!(f.old_temp)),
            ("newTemp", json!(f.new_temp)),
            ("temperature", json!(f.temperature)),
            ("lastVerified", json!(f.last_verified)),
        ] {
            if !value.is_null() {
                state[key] = value;
            }
        }
        state
    }

    fn set_filament(&mut self, status: &'static str, message: Option<String>) {
        let f = &mut self.filament;
        f.status = status;
        f.message = message;
        f.last_verified = verified_step(status).or(f.last_verified);
        let timed = f.active() && !matches!(status, "uncertain" | "parked_clear");
        f.deadline = timed.then(|| Instant::now() + step_timeout(status));
    }

    pub fn interrupt_filament(&mut self, message: Option<&str>) {
        if self.filament.active() {
            self.set_filament("uncertain", message.map(str::to_string));
        }
    }

    pub fn filament_send_failed(&mut self, outgoing: &Outgoing) {
        if self.filament.packet == outgoing.payload["print"] {
            let message = "Gửi lệnh chưa được xác nhận. Kiểm tra trực tiếp trên P2S.";
            self.interrupt_filament(Some(outgoing.on_failure.unwrap_or(message)));
        }
    }

    fn step(&mut self, status: &'static str, command: &str, fields: Value) -> Outgoing {
        let mut print = json!({ "command": command, "sequence_id": self.next_sequence().to_string() });
        for (key, value) in fields.as_object().into_iter().flatten() {
            print[key] = value.clone();
        }
        let f = &mut self.filament;
        f.packet = print.clone();
        f.accepted = false;
        f.observed_action = false;
        f.observed_temperature = false;
        f.observed_source = false;
        f.observed_ams = false;
        self.set_filament(status, None);
        Outgoing { payload: json!({ "print": print }), refresh: false, on_failure: None }
    }

    fn heat(&mut self, status: &'static str, value: i64) -> Result<Outgoing> {
        let input = json!({ "type": "nozzle", "value": value, "confirmed": true });
        let param = make_command(&input, 0, "")?["print"]["param"].clone();
        Ok(self.step(status, "gcode_line", json!({ "param": param })))
    }

    fn cool(&mut self, after: &'static str, message: Option<&str>) -> Step {
        self.filament.after_cooling = after;
        self.filament.cooling_message = message.map(str::to_string);
        let outgoing = self.heat("cooling", 0)?;
        Ok(Some(Outgoing { refresh: true, ..outgoing }))
    }

    fn load(&mut self) -> Outgoing {
        let f = &self.filament;
        let Target { ams, slot, target } = f.target;
        let fields = json!({
            "ams_id": ams, "slot_id": slot, "target": target, "curr_temp": f.old_temp, "tar_temp": f.new_temp,
        });
        self.step("loading", "ams_change_filament", fields)
    }

    fn unload(&mut self, status: &'static str, ams: i64, temperature: Option<i64>) -> Outgoing {
        let fields = json!({
            "ams_id": ams, "slot_id": 255, "target": 255, "curr_temp": temperature, "tar_temp": temperature,
        });
        self.step(status, "ams_change_filament", fields)
    }

    fn telemetry_fresh(&self) -> bool {
        self.health_fresh() && TELEMETRY.iter().all(|field| self.field_fresh(field))
    }

    fn check_idle(&self, rule: Idle) -> Result<Extruder> {
        self.assert_ready()?;
        if self.config_pending || self.job_pending || self.maintenance.active() || self.queue_active {
            return Err(AppError::conflict("Đợi tác vụ hiện tại kết thúc trước khi đổi filament."));
        }
        let extruder = self.extruder().filter(|_| self.telemetry_fresh()).ok_or_else(|| {
            AppError::conflict("Cần dữ liệu mới về đầu đùn và AMS từ P2S. Chạy kiểm tra kết nối rồi thử lại.")
        })?;
        let raw = &self.raw["print"];
        let stalled = rule.purge && rule.stalled_pullback && paused_pullback(raw);
        let paused = self.status() == "PAUSE";
        let paused_clear = rule.clear && paused;
        let working = extruder.busy || !matches!(ams_state(raw), 0 | 3);
        if !(is_resting(self.status()) || rule.purge && paused || paused_clear)
            || extruder.direction != 0
            || (!stalled && !paused_clear && working)
        {
            return Err(AppError::conflict("Máy đang bận hoặc đang đẩy filament. Đợi máy rảnh rồi thử lại."));
        }
        if rule.faults {
            let state = self.snapshot();
            let blocked =
                if rule.purge { purge_faults(&state, stalled) } else { has_error(&printer_faults(&state)) };
            if blocked {
                return Err(AppError::conflict("Xử lý lỗi trên P2S trước khi đổi filament."));
            }
        }
        Ok(extruder)
    }

    /// The nozzle is at the temperature this operation asked for, according to fresh reports.
    fn check_hot(&self, expected: i64, hot: fn(&Value, i64) -> bool) -> Result<()> {
        let raw = &self.raw["print"];
        let ready = self.field_fresh("nozzle_temper")
            && self.field_fresh("nozzle_target_temper")
            && equals(&raw["nozzle_target_temper"], expected)
            && hot(&raw["nozzle_temper"], expected);
        match ready {
            true => Ok(()),
            false => Err(AppError::conflict("Đầu phun chưa đủ nhiệt hoặc nhiệt độ đã thay đổi.")),
        }
    }

    fn start_operation(&mut self, mode: Option<&'static str>) -> Result<()> {
        self.filament = Filament { id: Some(new_id()?), mode, ..Filament::default() };
        Ok(())
    }

    fn check_free(&self, message: &str) -> Result<()> {
        if self.filament.active() {
            Err(AppError::conflict(message))
        } else {
            Ok(())
        }
    }

    fn check_current(&self, input: &Value) -> Result<()> {
        let same = self.filament.id.as_deref().is_some_and(|id| input["id"] == id);
        match self.filament.active() && same {
            true => Ok(()),
            false => Err(AppError::conflict("Thao tác đã thay đổi. Tải lại trạng thái đổi filament.")),
        }
    }

    fn can_cancel(&self, input: &Value) -> bool {
        let status = self.filament.status;
        input["action"] == "cancel" && !in_motion(status) && status != "cooling"
    }

    fn change_step(&mut self, input: &Value) -> Step {
        let action = input["action"].as_str().unwrap_or("");
        if action == "start" {
            self.check_free("Đang có một thao tác đổi filament.")?;
            let extruder = self.check_idle(IDLE)?;
            if !extruder.loaded || extruder.source.is_none() {
                return Err(AppError::conflict(
                    "Máy cần còn kẹp sợi cũ mới chạy được chu trình đẩy cũ trước.",
                ));
            }
            let wrong = |_| AppError::bad("Nhập nhiệt độ phù hợp với từng cuộn, từ 170 đến 300 °C.");
            let old = print_temperature(&input["oldTemp"]).map_err(wrong)?;
            let new = print_temperature(&input["newTemp"]).map_err(wrong)?;
            let target = resolve_target(input["source"].as_str(), &self.raw["print"])?;
            self.start_operation(None)?;
            let f = &mut self.filament;
            f.target = target;
            f.old_source = extruder.source;
            f.source = input["source"].as_str().map(str::to_string);
            (f.old_temp, f.new_temp) = (Some(old), Some(new));
            return self.heat("heating_old", old).map(Some);
        }
        self.check_current(input)?;
        if self.can_cancel(input) {
            self.check_idle(IGNORE_FAULTS)?;
            return self.cool("cancelled", None);
        }
        let extruder = self.check_idle(IDLE)?;
        let status = self.filament.status;
        let unexpected =
            || Err(AppError::conflict("Thao tác không phù hợp với bước hiện tại. Kiểm tra trạng thái máy."));
        let holds_old = extruder.loaded && extruder.source == self.filament.old_source;
        let holds_new = self.filament.holds_new(&extruder);
        let (old_temp, new_temp) = (self.filament.old_temp, self.filament.new_temp);
        match action {
            "pushOld" | "pushNew" => {
                let old = action == "pushOld";
                if matches!(status, "heating_old" | "heating_new") {
                    return Err(AppError::conflict("Đầu phun chưa đủ nhiệt."));
                }
                if status != (if old { "ready_old" } else { "ready_new" }) {
                    return unexpected();
                }
                if !(if old { holds_old } else { holds_new }) {
                    return Err(AppError::conflict("Nguồn filament ở đầu đùn đã thay đổi. Kiểm tra P2S."));
                }
                self.check_hot((if old { old_temp } else { new_temp }).unwrap_or(0), near)?;
                let next = if old { "pushing_old" } else { "pushing_new" };
                let push = json!({ "extruder_index": 0, "length": 10 });
                Ok(Some(self.step(next, "set_extrusion_length", push)))
            }
            "confirmOld" if status == "verify_old" && holds_old => {
                Ok(Some(self.unload("unloading", extruder.ams, old_temp)))
            }
            "loadExternal" if status == "waiting_external" => match extruder.source.as_deref() {
                Some(source) if extruder.loaded && source != "external" => unexpected(),
                _ => Ok(Some(self.load())),
            },
            "loadAms" if status == "waiting_ams_swap" && !extruder.loaded => {
                let source = self.filament.source.clone();
                self.filament.target = resolve_target(source.as_deref(), &self.raw["print"])?;
                Ok(Some(self.load()))
            }
            "heatMore" if status == "verify_new" && holds_new => {
                self.heat("heating_new", new_temp.unwrap_or(0)).map(Some)
            }
            "finish" if status == "verify_new" && holds_new => self.cool("completed", None),
            _ => unexpected(),
        }
    }

    fn unload_step(&mut self, input: &Value) -> Step {
        if input["action"] == "startUnload" {
            self.check_free("Đang có một thao tác filament.")?;
            let extruder = self.check_idle(IDLE)?;
            if !extruder.loaded || extruder.source.is_none() {
                return Err(AppError::conflict("Đầu đùn phải còn kẹp sợi trước khi unload cuộn."));
            }
            let temperature = print_temperature(&input["temperature"])?;
            self.start_operation(Some("unload"))?;
            self.filament.temperature = Some(temperature);
            self.filament.old_source = extruder.source.clone();
            self.filament.source = extruder.source;
            return self.heat("heating_unload", temperature).map(Some);
        }
        self.check_current(input)?;
        if self.can_cancel(input) {
            self.check_idle(IGNORE_FAULTS)?;
            return self.cool("cancelled", Some("Đã kết thúc thao tác unload cuộn."));
        }
        let status = self.filament.status;
        if input["action"] == "confirmUnload" && status == "heating_unload" {
            return Err(AppError::conflict("Đầu phun chưa đủ nhiệt."));
        }
        if input["action"] != "confirmUnload" || status != "ready_unload" {
            return Err(AppError::conflict("Thao tác không phù hợp với bước unload hiện tại."));
        }
        let extruder = self.check_idle(IDLE)?;
        if !extruder.loaded || extruder.source != self.filament.old_source {
            return Err(AppError::conflict("Nguồn filament ở đầu đùn đã thay đổi. Kiểm tra P2S."));
        }
        let temperature = self.filament.temperature;
        self.check_hot(temperature.unwrap_or(0), near)?;
        Ok(Some(self.unload("unloading_spool", extruder.ams, temperature)))
    }

    fn clear_step(&mut self, input: &Value) -> Step {
        let invalid = || Err(AppError::conflict("Thao tác không phù hợp với bước đưa đầu phun hiện tại."));
        if input["action"] == "startClear" {
            self.check_free("Đang có một thao tác filament.")?;
            self.check_idle(CLEAR)?;
            let temperature = print_temperature(&input["temperature"])?;
            self.start_operation(Some("clear"))?;
            self.filament.temperature = Some(temperature);
            let outgoing = self.heat("awaiting_clear_heat", temperature)?;
            return Ok(Some(Outgoing { refresh: true, ..outgoing }));
        }
        self.check_current(input)?;
        match self.filament.status {
            _ if input["action"] != "cancel" => invalid(),
            "moving_clear" => {
                Err(AppError::conflict("Đầu phun đang di chuyển. Đợi máy xác nhận rồi mới tắt gia nhiệt."))
            }
            "cooling" => invalid(),
            _ => {
                self.check_idle(CLEAR)?;
                self.cool("cancelled", Some("Đã tắt gia nhiệt."))
            }
        }
    }

    fn purge_job_id(&self) -> Value {
        let print = &self.raw["print"];
        let ids = ["subtask_id", "task_id", "job_id"].map(|key| &print[key]);
        ids.into_iter().find(|id| !id.is_null()).cloned().unwrap_or(Value::Null)
    }

    /// Whether the print that owned the heater before purging is still the one on the printer.
    fn same_purge_context(&self) -> bool {
        match &self.filament.job {
            _ if self.filament.context_lost => false,
            None => is_resting(self.status()),
            Some((file, id)) => {
                self.status() == "PAUSE"
                    && self.raw["print"]["gcode_file"] == *file
                    && self.purge_job_id() == *id
            }
        }
    }

    fn restore_purge(&mut self, status: &'static str, message: &str) -> Step {
        if !self.same_purge_context() {
            return Err(AppError::conflict("Trạng thái bản in đã thay đổi."));
        }
        if !self.field_fresh("nozzle_target_temper") {
            return Err(AppError::conflict("Chưa đọc được nhiệt độ mục tiêu hiện tại."));
        }
        let current = &self.raw["print"]["nozzle_target_temper"];
        let previous = self.filament.previous_target;
        let target = self.filament.temperature.unwrap_or(0);
        let heat_pending = !self.filament.heat_seen && equals(current, previous);
        if previous == target || (!equals(current, target) && !heat_pending) {
            self.set_filament(status, Some(message.into()));
            return Ok(None);
        }
        self.filament.after_restore = (status, message.into());
        self.filament.restore_needs_proof = heat_pending;
        self.heat("restoring_purge", previous).map(Some)
    }

    fn purge_step(&mut self, input: &Value) -> Step {
        let action = input["action"].as_str().unwrap_or("");
        let status = self.filament.status;
        let invalid = || Err(AppError::conflict("Thao tác không phù hợp với bước hiện tại."));
        if let "startPurge" | "startRetract" = action {
            self.check_free("Đang có một thao tác filament.")?;
            let retract = action == "startRetract";
            let extruder = self.check_idle(Idle { stalled_pullback: !retract, ..PURGE })?;
            if retract && !extruder.loaded {
                return Err(AppError::conflict("Đầu đùn phải còn kẹp sợi trước khi lùi."));
            }
            let temperature = print_temperature(&input["temperature"])?;
            let previous = whole(&self.raw["print"]["nozzle_target_temper"])
                .filter(|t| (0..=300).contains(t) && self.field_fresh("nozzle_target_temper"))
                .ok_or_else(|| AppError::conflict("Chưa đọc được nhiệt độ mục tiêu trước khi đùn."))?;
            let paused = self.status() == "PAUSE";
            let job = paused.then(|| (self.raw["print"]["gcode_file"].clone(), self.purge_job_id()));
            self.start_operation(Some(if retract { "retract" } else { "purge" }))?;
            self.filament.temperature = Some(temperature);
            self.filament.previous_target = previous;
            self.filament.job = job;
            let outgoing = self.heat("awaiting_purge_heat", temperature)?;
            return Ok(Some(Outgoing { refresh: true, ..outgoing }));
        }
        if self.check_current(input).is_err() {
            return invalid();
        }
        let retracting = self.filament.mode == Some("retract");
        let ended = match retracting {
            true => "Đã kết thúc thao tác lùi sợi.",
            false => "Đã kết thúc thao tác đùn.",
        };
        match action {
            "cancel" if !in_motion(status) && status != "restoring_purge" => {
                if !self.same_purge_context() {
                    let message = "Trạng thái bản in đã thay đổi. P2S đang quản lý nhiệt độ mục tiêu.";
                    self.set_filament("cancelled", Some(message.into()));
                    return Ok(None);
                }
                let restored = self.field_fresh("nozzle_target_temper")
                    && equals(&self.raw["print"]["nozzle_target_temper"], self.filament.previous_target);
                if status == "uncertain" && restored {
                    self.set_filament("cancelled", Some(ended.into()));
                    return Ok(None);
                }
                self.check_idle(PURGE_IGNORE_FAULTS)?;
                self.restore_purge("cancelled", ended)
            }
            "pushPurge" | "retractPurge" => {
                let retract = action == "retractPurge";
                if retracting && !retract {
                    return invalid();
                }
                if matches!(status, "awaiting_purge_heat" | "heating_purge") {
                    return Err(AppError::conflict("Đầu phun chưa đủ nhiệt."));
                }
                if status != "ready_purge" {
                    return invalid();
                }
                let extruder = self.check_idle(Idle { stalled_pullback: !retract, ..PURGE })?;
                if !self.same_purge_context() {
                    return invalid();
                }
                if retract && !extruder.loaded {
                    return Err(AppError::conflict("Đầu đùn phải còn kẹp sợi trước khi lùi."));
                }
                self.check_hot(self.filament.temperature.unwrap_or(0), purge_hot)?;
                let next = if retract { "retracting_purge" } else { "pushing_purge" };
                let push = json!({ "extruder_index": 0, "length": if retract { -10 } else { 10 } });
                Ok(Some(self.step(next, "set_extrusion_length", push)))
            }
            _ => invalid(),
        }
    }

    pub fn expire_filament(&mut self) -> Option<Outgoing> {
        let status = self.filament.status;
        let clear = self.filament.mode == Some("clear");
        if self.filament.purging() {
            let fallback = match status == "restoring_purge" && self.filament.restore_needs_proof {
                true => "P2S chưa xác nhận thay đổi nhiệt độ. Kiểm tra nhiệt độ mục tiêu trước khi thử lại.",
                false => "Hết thời gian chờ phản hồi. Kiểm tra vị trí đầu phun và nhiệt độ trên P2S.",
            };
            if status != "restoring_purge" {
                let retracting = status == "retracting_purge";
                let stalled_pullback = self.filament.mode != Some("retract") && !retracting;
                let (after, message) = match status {
                    "retracting_purge" => (
                        "uncertain",
                        "Hết thời gian chờ máy xác nhận nhịp lùi sợi. Kiểm tra P2S trước khi thử lại.",
                    ),
                    "pushing_purge" => (
                        "uncertain",
                        "Hết thời gian chờ máy xác nhận nhịp đùn. Kiểm tra P2S trước khi thử lại.",
                    ),
                    "awaiting_purge_heat" => (
                        "cancelled",
                        "P2S chưa xác nhận nhiệt độ yêu cầu. Kiểm tra trạng thái máy trước khi thử lại.",
                    ),
                    _ => ("cancelled", "Hết thời gian chờ. Đã kết thúc thao tác filament."),
                };
                let restored = self
                    .check_idle(Idle { stalled_pullback, ..PURGE_IGNORE_FAULTS })
                    .and_then(|_| self.restore_purge(after, message));
                if let Ok(outgoing) = restored {
                    return outgoing.map(|o| Outgoing { on_failure: Some(fallback), ..o });
                }
            }
            self.interrupt_filament(Some(fallback));
            return None;
        }
        if clear && status == "moving_clear" {
            let message = "Hết thời gian chờ xác nhận di chuyển. Kiểm tra vị trí đầu phun trên P2S.";
            self.interrupt_filament(Some(message));
            return None;
        }
        let fallback = match clear {
            true => "Quá thời gian chờ. Kiểm tra nhiệt độ và vị trí đầu phun trên P2S.",
            false => "Quá thời gian chờ. Kiểm tra trực tiếp đầu phun và trạng thái đổi sợi trên P2S.",
        };
        if status != "cooling" && !in_motion(status) {
            let message = clear.then_some("Hết thời gian nung. Đã tắt gia nhiệt.");
            let cooled = self
                .check_idle(Idle { clear, ..IGNORE_FAULTS })
                .and_then(|_| self.cool("cancelled", message));
            if let Ok(outgoing) = cooled {
                return outgoing.map(|o| Outgoing { on_failure: Some(fallback), ..o });
            }
        }
        // The printer may still be moving, so only stop and ask the user to look.
        self.interrupt_filament(Some(fallback));
        None
    }

    pub fn observe_filament(&mut self, delta: &Value) -> Option<Outgoing> {
        if !self.filament.active() || self.filament.uncertain() {
            return None;
        }
        let ours = !self.filament.packet.is_null()
            && delta["command"] == self.filament.packet["command"]
            && self.filament.packet["sequence_id"] == sequence_of(delta);
        let result = delta["result"].as_str().unwrap_or("");
        let errno = delta["errno"].as_f64();
        if ours && (matches!(result, "success" | "ok") || errno == Some(0.0)) {
            self.filament.accepted = true;
        }
        let rejected = ours && (matches!(result, "fail" | "failed") || errno.is_some_and(|e| e < 0.0));
        let extruder = &delta["device"]["extruder"];
        let seen = Seen {
            rejected,
            extruder: extruder["info"].is_array() && self.field_fresh("extruder_info"),
            extruder_state: extruder["state"].is_i64() && self.field_fresh("extruder_state"),
            ams: delta["ams_status"].is_i64() && self.field_fresh("ams_status"),
        };
        if delta["nozzle_temper"].is_number() {
            self.filament.observed_temperature = true;
        }
        match self.filament.mode {
            Some("purge" | "retract") => self.observe_purge(delta, seen),
            Some("clear") => self.observe_clear(delta, seen),
            _ => self.observe_change(delta, seen),
        }
    }

    fn finish_cooling(&mut self, delta: &Value) -> bool {
        let cooled = self.filament.status == "cooling" && equals(&delta["nozzle_target_temper"], 0);
        if cooled {
            let message = self.filament.cooling_message.clone();
            self.set_filament(self.filament.after_cooling, message);
        }
        cooled
    }

    fn observe_clear(&mut self, delta: &Value, seen: Seen) -> Option<Outgoing> {
        let status = self.filament.status;
        let temperature = self.filament.temperature.unwrap_or(0);
        if equals(&delta["nozzle_target_temper"], temperature) {
            self.filament.heat_seen = true;
        }
        let reported = delta["gcode_state"].as_str().unwrap_or("");
        if !reported.is_empty() && !is_resting(reported) && reported != "PAUSE" {
            let message = "Máy đã rời trạng thái rảnh. Không di chuyển đầu phun. Kiểm tra P2S.";
            self.interrupt_filament(Some(message));
            return None;
        }
        if seen.rejected {
            let message = "P2S từ chối lệnh hoặc báo lỗi. Kiểm tra đầu phun trước khi thử lại.";
            self.interrupt_filament(Some(message));
            return None;
        }
        if self.finish_cooling(delta) {
            return None;
        }
        if !matches!(status, "awaiting_clear_heat" | "heating_clear") {
            if status == "moving_clear" && self.filament.accepted {
                self.set_filament("parked_clear", None);
            }
            return None;
        }
        let raw = &self.raw["print"];
        if !self.filament.heat_seen || !equals(&raw["nozzle_target_temper"], temperature) {
            if status == "heating_clear" {
                let message = "P2S đã thay đổi nhiệt độ mục tiêu. Không di chuyển đầu phun.";
                self.interrupt_filament(Some(message));
            }
            return None;
        }
        let hot = self.filament.observed_temperature && self.check_hot(temperature, purge_hot).is_ok();
        if !hot {
            if status == "awaiting_clear_heat" {
                self.set_filament("heating_clear", None);
            }
            return None;
        }
        if self.filament.move_sent {
            return None;
        }
        self.filament.move_sent = true;
        let failed = "Đầu phun đã đủ nhiệt nhưng chưa di chuyển được. Kiểm tra máy đang rảnh.";
        if self.check_idle(CLEAR).is_err() {
            self.interrupt_filament(Some(failed));
            return None;
        }
        // The blob is already at the rear chute. Raise, travel to the front door, then sweep.
        let outgoing = self.step("moving_clear", "gcode_line", json!({ "param": DOOR_SWEEP }));
        Some(Outgoing { on_failure: Some(failed), ..outgoing })
    }

    fn observe_purge(&mut self, delta: &Value, seen: Seen) -> Option<Outgoing> {
        let status = self.filament.status;
        let temperature = self.filament.temperature.unwrap_or(0);
        let retracting = status == "retracting_purge";
        let moving = matches!(status, "pushing_purge" | "retracting_purge");
        let stalled_pullback = self.filament.mode != Some("retract") && !retracting;
        let refused = "P2S từ chối lệnh hoặc trạng thái máy đã thay đổi. Kiểm tra nhiệt độ và camera.";
        if equals(&delta["nozzle_target_temper"], temperature) {
            self.filament.heat_seen = true;
        }
        if seen.rejected && moving && self.same_purge_context() {
            let message = match retracting {
                true => "P2S từ chối lùi sợi. Kiểm tra thông báo trên máy.",
                false => "P2S từ chối đùn. Kiểm tra thông báo trên máy.",
            };
            let restored = self
                .check_idle(Idle { stalled_pullback, ..PURGE_IGNORE_FAULTS })
                .and_then(|_| self.restore_purge("cancelled", message));
            if let Ok(outgoing) = restored {
                return outgoing.map(|o| Outgoing { on_failure: Some(refused), ..o });
            }
        }
        if !self.same_purge_context() {
            self.filament.context_lost = true;
        }
        let stalled = stalled_pullback && paused_pullback(&self.raw["print"]);
        if seen.rejected
            || self.filament.context_lost
            || (status != "restoring_purge" && purge_faults(&self.snapshot(), stalled))
        {
            self.interrupt_filament(Some(refused));
            return None;
        }
        if status == "restoring_purge" {
            let proven =
                !self.filament.restore_needs_proof || self.filament.heat_seen || self.filament.accepted;
            if proven && equals(&delta["nozzle_target_temper"], self.filament.previous_target) {
                let (after, message) = self.filament.after_restore.clone();
                self.set_filament(after, Some(message));
            }
        } else if matches!(status, "awaiting_purge_heat" | "heating_purge") {
            let raw = &self.raw["print"];
            if self.filament.heat_seen && equals(&raw["nozzle_target_temper"], temperature) {
                if self.filament.observed_temperature && purge_hot(&raw["nozzle_temper"], temperature) {
                    self.set_filament("ready_purge", None);
                } else if status == "awaiting_purge_heat" {
                    self.set_filament("heating_purge", None);
                }
            } else if status == "heating_purge" {
                let message = "P2S đã thay đổi nhiệt độ mục tiêu. Kiểm tra trạng thái máy trước khi đùn.";
                self.interrupt_filament(Some(message));
            }
        } else if let Some(extruder) = self.extruder().filter(|_| moving && seen.extruder) {
            if extruder.direction == (if retracting { 2 } else { 1 }) {
                self.filament.observed_action = true;
            }
            if extruder.direction != 0 || !(self.filament.observed_action || self.filament.accepted) {
                return None;
            }
            let (message, failed) = match retracting {
                true => (
                    "Máy đã phản hồi lệnh lùi sợi 10 mm.",
                    "Máy đã báo xong nhịp lùi sợi. Chưa xác nhận được khôi phục nhiệt độ.",
                ),
                false => (
                    "Máy đã phản hồi lệnh đùn. Kiểm tra nhựa đã ra qua camera.",
                    "Máy đã báo xong nhịp đùn. Chưa xác nhận được khôi phục nhiệt độ.",
                ),
            };
            let restored = self
                .check_idle(Idle { stalled_pullback, ..PURGE })
                .and_then(|_| self.restore_purge("completed", message));
            match restored {
                Ok(outgoing) => return outgoing.map(|o| Outgoing { on_failure: Some(failed), ..o }),
                Err(_) => self.interrupt_filament(Some(failed)),
            }
        }
        None
    }

    /// Both the full change and the plain unload.
    fn observe_change(&mut self, delta: &Value, seen: Seen) -> Option<Outgoing> {
        let reported = delta["gcode_state"].as_str().unwrap_or("");
        let left_idle = !reported.is_empty() && !is_resting(reported);
        let fault_report = delta.get("print_error").is_some() || delta.get("hms").is_some();
        if seen.rejected || left_idle || (fault_report && has_error(&printer_faults(&self.snapshot()))) {
            let message = "Máy báo lỗi, từ chối lệnh hoặc bắt đầu tác vụ khác. Kiểm tra trực tiếp trên P2S.";
            self.interrupt_filament(Some(message));
            return None;
        }
        if self.finish_cooling(delta) {
            return None;
        }
        let status = self.filament.status;
        let heating = match status {
            "heating_old" => Some(("ready_old", self.filament.old_temp)),
            "heating_new" => Some(("ready_new", self.filament.new_temp)),
            "heating_unload" => Some(("ready_unload", self.filament.temperature)),
            _ => None,
        };
        if let Some((ready, target)) = heating {
            let (raw, target) = (&self.raw["print"], target.unwrap_or(0));
            if self.filament.observed_temperature
                && equals(&raw["nozzle_target_temper"], target)
                && near(&raw["nozzle_temper"], target)
            {
                self.set_filament(ready, None);
            }
            return None;
        }
        let extruder = self.extruder();
        if matches!(status, "pushing_old" | "pushing_new") {
            let extruder = extruder.filter(|_| seen.extruder)?;
            self.filament.observed_action |= extruder.direction == 1;
            if extruder.direction == 0 && (self.filament.observed_action || self.filament.accepted) {
                self.set_filament(if status == "pushing_old" { "verify_old" } else { "verify_new" }, None);
            }
            return None;
        }
        let changing = matches!(status, "unloading" | "loading" | "unloading_spool");
        if !changing || !(seen.extruder || seen.extruder_state || seen.ams) {
            return None;
        }
        let ams = ams_state(&self.raw["print"]);
        let f = &mut self.filament;
        f.observed_source |= seen.extruder;
        f.observed_ams |= seen.ams;
        f.observed_action |=
            seen.extruder_state && extruder.as_ref().is_some_and(|e| e.busy) || seen.ams && ams == 1;
        // A resting report alone may predate the command, so the action itself must have been seen.
        let proven = f.observed_action && f.observed_source && f.observed_ams;
        let extruder =
            extruder.filter(|e| proven && !e.busy && matches!(ams, 0 | 3) && self.telemetry_fresh())?;
        let empty = !extruder.loaded && extruder.source.is_none();
        let failed = match status {
            "loading" => {
                if self.filament.holds_new(&extruder) {
                    self.set_filament("verify_new", None);
                }
                return None;
            }
            _ if !empty => return None,
            "unloading_spool" => "Sợi đã rút khỏi đầu phun. Chưa tắt được gia nhiệt. Kiểm tra P2S.",
            _ if self.filament.source.as_deref() == Some("external") => {
                self.set_filament("waiting_external", None);
                return None;
            }
            _ if self.filament.source == self.filament.old_source => {
                self.set_filament("waiting_ams_swap", None);
                return None;
            }
            _ => "Sợi cũ đã rút. Chưa xác nhận nạp được sợi mới. Kiểm tra P2S.",
        };
        let next = if status == "unloading_spool" {
            self.check_idle(IGNORE_FAULTS)
                .and_then(|_| self.cool("completed", Some("Đã rút sợi. Có thể tháo cuộn.")))
        } else {
            self.check_idle(IDLE)
                .and_then(|_| resolve_target(self.filament.source.as_deref(), &self.raw["print"]))
                .map(|_| Some(self.load()))
        };
        match next {
            Ok(outgoing) => outgoing.map(|o| Outgoing { on_failure: Some(failed), ..o }),
            Err(_) => {
                self.interrupt_filament(Some(failed));
                None
            }
        }
    }
}

/// What this report proves about the current step.
#[derive(Clone, Copy)]
struct Seen {
    rejected: bool,
    extruder: bool,
    extruder_state: bool,
    ams: bool,
}

impl Printer {
    pub async fn filament_command(&self, input: &Value) -> Result<Value> {
        if input["confirmed"] != true {
            return Err(AppError::bad("Cần xác nhận thao tác đổi filament."));
        }
        let (mode, stale) = {
            let inner = self.lock();
            if inner.filament.uncertain() && input["action"] != "cancel" {
                return Err(AppError::conflict(
                    "Kiểm tra trạng thái máy trước khi kết thúc thao tác hiện tại.",
                ));
            }
            inner.assert_ready()?;
            let mode = match input["action"].as_str().unwrap_or("") {
                "start" => None,
                "startPurge" => Some("purge"),
                "startRetract" => Some("retract"),
                "startClear" => Some("clear"),
                "startUnload" => Some("unload"),
                _ => inner.filament.mode,
            };
            let target_known = mode.is_none() || inner.field_fresh("nozzle_target_temper");
            (mode, !inner.telemetry_fresh() || !target_known)
        };
        if stale {
            let mut fields = [&crate::printer::HEALTH_FIELDS[..], &TELEMETRY].concat();
            if mode.is_some() {
                fields.push("nozzle_target_temper");
            }
            self.refresh_status(Duration::from_secs(10), &fields, |_| true).await?;
        }
        let outgoing = {
            let mut inner = self.lock();
            match mode {
                Some("purge" | "retract") => inner.purge_step(input),
                Some("clear") => inner.clear_step(input),
                Some("unload") => inner.unload_step(input),
                _ => inner.change_step(input),
            }?
        };
        if let Some(outgoing) = outgoing {
            self.deliver(outgoing).await?;
        }
        Ok(self.lock().filament_snapshot())
    }
}

#[cfg(test)]
#[path = "filament_tests.rs"]
mod tests;
