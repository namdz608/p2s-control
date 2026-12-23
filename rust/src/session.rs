//! Signed login sessions, compatible with sessions.json from the Node server.
use crate::files::{atomic_write, random};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde_json::{json, Map, Value};
use sha2::Sha256;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SESSION_TTL_SECONDS: i64 = 12 * 3600;
const MAX_SESSIONS: usize = 32;

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

pub struct Sessions {
    mac: Hmac<Sha256>,
    file: PathBuf,
    /// Oldest first, so the first entry is evicted when the list is full.
    entries: Vec<(String, i64)>,
}

impl Sessions {
    pub fn open(key: &[u8], file: PathBuf) -> io::Result<Self> {
        let invalid = || io::Error::new(ErrorKind::InvalidData, "Không đọc được phiên đăng nhập.");
        let mac = Hmac::new_from_slice(key).map_err(|_| invalid())?;
        let saved: Map<String, Value> = match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text).map_err(|_| invalid())?,
            Err(error) if error.kind() == ErrorKind::NotFound => Map::new(),
            Err(error) => return Err(error),
        };
        let now = now_ms();
        let entries = saved
            .into_iter()
            .filter_map(|(id, expires)| Some((id, expires.as_f64()? as i64)))
            .filter(|(_, expires)| *expires >= now)
            .collect();
        Ok(Self { mac, file, entries })
    }

    fn persist(&self) -> io::Result<()> {
        let saved: Map<String, Value> =
            self.entries.iter().map(|(id, expires)| (id.clone(), json!(expires))).collect();
        atomic_write(&self.file, Value::Object(saved).to_string().as_bytes())
    }

    /// Returns the session id when the signature is valid and the session has not expired.
    pub fn find(&mut self, token: &str) -> Option<String> {
        let (id, signature) = token.trim().split_once('.')?;
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        self.mac.clone().chain_update(id).verify_slice(&signature).ok()?;
        let index = self.entries.iter().position(|(known, _)| known == id)?;
        if self.entries[index].1 < now_ms() {
            self.entries.remove(index);
            let _ = self.persist();
            return None;
        }
        Some(id.to_string())
    }

    pub fn create(&mut self) -> io::Result<String> {
        let now = now_ms();
        self.entries.retain(|(_, expires)| *expires >= now);
        if self.entries.len() >= MAX_SESSIONS {
            self.entries.remove(0);
        }
        let id = URL_SAFE_NO_PAD.encode(random::<32>()?);
        self.entries.push((id.clone(), now + SESSION_TTL_SECONDS * 1000));
        self.persist()?;
        let signature = self.mac.clone().chain_update(&id).finalize().into_bytes();
        Ok(format!("{id}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }

    pub fn remove(&mut self, token: &str) -> io::Result<()> {
        if let Some(id) = self.find(token) {
            self.entries.retain(|(known, _)| *known != id);
            self.persist()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_survive_restart_and_reject_tampering() {
        let file = std::env::temp_dir().join(format!("p2s-{}.json", hex::encode(random::<6>().unwrap())));
        let mut sessions = Sessions::open(&[7; 32], file.clone()).unwrap();
        let token = sessions.create().unwrap();
        let mut restarted = Sessions::open(&[7; 32], file.clone()).unwrap();
        assert!(restarted.find(&token).is_some());
        assert!(restarted.find(&format!("x{token}")).is_none());
        assert!(restarted.find("").is_none());
        assert!(Sessions::open(&[8; 32], file.clone()).unwrap().find(&token).is_none());
        restarted.remove(&token).unwrap();
        assert!(Sessions::open(&[7; 32], file.clone()).unwrap().find(&token).is_none());
        for _ in 0..40 {
            restarted.create().unwrap();
        }
        assert_eq!(restarted.entries.len(), MAX_SESSIONS);
        std::fs::remove_file(file).unwrap();
    }
}
