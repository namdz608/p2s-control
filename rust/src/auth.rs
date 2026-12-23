//! One shared password, signed sessions and a limit on wrong guesses per address.
use crate::error::{AppError, Result};
use crate::files::random;
use crate::session::Sessions;
use regex::Regex;
use scrypt::{scrypt, Params};
use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

const ATTEMPTS: u32 = 10;
const WINDOW: Duration = Duration::from_secs(900);

pub struct Auth {
    salt: [u8; 16],
    hash: [u8; 32],
    sessions: Mutex<Sessions>,
    attempts: Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

fn hash(password: &str, salt: &[u8]) -> [u8; 32] {
    let mut output = [0; 32];
    let params = Params::new(14, 8, 1).expect("fixed scrypt parameters are valid");
    scrypt(password.as_bytes(), salt, &params, &mut output).expect("the output length is valid");
    output
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Auth {
    pub fn open(password: &str, key: &[u8], sessions: PathBuf) -> io::Result<Self> {
        let sample = Regex::new("(?i)change.?me|your.?password").expect("the pattern is valid");
        if password.chars().count() < 8 || sample.is_match(password) {
            return Err(io::Error::other(
                "APP_PASSWORD phải dài ít nhất 8 ký tự và không dùng mật khẩu mẫu.",
            ));
        }
        let salt = random()?;
        Ok(Self {
            hash: hash(password, &salt),
            salt,
            sessions: Mutex::new(Sessions::open(key, sessions)?),
            attempts: Mutex::default(),
        })
    }

    pub fn valid(&self, token: &str) -> bool {
        lock(&self.sessions).find(token).is_some()
    }

    /// Slow by design; run off the async threads.
    pub fn login(&self, password: Option<&str>, address: IpAddr) -> Result<String> {
        {
            // Counted before checking, so parallel guesses cannot pass the limit.
            let mut attempts = lock(&self.attempts);
            let now = Instant::now();
            attempts.retain(|_, (_, until)| *until > now);
            let (count, _) = attempts.entry(address).or_insert((0, now + WINDOW));
            if *count >= ATTEMPTS {
                return Err(AppError::new("Đăng nhập sai nhiều lần. Thử lại sau 15 phút.", 429));
            }
            *count += 1;
        }
        let password = password.filter(|password| password.chars().count() <= 256);
        let correct = password.is_some_and(|p| hash(p, &self.salt).ct_eq(&self.hash).into());
        if !correct {
            return Err(AppError::new("Mật khẩu không đúng.", 401));
        }
        lock(&self.attempts).remove(&address);
        lock(&self.sessions).create().map_err(|_| AppError::new("Không lưu được phiên đăng nhập.", 500))
    }

    pub fn logout(&self, token: &str) {
        let _ = lock(&self.sessions).remove(token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(password: &str) -> io::Result<Auth> {
        let name = format!("p2s-{}.json", hex::encode(random::<6>().unwrap()));
        Auth::open(password, &[7; 32], std::env::temp_dir().join(name))
    }

    #[test]
    fn rejects_weak_passwords_and_limits_guesses_per_address() {
        for password in ["", "short12", "please-change-me", "YourPassword1"] {
            assert!(open(password).is_err(), "{password}");
        }
        let auth = open("mật-khẩu-thử").unwrap();
        let (guesser, owner) = ("10.0.0.1".parse().unwrap(), "10.0.0.2".parse().unwrap());
        for _ in 0..ATTEMPTS {
            assert_eq!(auth.login(Some("wrong"), guesser).unwrap_err().status, 401);
        }
        assert_eq!(auth.login(Some("mật-khẩu-thử"), guesser).unwrap_err().status, 429);
        assert_eq!(auth.login(None, owner).unwrap_err().status, 401);
        let token = auth.login(Some("mật-khẩu-thử"), owner).unwrap();
        assert!(auth.valid(&token));
        auth.logout(&token);
        assert!(!auth.valid(&token));
    }
}
