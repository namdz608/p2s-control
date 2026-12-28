//! Uploaded projects, their folders and the act of sending one to the printer.
use crate::command::whole;
use crate::error::{AppError, Result};
use crate::files::{atomic_write, private_directory, random};
use crate::print_request::build_print_request;
use crate::printer::{iso_now, Printer};
use crate::queue::Queue;
use crate::storage::Storage;
use crate::{archive, collate, model_preview, prime_line};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use unicode_normalization::UnicodeNormalization;

const CACHE_BYTES: usize = 32 << 20;

/// Compressed 3D previews, least recently used first.
type PreviewCache = Vec<((String, Option<u32>), Arc<Vec<u8>>)>;

pub struct Library {
    projects: PathBuf,
    folders: PathBuf,
    pub uploads: PathBuf,
    pub printer: Arc<Printer>,
    pub storage: Arc<Storage>,
    pub(crate) queue: Mutex<Queue>,
    /// Serializes changes to project and folder records.
    writing: AsyncMutex<()>,
    /// Builds one 3D preview at a time because a dense model needs a lot of memory.
    previewing: AsyncMutex<()>,
    cache: Mutex<PreviewCache>,
}

fn is_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn broken() -> AppError {
    AppError::new("Không thực hiện được yêu cầu. Kiểm tra kết nối và thử lại.", 500)
}

fn new_id() -> Result<String> {
    random::<16>().map(hex::encode).map_err(|_| broken())
}

fn read_records(directory: &Path) -> Result<Vec<Value>> {
    let mut records = Vec::new();
    for item in fs::read_dir(directory).map_err(|_| broken())? {
        let path = item.map_err(|_| broken())?.path();
        let id = path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_suffix(".json"));
        if !id.is_some_and(is_id) {
            continue;
        }
        match fs::read(&path) {
            Ok(data) => records.push(serde_json::from_slice(&data).map_err(|_| broken())?),
            // Deleted by another request since the directory was read.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(broken()),
        }
    }
    Ok(records)
}

fn read_record(directory: &Path, id: &str, missing: &str) -> Result<Value> {
    if !is_id(id) {
        return Err(AppError::new(missing, 404));
    }
    match fs::read(directory.join(format!("{id}.json"))) {
        Ok(data) => serde_json::from_slice(&data).map_err(|_| broken()),
        Err(error) if error.kind() == ErrorKind::NotFound => Err(AppError::new(missing, 404)),
        Err(_) => Err(broken()),
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|_| Err(broken()))
}

fn find_plate(project: &Value, number: i64) -> Option<&Value> {
    project["plates"].as_array()?.iter().find(|plate| whole(&plate["number"]) == Some(number))
}

fn plate_number(project: &Value, plate: &str) -> Result<u32> {
    let number = plate.parse::<u32>().ok().filter(|n| n.to_string() == plate);
    number
        .filter(|n| find_plate(project, i64::from(*n)).is_some())
        .ok_or_else(|| AppError::new("Plate không có trong tệp in.", 404))
}

/// The name shown in the library, without folders or the .gcode.3mf extension.
fn display_name(original: &str) -> String {
    let name = original.rsplit(['/', '\\']).next().unwrap_or("");
    let end = name.len().saturating_sub(".gcode.3mf".len());
    let sliced = name.get(end..).is_some_and(|suffix| suffix.eq_ignore_ascii_case(".gcode.3mf"));
    let stem = if sliced { &name[..end] } else { name };
    stem.chars().filter(|c| *c >= ' ').take(120).collect()
}

impl Library {
    pub fn open(directory: &Path, printer: Arc<Printer>, storage: Arc<Storage>) -> io::Result<Arc<Self>> {
        let [projects, folders, uploads] =
            ["projects", "project-folders", "uploads"].map(|name| directory.join(name));
        for path in [&projects, &folders, &uploads] {
            private_directory(path)?;
        }
        // A restart may leave incomplete upload files behind.
        for item in fs::read_dir(&uploads)? {
            fs::remove_file(item?.path())?;
        }
        Ok(Arc::new(Self {
            projects,
            folders,
            uploads,
            printer,
            storage,
            queue: Mutex::default(),
            writing: AsyncMutex::default(),
            previewing: AsyncMutex::default(),
            cache: Mutex::default(),
        }))
    }

    pub fn list(&self) -> Result<Vec<Value>> {
        let mut projects = read_records(&self.projects)?;
        projects.sort_by(|a, b| b["addedAt"].as_str().cmp(&a["addedAt"].as_str()));
        Ok(projects)
    }

