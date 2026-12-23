//! Lists, plays and deletes files on the printer's USB storage.
use crate::collate;
use crate::command::is_busy;
use crate::error::{AppError, Result};
use crate::printer::{iso, Printer};
use crate::printer_ftp::{Kind, Listed, PrinterFtp};
use futures_util::{stream, StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::UNIX_EPOCH;
use tokio::io::{AsyncWrite, AsyncWriteExt};

const VISIBLE: usize = 500;
const READABLE: usize = 5000;
const IN_USE: &str = "Tệp này đang được bản in dùng. Đợi máy in xong rồi mới xóa.";
const ONLY_FILES: &str = "Chỉ xóa được từng tệp. Thư mục trên USB được giữ nguyên.";
const KEEP_ROOT: &str = "Không xóa thư mục gốc của USB.";
const MISSING: &str = "Không thấy tệp này trên USB.";

pub fn resolve_path(input: &str) -> Result<String> {
    let invalid = || Err(AppError::bad("Đường dẫn USB không hợp lệ."));
    let raw = input.trim();
    if raw == "/" {
        return Ok("/".into());
    }
    let unsafe_text = raw.contains('\\') || raw.chars().any(|c| c < ' ');
    if !raw.starts_with('/') || raw.ends_with('/') || raw.chars().count() > 512 || unsafe_text {
        return invalid();
    }
    let parts: Vec<&str> = raw.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() || parts.iter().any(|part| matches!(*part, "." | "..")) {
        return invalid();
    }
    Ok(format!("/{}", parts.join("/")))
}

fn split(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((parent, name)) => (parent, name),
        None => ("/", path),
    }
}

/// The project name for a file this app uploaded under the project's id.
fn label<'a>(name: &str, projects: &'a [Value]) -> Option<&'a str> {
    let id = name.to_ascii_lowercase();
    let id = id.strip_suffix(".gcode.3mf").filter(|id| id.len() == 32)?;
    projects.iter().find(|p| p["id"] == id)?["name"].as_str().filter(|name| !name.is_empty())
}

pub fn attach_labels(listing: &mut Value, projects: &[Value]) {
    for entry in listing["entries"].as_array_mut().into_iter().flatten() {
        if let Some(label) = label(entry["name"].as_str().unwrap_or(""), projects) {
            entry["label"] = json!(label);
        }
    }
}

pub fn file_in_use(path: &str, print: &Value, projects: &[Value]) -> bool {
    let name = split(path).1;
    let reported: Vec<String> = ["gcode_file", "subtask_name", "file"]
        .iter()
        .filter_map(|key| print[key].as_str().map(str::to_lowercase))
        .collect();
    [Some(name), label(name, projects)]
        .into_iter()
        .flatten()
        .any(|wanted| reported.iter().any(|text| text.contains(&wanted.to_lowercase())))
}

fn check_confirmed(confirmed: bool) -> Result<()> {
    match confirmed {
        true => Ok(()),
        false => Err(AppError::bad("Cần xác nhận trước khi xóa tệp trên USB.")),
    }
}

pub struct Storage {
    printer: Arc<Printer>,
    port: u16,
}

pub struct Video {
    pub path: String,
    pub name: String,
    pub size: u64,
}

impl Storage {
    pub fn new(printer: Arc<Printer>, port: u16) -> Self {
        Self { printer, port }
    }

    pub async fn open(&self) -> Result<PrinterFtp> {
        let config = self.printer.config.get().ok_or_else(|| {
            AppError::conflict("Chưa lưu máy in. Vào Kết nối máy in trước khi kiểm tra USB.")
        })?;
        PrinterFtp::open(&config, self.port).await
    }

    async fn read(&self, directory: &str) -> Result<Vec<Listed>> {
        let mut entries = self.open().await?.list(directory.trim_start_matches('/')).await?;
        entries.retain(|entry| {
            let name = entry.name.as_str();
            !matches!(name, "" | "." | "..") && !name.contains(['/', '\\']) && !name.chars().any(|c| c < ' ')
        });
        if entries.len() > READABLE {
            return Err(AppError::conflict("Thư mục USB có quá nhiều mục để đọc an toàn."));
        }
        entries.sort_by(|a, b| {
            let after_folders = |entry: &Listed| entry.kind != Kind::Directory;
            after_folders(a).cmp(&after_folders(b)).then_with(|| collate::compare(&a.name, &b.name))
        });
        Ok(entries)
    }

