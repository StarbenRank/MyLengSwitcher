use std::{env, process::Command};

use anyhow::{anyhow, Context, Result};
use myswitcher_core::Layout;

use crate::capabilities::{detect_wayland_flavor, WaylandFlavor};
use crate::layout::LayoutController;

/// Parse layout name string like "English (US)" or "Russian" into our Layout enum.
fn layout_from_name(name: &str) -> Result<Layout> {
    let lowered = name.to_lowercase();
    if lowered.contains("ru") {
        Ok(Layout::Ru)
    } else {
        // Default to EnUs for anything else (including "us", "english", etc.)
        Ok(Layout::EnUs)
    }
}

pub enum WaylandBackend {
    Kde,
    Sway,
    Hyprland,
    Unsupported,
}

pub fn detect_wayland_backend() -> WaylandBackend {
    match detect_wayland_flavor() {
        Some(WaylandFlavor::Kde) => WaylandBackend::Kde,
        Some(WaylandFlavor::Sway) => WaylandBackend::Sway,
        Some(WaylandFlavor::Hyprland) => WaylandBackend::Hyprland,
        _ => {
            if env::var_os("SWAYSOCK").is_some() {
                WaylandBackend::Sway
            } else if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
                WaylandBackend::Hyprland
            } else {
                WaylandBackend::Unsupported
            }
        }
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
            WaylandBackend::Kde => "kde-wayland-degraded",
            WaylandBackend::Sway => "sway",
            WaylandBackend::Hyprland => "hyprland",
            WaylandBackend::Unsupported => "wayland-unsupported",
        }
    }

    fn current_layout(&self) -> Result<Layout> {
        match self.backend {
            WaylandBackend::Sway => query_sway_layout(),
            WaylandBackend::Hyprland => query_hyprland_layout(),
            _ => Err(anyhow!(
                "generic Wayland layout query is not implemented; use compositor-specific support or KDE DBus"
            )),
        }
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        let index = match layout {
            Layout::EnUs => "0",
            Layout::Ru => "1",
            Layout::Other(_) => "0",
        };

        let status = match self.backend {
            WaylandBackend::Kde => {
                return Err(anyhow!(
                    "KDE Wayland should use the dedicated KDE DBus controller instead of generic Wayland commands"
                ))
            }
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

fn query_sway_layout() -> Result<Layout> {
    let output = Command::new("swaymsg")
        .args(["-t", "get_inputs"])
        .output()
        .context("failed to run swaymsg get inputs")?;

    if !output.status.success() {
        return Err(anyhow!("swaymsg exited with non-zero status"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Search for xkb_active_layout_name in the entire output
    if let Some(pos) = stdout.find("xkb_active_layout_name") {
        let after = &stdout[pos + "xkb_active_layout_name".len()..];
        if let Some(start) = after.find('"') {
            let after_start = &after[start + 1..];
            if let Some(end) = after_start.find('"') {
                let name = &after_start[..end];
                return layout_from_name(name);
            }
        }
    }

    Err(anyhow!(
        "could not determine active layout from swaymsg output"
    ))
}

fn query_hyprland_layout() -> Result<Layout> {
    let output = Command::new("hyprctl")
        .args(["devices", "-j"])
        .output()
        .context("failed to run hyprctl devices")?;

    if !output.status.success() {
        return Err(anyhow!("hyprctl exited with non-zero status"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    // Search for active_keymap in keyboards array
    if let Some(pos) = stdout.find("active_keymap") {
        let after = &stdout[pos + "active_keymap".len()..];
        if let Some(start) = after.find('"') {
            let after_start = &after[start + 1..];
            if let Some(end) = after_start.find('"') {
                let name = &after_start[..end];
                return layout_from_name(name);
            }
        }
    }

    Err(anyhow!(
        "could not determine active layout from hyprctl devices output"
    ))
}
