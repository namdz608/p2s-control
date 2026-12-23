//! Prints every plate in the library in order, stopping at the first sign of doubt.
use crate::collate;
use crate::command::is_busy;
use crate::error::{AppError, Result};
use crate::library::Library;
use crate::print_request::automatic_print_input;
use serde_json::{json, Value};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

struct Item {
    id: String,
    name: String,
    plate: Value,
    request: Value,
    status: &'static str,
}

pub struct Queue {
    status: &'static str,
    items: Vec<Item>,
    index: usize,
    message: String,
    submitted: Option<Instant>,
}

impl Default for Queue {
    fn default() -> Self {
        Self { status: "idle", items: Vec::new(), index: 0, message: String::new(), submitted: None }
    }
}

impl Queue {
    fn active(&self) -> bool {
        matches!(self.status, "preparing" | "submitting" | "awaiting_start" | "printing")
    }

    fn snapshot(&self) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|item| {
                json!({
                    "id": item.id, "name": item.name, "plate": item.plate, "status": item.status,
                    "mapping": item.request["mapping"],
                })
            })
            .collect();
        json!({
            "status": self.status,
            "active": self.active(),
            "message": self.message,
            "current": self.index,
            "completed": self.items.iter().filter(|item| item.status == "completed").count(),
            "items": items,
        })
    }

    fn advance(&mut self, status: &'static str) {
        let position = format!("{}/{}", self.index + 1, self.items.len());
        let item = &mut self.items[self.index];
        let action = match status {
            "submitting" => format!("Đang gửi {position}"),
            "printing" => format!("Đang in {position}"),
            _ => "Chờ máy bắt đầu".into(),
        };
        self.message = format!("{action}: {} · Plate {}", item.name, item.plate);
        item.status = status;
        self.status = status;
    }
}

/// Lock order is always queue first, then printer.
impl Library {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn queue_snapshot(&self) -> Value {
        self.queue().snapshot()
    }

    fn fail_queue(&self, queue: &mut Queue, message: &str) {
        let index = queue.index;
        if let Some(item) = queue.items.get_mut(index) {
            item.status = "failed";
        }
        queue.status = "failed";
        queue.message = message.into();
        let mut inner = self.printer.lock();
        inner.queue_active = false;
        inner.event(format!("Hàng đợi đã dừng: {message}"), "error");
    }

    fn plan_queue(&self, timelapse: Option<&Value>) -> Result<Vec<Item>> {
        let state = {
            let inner = self.printer.lock();
            inner.assert_ready()?;
            inner.snapshot()
        };
        // Check readiness before material selection so the actual blocking reason is visible.
        if state["sdcard"] != true {
            return Err(AppError::conflict(
                "Máy in chưa nhận thẻ nhớ (sdcard=false hoặc chưa rõ). Lắp/kiểm tra thẻ nhớ rồi thử lại.",
            ));
        }
        let mut projects = self.list()?;
        if projects.is_empty() {
            return Err(AppError::bad("Chưa có tệp trong thư viện."));
        }
        let text = |value: &Value| value.as_str().unwrap_or("").to_string();
        projects.sort_by(|a, b| {
            collate::compare(&text(&a["name"]), &text(&b["name"]))
                .then_with(|| text(&a["id"]).cmp(&text(&b["id"])))
        });
        let mut items = Vec::new();
        for project in &projects {
            let mut plates = project["plates"].as_array().cloned().unwrap_or_default();
            plates.sort_by_key(|plate| plate["number"].as_u64());
            for plate in plates {
                items.push(Item {
                    id: text(&project["id"]),
                    name: text(&project["name"]),
                    request: automatic_print_input(project, &plate, &state, timelapse)?,
                    plate: plate["number"].clone(),
                    status: "pending",
                });
            }
        }
        match items.is_empty() {
            true => Err(AppError::bad("Không có plate để in.")),
            false => Ok(items),
        }
    }

