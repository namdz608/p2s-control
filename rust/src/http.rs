//! The web app and its JSON API. Paths and answers match the Node server, so the same frontend works.
use crate::auth::Auth;
use crate::camera::Camera;
use crate::diagnostics::Diagnostics;
use crate::error::{AppError, Result};
use crate::files::random;
use crate::library::Library;
use crate::printer::Printer;
use crate::printer_state::number;
use crate::session::SESSION_TTL_SECONDS;
use crate::settings::Settings;
use crate::storage::attach_labels;
use crate::timelapse::Timelapse;
use axum::body::{Body, Bytes};
use axum::extract::multipart::Field;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State};
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use reqwest::Url;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path as FilePath, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio_util::io::ReaderStream;

const JSON_LIMIT: usize = 32 << 10;
const UPLOAD_LIMIT: usize = 200 << 20;
const COOKIE: &str = "p2s_session=";
const POLICY: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'self'; form-action 'self'";

pub struct App {
    pub printer: Arc<Printer>,
    pub library: Arc<Library>,
    pub camera: Arc<Camera>,
    pub timelapse: Arc<Timelapse>,
    pub settings: Arc<Settings>,
    pub diagnostics: Arc<Diagnostics>,
    pub auth: Arc<Auth>,
    pub secure_cookies: bool,
    /// The only origin allowed to send changes, or None to compare with the Host header.
    pub public_origin: Option<String>,
    pub site: Site,
}

type Shared = State<Arc<App>>;
type Parameters = Query<HashMap<String, String>>;

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(json!({ "error": self.message }))).into_response()
    }
}

fn broken() -> AppError {
    AppError::new("Không thực hiện được yêu cầu. Kiểm tra kết nối và thử lại.", 500)
}

fn invalid() -> AppError {
    AppError::bad("Dữ liệu gửi lên không hợp lệ.")
}

/// Finishes the work even when the browser disconnects, as a dropped handler could leave the
/// printer reserved for a job that nobody is sending.
async fn detached<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> Result<T> {
    tokio::spawn(work).await.map_err(|_| broken())
}

/// A JSON body, or null when the request has none.
struct Input(Value);

impl FromRequest<Arc<App>> for Input {
    type Rejection = AppError;

    async fn from_request(request: Request, _: &Arc<App>) -> Result<Self> {
        let kind = request.headers().get(header::CONTENT_TYPE).and_then(|kind| kind.to_str().ok());
        let is_json = kind.is_some_and(|kind| kind.to_ascii_lowercase().starts_with("application/json"));
        let too_large = |_| AppError::new("Dữ liệu gửi lên quá lớn.", 413);
        let body = axum::body::to_bytes(request.into_body(), JSON_LIMIT).await.map_err(too_large)?;
        if !is_json || body.is_empty() {
            return Ok(Self(Value::Null));
        }
        let value: Value = serde_json::from_slice(&body).map_err(|_| invalid())?;
        match value.is_object() || value.is_array() {
            true => Ok(Self(value)),
            false => Err(invalid()),
        }
    }
}

// ---- Static files -------------------------------------------------------------------------

/// The frontend, read once at startup so no request can reach the file system through a path.
pub struct Site {
    home: String,
    files: HashMap<String, (&'static str, Bytes)>,
}

impl Site {
    /// `root` holds `public/`, `server/views/index.html` and three.js under `node_modules/`.
    pub fn open(root: &FilePath) -> io::Result<Self> {
        let mut files = HashMap::new();
        for item in std::fs::read_dir(root.join("public"))? {
            let path = item?.path();
            let kind = match path.extension().and_then(|extension| extension.to_str()) {
                Some("js") => "text/javascript; charset=utf-8",
                Some("css") => "text/css; charset=utf-8",
                Some("svg") => "image/svg+xml",
                _ => continue,
            };
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            files.insert(format!("/{name}"), (kind, std::fs::read(&path)?.into()));
        }
        for name in ["three.module.js", "three.core.js"] {
            let data = std::fs::read(root.join("node_modules/three/build").join(name))?;
            files.insert(format!("/vendor/{name}"), ("text/javascript; charset=utf-8", data.into()));
        }
        let mut home = std::fs::read_to_string(root.join("server/views/index.html"))?;
        for (marker, name) in [
            ("__APP_JS_VERSION__", "/app.js"),
            ("__STYLE_CSS_VERSION__", "/style.css"),
            ("__VIEWER_JS_VERSION__", "/project-viewer.js"),
        ] {
            let (_, data) =
                files.get(name).ok_or_else(|| io::Error::other(format!("Thiếu public{name}.")))?;
            home = home.replacen(marker, &hex::encode(Sha256::digest(data))[..16], 1);
        }
        Ok(Self { home, files })
    }
}

async fn home(State(app): Shared) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-store"),
        // Drop the previously cached uncolored /project-viewer.js (it was stored for 4 hours).
        (HeaderName::from_static("clear-site-data"), "\"cache\""),
    ];
    (headers, app.site.home.clone()).into_response()
}

