//! Records camera frames at an interval and turns them into a video with FFmpeg.
//!
//! State sits behind one short-lived lock. `capturing` is held while a frame is being taken, so
//! stopping can wait for that frame before the video is made.
use crate::camera::Camera;
use crate::command::is_busy;
use crate::error::{AppError, Result};
use crate::files::{atomic_write, private_directory, random};
use crate::library::Library;
use crate::printer::{iso_now, Printer};
use crate::printer_state::js_number;
use crate::session::now_ms;
use serde_json::{json, Value};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const MAX_FRAMES: u64 = 10_000;
const MAX_CLIP_BYTES: u64 = 1 << 30;
const MAX_STORAGE_BYTES: u64 = 5 << 30;
const MAX_DURATION_MS: i64 = 24 * 3_600_000;
const MAX_CLIPS: usize = 100;
const MIN_FREE_BYTES: u64 = 128 << 20;

struct State {
    settings: Value,
    /// Newest first, in the format of the Node server's index.json.
    clips: Vec<Value>,
    active: Option<String>,
    starting: bool,
    /// The print the user stopped recording, so automatic mode does not start it again.
    suppressed: Option<String>,
    auto_error: String,
    render: Option<JoinHandle<()>>,
}

pub struct Timelapse {
    directory: PathBuf,
    camera: Arc<Camera>,
    printer: Arc<Printer>,
    library: Arc<Library>,
    state: Mutex<State>,
    capturing: AsyncMutex<()>,
    closing: watch::Sender<bool>,
}

fn count(clip: &Value, key: &str) -> u64 {
    clip[key].as_u64().unwrap_or(0)
}

fn public(clip: &Value) -> Value {
    let mut clip = clip.clone();
    let duration = count(&clip, "frames") as f64 / clip["fps"].as_f64().unwrap_or(1.0);
    clip["duration"] = js_number(Some(duration));
    if let Some(fields) = clip.as_object_mut() {
        fields.shift_remove("jobKey");
    }
    clip
}

fn timing(input: &Value) -> Result<(u64, u64)> {
    let within = |key: &str, low, high| input[key].as_u64().filter(|n| (low..=high).contains(n));
    let interval = within("interval", 2, 300)
        .ok_or_else(|| AppError::bad("Khoảng chụp phải là số nguyên từ 2 đến 300 giây."))?;
    let fps = within("fps", 1, 60)
        .ok_or_else(|| AppError::bad("Tốc độ video phải là số nguyên từ 1 đến 60 fps."))?;
    Ok((interval, fps))
}

fn unsaved(_: io::Error) -> AppError {
    AppError::new("Không ghi được dữ liệu timelapse trên server.", 500)
}

fn stopping() -> AppError {
    AppError::conflict("Server đang dừng.")
}

impl State {
    fn find(&mut self, id: &str) -> Result<&mut Value> {
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Err(AppError::bad("Mã video không hợp lệ."));
        }
        let clip = self.clips.iter_mut().find(|clip| clip["id"] == id);
        clip.ok_or_else(|| AppError::new("Không tìm thấy video timelapse.", 404))
    }

    fn busy(&self) -> bool {
        self.starting || self.active.is_some()
    }

    fn used_bytes(&self) -> u64 {
        self.clips.iter().map(|clip| count(clip, "frameBytes") + count(clip, "size")).sum()
    }

    fn auto(&self) -> bool {
        self.settings["auto"] == true
    }

    fn end(&mut self, id: &str, status: &str, message: &str) {
        if let Ok(clip) = self.find(id) {
            clip["status"] = json!(status);
            clip["message"] = json!(message);
        }
        self.active = None;
    }
}

async fn encoder_available() -> bool {
    let mut command = Command::new("ffmpeg");
    command.args(["-hide_banner", "-h", "encoder=libx264"]).kill_on_drop(true);
    match timeout(Duration::from_secs(5), command.output()).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).contains("Encoder libx264"),
        _ => false,
    }
}