    pub fn start_queue(self: &Arc<Self>, input: &Value) -> Result<Value> {
        let mut queue = self.queue();
        let token = {
            let mut inner = self.printer.lock();
            if inner.filament.active() {
                return Err(AppError::conflict("Đợi đổi filament kết thúc trước khi bắt đầu hàng đợi."));
            }
            if inner.maintenance.active() {
                return Err(AppError::conflict(
                    "Đợi hiệu chuẩn kết thúc và xác minh máy trước khi bắt đầu hàng đợi.",
                ));
            }
            if queue.active() {
                return Err(AppError::conflict("Hàng đợi đang chạy. Đợi hoàn tất hoặc hủy hàng đợi."));
            }
            if inner.job_pending || inner.config_pending {
                return Err(AppError::conflict("Đang gửi tác vụ hoặc đổi kết nối. Vui lòng đợi."));
            }
            if input["confirmed"] != true {
                return Err(AppError::bad("Cần xác nhận bắt đầu in tất cả tệp."));
            }
            inner.queue_active = true;
            inner.queue_token += 1;
            inner.queue_token
        };
        *queue = Queue::default();
        match self.plan_queue(input.get("timelapse")) {
            Ok(items) => queue.items = items,
            Err(error) => {
                self.fail_queue(&mut queue, &error.message);
                return Err(error);
            }
        }
        self.submit_next(&mut queue, token);
        Ok(queue.snapshot())
    }

    fn submit_next(self: &Arc<Self>, queue: &mut Queue, token: u64) {
        queue.advance("submitting");
        let item = &queue.items[queue.index];
        let (id, request) = (item.id.clone(), item.request.clone());
        let library = self.clone();
        tokio::spawn(async move {
            let result = library.start(&id, &request, Some(token)).await;
            let mut queue = library.queue();
            let current = {
                let inner = library.printer.lock();
                inner.queue_active && inner.queue_token == token
            };
            match result {
                // Cancelled meanwhile, so this run no longer owns the queue.
                _ if !current => {}
                Ok(()) => {
                    queue.submitted = Some(Instant::now());
                    queue.advance("awaiting_start");
                }
                Err(error) => library.fail_queue(&mut queue, &error.message),
            }
        });
    }

    /// Compares the queue with the printer's reports. Called every two seconds.
    pub fn tick_queue(self: &Arc<Self>) {
        let mut queue = self.queue();
        let waiting = queue.status == "awaiting_start";
        if !waiting && queue.status != "printing" {
            return;
        }
        if waiting && queue.submitted.is_none_or(|at| at.elapsed() > Duration::from_secs(90)) {
            let message = "Máy chưa xác nhận bắt đầu in. Kiểm tra máy trước khi tạo lại hàng đợi.";
            return self.fail_queue(&mut queue, message);
        }
        let (status, task, job_pending, token) = {
            let inner = self.printer.lock();
            if !inner.fresh() || inner.config_pending {
                return;
            }
            let task = inner.snapshot()["task"].as_str().unwrap_or("").to_string();
            (inner.status().to_string(), task, inner.job_pending, inner.queue_token)
        };
        let ours = task == queue.items[queue.index].name;
        if waiting {
            if is_busy(&status) && ours {
                queue.advance("printing");
            } else if !is_busy(&status) && !job_pending {
                self.fail_queue(
                    &mut queue,
                    "Máy chưa xác nhận đúng tệp đã gửi. Hàng đợi đã dừng để tránh gửi trùng.",
                );
            }
            return;
        }
        let failure = match status.as_str() {
            "FAILED" => "Máy in báo lỗi. Hàng đợi đã dừng; kiểm tra máy trước khi in lại.",
            _ if !ours => "Tác vụ trên máy đã thay đổi. Hàng đợi đã dừng.",
            "IDLE" => "Tác vụ đã kết thúc mà chưa xác nhận hoàn thành. Hàng đợi đã dừng.",
            "FINISH" => {
                let index = queue.index;
                queue.items[index].status = "completed";
                queue.index += 1;
                if queue.index < queue.items.len() {
                    return self.submit_next(&mut queue, token);
                }
                queue.status = "completed";
                queue.message = format!("Đã in xong {} plate trong hàng đợi.", queue.items.len());
                let mut inner = self.printer.lock();
                inner.queue_active = false;
                return inner.event(queue.message.clone(), "info");
            }
            _ => return,
        };
        self.fail_queue(&mut queue, failure);
    }