async fn fallback(State(app): Shared, request: Request) -> Response {
    let read = matches!(*request.method(), Method::GET | Method::HEAD);
    match app.site.files.get(request.uri().path()).filter(|_| read) {
        // max-age=0 is rewritten to a 4 hour browser cache in front of this app.
        Some((kind, data)) => {
            let headers = [(header::CONTENT_TYPE, *kind), (header::CACHE_CONTROL, "no-store")];
            (headers, data.clone()).into_response()
        }
        None => AppError::new("Không tìm thấy đường dẫn.", 404).into_response(),
    }
}

// ---- Guard --------------------------------------------------------------------------------

fn session_token(headers: &HeaderMap) -> &str {
    let cookies = headers.get(header::COOKIE).and_then(|cookies| cookies.to_str().ok()).unwrap_or("");
    cookies.split(';').find_map(|part| part.trim().strip_prefix(COOKIE)).unwrap_or("")
}

fn same_origin(headers: &HeaderMap, public_origin: Option<&str>) -> bool {
    let text = |name| headers.get(name).and_then(|value: &HeaderValue| value.to_str().ok());
    let Some(origin) = text(header::ORIGIN).and_then(|origin| Url::parse(origin).ok()) else {
        return false;
    };
    if let Some(expected) = public_origin {
        return origin.origin().ascii_serialization() == expected;
    }
    let host = origin.host_str().map(|host| match origin.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.into(),
    });
    host.is_some() && host.as_deref() == text(header::HOST)
}

/// Runs before every request: same-origin changes only, then a session for everything private.
async fn guard(State(app): Shared, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let is_api = path.starts_with("/api/");
    let endpoint = path.strip_prefix("/api/v1/").or_else(|| path.strip_prefix("/api/")).unwrap_or("");
    let open = !is_api || endpoint == "health" || endpoint.starts_with("auth/");
    let reads = matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    let mut response = if is_api && !reads && !same_origin(request.headers(), app.public_origin.as_deref()) {
        AppError::new("Yêu cầu phải gửi từ chính trang web này.", 403).into_response()
    } else if !open && !app.auth.valid(session_token(request.headers())) {
        AppError::new("Cần đăng nhập để tiếp tục.", 401).into_response()
    } else if reads {
        next.run(request).await
    } else {
        detached(next.run(request)).await.unwrap_or_else(IntoResponse::into_response)
    };
    let headers = response.headers_mut();
    for (name, value) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "same-origin"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::CONTENT_SECURITY_POLICY, POLICY),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    if is_api && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

// ---- Files with byte ranges ---------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Range {
    Whole,
    Part(u64, u64),
    Invalid,
}

fn parse_range(headers: &HeaderMap, size: u64) -> Range {
    let Some(value) = headers.get(header::RANGE) else {
        return Range::Whole;
    };
    let parse = || {
        let (first, last) = value.to_str().ok()?.trim().strip_prefix("bytes=")?.split_once('-')?;
        let digits =
            |text: &str| text.bytes().all(|b| b.is_ascii_digit()).then(|| text.parse::<u64>().ok())?;
        let (start, end) = match (first, last) {
            ("", last) => (size.saturating_sub(digits(last).filter(|n| *n > 0)?), size.checked_sub(1)?),
            (first, "") => (digits(first)?, size.checked_sub(1)?),
            (first, last) => (digits(first)?, digits(last)?.min(size.checked_sub(1)?)),
        };
        (start < size && start <= end).then_some(Range::Part(start, end))
    };
    parse().unwrap_or(Range::Invalid)
}