    pub fn get(&self, id: &str) -> Result<Value> {
        read_record(&self.projects, id, "Không tìm thấy tệp.")
    }

    /// Only call with an id that `get` accepted.
    fn file(&self, id: &str) -> PathBuf {
        self.projects.join(format!("{id}.gcode.3mf"))
    }

    fn save(&self, id: &str, project: &Value) -> Result<()> {
        let path = self.projects.join(format!("{id}.json"));
        atomic_write(&path, project.to_string().as_bytes()).map_err(|_| broken())
    }

    pub fn list_folders(&self) -> Result<Vec<Value>> {
        let mut folders = read_records(&self.folders)?;
        folders.sort_by(|a, b| {
            collate::compare(a["name"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""))
        });
        Ok(folders)
    }

    pub async fn create_folder(&self, input: &Value) -> Result<Value> {
        let name: String = input["name"].as_str().unwrap_or("").trim().nfc().collect();
        let forbidden = name.contains(['/', '\\', '\u{7f}']) || name.chars().any(|c| c < ' ');
        if name.is_empty() || name.chars().count() > 80 || forbidden || name == "." || name == ".." {
            return Err(AppError::bad(
                "Tên thư mục phải có 1–80 ký tự, không chứa dấu /, \\ hoặc ký tự điều khiển.",
            ));
        }
        if !input["parentId"].is_null() {
            return Err(AppError::bad("Chỉ hỗ trợ thư mục một cấp."));
        }
        let _writing = self.writing.lock().await;
        let key = |name: &str| name.nfc().collect::<String>().to_lowercase();
        if self.list_folders()?.iter().any(|f| key(f["name"].as_str().unwrap_or("")) == key(&name)) {
            return Err(AppError::conflict("Tên thư mục đã tồn tại."));
        }
        let id = new_id()?;
        let folder = json!({ "id": id, "name": name });
        atomic_write(&self.folders.join(format!("{id}.json")), folder.to_string().as_bytes())
            .map_err(|_| broken())?;
        Ok(folder)
    }

    fn validate_folder(&self, folder: &Value) -> Result<Value> {
        if folder.is_null() || folder == "" {
            return Ok(Value::Null);
        }
        let id = folder.as_str().unwrap_or("");
        read_record(&self.folders, id, "Không tìm thấy thư mục.").map(|_| folder.clone())
    }

    pub async fn move_to(&self, id: &str, input: &Value) -> Result<Value> {
        let folder = input.get("folderId").ok_or_else(|| AppError::bad("Chưa chọn thư mục đích."))?;
        let _writing = self.writing.lock().await;
        let folder = self.validate_folder(folder)?;
        let mut project = self.get(id)?;
        project["folderId"] = folder;
        self.save(id, &project)?;
        Ok(project)
    }

    /// Takes over the uploaded file. The caller removes it if this fails.
    pub async fn add(&self, upload: &Path, original_name: &str, folder: &Value) -> Result<Value> {
        let folder = self.validate_folder(folder)?;
        let path = upload.to_path_buf();
        let plates = blocking(move || {
            let plates = archive::inspect(&path)?;
            prime_line::disable(&path)?;
            Ok(plates)
        })
        .await?;
        let id = new_id()?;
        let project = json!({
            "id": id,
            "name": display_name(original_name),
            "size": fs::metadata(upload).map_err(|_| broken())?.len(),
            "addedAt": iso_now(),
            "plates": plates,
            "folderId": folder,
        });
        fs::rename(upload, self.file(&id)).map_err(|_| broken())?;
        if let Err(error) = self.save(&id, &project) {
            let _ = fs::remove_file(self.file(&id));
            return Err(error);
        }
        Ok(project)
    }

    pub async fn remove(&self, id: &str) -> Result<Value> {
        {
            let inner = self.printer.lock();
            if inner.queue_active {
                return Err(AppError::conflict("Đợi hoặc hủy hàng đợi trước khi xóa tệp."));
            }
            if inner.job_pending {
                return Err(AppError::conflict("Đang gửi tệp in. Đợi tác vụ hoàn tất."));
            }
        }
        self.get(id)?;
        let usb = self.storage.remove_owned_copy(id, &self.list()?).await?;
        let _writing = self.writing.lock().await;
        self.get(id)?;
        fs::remove_file(self.projects.join(format!("{id}.json"))).map_err(|_| broken())?;
        let _ = fs::remove_file(self.file(id));
        self.cache().retain(|((cached, _), _)| cached != id);
        Ok(json!({ "ok": true, "usb": usb }))
    }

