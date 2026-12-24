//! The live printer: telemetry, connection supervision and the commands the web app may send.
//!
//! All state sits behind one short-lived lock. Checks and the state change they allow happen under
//! the same lock; network sends happen after it is released.
use crate::command::{is_busy, make_command, whole};
use crate::config_store::{ConfigStore, PrinterConfig};
use crate::error::{AppError, Result};
use crate::filament::Filament;
use crate::files::random;
use crate::health::{blocking_maintenance_fault, has_error, printer_faults};
use crate::maintenance::Maintenance;
use crate::mqtt::{ConnectFailure, Link};
use crate::printer_state::{
    active_filament, ams_refill_report, merge_report, read_extruder, summarize, Extruder, RefillReport,
};
use crate::session::now_ms;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{interval, sleep, timeout_at};

pub const HEALTH_FIELDS: [&str; 3] = ["gcode_state", "print_error", "hms"];
const TRACKED: [&str; 17] = [
    "gcode_state",
    "print_error",
    "hms",
    "sdcard",
    "nozzle_temper",
    "nozzle_target_temper",
    "bed_temper",
    "ams_status",
    "ams_tray_now",
    "ams_trays",
    "vir_slot",
    "vt_tray",
    "amsAutoRefill",
    "amsRefillGroups",
    "extruder_state",
    "extruder_info",
    "mc_percent",
];
const TELEMETRY: [&str; 13] = [
    "gcode_state",
    "mc_percent",
    "nozzle_temper",
    "nozzle_target_temper",
    "bed_temper",
    "device",
    "ams",
    "ams_status",
    "wifi_signal",
    "gcode_file",
    "hms",
    "print_error",
    "sdcard",
];
const FRESH: Duration = Duration::from_secs(120);

pub fn iso(ms: i64) -> String {
    let time = jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH);
    time.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

pub fn iso_now() -> String {
    iso(now_ms())
}

