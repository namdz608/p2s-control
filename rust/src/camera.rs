//! The go2rtc container turns the printer's RTSPS stream into JPEG frames for the browser.
use crate::config_store::{ConfigStore, PrinterConfig};
use crate::error::{AppError, Result};
use crate::files::{atomic_write, private_directory};
use reqwest::{Client, Response, Url};
use serde_json::json;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

const FRAME_LIMIT: usize = 5 << 20;

pub struct Camera {
    config: Arc<ConfigStore>,
    directory: PathBuf,
    base: String,
    client: Client,
    /// The host and Access Code go2rtc was last given.
    applied: AsyncMutex<String>,
    viewers: Arc<Semaphore>,
}

/// An open camera response. Dropping it ends the stream and frees the viewer slot.
pub struct Feed {
    pub response: Response,
    _viewer: OwnedSemaphorePermit,
}

fn sources(config: &PrinterConfig) -> [String; 2] {
    // Validation allows only letters and digits in the Access Code, so it needs no escaping.
    let address = format!("rtsps://bblp:{}@{}:322/streaming/live/1", config.access_code, config.text("host"));
    [address, "ffmpeg:p2s#video=mjpeg".into()]
}

fn no_picture() -> AppError {
    AppError::new("Chưa nhận được camera. Bật LAN Only Liveview trên P2S và kiểm tra cổng 322.", 502)
}

impl Camera {
    pub fn new(config: Arc<ConfigStore>, directory: PathBuf, base: String, client: Client) -> Self {
        let viewers = Arc::new(Semaphore::new(3));
        Self { config, directory, base, client, applied: AsyncMutex::default(), viewers }
    }

    pub fn init(&self) -> io::Result<()> {
        private_directory(&self.directory)?;
        let streams = self.config.get().map_or(json!({}), |config| json!({ "p2s": sources(&config) }));
        let settings = json!({
            "api": { "listen": ":1984", "origin": "" },
            "rtsp": { "listen": "127.0.0.1:8554" },
            "webrtc": { "listen": "" },
            "log": { "level": "fatal" },
            "ffmpeg": { "mjpeg": "-c:v mjpeg -q:v 2 -vf scale=1920:1080:flags=lanczos,fps=5" },
            "streams": streams,
        });
        atomic_write(&self.directory.join("go2rtc.yaml"), settings.to_string().as_bytes())?;
        // go2rtc rewrites this file and drops the frame cap. The camera container
        // waits for this stamp so it starts only after the full config is in place.
        atomic_write(&self.directory.join("go2rtc.ready"), b"")
    }

    /// Tells go2rtc which printer to read, once per address and Access Code.
    pub async fn configure(&self) -> Result<()> {
        let config =
            self.config.get().ok_or_else(|| AppError::conflict("Thêm máy in trước khi mở camera."))?;
        let key = format!("{}:{}", config.text("host"), config.access_code);
        let mut applied = self.applied.lock().await;
        if *applied == key {
            return Ok(());
        }
        let unready = || AppError::new("Dịch vụ camera chưa sẵn sàng. Thử lại sau vài giây.", 503);
        let mut url = Url::parse(&format!("{}/api/streams", self.base)).map_err(|_| unready())?;
        url.query_pairs_mut().append_pair("name", "p2s");
        for source in sources(&config) {
            url.query_pairs_mut().append_pair("src", &source);
        }
        let request = self.client.put(url).timeout(Duration::from_secs(6)).send().await;
        if !request.is_ok_and(|response| response.status().is_success()) {
            return Err(unready());
        }
        *applied = key;
        Ok(())
    }

    pub async fn open(&self, stream: bool) -> Result<Feed> {
        let viewer = self
            .viewers
            .clone()
            .try_acquire_owned()
            .map_err(|_| AppError::new("Camera đã có 3 lượt xem. Đóng một cửa sổ để tiếp tục.", 429))?;
        let path = match stream {
            true => "stream.mjpeg?src=p2s",
            false => "frame.jpeg?src=p2s&width=1920&height=1080",
        };
        let opening = async {
            self.configure().await.ok()?;
            let response = self.client.get(format!("{}/api/{path}", self.base)).send().await.ok()?;
            response.status().is_success().then_some(response)
        };
        let response = timeout(Duration::from_secs(20), opening).await.ok().flatten();
        Ok(Feed { response: response.ok_or_else(no_picture)?, _viewer: viewer })
    }

    /// One complete JPEG for the timelapse.
    pub async fn capture(&self) -> Result<Vec<u8>> {
        let reading = async {
            let mut feed = self.open(false).await?;
            let kind = feed.response.headers().get("content-type").and_then(|kind| kind.to_str().ok());
            if !kind.is_some_and(|kind| kind.to_ascii_lowercase().starts_with("image/jpeg")) {
                return Err(AppError::new("Camera chưa trả về ảnh JPEG hợp lệ.", 502));
            }
            let mut data = Vec::new();
            while let Some(chunk) = feed.response.chunk().await.map_err(|_| no_picture())? {
                data.extend_from_slice(&chunk);
                if data.len() > FRAME_LIMIT {
                    return Err(AppError::new("Ảnh camera vượt giới hạn 5 MB.", 502));
                }
            }
            if data.len() < 4 || !data.starts_with(&[0xff, 0xd8]) || !data.ends_with(&[0xff, 0xd9]) {
                return Err(AppError::new("Ảnh camera bị thiếu hoặc không hợp lệ.", 502));
            }
            Ok(data)
        };
        timeout(Duration::from_secs(15), reading).await.unwrap_or_else(|_| Err(no_picture()))
    }
}