    pub async fn preview(&self, id: &str, plate: Option<&str>) -> Result<(Vec<u8>, &'static str)> {
        let project = self.get(id)?;
        let plate = plate.filter(|p| !p.is_empty()).map(|p| plate_number(&project, p)).transpose()?;
        let path = self.file(id);
        blocking(move || {
            archive::read_plate_preview(&path, plate)
                .ok_or_else(|| AppError::new("Tệp không có ảnh xem trước.", 404))
        })
        .await
    }

    fn cache(&self) -> MutexGuard<'_, PreviewCache> {
        self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn cached(&self, key: &(String, Option<u32>)) -> Option<Arc<Vec<u8>>> {
        let mut cache = self.cache();
        let index = cache.iter().position(|(known, _)| known == key)?;
        let entry = cache.remove(index);
        let data = entry.1.clone();
        cache.push(entry);
        Some(data)
    }

    /// Gzip-compressed JSON for the 3D viewer.
    pub async fn preview_model(&self, id: &str, plate: &str) -> Result<Arc<Vec<u8>>> {
        let project = self.get(id)?;
        let plates = project["plates"].as_array().map(Vec::as_slice).unwrap_or_default();
        let number = if plate == "assembly" {
            if plates.len() < 2 {
                return Err(model_preview::assembly_unavailable());
            }
            None
        } else {
            Some(plate_number(&project, plate)?)
        };
        let key = (id.to_string(), number);
        if let Some(cached) = self.cached(&key) {
            return Ok(cached);
        }
        let _previewing = self.previewing.lock().await;
        if let Some(cached) = self.cached(&key) {
            return Ok(cached);
        }
        let filaments: Vec<Value> = plates
            .iter()
            .filter(|plate| number.is_none_or(|number| whole(&plate["number"]) == Some(i64::from(number))))
            .flat_map(|plate| plate["filaments"].as_array().into_iter().flatten())
            .cloned()
            .collect();
        let only = plates.len() == 1;
        let path = self.file(id);
        let model = blocking(move || model_preview::read_model(&path, number, only, &filaments)).await?;
        let model = Arc::new(model);
        // The project may have been deleted while its preview was being built.
        self.get(id)?;
        if model.len() <= CACHE_BYTES {
            let mut cache = self.cache();
            while cache.iter().map(|(_, data)| data.len()).sum::<usize>() + model.len() > CACHE_BYTES {
                cache.remove(0);
            }
            cache.push((key, model.clone()));
        }
        Ok(model)
    }

    pub fn download(&self, id: &str) -> Result<(PathBuf, String)> {
        let project = self.get(id)?;
        let name = project["name"].as_str().filter(|name| !name.is_empty()).unwrap_or(id);
        Ok((self.file(id), format!("{name}.gcode.3mf")))
    }

    /// Uploads the project and starts it. `token` identifies the queue run that asked for it.
    pub async fn start(&self, id: &str, input: &Value, token: Option<u64>) -> Result<()> {
        let (project, size) = self.reserve_start(id, input, token)?;
        self.submit_reserved(id, input, token, &project, size).await
    }

    /// Reserves and validates before replying, so a repeat request cannot start a second upload.
    pub fn start_background(self: &Arc<Self>, id: String, input: Value) -> Result<()> {
        let (project, size) = self.reserve_start(&id, &input, None)?;
        let library = self.clone();
        tokio::spawn(async move {
            let _ = library.submit_reserved(&id, &input, None, &project, size).await;
        });
        Ok(())
    }

    fn reserve_start(&self, id: &str, input: &Value, token: Option<u64>) -> Result<(Value, u64)> {
        let project = self.get(id)?;
        let mut inner = self.printer.lock();
        if inner.filament.active() {
            return Err(AppError::conflict("Đợi đổi filament kết thúc trước khi bắt đầu in."));
        }
        if inner.maintenance.active() {
            return Err(AppError::conflict(
                "Đang hiệu chuẩn hoặc chưa rõ kết quả hiệu chuẩn. Kiểm tra máy trước khi in.",
            ));
        }
        if inner.queue_active && token != Some(inner.queue_token) {
            return Err(AppError::conflict(
                "Hàng đợi đang chạy. Đợi hoặc hủy hàng đợi trước khi in riêng.",
            ));
        }
        if inner.job_pending || inner.config_pending {
            return Err(AppError::conflict("Đang gửi tác vụ in hoặc đổi kết nối. Vui lòng đợi."));
        }
        if token.is_some_and(|token| !inner.queue_active || token != inner.queue_token) {
            return Err(AppError::conflict("Hàng đợi đã bị hủy."));
        }
        inner.assert_ready()?;
        build_print_request(&project, input, &inner.snapshot())?;
        let size = fs::metadata(self.file(id))
            .map_err(|_| AppError::new("Không đọc được tệp in để gửi.", 500))?
            .len();
        inner.job_pending = true;
        inner.job_progress = Some((0, size));
        inner.event("Đang gửi tệp tới thẻ nhớ máy in…", "info");
        Ok((project, size))
    }

