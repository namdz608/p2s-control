//! Changing or reopening the printer connection, only while nothing depends on it.
use crate::camera::Camera;
use crate::error::{AppError, Result};
use crate::printer::Printer;
use crate::timelapse::Timelapse;
use serde_json::Value;
use std::sync::Arc;

pub struct Settings {
    pub printer: Arc<Printer>,
    pub camera: Arc<Camera>,
    pub timelapse: Arc<Timelapse>,
}

impl Settings {
    pub fn update(&self, input: &Value) -> Result<Value> {
        if self.timelapse.busy() {
            return Err(AppError::conflict("Dừng ghi và đợi ghép timelapse xong trước khi đổi máy in."));
        }
        {
            let mut inner = self.printer.lock();
            if inner.filament.active() {
                return Err(AppError::conflict(
                    "Đợi đổi filament kết thúc trước khi thay cấu hình máy in.",
                ));
            }
            if inner.maintenance.active() {
                return Err(AppError::conflict("Đợi hiệu chuẩn kết thúc trước khi thay cấu hình máy in."));
            }
            if inner.job_pending || inner.config_pending || inner.queue_active {
                return Err(AppError::conflict("Đợi tác vụ hiện tại xong trước khi thay cấu hình."));
            }
            inner.config_pending = true;
        }
        let saved = self.printer.config.save(input);
        if saved.is_ok() {
            self.printer.start();
        }
        self.printer.lock().config_pending = false;
        saved?;
        let camera = self.camera.clone();
        tokio::spawn(async move { camera.configure().await });
        Ok(self.printer.config.public())
    }

    pub fn reconnect(&self) -> Result<()> {
        {
            let mut inner = self.printer.lock();
            if inner.filament.active() && !inner.filament.uncertain() {
                return Err(AppError::conflict(
                    "Máy đang đổi filament. Đợi máy kết thúc trước khi kết nối lại.",
                ));
            }
            if inner.maintenance.running() {
                return Err(AppError::conflict(
                    "Máy đang hiệu chuẩn. Đợi máy kết thúc trước khi kết nối lại.",
                ));
            }
            if inner.job_pending || inner.config_pending || inner.queue_active {
                return Err(AppError::conflict("Đang gửi tác vụ in hoặc đổi kết nối."));
            }
            inner.config_pending = true;
        }
        self.printer.start();
        self.printer.lock().config_pending = false;
        Ok(())
    }
}
