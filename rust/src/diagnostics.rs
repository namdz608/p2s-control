//! Explains the printer's fault codes with Bambu's public catalog and runs the connection check.
use crate::error::Result;
use crate::health::{inspect_printer, printer_faults};
use crate::printer::{iso_now, Printer, HEALTH_FIELDS};
use crate::settings::Settings;
use futures_util::future::join_all;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;

/// Bambu's public catalog does not return an intro for this code.
const NOZZLE_CAMERA: &str = "0C0003000002001C";
const NOZZLE_CAMERA_TITLE: &str = "HMS · Cục nhựa trên đầu phun";
const NOZZLE_CAMERA_HELP: &str = "Camera đầu phun nghi ngờ có nhựa vón quanh đầu phun nên máy tạm dừng. Kiểm tra đầu phun. Nếu không có cục nhựa, lau kính camera đầu phun rồi in tiếp.";

struct Description {
    text: Option<String>,
    until: Instant,
}

pub struct Diagnostics {
    printer: Arc<Printer>,
    client: Client,
    catalog: String,
    cache: Mutex<HashMap<String, Description>>,
    last_check: Mutex<Value>,
    resolving: AsyncMutex<()>,
    checking: AsyncMutex<()>,
}

fn code(fault: &Value) -> &str {
    fault["code"].as_str().unwrap_or("")
}

impl Diagnostics {
    pub fn new(printer: Arc<Printer>, client: Client, catalog: String) -> Self {
        Self {
            printer,
            client,
            catalog,
            cache: Mutex::default(),
            last_check: Mutex::default(),
            resolving: AsyncMutex::default(),
            checking: AsyncMutex::default(),
        }
    }

    fn cache(&self) -> MutexGuard<'_, HashMap<String, Description>> {
        self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn last_check(&self) -> MutexGuard<'_, Value> {
        self.last_check.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn snapshot(&self) -> Value {
        let state = self.printer.snapshot();
        let mut faults = printer_faults(&state);
        for fault in &mut faults {
            let known = code(fault) == NOZZLE_CAMERA;
            let cached = self.cache().get(code(fault)).and_then(|entry| entry.text.clone());
            if known {
                fault["title"] = json!(NOZZLE_CAMERA_TITLE);
            }
            if let Some(text) = cached.or_else(|| known.then(|| NOZZLE_CAMERA_HELP.into())) {
                fault["description"] = json!(text);
            }
            fault["translated"] = json!(false);
        }
        let mut health = inspect_printer(&state, faults);
        health["lastCheck"] = self.last_check().clone();
        health
    }

    async fn lookup(&self, code: &str) -> Option<String> {
        let url = format!("{}/query.php?lang=en&e={code}", self.catalog);
        let response = self.client.get(url).timeout(Duration::from_secs(4)).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let answer: Value = serde_json::from_slice(&response.bytes().await.ok()?).ok()?;
        let group = if code.len() == 8 { "device_error" } else { "device_hms" };
        let entries = answer["data"][group]["en"].as_array().filter(|_| answer["result"] == 0)?;
        let same = |entry: &&Value| entry["ecode"].as_str().is_some_and(|c| c.eq_ignore_ascii_case(code));
        let intro = entries.iter().find(same)?["intro"].as_str()?;
        (!intro.trim().is_empty()).then(|| intro.chars().take(3000).collect())
    }

    /// Looks up faults that are not cached, unless another request is already doing so.
    pub async fn resolve_in_background(&self) {
        if let Ok(_resolving) = self.resolving.try_lock() {
            self.resolve().await;
        }
    }

    async fn resolve(&self) {
        let faults = printer_faults(&self.printer.snapshot());
        // Bound outbound work even if a malformed device floods HMS entries.
        let mut codes: Vec<&str> = faults.iter().take(20).map(code).collect();
        codes.sort_unstable();
        codes.dedup();
        codes.retain(|code| self.cache().get(*code).is_none_or(|entry| entry.until <= Instant::now()));
        let found = join_all(codes.iter().map(|code| self.lookup(code))).await;
        let mut cache = self.cache();
        for (code, text) in codes.into_iter().zip(found) {
            if cache.len() >= 200 {
                let oldest = cache.iter().min_by_key(|(_, entry)| entry.until).map(|(code, _)| code.clone());
                oldest.and_then(|code| cache.remove(&code));
            }
            let kept = Duration::from_secs(if text.is_some() { 86_400 } else { 60 });
            cache.insert(code.into(), Description { text, until: Instant::now() + kept });
        }
    }

    async fn contact(&self, settings: &Settings) -> Result<()> {
        if self.printer.lock().connection != "connected" {
            settings.reconnect()?;
        }
        self.printer.refresh_status(Duration::from_secs(10), &HEALTH_FIELDS, |_| true).await
    }

    /// Asks the printer for a fresh report. A second caller waits for the check already running.
    pub async fn run(&self, settings: &Settings) -> Value {
        let Ok(_checking) = self.checking.try_lock() else {
            drop(self.checking.lock().await);
            return self.snapshot();
        };
        let (received, message) = match self.printer.config.get() {
            None => (false, "Chưa cấu hình máy in.".to_string()),
            Some(_) => match self.contact(settings).await {
                Ok(()) => (true, "Đã nhận phản hồi trạng thái mới từ máy in.".into()),
                Err(error) => (false, error.message),
            },
        };
        {
            let _resolving = self.resolving.lock().await;
            self.resolve().await;
        }
        *self.last_check() = json!({ "at": iso_now(), "received": received, "message": message });
        self.printer.event(format!("Kiểm tra máy in: {message}"), if received { "info" } else { "error" });
        self.snapshot()
    }
}
