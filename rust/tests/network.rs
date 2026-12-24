//! MQTT and FTPS against real mosquitto and vsftpd processes, never against a printer.
//! Run as root in a disposable container: `cargo test --test network -- --ignored`.
use p2s_control::config_store::PrinterConfig;
use p2s_control::mqtt::{ConnectFailure, Link};
use p2s_control::printer_ftp::{Kind, PrinterFtp};
use serde_json::json;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tokio::time::{sleep, timeout};

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(program: &str, args: &[&str]) {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(output.status.success(), "{program}: {}", String::from_utf8_lossy(&output.stderr));
}

fn folder(name: &str) -> PathBuf {
    let path = PathBuf::from(format!("/tmp/p2s-{name}"));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

/// A device certificate signed by a CA the client never receives, like the printer's.
fn certificate(dir: &Path) {
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let new_key = ["req", "-newkey", "rsa:2048", "-nodes"];
    let ca = ["-x509", "-keyout", &path("ca.key"), "-out", &path("ca.pem"), "-subj", "/CN=test-ca"];
    run("openssl", &[&new_key[..], &ca].concat());
    let request = ["-keyout", &path("key.pem"), "-out", &path("csr.pem"), "-subj", "/CN=test-printer"];
    run("openssl", &[&new_key[..], &request].concat());
    fs::write(dir.join("ext"), "basicConstraints=critical,CA:FALSE\n").unwrap();
    let sign = ["x509", "-req", "-in", &path("csr.pem"), "-CA", &path("ca.pem"), "-CAkey", &path("ca.key")];
    let out = ["-CAcreateserial", "-extfile", &path("ext"), "-out", &path("cert.pem")];
    run("openssl", &[&sign[..], &out].concat());
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

async fn listening(port: u16) {
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
    panic!("server did not start on {port}");
}

fn printer(code: &str, pin: Option<&str>) -> PrinterConfig {
    let mut fields = json!({ "name": "P2S", "host": "127.0.0.1", "serial": "TEST123456" });
    if let Some(pin) = pin {
        fields["fingerprint"] = json!(pin);
    }
    PrinterConfig { fields: fields.as_object().unwrap().clone(), access_code: code.into() }
}

fn broker(dir: &Path, port: u16) -> Server {
    let config = format!(
        "listener {port} 127.0.0.1\nuser root\nallow_anonymous false\npassword_file {0}/users\ncertfile {0}/cert.pem\nkeyfile {0}/key.pem\n",
        dir.display()
    );
    fs::write(dir.join("mosquitto.conf"), config).unwrap();
    let mut command = Command::new("mosquitto");
    command.arg("-c").arg(dir.join("mosquitto.conf")).stdout(Stdio::null()).stderr(Stdio::null());
    Server(command.spawn().unwrap())
}

#[tokio::test]
#[ignore = "needs mosquitto and openssl"]
async fn mqtt_pins_the_device_certificate_and_never_replays_commands() {
    let (dir, port) = (folder("mqtt"), free_port());
    certificate(&dir);
    run("mosquitto_passwd", &["-b", "-c", dir.join("users").to_str().unwrap(), "bblp", "test1234"]);
    let server = broker(&dir, port);
    listening(port).await;

    let refused = Link::connect(&printer("wrong123", None), port).await.err();
    assert_eq!(refused, Some(ConnectFailure::Authentication));

    let (link, mut reports) = Link::connect(&printer("test1234", None), port).await.ok().unwrap();
    let expected = Command::new("openssl")
        .args(["x509", "-noout", "-fingerprint", "-sha256", "-in"])
        .arg(dir.join("cert.pem"))
        .output()
        .unwrap();
    let expected = String::from_utf8(expected.stdout).unwrap();
    assert_eq!(link.fingerprint, expected.trim().split_once('=').unwrap().1);
    assert_eq!(link.certificate, fs::read_to_string(dir.join("cert.pem")).unwrap());

    // The test acts as the printer through a second client.
    let ca = dir.join("ca.pem");
    let client = |program: &str| {
        let mut command = tokio::process::Command::new(program);
        command.args(["-h", "127.0.0.1", "-p", &port.to_string(), "-u", "bblp", "-P", "test1234"]);
        command.args(["--insecure", "--cafile", ca.to_str().unwrap()]);
        command
    };
    let mut subscriber = client("mosquitto_sub");
    subscriber.args(["-t", "device/TEST123456/request", "-C", "1", "-W", "10"]).stdout(Stdio::piped());
    let subscriber = subscriber.spawn().unwrap();
    sleep(Duration::from_millis(500)).await;
    link.publish(&json!({ "pushing": { "command": "pushall" } })).await.unwrap();
    let received = subscriber.wait_with_output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&received.stdout).trim(), r#"{"pushing":{"command":"pushall"}}"#);

    // Larger than the library's default 10 KB limit.
    let report = json!({ "print": { "gcode_state": "RUNNING", "pad": "x".repeat(200_000) } }).to_string();
    fs::write(dir.join("report.json"), &report).unwrap();
    let mut publisher = client("mosquitto_pub");
    publisher.args(["-t", "device/TEST123456/report", "-f"]).arg(dir.join("report.json"));
    assert!(publisher.status().await.unwrap().success());
    let got = timeout(Duration::from_secs(5), reports.recv()).await.unwrap().unwrap();
    assert_eq!(got, report.as_bytes());

    let pinned = link.fingerprint.clone();
    drop(server);
    assert!(timeout(Duration::from_secs(5), reports.recv()).await.unwrap().is_none());
    assert_eq!(link.publish(&json!({ "late": true })).await.unwrap_err().status, 409);
    let gone = Link::connect(&printer("test1234", Some(&pinned)), port).await.err();
    assert_eq!(gone, Some(ConnectFailure::Unreachable));

    let same = broker(&dir, port);
    listening(port).await;
    assert!(Link::connect(&printer("test1234", Some(&pinned)), port).await.is_ok());
    drop(same);
    certificate(&dir);
    let _replaced = broker(&dir, port);
    listening(port).await;
    let changed = Link::connect(&printer("test1234", Some(&pinned)), port).await.err();
    assert_eq!(changed, Some(ConnectFailure::CertificateChanged));
}

#[tokio::test]
#[ignore = "needs root, vsftpd, openssl and a bblp account with password test1234"]
async fn ftps_reuses_the_tls_session_and_transfers_binary_ranges() {
    let (dir, port) = (folder("ftps"), free_port());
    certificate(&dir);
    let home = folder("ftps-home");
    fs::create_dir(home.join("cache")).unwrap();
    // CR and LF bytes reveal an ASCII-mode transfer.
    let video: Vec<u8> = (0..300_000u32).map(|i| [b'\n', b'\r', 0, 0xff, i as u8][i as usize % 5]).collect();
    fs::write(home.join("cache/Tệp thử 1.mp4"), &video).unwrap();
    run("chown", &["-R", "bblp", home.to_str().unwrap()]);
    let config = [
        "listen=YES",
        "listen_address=127.0.0.1",
        &format!("listen_port={port}"),
        "background=NO",
        "local_enable=YES",
        "write_enable=YES",
        "chroot_local_user=YES",
        "allow_writeable_chroot=YES",
        &format!("local_root={}", home.display()),
        "seccomp_sandbox=NO",
        "ssl_enable=YES",
        "implicit_ssl=YES",
        "force_local_data_ssl=YES",
        "force_local_logins_ssl=YES",
        // Printers and strict servers refuse a data channel with a fresh TLS session.
        "require_ssl_reuse=YES",
        &format!("rsa_cert_file={}/cert.pem", dir.display()),
        &format!("rsa_private_key_file={}/key.pem", dir.display()),
    ];
    fs::write(dir.join("vsftpd.conf"), config.join("\n") + "\n").unwrap();
    let _server = Server(Command::new("vsftpd").arg(dir.join("vsftpd.conf")).spawn().unwrap());
    listening(port).await;

    assert_eq!(PrinterFtp::open(&printer("wrong123", None), port).await.err().unwrap().status, 502);
    let config = printer("test1234", None);
    let mut ftp = PrinterFtp::open(&config, port).await.unwrap();
    let root = ftp.list("").await.unwrap();
    assert!(root.iter().any(|item| item.name == "cache" && item.kind == Kind::Directory), "{root:?}");
    let cache = ftp.list("cache").await.unwrap();
    let found = cache.iter().find(|item| item.name == "Tệp thử 1.mp4").unwrap();
    assert_eq!((found.kind, found.size), (Kind::File, video.len() as u64));

    let mut whole = Vec::new();
    let length = video.len() as u64;
    assert_eq!(ftp.download("cache/Tệp thử 1.mp4", 0, length, &mut whole).await.unwrap(), length);
    assert!(whole == video, "download must be byte-identical");

    let mut ftp = PrinterFtp::open(&config, port).await.unwrap();
    let mut part = Vec::new();
    assert_eq!(ftp.download("cache/Tệp thử 1.mp4", 1001, 5000, &mut part).await.unwrap(), 5000);
    assert!(part == video[1001..6001], "range must match");

    let mut ftp = PrinterFtp::open(&config, port).await.unwrap();
    fs::write(dir.join("job.3mf"), &video).unwrap();
    let mut sent = 0;
    assert!(ftp.upload(&dir.join("job.3mf"), "job.part", |bytes| sent = bytes).await.unwrap());
    assert_eq!(ftp.size("job.part").await.unwrap(), sent);
    ftp.rename("job.part", "job.gcode.3mf").await.unwrap();
    assert!(fs::read(home.join("job.gcode.3mf")).unwrap() == video, "upload must be byte-identical");
    ftp.remove("job.gcode.3mf").await.unwrap();
    assert!(!home.join("job.gcode.3mf").exists());
    assert_eq!(ftp.remove("missing.3mf").await.unwrap_err().status, 502);
}
