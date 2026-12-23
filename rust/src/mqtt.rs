//! One MQTT session with the printer. A lost session is never reused: rumqttc would replay unsent
//! commands after reconnecting, and a late heat or print command is dangerous.
use crate::config_store::PrinterConfig;
use crate::error::{AppError, Result};
use crate::files::random;
use crate::tls;
use rumqttc::{
    AsyncClient, ConnectReturnCode, ConnectionError, Event, EventLoop, MqttOptions, Outgoing, Packet, QoS,
    SubscribeReasonCode, TlsConfiguration, Transport,
};
use serde_json::Value;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub const MQTT_PORT: u16 = 8883;
const MAX_REPORT: usize = 1024 * 1024;

#[derive(Debug, PartialEq)]
pub enum ConnectFailure {
    CertificateChanged,
    Authentication,
    Subscribe,
    Unreachable,
}

pub struct Link {
    client: AsyncClient,
    request_topic: String,
    sent: watch::Receiver<u64>,
    publishing: Mutex<()>,
    reader: JoinHandle<()>,
    pub certificate: String,
    pub fingerprint: String,
}

impl Drop for Link {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Link {
    /// Connects, logs in and subscribes. The receiver yields reports and closes when the link is lost.
    pub async fn connect(
        config: &PrinterConfig,
        port: u16,
    ) -> std::result::Result<(Self, mpsc::Receiver<Vec<u8>>), ConnectFailure> {
        let pinned = Some(config.text("fingerprint").to_string()).filter(|pin| !pin.is_empty());
        let (tls_config, verifier) = tls::client(pinned).map_err(|_| ConnectFailure::Unreachable)?;
        let id = random::<6>().map_err(|_| ConnectFailure::Unreachable)?;
        let mut options = MqttOptions::new(format!("p2s-web-{}", hex::encode(id)), config.text("host"), port);
        options
            .set_credentials("bblp", &config.access_code)
            .set_keep_alive(Duration::from_secs(30))
            .set_clean_session(true)
            .set_max_packet_size(8 * MAX_REPORT, MAX_REPORT)
            .set_transport(Transport::Tls(TlsConfiguration::Rustls(tls_config)));
        let (client, mut events) = AsyncClient::new(options, 16);
        events.network_options.set_connection_timeout(8);

        let report_topic = format!("device/{}/report", config.text("serial"));
        let opened = timeout(Duration::from_secs(15), open(&client, &mut events, &report_topic)).await;
        if verifier.changed() {
            return Err(ConnectFailure::CertificateChanged);
        }
        opened.unwrap_or(Err(ConnectFailure::Unreachable))?;
        let der = verifier.certificate().ok_or(ConnectFailure::Unreachable)?;

        let (sent_tx, sent) = watch::channel(0);
        let (reports_tx, reports) = mpsc::channel(64);
        let link = Self {
            client,
            request_topic: format!("device/{}/request", config.text("serial")),
            sent,
            publishing: Mutex::new(()),
            certificate: tls::pem(der),
            fingerprint: tls::fingerprint(der),
            reader: tokio::spawn(async move {
                // Sending is a side effect, so it stays out of the match guard.
                #[allow(clippy::collapsible_match)]
                while let Ok(event) = events.poll().await {
                    match event {
                        Event::Outgoing(Outgoing::Publish(_)) => sent_tx.send_modify(|count| *count += 1),
                        Event::Incoming(Packet::Publish(message))
                            if message.topic == report_topic && message.payload.len() <= MAX_REPORT =>
                        {
                            if reports_tx.send(message.payload.to_vec()).await.is_err() {
                                return;
                            }
                        }
                        _ => {}
                    }
                }
            }),
        };
        Ok((link, reports))
    }

    /// Returns once the command has been handed to the socket, not merely queued.
    pub async fn publish(&self, payload: &Value) -> Result<()> {
        let send = async {
            let _one_at_a_time = self.publishing.lock().await;
            let mut sent = self.sent.clone();
            let before = *sent.borrow_and_update();
            let lost = || AppError::conflict("Máy in chưa kết nối.");
            self.client
                .publish(&self.request_topic, QoS::AtMostOnce, false, payload.to_string())
                .await
                .map_err(|_| lost())?;
            sent.wait_for(|count| *count > before).await.map_err(|_| lost())?;
            Ok(())
        };
        timeout(Duration::from_secs(6), send)
            .await
            .unwrap_or_else(|_| Err(AppError::new("Gửi lệnh quá thời gian chờ.", 504)))
    }
}

async fn open(
    client: &AsyncClient,
    events: &mut EventLoop,
    topic: &str,
) -> std::result::Result<(), ConnectFailure> {
    loop {
        match events.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                client.subscribe(topic, QoS::AtMostOnce).await.map_err(|_| ConnectFailure::Subscribe)?
            }
            Ok(Event::Incoming(Packet::SubAck(ack))) => {
                let accepted = ack.return_codes.iter().all(|c| matches!(c, SubscribeReasonCode::Success(_)));
                return if accepted { Ok(()) } else { Err(ConnectFailure::Subscribe) };
            }
            Ok(_) => {}
            Err(ConnectionError::ConnectionRefused(
                ConnectReturnCode::BadUserNamePassword | ConnectReturnCode::NotAuthorized,
            )) => return Err(ConnectFailure::Authentication),
            Err(_) => return Err(ConnectFailure::Unreachable),
        }
    }
}
