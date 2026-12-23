use std::fmt;

/// An error whose message is safe to show in the web UI.
#[derive(Debug, Clone, PartialEq)]
pub struct AppError {
    pub message: String,
    pub status: u16,
}

pub type Result<T> = std::result::Result<T, AppError>;

impl AppError {
    pub fn new(message: impl Into<String>, status: u16) -> Self {
        Self { message: message.into(), status }
    }
    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(message, 400)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(message, 409)
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AppError {}