/// RFC 6266: a plain name for old clients and the exact name in UTF-8.
fn disposition(kind: &str, name: &str) -> String {
    let plain: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || ".-_ ".contains(c) { c } else { '_' }).collect();
    let mut encoded = String::new();
    for byte in name.bytes() {
        match byte {
            b if b.is_ascii_alphanumeric() || b".-_".contains(&b) => encoded.push(char::from(b)),
            b => encoded.push_str(&format!("%{b:02X}")),
        }
    }
    format!("{kind}; filename=\"{plain}\"; filename*=UTF-8''{encoded}")
}

struct Media<'a> {
    kind: &'static str,
    size: u64,
    disposition: String,
    headers: &'a HeaderMap,
}

impl Media<'_> {
    /// Answers with the part `source` opens for a start and a length.
    async fn respond<F: Future<Output = Result<Body>>>(
        self,
        source: impl FnOnce(u64, u64) -> F,
    ) -> Result<Response> {
        let size = self.size;
        let range = parse_range(self.headers, size);
        let (start, end) = match range {
            Range::Invalid => {
                let headers = [(header::CONTENT_RANGE, format!("bytes */{size}"))];
                return Ok((StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response());
            }
            Range::Whole => (0, size),
            Range::Part(start, end) => (start, end + 1),
        };
        let mut response = Response::new(source(start, end - start).await?);
        let mut fields = vec![
            (header::CONTENT_TYPE, self.kind.to_string()),
            (header::CONTENT_LENGTH, (end - start).to_string()),
            (header::CONTENT_DISPOSITION, self.disposition),
            (header::ACCEPT_RANGES, "bytes".into()),
            (header::CACHE_CONTROL, "private".into()),
        ];
        if range != Range::Whole {
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            fields.push((header::CONTENT_RANGE, format!("bytes {start}-{}/{size}", end - 1)));
        }
        for (name, value) in fields {
            response.headers_mut().insert(name, HeaderValue::try_from(value).map_err(|_| broken())?);
        }
        Ok(response)
    }
}

async fn send_file(
    path: &FilePath,
    kind: &'static str,
    disposition: String,
    headers: &HeaderMap,
) -> Result<Response> {
    let missing = |_| AppError::new("Không tìm thấy tệp.", 404);
    let mut file = tokio::fs::File::open(path).await.map_err(missing)?;
    let size = file.metadata().await.map_err(missing)?.len();
    let media = Media { kind, size, disposition, headers };
    media
        .respond(|start, length| async move {
            file.seek(SeekFrom::Start(start)).await.map_err(|_| broken())?;
            Ok(Body::from_stream(ReaderStream::with_capacity(file.take(length), 64 << 10)))
        })
        .await
}

// ---- Session ------------------------------------------------------------------------------

fn cookie(app: &App, token: &str, age: i64) -> [(HeaderName, String); 1] {
    let secure = if app.secure_cookies { "; Secure" } else { "" };
    let value = format!("{COOKIE}{token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={age}{secure}");
    [(header::SET_COOKIE, value)]
}

async fn session(State(app): Shared, headers: HeaderMap) -> Json<Value> {
    Json(json!({ "authenticated": app.auth.valid(session_token(&headers)) }))
}

async fn login(
    State(app): Shared,
    ConnectInfo(address): ConnectInfo<SocketAddr>,
    Input(input): Input,
) -> Result<Response> {
    let auth = app.auth.clone();
    let check = tokio::task::spawn_blocking(move || auth.login(input["password"].as_str(), address.ip()));
    let token = check.await.map_err(|_| broken())??;
    Ok((cookie(&app, &token, SESSION_TTL_SECONDS), Json(json!({ "ok": true }))).into_response())
}

async fn logout(State(app): Shared, headers: HeaderMap) -> Response {
    app.auth.logout(session_token(&headers));
    (cookie(&app, "", 0), Json(json!({ "ok": true }))).into_response()
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
}

// ---- Printer ------------------------------------------------------------------------------

