use std::io::{self, Read};

use anyhow::{bail, Result};
use myswitcher_config::BackendMode;

use crate::{has_readable_input_device, has_writable_uinput};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    StdinDemo,
    Evdev,
    X11,
    Wayland,
}

impl From<BackendMode> for BackendKind {
    fn from(value: BackendMode) -> Self {
        match value {
            BackendMode::StdinDemo => Self::StdinDemo,
            BackendMode::Evdev => Self::Evdev,
            BackendMode::X11 | BackendMode::X11Capture => Self::X11,
            BackendMode::Wayland => Self::Wayland,
        }
    }
}

#[derive(Default)]
pub struct StdinDemoBackend;

impl StdinDemoBackend {
    pub fn backend_name(&self) -> &'static str {
        "stdin-demo"
    }

    pub fn read_text(&mut self) -> Result<String> {
        let mut buffer = String::new();
        io::stdin().read_to_string(&mut buffer)?;
        Ok(buffer)
    }
}

pub fn probe_evdev_access() -> Result<()> {
    if has_readable_input_device() && has_writable_uinput() {
        return Ok(());
    }

    bail!("evdev/uinput devices are not available")
}
