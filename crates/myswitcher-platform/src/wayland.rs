use std::{env, process::Command};

use anyhow::{anyhow, Result};
use myswitcher_core::Layout;

use crate::layout::LayoutController;

pub enum WaylandBackend {
    Sway,
    Hyprland,
    Unsupported,
}

pub fn detect_wayland_backend() -> WaylandBackend {
    if env::var_os("SWAYSOCK").is_some() {
        WaylandBackend::Sway
    } else if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        WaylandBackend::Hyprland
    } else {
        WaylandBackend::Unsupported
    }
}

pub struct WaylandLayoutController {
    backend: WaylandBackend,
}

impl Default for WaylandLayoutController {
    fn default() -> Self {
        Self {
            backend: detect_wayland_backend(),
        }
    }
}

impl LayoutController for WaylandLayoutController {
    fn backend_name(&self) -> &'static str {
        match self.backend {
            WaylandBackend::Sway => "sway",
            WaylandBackend::Hyprland => "hyprland",
            WaylandBackend::Unsupported => "wayland-unsupported",
        }
    }

    fn current_layout(&self) -> Result<Layout> {
        Err(anyhow!(
            "generic Wayland layout query is not implemented; use compositor-specific support"
        ))
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        let index = match layout {
            Layout::EnUs => "0",
            Layout::Ru => "1",
        };

        let status = match self.backend {
            WaylandBackend::Sway => Command::new("swaymsg")
                .args(["input", "type:keyboard", "xkb_switch_layout", index])
                .status()?,
            WaylandBackend::Hyprland => Command::new("hyprctl")
                .args(["switchxkblayout", "current", index])
                .status()?,
            WaylandBackend::Unsupported => {
                return Err(anyhow!(
                    "this compositor is not supported by the command-based Wayland adapter"
                ))
            }
        };

        if status.success() {
            Ok(())
        } else {
            Err(anyhow!("layout switch command exited with non-zero status"))
        }
    }
}
