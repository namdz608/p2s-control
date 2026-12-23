//! Builds the services from the environment and runs them until the container stops.
use crate::auth::Auth;
use crate::camera::Camera;
use crate::config_store::ConfigStore;
use crate::diagnostics::Diagnostics;
use crate::http::{router, App, Site};
use crate::library::Library;
use crate::mqtt::MQTT_PORT;
use crate::printer::Printer;
use crate::printer_ftp::FTPS_PORT;
use crate::settings::Settings;
use crate::storage::Storage;
use crate::timelapse::Timelapse;
use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use std::future::{Future, IntoFuture};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::{interval, timeout};

pub struct Options {
    pub data: PathBuf,
    pub camera_directory: PathBuf,
    pub camera_url: String,
    pub web: PathBuf,
    pub password: String,
    pub secure_cookies: bool,
    pub public_origin: Option<String>,
    pub mqtt_port: u16,
    pub ftps_port: u16,
    pub catalog: String,
}

impl Options {
    pub fn from_environment() -> io::Result<Self> {
        let read = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let or = |name: &str, default: &str| read(name).unwrap_or_else(|| default.into());
        let password = match read("APP_PASSWORD_BASE64") {
            None => read("APP_PASSWORD").unwrap_or_default(),
            Some(encoded) => STANDARD
                .decode(encoded.trim())
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| io::Error::other("APP_PASSWORD_BASE64 không hợp lệ."))?,
        };
        let public_origin = match read("PUBLIC_ORIGIN") {
            None => None,
            Some(origin) => {
                let origin =
                    Url::parse(&origin).map_err(|_| io::Error::other("PUBLIC_ORIGIN không hợp lệ."))?;
                Some(origin.origin().ascii_serialization())
            }
        };
        let port =
            |name: &str, default: u16| read(name).and_then(|port| port.parse().ok()).unwrap_or(default);
        Ok(Self {
            data: or("DATA_DIR", "/app/data").into(),
            camera_directory: or("CAMERA_CONFIG_DIR", "/app/camera").into(),
            camera_url: or("CAMERA_URL", "http://camera:1984"),
            web: or("WEB_DIR", "/app").into(),
            password,
            secure_cookies: read("SECURE_COOKIES").as_deref() == Some("true"),
            public_origin,
            mqtt_port: port("PRINTER_MQTT_PORT", MQTT_PORT),
            ftps_port: port("PRINTER_FTPS_PORT", FTPS_PORT),
            catalog: "https://e.bambulab.com".into(),
        })
    }
}

pub fn build(options: Options) -> io::Result<Arc<App>> {
    crate::tls::install_provider();
    let client = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(6))
        .build()
        .map_err(io::Error::other)?;
    let config = Arc::new(ConfigStore::open(&options.data)?);
    let auth = Auth::open(&options.password, &config.key, options.data.join("sessions.json"))?;
    let printer = Printer::new(config.clone(), options.mqtt_port);
    let storage = Arc::new(Storage::new(printer.clone(), options.ftps_port));
    let library = Library::open(&options.data, printer.clone(), storage)?;
    let camera = Camera::new(config, options.camera_directory, options.camera_url, client.clone());
    let camera = Arc::new(camera);
    camera.init()?;
    let timelapse = Timelapse::open(&options.data, camera.clone(), library.clone())?;
    let settings =
        Settings { printer: printer.clone(), camera: camera.clone(), timelapse: timelapse.clone() };
    Ok(Arc::new(App {
        diagnostics: Arc::new(Diagnostics::new(printer.clone(), client, options.catalog)),
        settings: Arc::new(settings),
        site: Site::open(&options.web)?,
        auth: Arc::new(auth),
        secure_cookies: options.secure_cookies,
        public_origin: options.public_origin,
        printer,
        library,
        camera,
        timelapse,
    }))
}

/// Serves until `stop` resolves, then cancels the queue and saves the timelapse.
pub async fn serve(
    app: Arc<App>,
    listener: TcpListener,
    stop: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    app.printer.start();
    let printer = app.printer.clone();
    let ticks = tokio::spawn(async move {
        let mut clock = interval(Duration::from_millis(250));
        loop {
            clock.tick().await;
            printer.tick().await;
        }
    });
    let library = app.library.clone();
    let queue = tokio::spawn(async move {
        let mut clock = interval(Duration::from_secs(2));
        loop {
            clock.tick().await;
            library.tick_queue();
        }
    });
    let timelapse = app.timelapse.clone();
    let recorder = tokio::spawn(async move {
        let mut clock = interval(Duration::from_secs(2));
        loop {
            clock.tick().await;
            timelapse.tick().await;
        }
    });
    let (stopped, stopping) = oneshot::channel();
    let closing = app.clone();
    let shutdown = async move {
        stop.await;
        let _ = stopped.send(());
        closing.library.cancel_queue();
        closing.timelapse.close().await;
        closing.printer.close();
    };
    let service = router(app).into_make_service_with_connect_info::<SocketAddr>();
    let server = axum::serve(listener, service).with_graceful_shutdown(shutdown).into_future();
    tokio::pin!(server);
    let result = tokio::select! {
        result = &mut server => result,
        // Live camera streams never end by themselves, so waiting for them has a limit.
        _ = stopping => timeout(Duration::from_secs(5), &mut server).await.unwrap_or(Ok(())),
    };
    for task in [ticks, queue, recorder] {
        task.abort();
    }
    result
}
