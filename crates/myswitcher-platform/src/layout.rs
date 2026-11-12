use std::env;

use anyhow::Result;
use myswitcher_config::{BackendConfig, BackendMode};
use myswitcher_core::Layout;

use crate::{
    capabilities::{detect_session_type, is_gnome_session, is_kde_session, SessionType},
    gnome::GnomeLayoutController,
    kde::KdeLayoutController,
    wayland::WaylandLayoutController,
    x11::X11LayoutController,
};

pub trait LayoutController: Send {
    fn backend_name(&self) -> &'static str;
    fn current_layout(&self) -> Result<Layout>;
    fn switch_to(&mut self, layout: Layout) -> Result<()>;
}

pub fn create_layout_controller(
    preferred_mode: BackendMode,
    backend: Option<&BackendConfig>,
) -> Box<dyn LayoutController> {
    let x11_enabled = backend.map(|item| item.enable_x11).unwrap_or(true);
    let wayland_enabled = backend.map(|item| item.enable_wayland).unwrap_or(true);

    match preferred_mode {
        BackendMode::StdinDemo => Box::new(NoopLayoutController::default()),
        BackendMode::X11 | BackendMode::X11Capture => {
            if x11_enabled {
                Box::new(X11LayoutController::default())
            } else {
                Box::new(NoopLayoutController::default())
            }
        }
        BackendMode::Wayland => {
            if wayland_enabled {
                create_wayland_controller(backend)
            } else {
                Box::new(NoopLayoutController::default())
            }
        }
        BackendMode::Evdev => {
            let wayland_session = detect_session_type() == SessionType::Wayland
                || env::var_os("WAYLAND_DISPLAY").is_some();
            let x11_session =
                detect_session_type() == SessionType::X11 || env::var_os("DISPLAY").is_some();

            if wayland_session && wayland_enabled {
                create_wayland_controller(backend)
            } else if x11_session && x11_enabled {
                Box::new(X11LayoutController::default())
            } else {
                Box::new(NoopLayoutController::default())
            }
        }
    }
}

fn create_wayland_controller(backend: Option<&BackendConfig>) -> Box<dyn LayoutController> {
    let wayland_method = backend
        .map(|item| item.wayland_method.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_string());
    let kde_service = backend
        .map(|item| item.kde_dbus_service.as_str())
        .filter(|item| !item.trim().is_empty())
        .unwrap_or("org.kde.keyboard");

    let prefers_kde = matches!(wayland_method.as_str(), "auto" | "kde-dbus" | "kde_dbus");
    let prefers_gnome = matches!(
        wayland_method.as_str(),
        "auto" | "gnome" | "gnome-gsettings"
    );

    if is_kde_session() && prefers_kde {
        Box::new(KdeLayoutController::new(kde_service))
    } else if is_gnome_session() && prefers_gnome {
        Box::new(GnomeLayoutController::new())
    } else {
        Box::new(WaylandLayoutController::default())
    }
}

#[derive(Debug, Clone)]
pub struct NoopLayoutController {
    current: Layout,
}

impl Default for NoopLayoutController {
    fn default() -> Self {
        Self {
            current: Layout::EnUs,
        }
    }
}

impl NoopLayoutController {
    pub fn new(initial: Layout) -> Self {
        Self { current: initial }
    }
}

impl LayoutController for NoopLayoutController {
    fn backend_name(&self) -> &'static str {
        "noop"
    }

    fn current_layout(&self) -> Result<Layout> {
        Ok(self.current.clone())
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        self.current = layout;
        Ok(())
    }
}