async fn show_printer(State(app): Shared) -> Json<Value> {
    let diagnostics = app.diagnostics.clone();
    tokio::spawn(async move { diagnostics.resolve_in_background().await });
    Json(json!({
        "printer": app.printer.snapshot(),
        "settings": app.printer.config.public(),
        "events": app.printer.events(),
        "queue": app.library.queue_snapshot(),
        "health": app.diagnostics.snapshot(),
        "timelapse": app.timelapse.snapshot(),
    }))
}

async fn show_config(State(app): Shared) -> Json<Value> {
    Json(app.printer.config.public())
}

async fn update_config(State(app): Shared, Input(input): Input) -> Result<Json<Value>> {
    app.settings.update(&input).map(Json)
}

async fn reconnect(State(app): Shared) -> Result<Json<Value>> {
    app.settings.reconnect()?;
    Ok(Json(json!({ "ok": true })))
}

async fn diagnose(State(app): Shared) -> Json<Value> {
    Json(app.diagnostics.run(&app.settings).await)
}

async fn command(State(app): Shared, Input(input): Input) -> Result<Response> {
    let kind = input["type"].as_str().unwrap_or("");
    let confirmed = input["confirmed"] == true;
    let heats = matches!(kind, "nozzle" | "bed") && number(&input["value"]).is_some_and(|value| value > 0.0);
    if heats && !confirmed {
        return Err(AppError::bad("Cần xác nhận thay đổi nhiệt độ."));
    }
    if kind == "stop" {
        if !confirmed {
            return Err(AppError::bad("Cần xác nhận dừng tác vụ in."));
        }
        app.library.cancel_queue();
    }
    let result = app.printer.command(&input).await?;
    Ok(match kind {
        "filamentChange" => {
            (StatusCode::ACCEPTED, Json(json!({ "ok": true, "filamentChange": result }))).into_response()
        }
        "amsAutoRefill" => Json(json!({ "ok": true, "amsAutoRefill": result })).into_response(),
        _ => {
            let message = "Đã gửi yêu cầu. Chờ máy in cập nhật trạng thái.";
            (StatusCode::ACCEPTED, Json(json!({ "ok": true, "message": message }))).into_response()
        }
    })
}

async fn list_storage(State(app): Shared, Query(query): Parameters) -> Result<Json<Value>> {
    let path = query.get("path").map_or("/", String::as_str);
    let mut listing = app.library.storage.list(path).await?;
    attach_labels(&mut listing, &app.library.list()?);
    Ok(Json(listing))
}

async fn delete_storage(State(app): Shared, Input(input): Input) -> Result<Json<Value>> {
    let confirmed = input["confirmed"] == true;
    let (storage, projects) = (&app.library.storage, app.library.list()?);
    let result = match input["paths"].as_array() {
        Some(paths) => storage.remove_many(paths, confirmed, &projects).await?,
        None => storage.remove(input["path"].as_str().unwrap_or(""), confirmed, &projects).await?,
    };
    Ok(Json(result))
}

fn video_disposition(query: &HashMap<String, String>, name: &str) -> String {
    let download = query.get("download").is_some_and(|download| download == "1");
    disposition(if download { "attachment" } else { "inline" }, name)
}

async fn storage_video(State(app): Shared, Query(query): Parameters, headers: HeaderMap) -> Result<Response> {
    let storage = app.library.storage.clone();
    let video = storage.open_video(query.get("path").map_or("", String::as_str)).await?;
    let disposition = video_disposition(&query, &video.name);
    let media = Media { kind: "video/mp4", size: video.size, disposition, headers: &headers };
    media
        .respond(|start, length| async move {
            let (mut target, source) = tokio::io::duplex(256 << 10);
            // Ends by itself when the browser closes the other half. After an error the body is
            // shorter than its Content-Length, so the browser sees a broken transfer.
            tokio::spawn(async move { storage.write_video(&video.path, start, length, &mut target).await });
            Ok(Body::from_stream(ReaderStream::with_capacity(source, 64 << 10)))
        })
        .await
}

// ---- Projects -----------------------------------------------------------------------------

async fn list_projects(State(app): Shared) -> Result<Json<Value>> {
    Ok(Json(Value::Array(app.library.list()?)))
}

async fn list_folders(State(app): Shared) -> Result<Json<Value>> {
    Ok(Json(Value::Array(app.library.list_folders()?)))
}