pub fn sequence_of(reply: &Value) -> String {
    match &reply["sequence_id"] {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn uint(value: &Value, max: i64) -> bool {
    whole(value).is_some_and(|n| (0..=max).contains(&n)) && value.is_number()
}

fn valid_field(field: &str, value: &Value) -> bool {
    const U32: i64 = u32::MAX as i64;
    match field {
        "gcode_state" => value.as_str().is_some_and(|s| !s.is_empty()),
        "print_error" => uint(value, U32),
        "hms" => value
            .as_array()
            .is_some_and(|items| items.iter().all(|i| uint(&i["attr"], U32) && uint(&i["code"], U32))),
        "sdcard" | "amsAutoRefill" => value.is_boolean(),
        "ams_status" => uint(value, 0xffff),
        "ams_tray_now" => uint(value, 255),
        "ams_trays" => value.is_array(),
        "vir_slot" | "vt_tray" => value.is_object() || value.is_array(),
        "extruder_state" => uint(value, U32) && whole(value).is_some_and(|n| n & 15 == 1),
        "extruder_info" => value.as_array().is_some_and(|items| {
            items.iter().any(|e| e["id"] == 0 && uint(&e["info"], U32) && uint(&e["snow"], U32))
        }),
        _ => value.is_number(),
    }
}

struct Report {
    at: Instant,
    version: u64,
    value: Value,
}

/// Where commands go. Tests record them instead of opening a connection.
#[derive(Clone)]
pub enum Outlet {
    Mqtt(Arc<Link>),
    #[cfg(test)]
    Recorder(Arc<Mutex<Vec<Value>>>),
}

/// A command decided under the lock, to be sent after the lock is released.
pub struct Outgoing {
    pub payload: Value,
    /// Ask for a full report right after, so the confirmation arrives sooner.
    pub refresh: bool,
    /// Shown instead of the generic message when sending fails in the background.
    pub on_failure: Option<&'static str>,
}

pub struct Inner {
    pub raw: Value,
    pub connection: &'static str,
    pub message: String,
    last_report: Option<(Instant, i64)>,
    events: VecDeque<Value>,
    pub sequence: u64,
    generation: u64,
    pub job_pending: bool,
    pub job_progress: Option<(u64, u64)>,
    pub config_pending: bool,
    pub queue_active: bool,
    /// Changes with every queue run, so a cancelled run cannot start its next file.
    pub queue_token: u64,
    refill_pending: bool,
    refill: Option<RefillReport>,
    pub maintenance: Maintenance,
    pub filament: Filament,
    fields: HashMap<&'static str, Report>,
    version: u64,
    submission_deadline: Option<Instant>,
    outlet: Option<Outlet>,
    supervisor: Option<JoinHandle<()>>,
}

pub struct Printer {
    pub config: Arc<ConfigStore>,
    port: u16,
    inner: Mutex<Inner>,
    changed: watch::Sender<u64>,
}

impl Inner {
    fn new() -> Self {
        Self {
            raw: json!({}),
            connection: "unconfigured",
            message: "Thêm máy in để bắt đầu.".into(),
            last_report: None,
            events: VecDeque::new(),
            sequence: 0,
            generation: 0,
            job_pending: false,
            job_progress: None,
            config_pending: false,
            queue_active: false,
            queue_token: 0,
            refill_pending: false,
            refill: None,
            maintenance: Maintenance::default(),
            filament: Filament::default(),
            fields: HashMap::new(),
            version: 0,
            submission_deadline: None,
            outlet: None,
            supervisor: None,
        }
    }

    pub fn event(&mut self, message: impl Into<String>, kind: &str) {
        let id = hex::encode(random::<6>().unwrap_or_default());
        self.events.push_front(json!({ "id": id, "at": iso_now(), "message": message.into(), "kind": kind }));
        self.events.truncate(60);
    }

    pub fn next_sequence(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    /// The extruder as last merged, whether or not the report is still fresh.
    pub fn extruder(&self) -> Option<Extruder> {
        let extruder = &self.raw["print"]["device"]["extruder"];
        read_extruder(&extruder["state"], &extruder["info"])
    }

    fn field(&self, name: &str) -> &Value {
        self.fields.get(name).map_or(&Value::Null, |report| &report.value)
    }

    pub fn status(&self) -> &str {
        self.raw["print"]["gcode_state"].as_str().unwrap_or("UNKNOWN")
    }

    pub fn fresh(&self) -> bool {
        self.connection == "connected" && self.last_report.is_some_and(|(at, _)| at.elapsed() < FRESH)
    }

    pub fn field_fresh(&self, name: &str) -> bool {
        self.connection == "connected" && self.fields.get(name).is_some_and(|r| r.at.elapsed() < FRESH)
    }

    pub fn health_fresh(&self) -> bool {
        HEALTH_FIELDS.iter().all(|field| self.field_fresh(field))
    }

    pub fn snapshot(&self) -> Value {
        let connected = self.connection == "connected";
        let refill =
            self.refill.as_ref().filter(|_| connected && self.fields.contains_key("amsRefillGroups"));
        let mut state = summarize(&self.raw, refill);
        let filament = if connected {
            let extruder = read_extruder(self.field("extruder_state"), self.field("extruder_info"));
            // Trays from an earlier session must not label the filament of this one.
            let empty = json!([]);
            let trays = if self.fields.contains_key("ams_trays") { &state["ams"] } else { &empty };
            let tray_now = whole(self.field("ams_tray_now"));
            let (virtual_slot, tray) = (self.field("vir_slot"), self.field("vt_tray"));
            active_filament(virtual_slot, tray, trays, extruder.as_ref(), tray_now)
        } else {
            Value::Null
        };
        let field_fresh: Map<String, Value> = TRACKED
            .iter()
            .filter(|field| **field != "mc_percent")
            .map(|field| (field.to_string(), json!(self.field_fresh(field))))
            .collect();
        let auto_refill = if connected { self.field("amsAutoRefill").clone() } else { Value::Null };
        for (key, value) in [
            ("activeFilament", filament),
            ("connection", json!(self.connection)),
            ("message", json!(self.message)),
            ("lastReport", json!(self.last_report.map(|(_, ms)| iso(ms)))),
            ("fresh", json!(self.fresh())),
            ("jobPending", json!(self.job_pending)),
            (
                "jobProgress",
                self.job_progress.map_or(Value::Null, |(sent, total)| json!({ "sent": sent, "total": total })),
            ),
            ("configPending", json!(self.config_pending)),
            ("amsAutoRefill", auto_refill),
            ("amsAutoRefillPending", json!(self.refill_pending)),
            ("maintenance", self.maintenance.snapshot()),
            ("filamentChange", self.filament_snapshot()),
            ("fieldFresh", Value::Object(field_fresh)),
            ("healthFresh", json!(self.health_fresh())),
        ] {
            state[key] = value;
        }
        state
    }

    pub fn assert_ready(&self) -> Result<()> {
        match self.fresh() {
            true => Ok(()),
            false => Err(AppError::conflict(
                "Chưa có kết nối và dữ liệu mới từ máy in. Kiểm tra IP, LAN Only và Developer Mode.",
            )),
        }
    }

    fn record(&mut self, print: &Value, telemetry: bool, refill: Option<RefillReport>) {
        let at = Instant::now();
        if telemetry {
            self.last_report = Some((at, now_ms()));
            self.message = "Đang nhận dữ liệu từ máy in.".into();
        }
        self.version += 1;
        let version = self.version;
        let mut store = |field: &'static str, value: Value| {
            if valid_field(field, &value) {
                self.fields.insert(field, Report { at, version, value });
            } else {
                self.fields.remove(field);
            }
        };
        for field in TRACKED.iter().filter(|f| !f.starts_with("ams") || **f == "ams_status") {
            if let Some(value) = print.get(field).filter(|_| !field.starts_with("extruder")) {
                store(field, value.clone());
            }
        }
        if let Some(cfg) = print.get("cfg") {
            // Bambu Studio reads the current Auto Refill setting from bit 18 of print.cfg.
            let bits = cfg.as_str().filter(|c| c.bytes().all(|b| b.is_ascii_hexdigit()));
            let bits = bits.and_then(|c| u128::from_str_radix(c, 16).ok());
            store("amsAutoRefill", json!(bits.map(|b| b & (1 << 18) != 0)));
        }
        if let Some(tray) = print["ams"].get("tray_now") {
            let digits = tray.as_str().filter(|t| t.bytes().all(|b| b.is_ascii_digit()));
            let parsed = digits.and_then(|t| t.parse::<u16>().ok()).map(|n| json!(n));
            store("ams_tray_now", parsed.unwrap_or_else(|| tray.clone()));
        }
        if let Some(trays) = print["ams"].get("ams") {
            store("ams_trays", trays.clone());
        }
        let extruder = &print["device"]["extruder"];
        for (key, field) in [("state", "extruder_state"), ("info", "extruder_info")] {
            if let Some(value) = extruder.get(key) {
                store(field, value.clone());
            }
        }
        if refill.is_some() {
            self.fields.insert("amsRefillGroups", Report { at, version, value: json!(true) });
            self.refill = refill;
        }
    }

    /// Applies one report and returns the follow-up command it allows, if any.
    pub fn apply(&mut self, report: &Value) -> Option<Outgoing> {
        let previous = self.status().to_string();
        merge_report(&mut self.raw, report);
        let print = &report["print"];
        if !print.is_object() {
            return None;
        }
        let telemetry = TELEMETRY.iter().any(|key| print.get(key).is_some());
        let refill = ams_refill_report(print);
        let partial = ["cfg", "vir_slot", "vt_tray"].iter().any(|key| print.get(key).is_some());
        if telemetry || partial || refill.is_some() {
            self.record(print, telemetry, refill);
        }
        self.observe_maintenance(print);
        let follow_up = self.observe_filament(print);
        let status = self.status().to_string();
        if telemetry && is_busy(&status) {
            self.cancel_submission();
        }
        if status != previous && status != "UNKNOWN" {
            let kind = if status == "FAILED" { "error" } else { "info" };
            self.event(format!("Trạng thái máy in: {status}."), kind);
        }
        if matches!(print["result"].as_str(), Some("fail" | "failed")) {
            if print["command"] == "project_file" {
                self.cancel_submission();
            }
            let message = "Máy in từ chối lệnh. Kiểm tra Developer Mode và lỗi trên màn hình máy.";
            self.event(message, "error");
        }
        follow_up
    }

    /// Keeps the printer reserved until it reports the new job, or for 60 seconds.
    pub fn hold_submission(&mut self) {
        self.job_pending = true;
        self.job_progress = None;
        self.submission_deadline = Some(Instant::now() + Duration::from_secs(60));
    }

    pub fn cancel_submission(&mut self) {
        if self.submission_deadline.take().is_some() {
            self.job_pending = false;
        }
    }

    fn lose_connection(&mut self) {
        self.connection = "offline";
        self.last_report = None;
        self.fields.clear();
        self.outlet = None;
    }

    fn check_command(&self, input: &Value) -> Result<()> {
        let kind = input["type"].as_str().unwrap_or("");
        let always = matches!(kind, "stop" | "light");
        self.assert_ready()?;
        if self.filament.active() && !always {
            return Err(AppError::conflict("Đang đổi filament. Kiểm tra máy trước khi gửi lệnh khác."));
        }
        if self.job_pending || self.config_pending {
            return Err(AppError::conflict(
                "Đang gửi tác vụ in hoặc đổi kết nối. Đợi quá trình này hoàn tất.",
            ));
        }
        if self.maintenance.active() && !always {
            return Err(AppError::conflict(
                "Đang hiệu chuẩn hoặc chưa rõ kết quả hiệu chuẩn. Kiểm tra máy trước khi thao tác.",
            ));
        }
        if !matches!(kind, "calibration" | "systemCheck") {
            return Ok(());
        }
        if !self.health_fresh() {
            return Err(AppError::conflict(
                "Cần dữ liệu trạng thái và lỗi mới từ máy in. Chạy kiểm tra kết nối trước khi hiệu chuẩn.",
            ));
        }
        if self.queue_active {
            return Err(AppError::conflict("Hàng đợi đang chạy. Hủy hàng đợi trước khi hiệu chuẩn."));
        }
        let state = self.snapshot();
        match kind {
            "systemCheck" if blocking_maintenance_fault(&state) => Err(AppError::conflict(
                "Còn lỗi khác trên máy. Xử lý lỗi đó trước khi kiểm tra toàn hệ thống.",
            )),
            "calibration" if has_error(&printer_faults(&state)) => {
                Err(AppError::conflict("Xử lý lỗi máy in trước khi hiệu chuẩn."))
            }
            _ => Ok(()),
        }
    }
}

impl Printer {
    pub fn new(config: Arc<ConfigStore>, port: u16) -> Arc<Self> {
        Arc::new(Self { config, port, inner: Mutex::new(Inner::new()), changed: watch::channel(0).0 })
    }

    pub fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn snapshot(&self) -> Value {
        self.lock().snapshot()
    }

    pub fn events(&self) -> Vec<Value> {
        self.lock().events.iter().cloned().collect()
    }

    pub fn event(&self, message: impl Into<String>, kind: &str) {
        self.lock().event(message, kind);
    }

    fn notify(&self) {
        self.changed.send_modify(|count| *count += 1);
    }

    pub async fn publish(&self, payload: &Value) -> Result<()> {
        let outlet = self.lock().outlet.clone();
        match outlet {
            Some(Outlet::Mqtt(link)) => link.publish(payload).await,
            #[cfg(test)]
            Some(Outlet::Recorder(sent)) => {
                if payload.get("print").is_some() {
                    sent.lock().unwrap().push(payload["print"].clone());
                }
                Ok(())
            }
            None => Err(AppError::conflict("Máy in chưa kết nối.")),
        }
    }

    pub async fn pushall(&self) -> Result<()> {
        let sequence = self.lock().next_sequence().to_string();
        self.publish(&json!({ "pushing": { "sequence_id": sequence, "command": "pushall" } })).await
    }

    /// Sends a filament step. A failed send leaves the step uncertain rather than retried.
    pub async fn deliver(&self, outgoing: Outgoing) -> Result<()> {
        let sent = self.publish(&outgoing.payload).await;
        if sent.is_err() {
            self.lock().filament_send_failed(&outgoing);
        } else if outgoing.refresh {
            let _ = self.pushall().await;
        }
        sent
    }

    pub async fn receive(&self, report: &Value) {
        let follow_up = self.lock().apply(report);
        self.notify();
        if let Some(outgoing) = follow_up {
            let _ = self.deliver(outgoing).await;
        }
    }

    pub async fn wait_until_fresh(&self, limit: Duration) -> Result<()> {
        let mut changes = self.changed.subscribe();
        let fresh = matches!(tokio::time::timeout(limit, changes.wait_for(|_| self.lock().fresh())).await, Ok(Ok(_)));
        if fresh {
            Ok(())
        } else {
            Err(AppError::new(
                "Đã chuyển tệp nhưng chưa nhận lại trạng thái máy in. Chưa gửi lệnh bắt đầu in.",
                504,
            ))
        }
    }

    /// Waits for reports newer than this call that contain every field and satisfy `matches`.
    pub async fn refresh_status(
        &self,
        limit: Duration,
        fields: &[&str],
        matches: impl Fn(&Inner) -> bool,
    ) -> Result<()> {
        if self.config.get().is_none() {
            return Err(AppError::conflict("Chưa cấu hình máy in."));
        }
        let deadline = tokio::time::Instant::now() + limit;
        let mut changes = self.changed.subscribe();
        let (since, generation, connected) = {
            let inner = self.lock();
            if inner.config_pending {
                return Err(AppError::conflict("Đang thay đổi kết nối máy in."));
            }
            (inner.version, inner.generation, inner.outlet.is_some())
        };
        // A connection in progress asks for a full report by itself after subscribing.
        if connected {
            self.pushall().await?;
        }
        loop {
            {
                let inner = self.lock();
                if inner.generation != generation {
                    return Err(AppError::conflict("Kết nối máy in đã thay đổi trong lúc kiểm tra."));
                }
                let new = |field: &&str| inner.fields.get(*field).is_some_and(|r| r.version > since);
                if fields.iter().all(new) && matches(&inner) {
                    return Ok(());
                }
            }
            if !matches!(timeout_at(deadline, changes.changed()).await, Ok(Ok(()))) {
                return Err(AppError::new("Chưa nhận được đầy đủ phản hồi trạng thái và lỗi mới từ máy in. Kiểm tra IP, serial, LAN Only và Developer Mode.", 504));
            }
        }
    }

    pub async fn command(&self, input: &Value) -> Result<Value> {
        let kind = input["type"].as_str().unwrap_or("");
        if kind == "filamentChange" {
            return self.filament_command(input).await;
        }
        let calibrating = matches!(kind, "calibration" | "systemCheck");
        let payload = {
            let mut inner = self.lock();
            inner.check_command(input)?;
            let sequence = inner.next_sequence();
            let payload = make_command(input, sequence, inner.status())?;
            if calibrating {
                inner.begin_maintenance(&sequence.to_string());
            }
            payload
        };
        if let ("amsAutoRefill", Some(enabled)) = (kind, input["value"].as_bool()) {
            return self.set_auto_refill(&payload, enabled).await.map(|()| json!(enabled));
        }
        if let Err(error) = self.publish(&payload).await {
            if calibrating {
                self.lock().maintenance_uncertain();
            }
            return Err(error);
        }
        let name = match kind {
            "pause" => "tạm dừng",
            "resume" => "tiếp tục",
            "stop" => "dừng in",
            "light" => "đổi đèn",
            "speed" => "đổi tốc độ",
            "nozzle" => "đổi nhiệt đầu phun",
            "bed" => "đổi nhiệt bàn in",
            _ => return Ok(Value::Null),
        };
        self.event(format!("Đã gửi yêu cầu {name}. Chờ máy in cập nhật trạng thái."), "info");
        Ok(Value::Null)
    }

    async fn set_auto_refill(&self, payload: &Value, enabled: bool) -> Result<()> {
        let generation = {
            let mut inner = self.lock();
            if inner.refill_pending {
                return Err(AppError::conflict("Đang cập nhật chế độ tự chuyển cuộn. Vui lòng đợi."));
            }
            let current = inner.field("amsAutoRefill").as_bool();
            let units = inner.raw["print"]["ams"]["ams"].as_array().map_or(0, Vec::len);
            match current {
                Some(current) if units > 0 && current == enabled => return Ok(()),
                Some(_) if units > 0 => {}
                _ => return Err(AppError::conflict("Chưa nhận được trạng thái tự chuyển cuộn từ AMS.")),
            }
            inner.refill_pending = true;
            inner.generation
        };
        let result = async {
            self.publish(payload).await?;
            if self.lock().generation != generation {
                return Err(AppError::conflict("Kết nối máy in đã thay đổi trong lúc cập nhật."));
            }
            let confirmed = |inner: &Inner| inner.field("amsAutoRefill").as_bool() == Some(enabled);
            let ask_again = async {
                sleep(Duration::from_millis(2500)).await;
                let _ = self.pushall().await;
                std::future::pending::<Result<()>>().await
            };
            tokio::select! {
                result = self.refresh_status(Duration::from_millis(7500), &["amsAutoRefill"], confirmed) => result,
                never = ask_again => never,
            }
        }
        .await;
        self.lock().refill_pending = false;
        match result {
            Ok(()) => {
                let action = if enabled { "bật" } else { "tắt" };
                self.event(format!("Đã {action} chế độ tự chuyển cuộn AMS."), "info");
                Ok(())
            }
            Err(error) if error.status == 504 => {
                Err(AppError::new("P2S chưa xác nhận thay đổi chế độ tự chuyển cuộn.", 504))
            }
            Err(error) => Err(error),
        }
    }

    /// Runs every timeout in the state machines. Called a few times per second.
    pub async fn tick(&self) {
        let now = Instant::now();
        let passed = |deadline: Option<Instant>| deadline.is_some_and(|at| at <= now);
        let expired = {
            let mut inner = self.lock();
            if passed(inner.maintenance.deadline) {
                inner.maintenance_uncertain();
            }
            if passed(inner.submission_deadline) {
                inner.cancel_submission();
                inner.event("Chưa nhận được trạng thái bắt đầu in sau 60 giây. Kiểm tra trực tiếp máy in trước khi gửi lại.", "error");
            }
            passed(inner.filament.deadline).then(|| inner.expire_filament()).flatten()
        };
        if let Some(outgoing) = expired {
            let _ = self.deliver(outgoing).await;
        }
    }

    pub fn close(&self) {
        {
            let mut inner = self.lock();
            inner.generation += 1;
            if let Some(task) = inner.supervisor.take() {
                task.abort();
            }
            inner.maintenance_disconnected();
            inner.interrupt_filament(None);
            inner.lose_connection();
        }
        self.notify();
    }

    pub fn start(self: &Arc<Self>) {
        self.close();
        let config = self.config.get();
        let mut inner = self.lock();
        let Some(config) = config else {
            inner.connection = "unconfigured";
            inner.message = "Thêm máy in để bắt đầu.".into();
            return;
        };
        inner.raw = json!({});
        inner.refill = None;
        inner.connection = "connecting";
        inner.message = "Đang kết nối đến máy in…".into();
        inner.supervisor = Some(tokio::spawn(self.clone().supervise(config, inner.generation)));
    }

    /// Runs `update` only while this connection attempt is still the current one.
    fn update(&self, generation: u64, update: impl FnOnce(&mut Inner)) -> bool {
        let mut inner = self.lock();
        let current = inner.generation == generation;
        if current {
            update(&mut inner);
        }
        drop(inner);
        self.notify();
        current
    }

    async fn supervise(self: Arc<Self>, mut config: PrinterConfig, generation: u64) {
        loop {
            let delay = match Link::connect(&config, self.port).await {
                Ok((link, reports)) => {
                    let pinned = self.config.pin(&link.certificate, &link.fingerprint, &config);
                    if !matches!(pinned, Ok(true)) {
                        self.update(generation, |inner| {
                            inner.connection = "error";
                            inner.message = "Không lưu được chứng chỉ máy in.".into();
                        });
                        15
                    } else {
                        // Later attempts must see the same certificate.
                        config = self.config.get().unwrap_or(config);
                        if !self.serve(Arc::new(link), reports, generation).await {
                            return;
                        }
                        10
                    }
                }
                Err(failure) => {
                    let (connection, message, delay) = match failure {
                        ConnectFailure::CertificateChanged => (
                            "error",
                            "Chứng chỉ máy in đã thay đổi. Kiểm tra thiết bị trước khi kết nối lại.",
                            None,
                        ),
                        ConnectFailure::Authentication => {
                            ("error", "Xác thực thất bại. Kiểm tra Access Code và Developer Mode.", Some(10))
                        }
                        ConnectFailure::Subscribe => (
                            "error",
                            "Không đăng ký được dữ liệu máy in. Kiểm tra serial và quyền truy cập.",
                            Some(10),
                        ),
                        ConnectFailure::Unreachable => (
                            "offline",
                            "Không tới được máy in qua cổng 8883. Kiểm tra IP và đường mạng từ Ubuntu.",
                            Some(15),
                        ),
                    };
                    self.update(generation, |inner| {
                        inner.connection = connection;
                        inner.message = message.into();
                        inner.interrupt_filament(None);
                        if delay.is_none() {
                            inner.event(message, "error");
                        }
                    });
                    match delay {
                        Some(delay) => delay,
                        // Never retry past a changed certificate; the user must check the device.
                        None => return,
                    }
                }
            };
            sleep(Duration::from_secs(delay)).await;
            let current = self.update(generation, |inner| {
                inner.connection = "connecting";
                inner.message = "Đang kết nối lại máy in…".into();
            });
            if !current {
                return;
            }
        }
    }

    async fn serve(
        &self,
        link: Arc<Link>,
        mut reports: tokio::sync::mpsc::Receiver<Vec<u8>>,
        generation: u64,
    ) -> bool {
        let connected = self.update(generation, |inner| {
            inner.outlet = Some(Outlet::Mqtt(link));
            inner.connection = "connected";
            inner.message = "Đã kết nối MQTT. Đang chờ dữ liệu máy in.".into();
            inner.event("Đã kết nối máy in.", "info");
        });
        if !connected {
            return false;
        }
        let mut refresh = interval(Duration::from_secs(300));
        loop {
            tokio::select! {
                _ = refresh.tick() => { let _ = self.pushall().await; }
                report = reports.recv() => match report {
                    None => break,
                    Some(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                        Ok(report) if report.is_object() => self.receive(&report).await,
                        Ok(_) => {}
                        Err(_) => self.event("Bỏ qua một bản tin máy in không hợp lệ.", "error"),
                    },
                },
            }
        }
        self.update(generation, |inner| {
            inner.lose_connection();
            inner.message = "Mất kết nối máy in. App sẽ tự thử lại.".into();
            inner.maintenance_uncertain();
            inner.interrupt_filament(None);
        })
    }

    #[cfg(test)]
    pub fn recording() -> (Arc<Self>, Arc<Mutex<Vec<Value>>>) {
        let name = format!("p2s-{}", hex::encode(random::<6>().unwrap()));
        let store = ConfigStore::open(&std::env::temp_dir().join(name)).unwrap();
        let printer = Self::new(Arc::new(store), crate::mqtt::MQTT_PORT);
        let sent = Arc::new(Mutex::new(Vec::new()));
        {
            let mut inner = printer.lock();
            inner.connection = "connected";
            inner.outlet = Some(Outlet::Recorder(sent.clone()));
        }
        (printer, sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle() -> Value {
        json!({ "print": { "gcode_state": "IDLE", "print_error": 0, "hms": [], "nozzle_temper": 24 } })
    }

    fn calibration() -> Value {
        json!({ "type": "calibration", "confirmed": true, "options": { "vibration": true } })
    }

    async fn refused(printer: &Printer, input: Value) -> String {
        printer.command(&input).await.unwrap_err().message
    }

    #[tokio::test]
    async fn calibration_reserves_the_printer_and_needs_reported_progress() {
        let (printer, sent) = Printer::recording();
        assert!(refused(&printer, calibration()).await.contains("dữ liệu mới"));
        printer.receive(&json!({ "print": { "nozzle_temper": 24 } })).await;
        assert!(refused(&printer, calibration()).await.contains("Cần dữ liệu trạng thái"));
        printer.receive(&idle()).await;
        printer.lock().queue_active = true;
        assert!(refused(&printer, calibration()).await.contains("Hàng đợi"));
        printer.lock().queue_active = false;
        printer.command(&calibration()).await.unwrap();
        assert!(refused(&printer, calibration()).await.contains("Đang hiệu chuẩn"));
        assert_eq!(sent.lock().unwrap().len(), 1);

        let status = || printer.snapshot()["maintenance"]["status"].clone();
        printer.receive(&json!({ "print": { "gcode_state": "FINISH" } })).await;
        assert_eq!(status(), "awaiting_start", "an earlier FINISH proves nothing");
        let running =
            json!({ "print": { "gcode_state": "RUNNING", "gcode_file": "/auto_cali_for_user.gcode" } });
        printer.receive(&running).await;
        assert_eq!(status(), "running");
        printer.receive(&json!({ "print": { "gcode_state": "FINISH" } })).await;
        assert_eq!(status(), "completed");
    }

    #[tokio::test]
    async fn calibration_rejection_matches_the_sequence_and_other_jobs_stay_uncertain() {
        let (printer, sent) = Printer::recording();
        printer.receive(&idle()).await;
        printer.command(&calibration()).await.unwrap();
        let status = || printer.snapshot()["maintenance"]["status"].clone();
        let reply = |sequence: Value| json!({ "print": { "command": "calibration", "sequence_id": sequence, "result": "fail" } });
        printer.receive(&reply(json!("999"))).await;
        assert_eq!(status(), "awaiting_start");
        let sequence = sent.lock().unwrap()[0]["sequence_id"].clone();
        printer.receive(&reply(sequence)).await;
        assert_eq!(status(), "failed");

        printer.command(&calibration()).await.unwrap();
        printer
            .receive(&json!({ "print": { "gcode_state": "RUNNING", "gcode_file": "auto_cali_for_user" } }))
            .await;
        printer.receive(&json!({ "print": { "gcode_file": "customer.gcode" } })).await;
        assert_eq!(status(), "uncertain");
    }

    #[tokio::test]
    async fn system_check_allows_only_the_recoverable_axis_warning() {
        let (printer, sent) = Printer::recording();
        let input = json!({ "type": "systemCheck", "confirmed": true });
        let mut report = idle();
        report["print"]["print_error"] = json!(0x0300_4001);
        printer.receive(&report).await;
        assert!(refused(&printer, input.clone()).await.contains("Còn lỗi khác"));
        report["print"]["print_error"] = json!(0x0300_400C);
        printer.receive(&report).await;
        assert!(refused(&printer, calibration()).await.contains("Xử lý lỗi"));
        printer.command(&input).await.unwrap();
        assert_eq!(sent.lock().unwrap()[0]["option"], 14);
    }

    #[tokio::test]
    async fn telemetry_freshness_tracks_each_field() {
        let (printer, _) = Printer::recording();
        printer.receive(&idle()).await;
        assert_eq!(printer.snapshot()["healthFresh"], true);
        printer.receive(&json!({ "print": { "hms": [null] } })).await;
        assert_eq!(printer.snapshot()["healthFresh"], false, "malformed HMS is not a healthy printer");
        let on = json!({ "print": { "cfg": "C10057DC99", "ams": { "tray_now": "0", "ams": [
            { "id": "0", "tray": [{ "id": "0", "tray_type": "PLA" }, { "id": "2" }] }] }, "filam_bak": [5] } });
        printer.receive(&on).await;
        let state = printer.snapshot();
        assert_eq!(state["amsAutoRefill"], true);
        assert_eq!(state["activeFilament"]["type"], "PLA");
        assert_eq!(state["amsRefillGroups"].as_array().unwrap().len(), 1);
        printer.lock().fields.clear();
        let state = printer.snapshot();
        assert_eq!((&state["amsRefillGroups"], &state["activeFilament"]), (&Value::Null, &Value::Null));
        printer.close();
        assert!(!refused(&printer, json!({ "type": "light", "value": true })).await.is_empty());
    }

    #[tokio::test]
    async fn submission_is_released_by_a_running_report_or_a_refusal() {
        let (printer, _) = Printer::recording();
        printer.receive(&idle()).await;
        for report in [
            json!({ "print": { "gcode_state": "PREPARE" } }),
            json!({ "print": { "command": "project_file", "result": "fail" } }),
        ] {
            printer.receive(&idle()).await;
            printer.lock().hold_submission();
            assert!(refused(&printer, json!({ "type": "nozzle", "value": 0 })).await.contains("tác vụ in"));
            printer.receive(&report).await;
            assert_eq!(printer.snapshot()["jobPending"], false);
        }
    }
}
