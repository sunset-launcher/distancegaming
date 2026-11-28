pub mod grab;
pub mod keymap;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "windows")]
pub mod windows;

use crate::protocol::InputEvent;
use anyhow::Result;
use parking_lot::Mutex;
use std::sync::Arc;

pub trait InputInjector: Send {
    fn backend_name(&self) -> &'static str;
    fn inject(&mut self, event: InputEvent) -> Result<()>;
}

pub struct MockInjector {
    pub events: Arc<Mutex<Vec<InputEvent>>>,
}

impl MockInjector {
    pub fn new(events: Arc<Mutex<Vec<InputEvent>>>) -> Self {
        Self { events }
    }
}

impl InputInjector for MockInjector {
    fn backend_name(&self) -> &'static str {
        "MockInput"
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        self.events.lock().push(event);
        Ok(())
    }
}

pub fn create_injector() -> Box<dyn InputInjector> {
    #[cfg(target_os = "linux")]
    {
        match linux::LinuxInputInjector::new() {
            Ok(inj) => Box::new(inj),
            Err(e) => {
                tracing::warn!(
                    "Linux /dev/uinput unavailable ({e}), trying XTest/fallback"
                );
                linux::create_fallback_injector()
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsInputInjector::new())
    }
}