    pub async fn list(&self, input: &str) -> Result<Value> {
        let directory = resolve_path(input)?;
        let entries = self.read(&directory).await?;
        let base = directory.trim_end_matches('/');
        let shown: Vec<Value> = entries
            .iter()
            .take(VISIBLE)
            .map(|entry| {
                let modified = entry.modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
                json!({
                    "name": entry.name,
                    "path": format!("{base}/{}", entry.name),
                    "type": match entry.kind {
                        Kind::Directory => "directory",
                        Kind::File => "file",
                        Kind::Other => "other",
                    },
                    "size": entry.size,
                    "modifiedAt": modified.map(|time| iso(time.as_millis() as i64)),
                })
            })
            .collect();
        let parent = (directory != "/").then(|| split(&directory).0);
        Ok(json!({
            "path": directory, "parent": parent, "entries": shown, "truncated": entries.len() > VISIBLE,
        }))
    }

    pub async fn open_video(&self, input: &str) -> Result<Video> {
        let path = resolve_path(input)?;
        if !path.to_ascii_lowercase().ends_with(".mp4") {
            return Err(AppError::bad("Chỉ mở được tệp video MP4."));
        }
        let (parent, name) = split(&path);
        let entries = self.read(parent).await?;
        let entry = entries.iter().find(|entry| entry.name == name && entry.kind == Kind::File);
        let entry = entry.ok_or_else(|| AppError::new("Không thấy tệp video này trên USB.", 404))?;
        if entry.size == 0 {
            return Err(AppError::conflict("Tệp video trên USB đang trống."));
        }
        Ok(Video { name: name.into(), size: entry.size, path })
    }

    pub async fn write_video<W: AsyncWrite + Unpin>(
        &self,
        path: &str,
        start: u64,
        length: u64,
        target: &mut W,
    ) -> Result<()> {
        let sent = self.open().await?.download(&path[1..], start, length, target).await?;
        let _ = target.shutdown().await;
        match sent == length {
            true => Ok(()),
            false => Err(AppError::new("Không đọc đủ video từ USB.", 502)),
        }
    }

    fn check_free(&self) -> Result<()> {
        match self.printer.lock().job_pending {
            true => Err(AppError::conflict("Đang gửi tệp in. Đợi xong rồi mới xóa tệp trên USB.")),
            false => Ok(()),
        }
    }

    fn in_use(&self, path: &str, projects: &[Value]) -> bool {
        let inner = self.printer.lock();
        is_busy(inner.status()) && file_in_use(path, &inner.raw["print"], projects)
    }

    async fn delete(&self, path: &str) -> Result<()> {
        self.open().await?.remove(&path[1..]).await?;
        self.printer.event(format!("Đã xóa tệp trên USB: {}", split(path).1), "info");
        Ok(())
    }

    pub async fn remove(&self, input: &str, confirmed: bool, projects: &[Value]) -> Result<Value> {
        check_confirmed(confirmed)?;
        let path = resolve_path(input)?;
        if path == "/" {
            return Err(AppError::bad(KEEP_ROOT));
        }
        self.check_free()?;
        if self.in_use(&path, projects) {
            return Err(AppError::conflict(IN_USE));
        }
        let (parent, name) = split(&path);
        let entries = self.read(parent).await?;
        let entry = entries.iter().find(|entry| entry.name == name);
        if entry.ok_or_else(|| AppError::new(MISSING, 404))?.kind != Kind::File {
            return Err(AppError::bad(ONLY_FILES));
        }
        self.delete(&path).await?;
        Ok(json!({ "ok": true, "path": path }))
    }