async fn encode(frames: &Path, output: &Path, fps: u64, mut closing: watch::Receiver<bool>) -> Result<()> {
    let mut command = Command::new("ffmpeg");
    command
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-framerate", &fps.to_string()])
        .args(["-start_number", "1", "-i"])
        .arg(frames.join("frame-%08d.jpg"))
        .args(["-an", "-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2", "-c:v", "libx264", "-preset", "veryfast"])
        .args(["-crf", "23", "-pix_fmt", "yuv420p", "-threads", "2", "-movflags", "+faststart"])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|_| AppError::new("Không chạy được FFmpeg. Kiểm tra cài đặt trên server.", 503))?;
    let finished = tokio::select! {
        status = child.wait() => status.is_ok_and(|status| status.success()),
        () = sleep(Duration::from_secs(300)) => false,
        _ = closing.wait_for(|closing| *closing) => false,
    };
    if !finished {
        let _ = child.kill().await;
        return Err(AppError::new("Không ghép được video timelapse. Ảnh được giữ lại để thử ghép lại.", 502));
    }
    Ok(())
}

impl Timelapse {
    pub fn open(directory: &Path, camera: Arc<Camera>, library: Arc<Library>) -> io::Result<Arc<Self>> {
        let directory = directory.join("timelapses");
        private_directory(&directory)?;
        let mut state = State {
            settings: json!({ "auto": false, "interval": 10, "fps": 24 }),
            clips: Vec::new(),
            active: None,
            starting: false,
            suppressed: None,
            auto_error: String::new(),
            render: None,
        };
        match fs::read(directory.join("index.json")) {
            Ok(saved) => {
                let invalid =
                    || io::Error::other("Không đọc được thư viện timelapse. Kiểm tra dữ liệu đã lưu.");
                let mut saved: Value = serde_json::from_slice(&saved).map_err(|_| invalid())?;
                if !saved["clips"].is_array() || !saved["settings"].is_object() {
                    return Err(invalid());
                }
                state.settings = saved["settings"].take();
                state.clips = saved["clips"].as_array_mut().map(std::mem::take).unwrap_or_default();
                for index in 0..state.clips.len() {
                    let id = state.clips[index]["id"].as_str().unwrap_or("").to_string();
                    let clip = state.find(&id).map_err(|_| invalid())?;
                    if matches!(clip["status"].as_str(), Some("recording" | "stopping" | "rendering")) {
                        clip["status"] = json!("interrupted");
                        clip["message"] =
                            json!("Server đã dừng. Ảnh đã chụp được giữ lại; bấm Ghép lại để tạo video.");
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let timelapse = Self {
            directory,
            camera,
            printer: library.printer.clone(),
            library,
            state: Mutex::new(state),
            capturing: AsyncMutex::default(),
            closing: watch::channel(false).0,
        };
        timelapse.save(&timelapse.lock()).map_err(|error| io::Error::other(error.message))?;
        Ok(Arc::new(timelapse))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save(&self, state: &State) -> Result<()> {
        let saved = json!({ "settings": state.settings, "clips": state.clips });
        atomic_write(&self.directory.join("index.json"), saved.to_string().as_bytes()).map_err(unsaved)
    }

    fn is_closing(&self) -> bool {
        *self.closing.borrow()
    }

    /// Only call with an id that `State::find` accepted.
    fn frames(&self, id: &str) -> PathBuf {
        self.directory.join(id).join("frames")
    }

    fn file(&self, id: &str) -> PathBuf {
        self.directory.join(id).join("video.mp4")
    }

    pub fn busy(&self) -> bool {
        self.lock().busy()
    }

    pub fn snapshot(&self) -> Value {
        let mut state = self.lock();
        let active = state.active.clone().and_then(|id| state.find(&id).ok().map(|clip| public(clip)));
        json!({
            "settings": state.settings,
            "busy": state.busy(),
            "active": active,
            "clips": state.clips.iter().map(public).collect::<Vec<_>>(),
            "limits": {
                "maxFrames": MAX_FRAMES,
                "maxClipBytes": MAX_CLIP_BYTES,
                "maxStorageBytes": MAX_STORAGE_BYTES,
                "maxDurationMs": MAX_DURATION_MS,
                "maxClips": MAX_CLIPS,
                "minFreeBytes": MIN_FREE_BYTES,
            },
            "usedBytes": state.used_bytes(),
            "autoError": state.auto_error,
        })
    }

    fn check_space(&self, extra: u64) -> Result<()> {
        if self.lock().used_bytes() + extra > MAX_STORAGE_BYTES {
            return Err(AppError::conflict(
                "Thư viện timelapse đã đạt giới hạn dung lượng. Tải và xóa video cũ trước khi ghi tiếp.",
            ));
        }
        let disk = rustix::fs::statvfs(&self.directory).map_err(|error| unsaved(error.into()))?;
        if disk.f_bavail.saturating_mul(disk.f_frsize) < MIN_FREE_BYTES + extra {
            return Err(AppError::conflict("Server không còn đủ dung lượng trống để ghi timelapse."));
        }
        Ok(())
    }

    pub async fn update_settings(self: &Arc<Self>, input: &Value) -> Result<Value> {
        let (interval, fps) = timing(input)?;
        let auto =
            input["auto"].as_bool().ok_or_else(|| AppError::bad("Chọn bật hoặc tắt tự ghi timelapse."))?;
        let recording = {
            let mut state = self.lock();
            state.settings = json!({ "auto": auto, "interval": interval, "fps": fps });
            state.auto_error.clear();
            state.suppressed = None;
            self.save(&state)?;
            let active = state.active.clone().filter(|_| !auto);
            active.filter(|id| state.find(id).is_ok_and(|clip| clip["mode"] == "auto"))
        };
        if let Some(id) = recording {
            self.stop(&id, "Đã tắt tự ghi timelapse.", true).await?;
        }
        Ok(self.snapshot())
    }

    pub async fn start(self: &Arc<Self>, input: &Value, job: Option<&str>) -> Result<Value> {
        let (interval, fps) = timing(input)?;
        if self.printer.lock().config_pending {
            return Err(AppError::conflict("Đang đổi cấu hình máy in. Đợi kết nối ổn định trước khi ghi."));
        }
        {
            let mut state = self.lock();
            if state.busy() || self.is_closing() {
                return Err(AppError::conflict(
                    "Đang ghi hoặc ghép video hiện tại. Đợi hoàn tất trước khi ghi tiếp.",
                ));
            }
            if state.clips.len() >= MAX_CLIPS {
                return Err(AppError::conflict(
                    "Thư viện đã đủ 100 bản ghi. Xóa video cũ trước khi ghi tiếp.",
                ));
            }
            state.starting = true;
        }
        let name: String = input["name"].as_str().unwrap_or("").chars().filter(|c| *c >= ' ').collect();
        let name: String = name.trim().chars().take(100).collect();
        let result = self.begin(name, interval, fps, job).await;
        self.lock().starting = false;
        result
    }

    async fn begin(
        self: &Arc<Self>,
        name: String,
        interval: u64,
        fps: u64,
        job: Option<&str>,
    ) -> Result<Value> {
        if !encoder_available().await {
            return Err(AppError::new(
                "Server chưa có FFmpeg với libx264. Cập nhật image Docker hoặc cài FFmpeg trước khi ghi.",
                503,
            ));
        }
        self.check_space(0)?;
        let id = hex::encode(random::<16>().map_err(unsaved)?);
        let name = match name.is_empty() {
            false => name,
            true => format!("Timelapse {}", jiff::Zoned::now().strftime("%H:%M:%S %-d/%-m/%Y")),
        };
        let current = job.is_none_or(|job| self.print_key().as_deref() == Some(job));
        {
            let mut state = self.lock();
            if self.is_closing() {
                return Err(stopping());
            }
            if !current || (job.is_some() && !state.auto()) {
                return Err(AppError::conflict("Tự ghi đã tắt hoặc tác vụ in đã thay đổi."));
            }
            private_directory(&self.frames(&id)).map_err(unsaved)?;
            let clip = json!({
                "interval": interval, "fps": fps, "mode": if job.is_some() { "auto" } else { "manual" },
                "jobKey": job, "name": name, "id": id, "frames": 0, "frameBytes": 0, "size": 0,
                "missedFrames": 0, "status": "recording", "startedAt": iso_now(),
                "message": "Đang chụp timelapse.",
            });
            state.clips.insert(0, clip);
            state.active = Some(id.clone());
            self.save(&state)?;
        }
        // The first frame proves that the camera works before the user walks away.
        match self.capture(&id).await {
            Err(error) => {
                let mut state = self.lock();
                state.end(&id, if self.is_closing() { "interrupted" } else { "failed" }, &error.message);
                let _ = self.save(&state);
                return Err(error);
            }
            Ok(Some(reason)) => {
                self.stop(&id, &reason, true).await?;
            }
            Ok(None) => {
                tokio::spawn(self.clone().record(id.clone(), Duration::from_secs(interval)));
            }
        }
        self.printer.event("Đã bắt đầu ghi timelapse trên server.", "info");
        self.lock().find(&id).map(|clip| public(clip))
    }

    async fn record(self: Arc<Self>, id: String, interval: Duration) {
        let mut closing = self.closing.subscribe();
        loop {
            tokio::select! {
                () = sleep(interval) => {}
                _ = closing.wait_for(|closing| *closing) => return,
            }
            if self.lock().active.as_deref() != Some(&id) {
                return;
            }
            if let Ok(Some(reason)) = self.capture(&id).await {
                let _ = self.stop(&id, &reason, true).await;
                return;
            }
        }
    }

    /// Takes one frame. Returns a reason when recording has to end.
    async fn capture(&self, id: &str) -> Result<Option<String>> {
        let _capturing = self.capturing.lock().await;
        {
            let mut state = self.lock();
            let clip = state.find(id)?;
            if clip["status"] != "recording" {
                return Ok(None);
            }
            let started = clip["startedAt"].as_str().and_then(|at| at.parse::<jiff::Timestamp>().ok());
            let elapsed = started.map_or(0, |at| now_ms() - at.as_millisecond());
            let full = count(clip, "frames") >= MAX_FRAMES || count(clip, "frameBytes") >= MAX_CLIP_BYTES;
            if full || elapsed >= MAX_DURATION_MS {
                return Ok(Some("Đã dừng ghi khi đạt giới hạn ảnh, dung lượng hoặc 24 giờ.".into()));
            }
        }
        let mut closing = self.closing.subscribe();
        let frame = tokio::select! {
            frame = self.take_frame(id) => frame,
            _ = closing.wait_for(|closing| *closing) => return Err(stopping()),
        };
        let mut state = self.lock();
        let clip = state.find(id)?;
        let outcome = match frame {
            Ok(None) => return Ok(Some("Đã đạt giới hạn dung lượng bản ghi.".into())),
            Ok(Some(size)) => {
                clip["frames"] = json!(count(clip, "frames") + 1);
                clip["frameBytes"] = json!(count(clip, "frameBytes") + size);
                clip["lastFrameAt"] = json!(iso_now());
                clip["lastError"] = json!("");
                clip["consecutiveFailures"] = json!(0);
                Ok(None)
            }
            Err(error) => {
                let failures = count(clip, "consecutiveFailures") + 1;
                clip["missedFrames"] = json!(count(clip, "missedFrames") + 1);
                clip["lastError"] = json!(error.message);
                clip["consecutiveFailures"] = json!(failures);
                let ends = failures >= 5 || error.status == 409;
                match count(clip, "frames") {
                    0 => Err(error),
                    _ => Ok(ends.then(|| format!("Đã dừng ghi: {}", error.message))),
                }
            }
        };
        let _ = self.save(&state);
        outcome
    }

    /// Stores the next frame and returns its size, or None when the clip has no room for it.
    async fn take_frame(&self, id: &str) -> Result<Option<u64>> {
        self.check_space(0)?;
        let frame = self.camera.capture().await?;
        let size = frame.len() as u64;
        let (number, stored) = {
            let mut state = self.lock();
            let clip = state.find(id)?;
            (count(clip, "frames") + 1, count(clip, "frameBytes"))
        };
        if stored + size > MAX_CLIP_BYTES {
            return Ok(None);
        }
        self.check_space(size)?;
        atomic_write(&self.frames(id).join(format!("frame-{number:08}.jpg")), &frame).map_err(unsaved)?;
        Ok(Some(size))
    }

    /// Ends the recording and starts making the video.
    pub async fn stop(self: &Arc<Self>, id: &str, reason: &str, suppress: bool) -> Result<Value> {
        let key = self.print_key();
        let already_stopping = {
            let mut state = self.lock();
            let active = state.active.as_deref() == Some(id);
            let clip = state.find(id)?;
            let status = clip["status"].as_str().unwrap_or("").to_string();
            match status.as_str() {
                "rendering" => return Ok(public(clip)),
                "stopping" => true,
                "recording" if active => {
                    clip["status"] = json!("stopping");
                    if suppress {
                        state.suppressed = key;
                    }
                    false
                }
                _ => return Err(AppError::conflict("Bản ghi này không đang ghi hình.")),
            }
        };
        let _capturing = self.capturing.lock().await;
        let mut state = self.lock();
        let clip = state.find(id)?;
        if !already_stopping {
            clip["endedAt"] = json!(iso_now());
            clip["message"] = json!(reason);
            self.begin_render(&mut state, id)?;
        }
        state.find(id).map(|clip| public(clip))
    }

    pub async fn render(self: &Arc<Self>, id: &str) -> Result<Value> {
        {
            let mut state = self.lock();
            if state.busy() || self.is_closing() {
                return Err(AppError::conflict("Đang ghi hoặc ghép video khác."));
            }
            let clip = state.find(id)?;
            if !matches!(clip["status"].as_str(), Some("interrupted" | "failed")) {
                return Err(AppError::conflict("Bản ghi này không cần ghép lại."));
            }
            state.starting = true;
        }
        let available = encoder_available().await;
        let mut state = self.lock();
        state.starting = false;
        if !available {
            return Err(AppError::new("Không tìm thấy FFmpeg với libx264.", 503));
        }
        if self.is_closing() {
            return Err(stopping());
        }
        state.find(id)?;
        state.active = Some(id.into());
        self.begin_render(&mut state, id)?;
        state.find(id).map(|clip| public(clip))
    }

    fn begin_render(self: &Arc<Self>, state: &mut State, id: &str) -> Result<()> {
        if count(state.find(id)?, "frames") < 2 {
            state.end(id, "failed", "Cần ít nhất 2 ảnh để ghép video. Bản ghi chưa đủ ảnh.");
        } else if self.is_closing() {
            state.end(id, "interrupted", "Server đã dừng trước khi ghép video.");
        } else {
            state.find(id)?["status"] = json!("rendering");
            state.render = Some(tokio::spawn(self.clone().encode_clip(id.into())));
        }
        self.save(state)
    }

    async fn encode_clip(self: Arc<Self>, id: String) {
        let temporary = self.directory.join(&id).join("video.pending.mp4");
        let result = self.make_video(&id, &temporary).await;
        let mut state = self.lock();
        match result {
            Ok(()) => {
                state.active = None;
                let _ = self.save(&state);
                drop(state);
                self.printer.event("Video timelapse đã sẵn sàng để xem và tải xuống.", "info");
            }
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                if self.is_closing() {
                    let message = "Server đã dừng khi ghép. Bấm Ghép lại để tạo video từ ảnh đã lưu.";
                    state.end(&id, "interrupted", message);
                } else {
                    state.end(&id, "failed", &error.message);
                }
                let _ = self.save(&state);
            }
        }
    }

    async fn make_video(&self, id: &str, temporary: &Path) -> Result<()> {
        let (fps, stored) = {
            let mut state = self.lock();
            let clip = state.find(id)?;
            (count(clip, "fps"), count(clip, "frameBytes"))
        };
        self.check_space(stored)?;
        encode(&self.frames(id), temporary, fps, self.closing.subscribe()).await?;
        let size = fs::metadata(temporary).map_or(0, |file| file.len());
        if size == 0 {
            return Err(AppError::new("FFmpeg chưa tạo được video.", 502));
        }
        {
            let mut state = self.lock();
            if state.used_bytes() + size > MAX_STORAGE_BYTES {
                return Err(AppError::conflict(
                    "Video vượt dung lượng còn lại của thư viện. Xóa video cũ rồi bấm Ghép lại.",
                ));
            }
            fs::rename(temporary, self.file(id)).map_err(unsaved)?;
            let clip = state.find(id)?;
            clip["status"] = json!("ready");
            clip["size"] = json!(size);
            // Save before deleting the frames, so a crash cannot lose both.
            self.save(&state)?;
        }
        if tokio::fs::remove_dir_all(self.frames(id)).await.is_ok() {
            self.lock().find(id)?["frameBytes"] = json!(0);
        }
        Ok(())
    }

    pub fn video(&self, id: &str) -> Result<PathBuf> {
        if self.lock().find(id)?["status"] != "ready" {
            return Err(AppError::conflict("Video chưa sẵn sàng. Đợi ghép xong hoặc bấm Ghép lại."));
        }
        let file = self.file(id);
        match file.is_file() {
            true => Ok(file),
            false => Err(AppError::new("Không tìm thấy tệp video trên server.", 404)),
        }
    }

    pub fn remove(&self, id: &str) -> Result<()> {
        let mut state = self.lock();
        if state.active.as_deref() == Some(id) {
            return Err(AppError::conflict("Dừng ghi và đợi ghép xong trước khi xóa."));
        }
        state.find(id)?;
        match fs::remove_dir_all(self.directory.join(id)) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(unsaved(error)),
            _ => {}
        }
        state.clips.retain(|clip| clip["id"] != id);
        self.save(&state)
    }

    /// Identifies the running print, or None when the printer is not printing a user's file.
    fn print_key(&self) -> Option<String> {
        let queue = self.library.queue_snapshot();
        let inner = self.printer.lock();
        let snapshot = inner.snapshot();
        let task = snapshot["task"].as_str().filter(|task| !task.is_empty())?;
        let file = inner.raw["print"]["gcode_file"].as_str().unwrap_or("");
        if !inner.fresh()
            || !is_busy(inner.status())
            || inner.maintenance.active()
            || file.contains("auto_cali_for_user")
        {
            return None;
        }
        Some(match queue["active"] == true {
            true => format!("queue:{}:{task}", queue["current"]),
            false => task.into(),
        })
    }

    /// Follows the printer in automatic mode. Called every two seconds.
    pub async fn tick(self: &Arc<Self>) {
        let snapshot = self.printer.snapshot();
        if self.is_closing() || snapshot["fresh"] != true {
            return;
        }
        let key = self.print_key();
        let ended = {
            let mut state = self.lock();
            if key.is_none() {
                state.suppressed = None;
            }
            let auto = state.auto();
            state.active.clone().filter(|id| {
                state.find(id).is_ok_and(|clip| {
                    let same = key.is_some() && clip["jobKey"].as_str() == key.as_deref();
                    clip["mode"] == "auto" && clip["status"] == "recording" && (!auto || !same)
                })
            })
        };
        if let Some(id) = ended {
            let reason = match snapshot["status"] == "FAILED" {
                true => "Bản in có lỗi; đã kết thúc ghi.",
                false => "Bản in đã kết thúc hoặc chuyển tác vụ.",
            };
            let _ = self.stop(&id, reason, false).await;
        }
        let Some(key) = key else {
            return;
        };
        let input = {
            let state = self.lock();
            if !state.auto() || state.busy() || state.suppressed.as_ref() == Some(&key) {
                return;
            }
            let mut input = state.settings.clone();
            input["name"] = snapshot["task"].clone();
            input
        };
        let result = self.start(&input, Some(&key)).await;
        let mut state = self.lock();
        match result {
            Ok(_) => state.auto_error.clear(),
            Err(error) if state.auto() && !self.is_closing() => {
                state.suppressed = Some(key);
                state.auto_error = format!(
                    "Không tự ghi được bản in này: {} Khắc phục camera rồi bấm Bắt đầu ghi thủ công.",
                    error.message
                );
            }
            Err(_) => {}
        }
    }

    /// Stops recording and rendering but keeps the frames for a later render.
    pub async fn close(&self) {
        self.closing.send_replace(true);
        drop(self.capturing.lock().await);
        let render = self.lock().render.take();
        if let Some(render) = render {
            let _ = render.await;
        }
        let mut state = self.lock();
        if let Some(id) = state.active.clone() {
            let message = "Server đã dừng. Bấm Ghép lại để tạo video từ ảnh đã lưu.";
            state.end(&id, "interrupted", message);
            let _ = self.save(&state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;
    use reqwest::Client;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// A camera service that always answers with this image.
    async fn fake_go2rtc(image: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let _ = socket.read(&mut request).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    image.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(&image).await;
            }
        });
        address
    }

    async fn jpeg() -> Vec<u8> {
        let mut command = Command::new("ffmpeg");
        command.args(["-loglevel", "error", "-f", "lavfi", "-i", "testsrc=size=65x49", "-frames:v", "1"]);
        let output = command.args(["-f", "mjpeg", "-"]).output().await.expect("ffmpeg is installed");
        output.stdout
    }

    async fn rig(image: Vec<u8>) -> (Arc<Timelapse>, Arc<Library>, Arc<Camera>) {
        crate::tls::install_provider();
        let (printer, _) = Printer::recording();
        let directory = printer.config.directory.clone();
        let input = json!({ "host": "192.168.1.20", "serial": "TEST123456", "accessCode": "test1234" });
        printer.config.save(&input).unwrap();
        let storage = Arc::new(Storage::new(printer.clone(), 1));
        let library = Library::open(&directory, printer.clone(), storage).unwrap();
        let base = fake_go2rtc(image).await;
        let camera = Camera::new(printer.config.clone(), directory.join("camera"), base, Client::new());
        let camera = Arc::new(camera);
        (Timelapse::open(&directory, camera.clone(), library.clone()).unwrap(), library, camera)
    }

    async fn status(timelapse: &Arc<Timelapse>, wanted: &str) -> Value {
        for _ in 0..200 {
            let clip = timelapse.snapshot()["clips"][0].clone();
            if clip["status"] == wanted {
                return clip;
            }
            sleep(Duration::from_millis(50)).await;
        }
        panic!("never became {wanted}: {}", timelapse.snapshot());
    }

    #[tokio::test]
    #[ignore = "needs ffmpeg"]
    async fn records_renders_and_recovers_after_a_restart() {
        let (timelapse, library, camera) = rig(jpeg().await).await;
        let input = json!({ "interval": 2, "fps": 24, "name": " a\nb " });
        let clip = timelapse.start(&input, None).await.unwrap();
        assert_eq!((&clip["name"], &clip["frames"]), (&json!("ab"), &json!(1)));
        assert_eq!(timelapse.start(&input, None).await.unwrap_err().status, 409);
        let id = clip["id"].as_str().unwrap().to_string();
        assert_eq!(timelapse.remove(&id).unwrap_err().status, 409);
        sleep(Duration::from_millis(2500)).await;
        timelapse.close().await;
        assert_eq!(timelapse.snapshot()["clips"][0]["status"], "interrupted");

        let directory = library.printer.config.directory.clone();
        let restarted = Timelapse::open(&directory, camera, library).unwrap();
        assert_eq!(restarted.render(&id).await.unwrap()["status"], "rendering");
        let ready = status(&restarted, "ready").await;
        assert!(count(&ready, "size") > 0 && ready.get("jobKey").is_none());
        assert_eq!((&ready["frames"], &ready["duration"]), (&json!(2), &json!(2.0 / 24.0)));
        assert!(fs::read(restarted.video(&id).unwrap()).unwrap()[4..].starts_with(b"ftyp"));
        assert!(!restarted.frames(&id).exists());
        restarted.remove(&id).unwrap();
        assert_eq!(restarted.video(&id).unwrap_err().status, 404);
    }

    #[tokio::test]
    #[ignore = "needs ffmpeg"]
    async fn automatic_mode_follows_the_print_and_reports_a_bad_camera() {
        let (timelapse, library, _) = rig(jpeg().await).await;
        let settings = json!({ "auto": true, "interval": 2, "fps": 5 });
        timelapse.update_settings(&settings).await.unwrap();
        let report =
            |status: &str, task: &str| json!({ "print": { "gcode_state": status, "subtask_name": task } });
        library.printer.receive(&report("RUNNING", "hộp")).await;
        timelapse.tick().await;
        let clip = timelapse.snapshot()["active"].clone();
        assert_eq!((&clip["name"], &clip["mode"]), (&json!("hộp"), &json!("auto")));
        // A manual stop must not be undone by the next tick.
        timelapse.stop(clip["id"].as_str().unwrap(), "x", true).await.unwrap();
        timelapse.tick().await;
        assert_eq!(timelapse.snapshot()["clips"].as_array().unwrap().len(), 1);
        library.printer.receive(&report("FINISH", "hộp")).await;
        timelapse.tick().await;
        library.printer.receive(&report("RUNNING", "hộp")).await;
        timelapse.tick().await;
        sleep(Duration::from_millis(2500)).await;
        library.printer.receive(&report("FINISH", "hộp")).await;
        timelapse.tick().await;
        status(&timelapse, "ready").await;

        let (broken, library, _) = rig(b"not a jpeg".to_vec()).await;
        broken.update_settings(&settings).await.unwrap();
        library.printer.receive(&report("RUNNING", "hộp")).await;
        broken.tick().await;
        let snapshot = broken.snapshot();
        assert_eq!(snapshot["clips"][0]["status"], "failed");
        assert!(snapshot["autoError"].as_str().unwrap().contains("Ảnh camera bị thiếu"));
        broken.tick().await;
        assert_eq!(broken.snapshot()["clips"].as_array().unwrap().len(), 1, "no retry loop");
    }
}
