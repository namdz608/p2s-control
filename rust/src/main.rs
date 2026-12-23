use p2s_control::server::{build, serve, Options};
use std::io;
use tokio::net::TcpListener;
use tokio::signal::unix::{signal, SignalKind};

#[tokio::main]
async fn main() -> io::Result<()> {
    let port = match std::env::var("PORT") {
        Ok(port) => port.parse().map_err(|_| io::Error::other("PORT không hợp lệ."))?,
        Err(_) => 3080u16,
    };
    let app = build(Options::from_environment()?)?;
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    println!("P2S Control đã sẵn sàng tại cổng {port}");
    let (mut terminate, mut interrupt) =
        (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let stop = async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    };
    serve(app, listener, stop).await
}