    pub async fn remove_many(&self, inputs: &[Value], confirmed: bool, projects: &[Value]) -> Result<Value> {
        check_confirmed(confirmed)?;
        if inputs.is_empty() {
            return Err(AppError::bad("Chọn ít nhất một tệp trước khi xóa."));
        }
        if inputs.len() > VISIBLE {
            return Err(AppError::conflict("Chọn quá nhiều tệp để xóa một lần."));
        }
        self.check_free()?;
        let mut failed: Vec<Value> = Vec::new();
        let mut fail = |path: &str, error: &str| failed.push(json!({ "path": path, "error": error }));
        let mut seen: Vec<String> = Vec::new();
        // Files grouped by folder, so each folder is listed once.
        let mut folders: Vec<(String, Vec<String>)> = Vec::new();
        for input in inputs {
            let raw = input.as_str().unwrap_or("");
            let path = match resolve_path(raw) {
                Ok(path) => path,
                Err(error) => {
                    fail(raw, &error.message);
                    continue;
                }
            };
            if seen.contains(&path) {
                continue;
            }
            seen.push(path.clone());
            if path == "/" {
                fail(&path, KEEP_ROOT);
            } else if self.in_use(&path, projects) {
                fail(&path, IN_USE);
            } else {
                let parent = split(&path).0.to_string();
                match folders.iter_mut().find(|(known, _)| *known == parent) {
                    Some((_, paths)) => paths.push(path),
                    None => folders.push((parent, vec![path])),
                }
            }
        }
        let mut ready = Vec::new();
        for (parent, paths) in folders {
            let entries = match self.read(&parent).await {
                Ok(entries) => entries,
                Err(error) => {
                    paths.iter().for_each(|path| fail(path, &error.message));
                    continue;
                }
            };
            for path in paths {
                match entries.iter().find(|entry| entry.name == split(&path).1) {
                    None => fail(&path, MISSING),
                    Some(entry) if entry.kind != Kind::File => fail(&path, ONLY_FILES),
                    Some(_) => ready.push(path),
                }
            }
        }
        let outcomes: Vec<(String, Result<()>)> = stream::iter(ready)
            .map(|path| async move {
                let outcome = self.delete(&path).await;
                (path, outcome)
            })
            .buffered(4)
            .collect()
            .await;
        let mut removed = Vec::new();
        for (path, outcome) in outcomes {
            match outcome {
                Ok(()) => removed.push(path),
                Err(error) => fail(&path, &error.message),
            }
        }
        Ok(json!({ "ok": failed.is_empty(), "removed": removed, "failed": failed }))
    }

    /// Removes the copy this app uploaded for a project and says what happened to it.
    pub async fn remove_owned_copy(&self, id: &str, projects: &[Value]) -> Result<&'static str> {
        if self.printer.config.get().is_none() {
            return Ok("unconfigured");
        }
        match self.remove(&format!("/{id}.gcode.3mf"), true, projects).await {
            Ok(_) => Ok("removed"),
            Err(error) if error.status == 404 => Ok("absent"),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside_the_usb_root() {
        assert_eq!(resolve_path(" /a//b.mp4 ").unwrap(), "/a/b.mp4");
        assert_eq!(resolve_path("/").unwrap(), "/");
        for path in ["", "a", "/../x", "/a/..", "/./a", "/a/", "//", "/a\\b", "/a\nb"] {
            assert!(resolve_path(path).is_err(), "{path:?}");
        }
        assert_eq!(split("/a/b"), ("/a", "b"));
        assert_eq!(split("/b"), ("/", "b"));
    }

    #[test]
    fn files_in_use_match_by_name_or_project() {
        let id = "a".repeat(32);
        let projects = [json!({ "id": id, "name": "Vỏ Hộp" })];
        let file = format!("/{id}.gcode.3mf");
        assert!(file_in_use(&file, &json!({ "subtask_name": "vỏ hộp" }), &projects));
        assert!(file_in_use("/cache/x.3mf", &json!({ "gcode_file": "/X.3MF" }), &projects));
        assert!(!file_in_use("/cache/y.3mf", &json!({ "gcode_file": "/x.3mf" }), &projects));
        let mut listing = json!({ "entries": [{ "name": format!("{id}.gcode.3mf") }, { "name": "x" }] });
        attach_labels(&mut listing, &projects);
        assert_eq!(listing["entries"][0]["label"], "Vỏ Hộp");
        assert!(listing["entries"][1].get("label").is_none());
    }
}
