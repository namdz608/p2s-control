//! Printer settings, encrypted exactly as the Node server stores them.
use crate::error::{AppError, Result};
use crate::files::{atomic_write, create_private, private_directory, random};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use serde_json::{json, Map, Value};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::net::Ipv4Addr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

#[derive(Clone, Debug, PartialEq)]
pub struct PrinterConfig {
    /// name, host, serial and, once pinned, certificate and fingerprint.
    pub fields: Map<String, Value>,
    pub access_code: String,
}

impl PrinterConfig {
    pub fn text(&self, key: &str) -> &str {
        self.fields.get(key).and_then(Value::as_str).unwrap_or("")
    }
    fn same_printer(&self, other: &Self) -> bool {
        self.text("host") == other.text("host") && self.text("serial") == other.text("serial")
    }
}

pub struct ConfigStore {
    pub directory: PathBuf,
    pub key: [u8; 32],
    file: PathBuf,
    value: Mutex<Option<PrinterConfig>>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message)
}

impl ConfigStore {
    pub fn open(directory: &Path) -> io::Result<Self> {
        private_directory(directory)?;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
        let key_path = directory.join("master.key");
        match create_private(&key_path) {
            Ok(mut file) => file.write_all(&random::<32>()?)?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let key: [u8; 32] =
            fs::read(&key_path)?.try_into().map_err(|_| invalid("Khóa dữ liệu không hợp lệ."))?;
        let file = directory.join("printer.json");
        let value = match fs::read(&file) {
            Ok(saved) => Some(decrypt(&key, &saved).ok_or_else(|| {
                invalid("Không đọc được cấu hình máy in. Giữ lại cả master.key khi phục hồi dữ liệu.")
            })?),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self { directory: directory.into(), key, file, value: Mutex::new(value) })
    }

    fn lock(&self) -> MutexGuard<'_, Option<PrinterConfig>> {
        self.value.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn get(&self) -> Option<PrinterConfig> {
        self.lock().clone()
    }

    /// The settings the browser may see: no Access Code and no certificate.
    pub fn public(&self) -> Value {
        let Some(config) = self.get() else {
            return json!({
                "configured": false, "name": "Bambu Lab P2S", "host": "", "serial": "", "hasAccessCode": false,
            });
        };
        let mut fields = config.fields;
        fields.shift_remove("certificate");
        fields.insert("configured".into(), json!(true));
        fields.insert("hasAccessCode".into(), json!(!config.access_code.is_empty()));
        Value::Object(fields)
    }

    pub fn save(&self, input: &Value) -> Result<()> {
        let mut current = self.lock();
        let mut next = validate_config(input, current.as_ref())?;
        if let Some(previous) = current.as_ref().filter(|p| p.same_printer(&next)) {
            for key in ["certificate", "fingerprint"] {
                if let Some(value) = previous.fields.get(key) {
                    next.fields.insert(key.into(), value.clone());
                }
            }
        }
        self.persist(&next)?;
        *current = Some(next);
        Ok(())
    }

    /// Pin the certificate unless the settings changed while the connection was opening.
    pub fn pin(&self, certificate: &str, fingerprint: &str, identity: &PrinterConfig) -> Result<bool> {
        let mut current = self.lock();
        let Some(mut next) = current.clone() else {
            return Ok(false);
        };
        if !next.same_printer(identity) || next.access_code != identity.access_code {
            return Ok(false);
        }
        next.fields.insert("certificate".into(), json!(certificate));
        next.fields.insert("fingerprint".into(), json!(fingerprint));
        self.persist(&next)?;
        *current = Some(next);
        Ok(true)
    }

    fn persist(&self, config: &PrinterConfig) -> Result<()> {
        let failed = || AppError::new("Không lưu được cấu hình máy in.", 500);
        let iv = random::<12>().map_err(|_| failed())?;
        let sealed = Aes256Gcm::new(&self.key.into())
            .encrypt(Nonce::from_slice(&iv), config.access_code.as_bytes())
            .map_err(|_| failed())?;
        let (data, tag) = sealed.split_at(sealed.len() - 16);
        let saved = json!({
            "printer": config.fields,
            "secret": { "iv": hex::encode(iv), "tag": hex::encode(tag), "data": hex::encode(data) },
        });
        atomic_write(&self.file, saved.to_string().as_bytes()).map_err(|_| failed())
    }
}

fn decrypt(key: &[u8; 32], saved: &[u8]) -> Option<PrinterConfig> {
    let saved: Value = serde_json::from_slice(saved).ok()?;
    let part = |name: &str| hex::decode(saved["secret"][name].as_str()?).ok();
    let (iv, tag, mut sealed) = (part("iv")?, part("tag")?, part("data")?);
    if iv.len() != 12 || tag.len() != 16 {
        return None;
    }
    sealed.extend(tag);
    let plain = Aes256Gcm::new(key.into()).decrypt(Nonce::from_slice(&iv), sealed.as_slice()).ok()?;
    Some(PrinterConfig {
        fields: saved["printer"].as_object()?.clone(),
        access_code: String::from_utf8(plain).ok()?,
    })
}

pub fn validate_config(input: &Value, previous: Option<&PrinterConfig>) -> Result<PrinterConfig> {
    if !input.is_object() {
        return Err(AppError::bad("Thông tin kết nối không hợp lệ."));
    }
    let field = |key: &str| match &input[key] {
        Value::String(s) => s.clone(),
        Value::Null | Value::Bool(false) => String::new(),
        other => other.to_string(),
    };
    let host = field("host").trim().to_string();
    let private = host.parse::<Ipv4Addr>().is_ok_and(|ip| {
        let [a, b, ..] = ip.octets();
        ip.is_private() || (a == 100 && (64..=127).contains(&b))
    });
    if !private {
        return Err(AppError::bad("Nhập IPv4 nội bộ hoặc VPN của máy in, ví dụ 192.168.1.25."));
    }
    let alphanumeric = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric());
    let serial = field("serial").trim().to_string();
    if !(8..=32).contains(&serial.len()) || !alphanumeric(&serial) {
        return Err(AppError::bad("Số serial phải gồm 8–32 chữ và số."));
    }
    let mut access_code = field("accessCode");
    if access_code.is_empty() {
        let same = previous.filter(|p| p.text("host") == host && p.text("serial") == serial);
        access_code = same.map(|p| p.access_code.clone()).unwrap_or_default();
    }
    if access_code.len() != 8 || !alphanumeric(&access_code) {
        return Err(AppError::bad("Access Code gồm đúng 8 chữ hoặc số, lấy từ màn hình máy in."));
    }
    let name = Some(field("name")).filter(|n| !n.is_empty()).unwrap_or_else(|| "Bambu Lab P2S".into());
    let name: String = name.trim().chars().take(60).collect();
    let mut fields = Map::new();
    fields.insert("name".into(), json!(name));
    fields.insert("host".into(), json!(host));
    fields.insert("serial".into(), json!(serial));
    Ok(PrinterConfig { fields, access_code })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(host: &str, code: &str) -> Value {
        json!({ "name": "P2S", "host": host, "serial": "TEST123456", "accessCode": code })
    }