    async fn submit_reserved(
        &self, id: &str, input: &Value, token: Option<u64>, project: &Value, size: u64,
    ) -> Result<()> {
        let result = self.submit(id, input, token, project, size).await;
        if let Err(error) = &result {
            let mut inner = self.printer.lock();
            inner.cancel_submission();
            inner.job_pending = false;
            inner.job_progress = None;
            inner.event(error.message.clone(), "error");
        }
        result
    }

    async fn upload_print_file(&self, id: &str, size: u64) -> Result<()> {
        let local = self.file(id);
        let remote = format!("{id}.gcode.3mf");
        // A new temporary name makes SIZE meaningful even if an older printable copy exists.
        let stage = format!("p2s-{}.part", new_id()?);
        let mut stage_requested = false;
        let upload = async {
            let mut ftp = self.storage.open().await?;
            stage_requested = true;
            let confirmed = ftp
                .upload(&local, &stage, |sent| self.printer.lock().job_progress = Some((sent, size)))
                .await?;
            if confirmed && ftp.rename(&stage, &remote).await.is_ok() {
                return Ok(());
            }
            drop(ftp);
            // The printer can temporarily stop accepting connections near the end of a large upload.
            // Recover only a fully written temporary copy, and never retry the MQTT print command.
            tokio::time::timeout(Duration::from_secs(45), async {
                loop {
                    if let Ok(mut ftp) = self.storage.open().await {
                        if let Ok(actual) = ftp.size(&stage).await {
                            if actual != size {
                                return Err(AppError::new("Tệp trên USB chưa đủ dung lượng.", 502));
                            }
                            return ftp.rename(&stage, &remote).await;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            })
            .await
            .map_err(|_| AppError::new("Máy in chưa xác nhận tệp đã gửi.", 502))?
        };
        if upload.await.is_err() {
            if stage_requested {
                let _ = tokio::time::timeout(Duration::from_secs(5), async {
                    self.storage.open().await?.remove(&stage).await
                }).await;
            }
            return Err(AppError::new(
                "Không xác nhận được tệp trên USB qua FTPS. Chưa gửi lệnh bắt đầu in.",
                502,
            ));
        }
        Ok(())
    }

    async fn submit(&self, id: &str, input: &Value, token: Option<u64>, project: &Value, size: u64) -> Result<()> {
        self.upload_print_file(id, size).await?;
        self.printer.wait_until_fresh(Duration::from_secs(30)).await?;
        let payload = {
            let mut inner = self.printer.lock();
            if token.is_some_and(|token| !inner.queue_active || inner.queue_token != token) {
                return Err(AppError::conflict("Hàng đợi đã bị hủy."));
            }
            inner.assert_ready()?;
            let mut payload = build_print_request(project, input, &inner.snapshot())?;
            let sequence = u32::from_be_bytes(random::<4>().map_err(|_| broken())?);
            payload["print"]["sequence_id"] = json!(sequence.to_string());
            inner.hold_submission();
            payload
        };
        self.printer.publish(&payload).await?;
        self.printer.event("Đã gửi tác vụ in. Chờ máy in xác nhận và cập nhật tiến độ.", "info");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::tests::{sample, SLICE_INFO};

    fn library() -> Arc<Library> {
        let (printer, _) = Printer::recording();
        let directory = printer.config.directory.clone();
        let storage = Arc::new(Storage::new(printer.clone(), 1));
        Library::open(&directory, printer, storage).unwrap()
    }

    async fn add(library: &Library, name: &str) -> Value {
        let file =
            sample(&[("Metadata/slice_info.config", SLICE_INFO), ("Metadata/plate_2.gcode", b"G130\n")]);
        library.add(&file.0, name, &Value::Null).await.unwrap()
    }

    #[test]
    fn display_names_drop_folders_and_the_extension() {
        assert_eq!(display_name("C:\\in\\Vỏ hộp.GCODE.3MF"), "Vỏ hộp");
        assert_eq!(display_name("../a\nb.gcode.3mf"), "ab");
        assert_eq!(display_name("ộộộộ"), "ộộộộ");
        assert_eq!(display_name(&"ộ".repeat(200)).chars().count(), 120);
    }

    #[tokio::test]
    async fn projects_are_stored_moved_and_removed() {
        let library = library();
        let project = add(&library, "Vỏ hộp.gcode.3mf").await;
        let id = project["id"].as_str().unwrap();
        assert_eq!(library.list().unwrap(), std::slice::from_ref(&project));
        let folder = library.create_folder(&json!({ "name": " Đồ chơi " })).await.unwrap();
        assert_eq!(folder["name"], "Đồ chơi");
        let again = library.create_folder(&json!({ "name": "đồ CHƠI" })).await;
        assert_eq!(again.unwrap_err().status, 409);
        for name in ["", "a/b", "..", "a\nb"] {
            assert_eq!(library.create_folder(&json!({ "name": name })).await.unwrap_err().status, 400);
        }
        let moved = library.move_to(id, &json!({ "folderId": folder["id"] })).await.unwrap();
        assert_eq!(moved["folderId"], folder["id"]);
        let unknown = json!({ "folderId": "0".repeat(32) });
        assert_eq!(library.move_to(id, &unknown).await.unwrap_err().status, 404);
        assert_eq!(library.get("../printer").unwrap_err().status, 404);
        assert_eq!(library.preview(id, Some("02")).await.unwrap_err().status, 404);
        library.printer.lock().queue_active = true;
        assert_eq!(library.remove(id).await.unwrap_err().status, 409);
        library.printer.lock().queue_active = false;
        assert_eq!(library.remove(id).await.unwrap(), json!({ "ok": true, "usb": "unconfigured" }));
        assert!(library.list().unwrap().is_empty() && !library.file(id).exists());
    }

    #[tokio::test]
    async fn background_start_reserves_the_printer_and_reports_a_transfer_failure() {
        let library = library();
        let project = add(&library, "a.gcode.3mf").await;
        let id = project["id"].as_str().unwrap();
        let trays = json!([{ "id": "0", "tray_type": "PLA" }, { "id": "1", "tray_type": "PETG" }]);
        library.printer.receive(&json!({ "print": { "gcode_state": "IDLE", "sdcard": true, "ams": {
            "ams": [{ "id": "0", "tray": trays }]
        } } })).await;
        let unconfirmed = json!({ "plate": 2, "useAms": false });
        assert_eq!(library.start_background(id.to_string(), unconfirmed).unwrap_err().status, 400);
        assert_eq!(library.printer.snapshot()["jobPending"], false);
        let input = json!({
            "confirmed": true, "plate": 2, "useAms": true, "mappingMode": "manual", "mapping": [0, -1, 1]
        });
        library.start_background(id.to_string(), input.clone()).unwrap();
        assert_eq!(library.printer.snapshot()["jobPending"], true);
        assert_eq!(library.start_background(id.to_string(), input).unwrap_err().status, 409);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while library.printer.snapshot()["jobPending"] == true {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        assert_eq!(library.printer.events()[0]["kind"], "error");
        assert!(library.printer.events()[0]["message"].as_str().unwrap().contains("FTPS"));
    }

    #[tokio::test]
    async fn a_failed_start_releases_the_printer() {
        let library = library();
        let project = add(&library, "a.gcode.3mf").await;
        let id = project["id"].as_str().unwrap();
        let trays = json!([{ "id": "0", "tray_type": "PLA" }, { "id": "1", "tray_type": "PETG" }]);
        let report = json!({ "print": { "gcode_state": "IDLE", "sdcard": true, "ams": { "ams": [
            { "id": "0", "tray": trays }] } } });
        library.printer.receive(&report).await;
        let mut input = json!({ "confirmed": true, "plate": 2, "useAms": false });
        let refused = library.start(id, &input, None).await.unwrap_err();
        assert!(refused.message.contains("Plate nhiều vật liệu"));
        assert_eq!(library.printer.snapshot()["jobPending"], false);
        input["useAms"] = json!(true);
        input["mappingMode"] = json!("manual");
        input["mapping"] = json!([0, -1, 1]);
        // No printer is saved, so the upload cannot start.
        assert_eq!(library.start(id, &input, None).await.unwrap_err().status, 502);
        assert_eq!(library.printer.snapshot()["jobPending"], false);
        library.printer.lock().queue_active = true;
        assert!(library
            .start(id, &input, Some(99))
            .await
            .unwrap_err()
            .message
            .contains("Hàng đợi đang chạy"));
    }
}