async fn create_folder(State(app): Shared, Input(input): Input) -> Result<Response> {
    let folder = app.library.create_folder(&input).await?;
    Ok((StatusCode::CREATED, Json(folder)).into_response())
}

async fn move_project(
    State(app): Shared,
    Path(id): Path<String>,
    Input(input): Input,
) -> Result<Json<Value>> {
    app.library.move_to(&id, &input).await.map(Json)
}

/// An uploaded file that is deleted unless the library took it.
struct Upload {
    path: PathBuf,
    name: String,
}

impl Drop for Upload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn receive_file(app: &App, mut field: Field<'_>) -> Result<Upload> {
    let name = field.file_name().unwrap_or("").to_string();
    if !name.to_lowercase().ends_with(".gcode.3mf") {
        return Err(AppError::bad("Chọn tệp .gcode.3mf đã slice cho P2S."));
    }
    let path = app.library.uploads.join(hex::encode(random::<16>().map_err(|_| broken())?));
    let upload = Upload { path, name };
    let file = crate::files::create_private(&upload.path).map_err(|_| broken())?;
    let mut file = tokio::fs::File::from_std(file);
    let mut size = 0;
    while let Some(chunk) = field.chunk().await.map_err(|_| invalid())? {
        size += chunk.len();
        if size > UPLOAD_LIMIT {
            return Err(AppError::new("Tệp vượt quá giới hạn 200 MB.", 413));
        }
        file.write_all(&chunk).await.map_err(|_| broken())?;
    }
    file.flush().await.map_err(|_| broken())?;
    Ok(upload)
}

async fn upload_project(State(app): Shared, mut form: Multipart) -> Result<Response> {
    let mut upload = None;
    let mut folder = Value::Null;
    while let Some(field) = form.next_field().await.map_err(|_| invalid())? {
        match field.name() {
            Some("file") if upload.is_none() => upload = Some(receive_file(&app, field).await?),
            Some("folderId") => {
                let mut field = field;
                let mut text = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(|_| invalid())? {
                    text.extend_from_slice(&chunk);
                    if text.len() > 128 {
                        return Err(invalid());
                    }
                }
                folder = json!(String::from_utf8(text).map_err(|_| invalid())?);
            }
            _ => return Err(invalid()),
        }
    }
    let upload = upload.ok_or_else(|| AppError::bad("Chưa chọn tệp in."))?;
    let project = app.library.add(&upload.path, &upload.name, &folder).await?;
    Ok((StatusCode::CREATED, Json(project)).into_response())
}

async fn remove_project(State(app): Shared, Path(id): Path<String>) -> Result<Json<Value>> {
    app.library.remove(&id).await.map(Json)
}

async fn preview(State(app): Shared, Path(id): Path<String>, Query(query): Parameters) -> Result<Response> {
    let (image, kind) = app.library.preview(&id, query.get("plate").map(String::as_str)).await?;
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "private, max-age=86400"),
        (header::CONTENT_DISPOSITION, "inline"),
    ];
    Ok((headers, image).into_response())
}

async fn preview_model(
    State(app): Shared,
    Path(id): Path<String>,
    Query(query): Parameters,
    headers: HeaderMap,
) -> Result<Response> {
    let library = app.library.clone();
    let plate = query.get("plate").cloned().unwrap_or_default();
    let model = detached(async move { library.preview_model(&id, &plate).await }).await??;
    let accepted = headers.get(header::ACCEPT_ENCODING).and_then(|value| value.to_str().ok());
    let mut response = if accepted.is_some_and(|encodings| encodings.contains("gzip")) {
        ([(header::CONTENT_ENCODING, "gzip")], model.to_vec()).into_response()
    } else {
        let mut plain = Vec::new();
        flate2::read::GzDecoder::new(&model[..]).read_to_end(&mut plain).map_err(|_| broken())?;
        plain.into_response()
    };
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response.headers_mut().insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    Ok(response)
}

async fn download_project(
    State(app): Shared,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    let (path, name) = app.library.download(&id)?;
    send_file(&path, "model/3mf", disposition("attachment", &name), &headers).await
}

