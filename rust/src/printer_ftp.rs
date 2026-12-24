//! Implicit FTPS to the printer's USB storage.
use crate::config_store::PrinterConfig;
use crate::error::{AppError, Result};
use crate::tls;
use std::future::Future;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use suppaftp::list::{File, ListParser};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream};
use suppaftp::types::FileType;
use suppaftp::FtpError;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_rustls::TlsConnector;

pub const FTPS_PORT: u16 = 990;
const IDLE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Directory,
    File,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub name: String,
    pub kind: Kind,
    pub size: u64,
    /// Only MLSD gives a time with a known zone; LIST leaves this empty.
    pub modified: Option<SystemTime>,
}

fn unreachable_error() -> AppError {
    AppError::new(
        "Không truy cập được USB máy in qua FTPS cổng 990. Kiểm tra Developer Mode, USB và kết nối.",
        502,
    )
}

async fn step<T, E>(work: impl Future<Output = std::result::Result<T, E>>) -> Result<T> {
    match tokio::time::timeout(IDLE, work).await {
        Ok(Ok(value)) => Ok(value),
        _ => Err(unreachable_error()),
    }
}

pub struct PrinterFtp(AsyncRustlsFtpStream);

impl PrinterFtp {
    pub async fn open(config: &PrinterConfig, port: u16) -> Result<Self> {
        let host = config.text("host");
        if host.is_empty() || config.access_code.is_empty() {
            return Err(AppError::conflict("Chưa lưu máy in. Vào Kết nối máy in trước khi kiểm tra USB."));
        }
        let (tls_config, _) = tls::client(None).map_err(|_| unreachable_error())?;
        let connector = AsyncRustlsConnector::from(TlsConnector::from(tls_config));
        let mut ftp =
            step(AsyncRustlsFtpStream::connect_secure_implicit((host, port), connector, host)).await?;
        // Some printers announce an address that is only valid on their own network.
        ftp.set_passive_nat_workaround(true);
        step(ftp.login("bblp", config.access_code.as_str())).await?;
        step(ftp.custom_command("PBSZ 0", &[suppaftp::Status::CommandOk])).await?;
        step(ftp.custom_command("PROT P", &[suppaftp::Status::CommandOk])).await?;
        // The library starts in ASCII mode, which would corrupt 3MF and video files.
        step(ftp.transfer_type(FileType::Binary)).await?;
        Ok(Self(ftp))
    }

    pub async fn list(&mut self, directory: &str) -> Result<Vec<Listed>> {
        // Firmware that ignores OPTS still lists files, so its refusal is not an error.
        optional(self.0.opts("UTF8", Some("ON"))).await?;
        let features = optional(self.0.feat()).await?.unwrap_or_default();
        if features.keys().any(|name| name.eq_ignore_ascii_case("MLST")) {
            let path = Some(directory).filter(|path| !path.is_empty());
            let lines = step(self.0.mlsd(path)).await?;
            return Ok(lines.iter().filter_map(|l| ListParser::parse_mlsd(l).ok()).map(mlsd_entry).collect());
        }
        let all = format!("-a {directory}");
        let lines = match optional(self.0.list(Some(all.trim_end()))).await? {
            Some(lines) => lines,
            None => step(self.0.list(Some(directory).filter(|path| !path.is_empty()))).await?,
        };
        Ok(lines.iter().filter_map(|l| File::from_str(l).ok()).map(|f| entry(&f)).collect())
    }

    pub async fn remove(&mut self, file: &str) -> Result<()> {
        step(self.0.rm(file)).await
    }

    pub async fn size(&mut self, path: &str) -> Result<u64> {
        step(self.0.size(path)).await.map(|size| size as u64)
    }

    pub async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        step(self.0.rename(from, to)).await
    }

    /// Returns false when the data was sent but the control connection did not confirm it.
    pub async fn upload(&mut self, local: &Path, remote: &str, progress: impl FnMut(u64)) -> Result<bool> {
        let mut source = tokio::fs::File::open(local)
            .await
            .map_err(|_| AppError::new("Không đọc được tệp in để gửi.", 500))?;
        let mut target = step(self.0.put_with_stream(remote)).await?;
        copy(&mut source, &mut target, progress).await?;
        match tokio::time::timeout(IDLE, target.finish()).await {
            Ok(Ok(())) => Ok(true),
            Ok(Err(FtpError::UnexpectedResponse(_))) => Err(unreachable_error()),
            _ => Ok(false),
        }
    }

    /// Copies `length` bytes from `start`. Returns how many arrived before the end of the file.
    pub async fn download<W: AsyncWrite + Unpin>(
        &mut self,
        file: &str,
        start: u64,
        length: u64,
        target: &mut W,
    ) -> Result<u64> {
        if start > 0 {
            let offset = usize::try_from(start).map_err(|_| unreachable_error())?;
            step(self.0.resume_transfer(offset)).await?;
        }
        let source = step(self.0.retr_as_stream(file)).await?;
        // Dropping the client afterwards ends a partial transfer.
        copy(&mut source.take(length), target, |_| {}).await
    }
}

/// Separates "the printer refused this command" (None) from a lost connection (error).
async fn optional<T>(work: impl Future<Output = suppaftp::FtpResult<T>>) -> Result<Option<T>> {
    match tokio::time::timeout(IDLE, work).await {
        Ok(Ok(value)) => Ok(Some(value)),
        Ok(Err(FtpError::UnexpectedResponse(_))) => Ok(None),
        _ => Err(unreachable_error()),
    }
}

/// The timeout covers each read and write, so a large file may take as long as it needs.
async fn copy<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    source: &mut R,
    target: &mut W,
    mut progress: impl FnMut(u64),
) -> Result<u64> {
    let mut buffer = vec![0; 64 * 1024];
    let mut total = 0;
    loop {
        let count = step(source.read(&mut buffer)).await?;
        if count == 0 {
            step(target.flush()).await?;
            return Ok(total);
        }
        step(target.write_all(&buffer[..count])).await?;
        total += count as u64;
        progress(total);
    }
}

fn entry(file: &File) -> Listed {
    let kind = match () {
        () if file.is_directory() => Kind::Directory,
        () if file.is_file() => Kind::File,
        () => Kind::Other,
    };
    Listed { name: file.name().to_string(), kind, size: file.size() as u64, modified: None }
}

fn mlsd_entry(file: File) -> Listed {
    let modified = Some(file.modified()).filter(|time| *time > UNIX_EPOCH);
    Listed { modified, ..entry(&file) }
}