    pub fn cancel_queue(&self) -> Value {
        let mut queue = self.queue();
        if queue.active() {
            queue.status = "cancelled";
            for item in queue.items.iter_mut().filter(|item| item.status != "completed") {
                item.status = "cancelled";
            }
            queue.message =
                "Đã hủy các lượt còn lại. Tệp đã bắt đầu in vẫn tiếp tục; dùng Dừng in để dừng máy.".into();
            let mut inner = self.printer.lock();
            inner.queue_active = false;
            inner.event("Đã hủy hàng đợi in.", "info");
        }
        queue.snapshot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::Printer;
    use crate::storage::Storage;

    async fn library() -> Arc<Library> {
        let (printer, _) = Printer::recording();
        let directory = printer.config.directory.clone();
        let storage = Arc::new(Storage::new(printer.clone(), 1));
        printer.receive(&json!({ "print": { "gcode_state": "IDLE", "sdcard": true } })).await;
        Library::open(&directory, printer, storage).unwrap()
    }

    fn submitted(library: &Library, names: &[&str]) {
        let mut queue = library.queue();
        *queue = Queue::default();
        for name in names {
            let (id, name) = (String::new(), name.to_string());
            queue.items.push(Item { id, name, plate: json!(1), request: json!({}), status: "pending" });
        }
        queue.submitted = Some(Instant::now());
        queue.advance("awaiting_start");
        library.printer.lock().queue_active = true;
    }

    async fn report(library: &Arc<Library>, status: &str, task: &str) -> String {
        let report = json!({ "print": { "gcode_state": status, "subtask_name": task } });
        library.printer.receive(&report).await;
        library.tick_queue();
        library.queue_snapshot()["status"].as_str().unwrap().into()
    }

    #[tokio::test]
    async fn completes_only_the_task_it_sent() {
        let library = library().await;
        submitted(&library, &["a"]);
        assert_eq!(report(&library, "RUNNING", "other").await, "awaiting_start");
        assert_eq!(report(&library, "RUNNING", "a").await, "printing");
        assert_eq!(report(&library, "FINISH", "a").await, "completed");
        assert!(!library.printer.lock().queue_active);
        for (status, task) in [("FAILED", "a"), ("RUNNING", "other"), ("IDLE", "a")] {
            submitted(&library, &["a", "b"]);
            assert_eq!(report(&library, "RUNNING", "a").await, "printing");
            assert_eq!(report(&library, status, task).await, "failed", "{status} {task}");
        }
        submitted(&library, &["a"]);
        assert_eq!(report(&library, "IDLE", "a").await, "failed", "never resend an unconfirmed job");
    }

    #[tokio::test]
    async fn needs_confirmation_a_card_and_files_and_can_be_cancelled() {
        let library = library().await;
        assert_eq!(library.start_queue(&json!({})).unwrap_err().status, 400);
        let go = json!({ "confirmed": true });
        assert!(library.start_queue(&go).unwrap_err().message.contains("Chưa có tệp"));
        library.printer.receive(&json!({ "print": { "sdcard": false } })).await;
        assert!(library.start_queue(&go).unwrap_err().message.contains("thẻ nhớ"));
        assert!(!library.printer.lock().queue_active);
        submitted(&library, &["a", "b"]);
        assert_eq!(library.start_queue(&go).unwrap_err().status, 409);
        assert_eq!(library.cancel_queue()["status"], "cancelled");
        assert!(!library.printer.lock().queue_active);
    }
}