async fn start_project(State(app): Shared, Path(id): Path<String>, Input(input): Input) -> Result<Response> {
    if input["background"] == true {
        app.library.start_background(id, input)?;
        let answer = json!({ "ok": true, "message": "Đã nhận yêu cầu in. Theo dõi tiến độ gửi tệp trên trang Tổng quan." });
        return Ok((StatusCode::ACCEPTED, Json(answer)).into_response());
    }
    app.library.start(&id, &input, None).await?;
    let answer = json!({ "ok": true, "message": "Đã gửi tác vụ. Chờ máy in xác nhận." });
    Ok((StatusCode::ACCEPTED, Json(answer)).into_response())
}

async fn show_queue(State(app): Shared) -> Json<Value> {
    Json(app.library.queue_snapshot())
}

async fn start_queue(State(app): Shared, Input(input): Input) -> Result<Response> {
    Ok((StatusCode::ACCEPTED, Json(app.library.start_queue(&input)?)).into_response())
}

async fn cancel_queue(State(app): Shared) -> Json<Value> {
    Json(app.library.cancel_queue())
}

// ---- Camera and timelapse -----------------------------------------------------------------

async fn camera(app: &App, stream: bool) -> Result<Response> {
    let feed = app.camera.open(stream).await?;
    let default = if stream { "multipart/x-mixed-replace; boundary=frame" } else { "image/jpeg" };
    let kind = feed.response.headers().get(header::CONTENT_TYPE).cloned();
    // The feed lives inside the body, so its viewer slot is freed when the browser leaves.
    let frames = futures_util::stream::unfold(feed, |mut feed| async move {
        let chunk = feed.response.chunk().await.transpose()?;
        Some((chunk, feed))
    });
    let mut response = Response::new(Body::from_stream(frames));
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, kind.unwrap_or_else(|| HeaderValue::from_static(default)));
    headers.insert(HeaderName::from_static("x-accel-buffering"), HeaderValue::from_static("no"));
    Ok(response)
}

async fn camera_snapshot(State(app): Shared) -> Result<Response> {
    camera(&app, false).await
}

async fn camera_stream(State(app): Shared) -> Result<Response> {
    camera(&app, true).await
}

async fn show_timelapses(State(app): Shared) -> Json<Value> {
    Json(app.timelapse.snapshot())
}

async fn timelapse_settings(State(app): Shared, Input(input): Input) -> Result<Json<Value>> {
    app.timelapse.update_settings(&input).await.map(Json)
}

async fn start_timelapse(State(app): Shared, Input(input): Input) -> Result<Response> {
    Ok((StatusCode::CREATED, Json(app.timelapse.start(&input, None).await?)).into_response())
}

async fn stop_timelapse(State(app): Shared, Path(id): Path<String>) -> Result<Response> {
    let clip = app.timelapse.stop(&id, "Đã dừng ghi timelapse.", true).await?;
    Ok((StatusCode::ACCEPTED, Json(clip)).into_response())
}

async fn render_timelapse(State(app): Shared, Path(id): Path<String>) -> Result<Response> {
    Ok((StatusCode::ACCEPTED, Json(app.timelapse.render(&id).await?)).into_response())
}

async fn remove_timelapse(State(app): Shared, Path(id): Path<String>) -> Result<Json<Value>> {
    app.timelapse.remove(&id)?;
    Ok(Json(json!({ "ok": true })))
}

async fn timelapse_video(
    State(app): Shared,
    Path(id): Path<String>,
    Query(query): Parameters,
    headers: HeaderMap,
) -> Result<Response> {
    let path = app.timelapse.video(&id)?;
    let disposition = video_disposition(&query, &format!("timelapse-{id}.mp4"));
    send_file(&path, "video/mp4", disposition, &headers).await
}

// ---- Routes -------------------------------------------------------------------------------

