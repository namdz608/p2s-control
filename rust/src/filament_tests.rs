//! Port of test/filament-change.test.mjs.
use super::*;
use std::sync::{Arc, Mutex};

struct Rig {
    printer: Arc<Printer>,
    sent: Arc<Mutex<Vec<Value>>>,
}

/// Extruder report. `flags`: "busy", "moving", "reverse", "loaded", "empty".
fn extruder(slot: i64, flags: &[&str]) -> Value {
    let on = |flag: &str| flags.contains(&flag);
    let loaded = on("loaded") || slot != 255 && !on("empty");
    let direction = if on("reverse") { 2 } else { i64::from(on("moving")) };
    let state = 1 | i64::from(on("busy")) << 19;
    let info = i64::from(loaded) << 1 | direction << 11;
    json!({ "device": { "extruder": { "state": state, "info": [{ "id": 0, "snow": slot, "info": info }] } } })
}

fn with(mut base: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

fn hot(target: i64) -> Value {
    json!({ "nozzle_target_temper": target, "nozzle_temper": target })
}

fn stalled_pullback() -> Value {
    let faults =
        json!([{ "attr": 0x0700_2300, "code": 0x0002_0011 }, { "attr": 0x0300_1100, "code": 0x0002_0002 }]);
    let report = json!({
        "gcode_state": "PAUSE", "ams_status": 0x104, "print_error": 0x0700_8004, "hms": faults, "nozzle_target_temper": 42,
    });
    with(extruder(3, &["busy", "empty"]), report)
}

impl Rig {
    async fn new() -> Self {
        let (printer, sent) = Printer::recording();
        let rig = Self { printer, sent };
        let trays = json!([{ "id": "0", "tray": [{ "id": "0", "tray_type": "PLA" }, { "id": "1", "tray_type": "PETG" }] }]);
        let idle = json!({
            "gcode_state": "IDLE", "print_error": 0, "hms": [], "nozzle_temper": 24, "nozzle_target_temper": 0,
            "ams_status": 0, "ams": { "ams": trays },
        });
        rig.report(with(idle, extruder(0, &[]))).await;
        rig
    }
    async fn report(&self, print: Value) {
        self.printer.receive(&json!({ "print": print })).await;
    }
    async fn command(&self, action: &str, extra: Value) -> Result<Value> {
        let base = json!({ "type": "filamentChange", "action": action, "confirmed": true });
        self.printer.command(&with(base, extra)).await
    }
    async fn start(&self, source: &str) -> Result<Value> {
        self.command("start", json!({ "source": source, "oldTemp": 215, "newTemp": 240 })).await
    }
    async fn heat(&self, action: &str, temperature: i64) -> Result<Value> {
        self.command(action, json!({ "temperature": temperature })).await
    }
    async fn act(&self, action: &str) -> Result<Value> {
        let id = self.state()["id"].clone();
        self.command(action, json!({ "id": id })).await
    }
    async fn refuse(&self, action: &str, expected: &str) {
        let message = self.act(action).await.unwrap_err().message;
        assert!(message.contains(expected), "{action}: {message}");
    }
    async fn refuse_unconfirmed(&self, action: &str) {
        let id = self.state()["id"].clone();
        let error = self.command(action, json!({ "id": id, "confirmed": false })).await.unwrap_err();
        assert!(error.message.contains("xác nhận"));
    }
    async fn reply(&self, index: usize, result: &str) {
        let sent = self.sent(index);
        let reply =
            json!({ "command": sent["command"], "sequence_id": sent["sequence_id"], "result": result });
        self.report(reply).await;
    }
    async fn expire(&self) {
        let outgoing = self.printer.lock().expire_filament();
        if let Some(outgoing) = outgoing {
            let _ = self.printer.deliver(outgoing).await;
        }
    }
    fn state(&self) -> Value {
        self.printer.snapshot()["filamentChange"].clone()
    }
    fn status(&self) -> String {
        self.state()["status"].as_str().unwrap().into()
    }
    fn sent(&self, index: usize) -> Value {
        self.sent.lock().unwrap()[index].clone()
    }
    fn count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
    fn params(&self) -> Vec<String> {
        self.sent.lock().unwrap().iter().filter_map(|p| p["param"].as_str().map(str::to_string)).collect()
    }
    /// Drives a change to the point where the old filament is out.
    async fn unload_old(&self, source: &str) {
        self.start(source).await.unwrap();
        self.report(hot(215)).await;
        self.act("pushOld").await.unwrap();
        self.report(extruder(0, &["moving"])).await;
        self.report(extruder(0, &[])).await;
        self.act("confirmOld").await.unwrap();
        self.report(with(extruder(0, &["busy"]), json!({ "ams_status": 0x103 }))).await;
        self.report(with(extruder(255, &[]), json!({ "ams_status": 0 }))).await;
    }
}

#[tokio::test]
async fn pushes_old_filament_before_unloading_and_loading() {
    let rig = Rig::new().await;
    rig.start("0:1").await.unwrap();
    assert_eq!((rig.status().as_str(), rig.sent(0)["param"].as_str()), ("heating_old", Some("M104 S215\n")));
    rig.refuse("pushOld", "đủ nhiệt").await;
    rig.report(hot(215)).await;
    assert_eq!(rig.status(), "ready_old");
    rig.refuse_unconfirmed("pushOld").await;
    rig.act("pushOld").await.unwrap();
    assert_eq!(
        (&rig.sent(1)["command"], &rig.sent(1)["length"]),
        (&json!("set_extrusion_length"), &json!(10))
    );
    rig.reply(1, "success").await;
    assert_eq!(rig.count(), 2);
    rig.report(extruder(0, &["moving"])).await;
    rig.refuse("confirmOld", "đang đẩy").await;
    rig.report(extruder(0, &[])).await;
    assert_eq!(rig.status(), "verify_old");
    rig.act("confirmOld").await.unwrap();
    assert_eq!(rig.sent(2)["target"], 255);
    rig.report(with(extruder(255, &[]), json!({ "ams_status": 0 }))).await;
    assert_eq!(rig.count(), 3, "a resting report alone is insufficient");
    rig.report(with(extruder(0, &["busy"]), json!({ "ams_status": 0x103 }))).await;
    rig.report(with(extruder(255, &[]), json!({ "ams_status": 0 }))).await;
    assert_eq!(rig.sent(3)["target"], 1);
    rig.report(with(extruder(255, &["busy"]), json!({ "ams_status": 0x105 }))).await;
    rig.report(with(extruder(1, &[]), json!({ "ams_status": 0 }))).await;
    assert_eq!(rig.status(), "verify_new");
    rig.act("finish").await.unwrap();
    assert_eq!(rig.status(), "cooling");
    rig.report(json!({ "nozzle_target_temper": 0 })).await;
    assert_eq!((rig.status().as_str(), rig.params().last().unwrap().as_str()), ("completed", "M104 S0\n"));
}

#[tokio::test]
async fn external_and_same_slot_changes_wait_for_the_user() {
    let rig = Rig::new().await;
    rig.unload_old("external").await;
    assert_eq!((rig.status().as_str(), rig.count()), ("waiting_external", 3));
    rig.act("loadExternal").await.unwrap();
    let load = rig.sent(3);
    assert_eq!([&load["ams_id"], &load["slot_id"], &load["target"]], [&json!(255), &json!(0), &json!(255)]);

    let rig = Rig::new().await;
    rig.unload_old("0:0").await;
    assert_eq!((rig.status().as_str(), rig.count()), ("waiting_ams_swap", 3));
    rig.act("loadAms").await.unwrap();
    assert_eq!(rig.sent(3)["target"], 0);
}

#[tokio::test]
async fn refuses_invalid_sources_and_ungripped_filament() {
    let rig = Rig::new().await;
    for source in ["00:0", "0:3", "0:4", "16:0", "+0:0", ""] {
        assert!(rig.start(source).await.unwrap_err().message.contains("khay AMS"), "{source}");
    }
    rig.report(extruder(255, &[])).await;
    assert!(rig.start("0:1").await.unwrap_err().message.contains("sợi cũ"));
    assert_eq!(rig.count(), 0);
}

#[tokio::test]
async fn separate_deltas_must_all_arrive_before_loading() {
    let rig = Rig::new().await;
    rig.start("0:1").await.unwrap();
    rig.report(hot(215)).await;
    rig.act("pushOld").await.unwrap();
    rig.report(extruder(0, &["moving"])).await;
    rig.report(extruder(0, &[])).await;
    rig.act("confirmOld").await.unwrap();
    rig.report(extruder(0, &["busy"])).await;
    rig.report(extruder(255, &[])).await;
    rig.report(json!({ "ams_status": null })).await;
    assert_eq!((rig.status().as_str(), rig.count()), ("unloading", 3));
    rig.report(json!({ "ams_status": 0 })).await;
    assert_eq!(rig.sent(3)["target"], 1);
}

#[tokio::test]
async fn timeouts_and_lost_connections_hold_the_lock_without_acting() {
    let rig = Rig::new().await;
    rig.start("0:1").await.unwrap();
    let nozzle = json!({ "type": "nozzle", "value": 250, "confirmed": true });
    assert!(rig.printer.command(&nozzle).await.unwrap_err().message.contains("filament"));
    rig.report(hot(215)).await;
    rig.act("pushOld").await.unwrap();
    rig.expire().await;
    rig.report(json!({ "nozzle_target_temper": 0 })).await;
    assert_eq!((rig.status().as_str(), &rig.state()["active"], rig.count()), ("uncertain", &json!(true), 2));

    let rig = Rig::new().await;
    rig.start("0:1").await.unwrap();
    rig.printer.lock().interrupt_filament(None);
    rig.report(hot(215)).await;
    rig.refuse("pushOld", "trạng thái").await;
    assert_eq!((rig.status().as_str(), rig.count()), ("uncertain", 1));
}

#[tokio::test]
async fn a_failed_send_is_uncertain_and_not_retried() {
    let rig = Rig::new().await;
    rig.report(json!({})).await;
    rig.start("0:1").await.unwrap();
    let outgoing = Outgoing { payload: json!({ "print": rig.sent(0) }), refresh: false, on_failure: None };
    rig.printer.lock().filament_send_failed(&outgoing);
    assert_eq!((rig.status().as_str(), rig.count()), ("uncertain", 1));
}

#[tokio::test]
async fn purge_during_paused_pullback_pushes_once_and_restores_heat() {
    let rig = Rig::new().await;
    rig.report(stalled_pullback()).await;
    assert_eq!(rig.heat("startPurge", 220).await.unwrap()["mode"], "purge");
    rig.report(hot(42)).await;
    assert_eq!(rig.status(), "awaiting_purge_heat");
    rig.refuse("pushPurge", "đủ nhiệt").await;
    rig.report(json!({ "nozzle_target_temper": 220 })).await;
    assert_eq!(rig.status(), "heating_purge");
    rig.report(hot(220)).await;
    assert_eq!(rig.status(), "ready_purge");
    rig.refuse("retractPurge", "Máy đang bận").await;
    rig.refuse_unconfirmed("pushPurge").await;
    rig.act("pushPurge").await.unwrap();
    assert_eq!(rig.sent(1)["length"], 10);
    rig.refuse("pushPurge", "bước").await;
    rig.report(with(extruder(3, &["busy", "moving", "empty"]), json!({ "print_error": 0x0700_8004 }))).await;
    rig.report(extruder(3, &["busy", "empty"])).await;
    assert_eq!((rig.status().as_str(), rig.count()), ("restoring_purge", 3));
    assert_eq!(rig.params(), ["M104 S220\n", "M104 S42\n"]);
    rig.report(json!({ "nozzle_target_temper": 42 })).await;
    assert_eq!((rig.status().as_str(), &rig.printer.snapshot()["status"]), ("completed", &json!("PAUSE")));
}

#[tokio::test]
async fn retract_needs_reverse_motion_and_restores_heat() {
    let rig = Rig::new().await;
    let paused = json!({ "gcode_state": "PAUSE", "gcode_file": "plate_1.gcode", "task_id": "p", "nozzle_target_temper": 42 });
    rig.report(with(extruder(255, &[]), paused)).await;
    assert!(rig.heat("startRetract", 230).await.unwrap_err().message.contains("kẹp sợi"));
    assert_eq!(rig.count(), 0);
    rig.report(extruder(2, &[])).await;
    assert_eq!(rig.heat("startRetract", 230).await.unwrap()["mode"], "retract");
    rig.refuse("retractPurge", "đủ nhiệt").await;
    rig.report(with(extruder(255, &[]), hot(230))).await;
    rig.refuse("retractPurge", "kẹp sợi").await;
    rig.report(extruder(2, &[])).await;
    rig.refuse("pushPurge", "bước").await;
    rig.act("retractPurge").await.unwrap();
    assert_eq!((rig.status().as_str(), &rig.sent(1)["length"]), ("retracting_purge", &json!(-10)));
    rig.report(extruder(2, &["moving"])).await;
    rig.report(extruder(2, &[])).await;
    assert_eq!(rig.status(), "retracting_purge", "forward motion is not a retraction");
    rig.report(extruder(2, &["reverse"])).await;
    rig.report(extruder(2, &[])).await;
    assert_eq!((rig.status().as_str(), &rig.sent(2)["param"]), ("restoring_purge", &json!("M104 S42\n")));
    rig.report(json!({ "nozzle_target_temper": 42 })).await;
    assert_eq!(rig.status(), "completed");
    assert!(rig.state()["message"].as_str().unwrap().contains("lùi sợi"));
}

#[tokio::test]
async fn purge_refuses_motion_and_stops_when_printing_resumes() {
    let rig = Rig::new().await;
    rig.report(with(stalled_pullback(), extruder(3, &["busy", "moving"]))).await;
    assert!(rig.heat("startPurge", 220).await.unwrap_err().message.contains("Máy đang bận"));
    rig.report(stalled_pullback()).await;
    rig.heat("startPurge", 220).await.unwrap();
    rig.report(with(hot(220), json!({ "gcode_state": "RUNNING" }))).await;
    rig.refuse("pushPurge", "trạng thái").await;
    assert_eq!((rig.status().as_str(), rig.count()), ("uncertain", 1));
}

#[tokio::test]
async fn rejected_purge_restores_heat_without_a_second_push() {
    let rig = Rig::new().await;
    rig.report(stalled_pullback()).await;
    rig.heat("startPurge", 220).await.unwrap();
    rig.report(hot(220)).await;
    rig.act("pushPurge").await.unwrap();
    rig.reply(1, "fail").await;
    assert_eq!(rig.status(), "restoring_purge");
    rig.report(json!({ "nozzle_target_temper": 42 })).await;
    assert_eq!(rig.status(), "cancelled");
    assert!(rig.state()["message"].as_str().unwrap().contains("từ chối đùn"));
    assert_eq!((rig.count(), rig.params()), (3, vec!["M104 S220\n".into(), "M104 S42\n".into()]));
}

#[tokio::test]
async fn cancelled_purge_needs_proof_that_heat_was_restored() {
    let rig = Rig::new().await;
    rig.report(stalled_pullback()).await;
    rig.heat("startPurge", 220).await.unwrap();
    rig.act("cancel").await.unwrap();
    for target in [42, 220] {
        rig.report(json!({ "nozzle_target_temper": target })).await;
        assert_eq!(rig.status(), "restoring_purge");
    }
    rig.report(json!({ "nozzle_target_temper": 42 })).await;
    assert_eq!(rig.status(), "cancelled");
    assert_eq!(rig.params(), ["M104 S220\n", "M104 S42\n"]);

    let rig = Rig::new().await;
    rig.report(stalled_pullback()).await;
    rig.heat("startPurge", 240).await.unwrap();
    rig.expire().await;
    assert_eq!(rig.status(), "restoring_purge");
    rig.expire().await;
    assert_eq!(rig.status(), "uncertain");
    let count = rig.count();
    rig.act("cancel").await.unwrap();
    assert_eq!((rig.status().as_str(), rig.count()), ("cancelled", count));
}

#[tokio::test]
async fn cancel_never_heats_a_different_paused_print() {
    let rig = Rig::new().await;
    rig.report(with(stalled_pullback(), json!({ "gcode_file": "old-print" }))).await;
    rig.heat("startPurge", 220).await.unwrap();
    let other = json!({ "gcode_file": "different-print", "nozzle_target_temper": 220 });
    rig.report(with(stalled_pullback(), other)).await;
    assert_eq!(rig.status(), "uncertain");
    rig.act("cancel").await.unwrap();
    assert_eq!((rig.status().as_str(), rig.params()), ("cancelled", vec!["M104 S220\n".to_string()]));
}

#[tokio::test]
async fn purge_needs_at_least_170_degrees() {
    let rig = Rig::new().await;
    rig.report(stalled_pullback()).await;
    rig.heat("startPurge", 170).await.unwrap();
    rig.report(json!({ "nozzle_target_temper": 170, "nozzle_temper": 168 })).await;
    assert_eq!(rig.status(), "heating_purge");
    rig.report(json!({ "nozzle_temper": 170 })).await;
    assert_eq!(rig.status(), "ready_purge");
    rig.report(json!({ "nozzle_temper": 169 })).await;
    rig.refuse("pushPurge", "đủ nhiệt").await;
    assert_eq!(rig.count(), 1);
}

#[tokio::test]
async fn clear_moves_to_the_door_only_when_hot() {
    let rig = Rig::new().await;
    rig.heat("startClear", 220).await.unwrap();
    rig.report(json!({ "nozzle_temper": 220 })).await;
    assert_eq!(rig.status(), "awaiting_clear_heat");
    rig.report(json!({ "nozzle_target_temper": 220, "nozzle_temper": 200 })).await;
    assert_eq!((rig.status().as_str(), rig.count()), ("heating_clear", 1));
    rig.report(json!({ "nozzle_temper": 220 })).await;
    assert_eq!((rig.status().as_str(), &rig.sent(1)["param"]), ("moving_clear", &json!(DOOR_SWEEP)));
    rig.refuse("cancel", "đang di chuyển").await;
    rig.reply(1, "success").await;
    assert_eq!((rig.status().as_str(), rig.count()), ("parked_clear", 2));
    rig.act("cancel").await.unwrap();
    rig.report(json!({ "nozzle_target_temper": 0 })).await;
    assert_eq!((rig.status().as_str(), rig.params().last().unwrap().as_str()), ("cancelled", "M104 S0\n"));
}

#[tokio::test]
async fn clear_does_not_move_a_busy_printer_or_repeat_a_rejected_move() {
    for extra in [json!({ "gcode_state": "RUNNING" }), extruder(0, &["moving"])] {
        let rig = Rig::new().await;
        rig.heat("startClear", 220).await.unwrap();
        rig.report(with(hot(220), extra)).await;
        assert_eq!((rig.status().as_str(), rig.count()), ("uncertain", 1));
    }
    let rig = Rig::new().await;
    rig.heat("startClear", 220).await.unwrap();
    rig.report(hot(220)).await;
    rig.reply(1, "fail").await;
    assert_eq!(rig.status(), "uncertain");
    rig.report(hot(220)).await;
    assert_eq!(rig.count(), 2);
}

#[tokio::test]
async fn clear_works_with_an_existing_fault_or_a_paused_print() {
    let stuck = json!({ "print_error": 0x0300_4001, "hms": [{ "attr": 0x0700_0000, "code": 0x0002_0001 }] });
    let paused = with(extruder(0, &["busy"]), json!({ "gcode_state": "PAUSE" }));
    for condition in [stuck, paused] {
        let rig = Rig::new().await;
        rig.report(condition.clone()).await;
        rig.heat("startClear", 220).await.unwrap();
        rig.report(with(condition, hot(220))).await;
        assert_eq!((rig.status().as_str(), &rig.sent(1)["param"]), ("moving_clear", &json!(DOOR_SWEEP)));
    }
}

#[tokio::test]
async fn clear_refuses_cold_unconfirmed_or_busy_starts() {
    let rig = Rig::new().await;
    let unconfirmed = rig.command("startClear", json!({ "temperature": 220, "confirmed": false })).await;
    assert!(unconfirmed.unwrap_err().message.contains("xác nhận"));
    assert!(rig.heat("startClear", 160).await.unwrap_err().message.contains("170"));
    rig.report(json!({ "gcode_state": "RUNNING" })).await;
    assert!(rig.heat("startClear", 220).await.unwrap_err().message.contains("bận"));
    assert_eq!(rig.count(), 0);
}

#[tokio::test]
async fn unload_finishes_only_when_the_extruder_reports_it_empty() {
    let rig = Rig::new().await;
    rig.report(json!({ "gcode_state": "RUNNING" })).await;
    assert!(rig.heat("startUnload", 220).await.unwrap_err().message.contains("bận"));
    rig.report(with(extruder(255, &[]), json!({ "gcode_state": "IDLE" }))).await;
    assert!(rig.heat("startUnload", 220).await.unwrap_err().message.contains("kẹp sợi"));
    rig.report(extruder(1, &[])).await;
    assert_eq!(rig.heat("startUnload", 220).await.unwrap()["mode"], "unload");
    rig.refuse("confirmUnload", "đủ nhiệt").await;
    rig.report(with(extruder(0, &[]), hot(220))).await;
    rig.refuse("confirmUnload", "Nguồn filament").await;
    rig.report(extruder(1, &[])).await;
    rig.refuse_unconfirmed("confirmUnload").await;
    rig.act("confirmUnload").await.unwrap();
    let sent = rig.sent(1);
    assert_eq!(
        [&sent["target"], &sent["slot_id"], &sent["curr_temp"]],
        [&json!(255), &json!(255), &json!(220)]
    );
    rig.report(with(extruder(255, &[]), json!({ "ams_status": 0 }))).await;
    assert_eq!(rig.count(), 2, "a resting report alone must not finish");
    rig.report(with(extruder(1, &["busy"]), json!({ "ams_status": 0x103 }))).await;
    rig.report(with(extruder(255, &[]), json!({ "ams_status": 0 }))).await;
    assert_eq!((rig.status().as_str(), rig.count()), ("cooling", 3));
    rig.report(json!({ "nozzle_target_temper": 0 })).await;
    assert_eq!(rig.status(), "completed");
    assert!(rig.state()["message"].as_str().unwrap().contains("tháo cuộn"));
}
