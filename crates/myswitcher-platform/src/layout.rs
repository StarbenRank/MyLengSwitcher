use std::env;

use anyhow::Result;
use myswitcher_config::BackendMode;
use myswitcher_core::Layout;

use crate::{kde::KdeLayoutController, wayland::WaylandLayoutController, x11::X11LayoutController};

pub trait LayoutController: Send {
    fn backend_name(&self) -> &'static str;
    fn current_layout(&self) -> Result<Layout>;
    fn switch_to(&mut self, layout: Layout) -> Result<()>;
}

pub fn create_layout_controller(preferred_mode: BackendMode) -> Box<dyn LayoutController> {
    match preferred_mode {
        BackendMode::StdinDemo => Box::new(NoopLayoutController::default()),
        BackendMode::X11 => Box::new(X11LayoutController),
        BackendMode::Wayland => {
            if is_kde_session() {
                Box::new(KdeLayoutController)
            } else {
                Box::new(WaylandLayoutController::default())
            }
        }
        BackendMode::Evdev => {
            if is_kde_session() {
                Box::new(KdeLayoutController)
            } else if env::var_os("WAYLAND_DISPLAY").is_some() {
                Box::new(WaylandLayoutController::default())
            } else if env::var_os("DISPLAY").is_some() {
                Box::new(X11LayoutController)
            } else {
                Box::new(NoopLayoutController::default())
            }
        }
    }
}

fn is_kde_session() -> bool {
    env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .map(|value| value.to_ascii_lowercase().contains("kde"))
        .unwrap_or(false)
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
        Ok(self.current)
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        self.current = layout;
        Ok(())
    }
}