/// Routes that exist under both `/api/v1` and the older `/api`.
fn common() -> Router<Arc<App>> {
    // Room for the multipart envelope around a file of the maximum size.
    let upload = post(upload_project).layer(DefaultBodyLimit::max(UPLOAD_LIMIT + (1 << 20)));
    Router::new()
        .route("/health", get(health))
        .route("/auth/session", get(session))
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route("/projects", get(list_projects).merge(upload))
        .route("/projects/folders", get(list_folders).post(create_folder))
        .route("/projects/queue", get(show_queue))
        .route("/projects/queue/start", post(start_queue))
        .route("/projects/queue/cancel", post(cancel_queue))
        .route("/projects/{id}", delete(remove_project))
        .route("/projects/{id}/folder", patch(move_project))
        .route("/projects/{id}/preview", get(preview))
        .route("/projects/{id}/model", get(preview_model))
        .route("/projects/{id}/file", get(download_project))
        .route("/projects/{id}/start", post(start_project))
        .route("/camera/snapshot", get(camera_snapshot))
        .route("/camera/stream", get(camera_stream))
}

pub fn router(app: Arc<App>) -> Router {
    let v1 = common()
        .route("/printer", get(show_printer))
        .route("/printer/config", get(show_config).put(update_config))
        .route("/printer/reconnect", post(reconnect))
        .route("/printer/commands", post(command))
        .route("/printer/diagnostics", post(diagnose))
        .route("/printer/storage", get(list_storage).delete(delete_storage))
        .route("/printer/storage/video", get(storage_video))
        .route("/timelapses", get(show_timelapses))
        .route("/timelapses/settings", put(timelapse_settings))
        .route("/timelapses/start", post(start_timelapse))
        .route("/timelapses/{id}", delete(remove_timelapse))
        .route("/timelapses/{id}/stop", post(stop_timelapse))
        .route("/timelapses/{id}/render", post(render_timelapse))
        .route("/timelapses/{id}/video", get(timelapse_video));
    let legacy = common()
        .route("/state", get(show_printer))
        .route("/config", get(show_config).post(update_config))
        .route("/reconnect", post(reconnect))
        .route("/commands", post(command));
    Router::new()
        .route("/", get(home))
        .nest("/api/v1", v1)
        .nest("/api", legacy)
        .fallback(fallback)
        .method_not_allowed_fallback(fallback)
        .layer(from_fn_with_state(app.clone(), guard))
        .with_state(app)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(HeaderName, &str)]) -> HeaderMap {
        pairs.iter().map(|(name, value)| (name.clone(), HeaderValue::from_str(value).unwrap())).collect()
    }

    #[test]
    fn ranges_follow_the_file_size() {
        let parse = |range: &str| parse_range(&headers(&[(header::RANGE, range)]), 100);
        assert_eq!(parse_range(&HeaderMap::new(), 100), Range::Whole);
        assert_eq!(parse("bytes=0-9"), Range::Part(0, 9));
        assert_eq!(parse("bytes=90-"), Range::Part(90, 99));
        assert_eq!(parse("bytes=90-500"), Range::Part(90, 99));
        assert_eq!(parse("bytes=-10"), Range::Part(90, 99));
        assert_eq!(parse("bytes=-500"), Range::Part(0, 99));
        for range in ["bytes=100-", "bytes=9-1", "bytes=-0", "bytes=-", "bytes=a-b", "bytes=0-1,5-6", "x=0-1"]
        {
            assert_eq!(parse(range), Range::Invalid, "{range}");
        }
    }

    #[test]
    fn changes_need_the_same_origin() {
        let check = |origin: &str, host: &str, expected: Option<&str>| {
            same_origin(&headers(&[(header::ORIGIN, origin), (header::HOST, host)]), expected)
        };
        assert!(check("http://10.0.0.2:3080", "10.0.0.2:3080", None));
        assert!(check("https://p2s.example", "p2s.example", None));
        assert!(!check("https://evil.example", "p2s.example", None));
        assert!(!check("null", "p2s.example", None));
        assert!(!same_origin(&headers(&[(header::HOST, "p2s.example")]), None));
        assert!(check("https://p2s.example", "internal:3080", Some("https://p2s.example")));
        assert!(!check("http://p2s.example", "p2s.example", Some("https://p2s.example")));
    }

    #[test]
    fn download_names_keep_vietnamese_and_cannot_break_the_header() {
        let value = disposition("attachment", "Vỏ \"a\"\r\n.3mf");
        assert_eq!(
            value,
            "attachment; filename=\"V_ _a___.3mf\"; filename*=UTF-8''V%E1%BB%8F%20%22a%22%0D%0A.3mf"
        );
    }
}