    #[test]
    fn saves_encrypted_and_reopens_with_pinned_certificate() {
        let dir = std::env::temp_dir().join(format!("p2s-{}", hex::encode(random::<6>().unwrap())));
        let store = ConfigStore::open(&dir).unwrap();
        store.save(&input("192.168.1.20", "abcd1234")).unwrap();
        assert!(store.pin("PEM", "AA:BB", &store.get().unwrap()).unwrap());
        assert!(!fs::read_to_string(dir.join("printer.json")).unwrap().contains("abcd1234"));
        let mode = fs::metadata(dir.join("printer.json")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let reopened = ConfigStore::open(&dir).unwrap();
        assert_eq!(reopened.get(), store.get());
        assert!(!reopened.public().to_string().contains("abcd1234"));
        assert!(reopened.public().get("certificate").is_none());

        // An empty code keeps the old one only for the same printer.
        reopened.save(&input("192.168.1.20", "")).unwrap();
        assert_eq!(reopened.get().unwrap().text("fingerprint"), "AA:BB");
        assert_eq!(reopened.save(&input("192.168.1.21", "")).unwrap_err().status, 400);
        fs::write(dir.join("master.key"), [1; 32]).unwrap();
        assert!(ConfigStore::open(&dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn accepts_only_lan_and_vpn_addresses() {
        for host in ["10.0.0.2", "172.16.0.2", "192.168.1.2", "100.64.0.2"] {
            assert!(validate_config(&input(host, "abcd1234"), None).is_ok(), "{host}");
        }
        for host in ["8.8.8.8", "169.254.169.254", "127.0.0.1", "172.32.0.1", "100.128.0.1", "printer"] {
            assert!(validate_config(&input(host, "abcd1234"), None).is_err(), "{host}");
        }
    }

    /// Reads files written by the Node server; see the compatibility command in the PR.
    #[test]
    #[ignore = "needs P2S_NODE_FIXTURE"]
    fn reads_node_data() {
        let dir = PathBuf::from(std::env::var("P2S_NODE_FIXTURE").unwrap());
        let store = ConfigStore::open(&dir).unwrap();
        let config = store.get().unwrap();
        assert_eq!((config.text("host"), config.access_code.as_str()), ("192.168.1.20", "test1234"));
        assert_eq!(config.text("fingerprint"), "AA:BB");
        let mut sessions = crate::session::Sessions::open(&store.key, dir.join("sessions.json")).unwrap();
        let token = fs::read_to_string(dir.join("token.txt")).unwrap();
        assert!(sessions.find(&token).is_some());
        // Rewrite both so Node can check the opposite direction.
        store.save(&input("192.168.1.20", "rust5678")).unwrap();
        fs::write(dir.join("token.txt"), sessions.create().unwrap()).unwrap();
    }
}
