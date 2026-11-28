pub mod mock;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "linux")]
pub mod x11;

use crate::video::yuv::PixelFormat;
use anyhow::Result;

#[derive(Debug, Clone, Copy)]
pub struct FrameMeta {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub format: PixelFormat,
}

pub trait ScreenCapturer: Send {
    fn backend_name(&self) -> &'static str;
    fn capture_frame(&mut self, out_buf: &mut Vec<u8>) -> Result<Option<FrameMeta>>;
}

pub fn create_capturer(monitor_index: usize, use_mock: bool) -> Result<Box<dyn ScreenCapturer>> {
    if use_mock {
        return Ok(Box::new(mock::MockCapturer::new(1280, 720)));
    }

    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            match wayland::WaylandCapturer::new(monitor_index) {
                Ok(cap) => return Ok(Box::new(cap)),
                Err(e) => {
                    tracing::warn!("Wayland screencopy unavailable ({e}), trying X11 fallback");
                }
            }
        }
        if std::env::var_os("DISPLAY").is_some() {
            return Ok(Box::new(x11::X11Capturer::new()?));
        }
        anyhow::bail!(
            "No WAYLAND_DISPLAY or DISPLAY found; pass --test-pattern to test without a display"
        )
    }

    #[cfg(target_os = "windows")]
    {
        match windows::DxgiCapturer::new(monitor_index) {
            Ok(cap) => Ok(Box::new(cap)),
            Err(e) => {
                tracing::warn!("DXGI Desktop Duplication failed ({e}), using GDI BitBlt fallback");
                Ok(Box::new(windows::GdiCapturer::new(monitor_index)?))
            }
        }
    }
}

