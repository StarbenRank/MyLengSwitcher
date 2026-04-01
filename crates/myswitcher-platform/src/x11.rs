use std::process::Command;

use anyhow::{anyhow, Context, Result};
use myswitcher_core::Layout;
use x11rb::{
    connection::Connection,
    properties::WmClass,
    protocol::{xkb, xproto, xproto::AtomEnum},
    rust_connection::RustConnection,
};

use crate::layout::LayoutController;

enum X11Backend {
    Xkb(RustConnection),
    Command,
}

pub struct X11LayoutController {
    backend: X11Backend,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct X11WindowIdentity {
    pub instance: Option<String>,
    pub class: Option<String>,
}

impl Default for X11LayoutController {
    fn default() -> Self {
        Self::new()
    }
}

impl X11LayoutController {
    pub fn new() -> Self {
        let backend = connect_xkb_backend()
            .map(X11Backend::Xkb)
            .unwrap_or(X11Backend::Command);
        Self { backend }
    }
}

pub fn query_active_window_identity() -> Result<Option<X11WindowIdentity>> {
    let (conn, screen_num) =
        RustConnection::connect(None).context("failed to connect to X11 server")?;
    let Some(window) = active_window(&conn, screen_num)? else {
        return Ok(None);
    };

    let Some(wm_class) = WmClass::get(&conn, window)
        .context("failed to request WM_CLASS")?
        .reply()
        .context("failed to read WM_CLASS")?
    else {
        return Ok(None);
    };

    Ok(Some(X11WindowIdentity {
        instance: decode_wm_class_part(wm_class.instance()),
        class: decode_wm_class_part(wm_class.class()),
    }))
}

impl LayoutController for X11LayoutController {
    fn backend_name(&self) -> &'static str {
        match self.backend {
            X11Backend::Xkb(_) => "x11-xkb",
            X11Backend::Command => "x11-command",
        }
    }

    fn current_layout(&self) -> Result<Layout> {
        match &self.backend {
            X11Backend::Xkb(conn) => current_layout_xkb(conn),
            X11Backend::Command => current_layout_command(),
        }
    }

    fn switch_to(&mut self, layout: Layout) -> Result<()> {
        match &self.backend {
            X11Backend::Xkb(conn) => switch_layout_xkb(conn, layout),
            X11Backend::Command => switch_layout_command(layout),
        }
    }
}

fn connect_xkb_backend() -> Result<RustConnection> {
    let (conn, _) = RustConnection::connect(None).context("failed to connect to X11 server")?;
    let reply = xkb::use_extension(&conn, 1, 0)
        .context("failed to initialize XKB extension")?
        .reply()
        .context("failed to negotiate XKB extension")?;

    if !reply.supported {
        return Err(anyhow!("XKB extension is not supported by this X11 server"));
    }

    Ok(conn)
}

fn current_layout_xkb(conn: &RustConnection) -> Result<Layout> {
    let reply = xkb::get_state(conn, xkb::ID::USE_CORE_KBD.into())
        .context("failed to request XKB state")?
        .reply()
        .context("failed to read XKB state")?;

    Ok(layout_from_group(u8::from(reply.group)))
}

fn active_window(conn: &RustConnection, screen_num: usize) -> Result<Option<xproto::Window>> {
    let atom = xproto::intern_atom(conn, false, b"_NET_ACTIVE_WINDOW")
        .context("failed to intern _NET_ACTIVE_WINDOW atom")?
        .reply()
        .context("failed to resolve _NET_ACTIVE_WINDOW atom")?
        .atom;
    let root = conn
        .setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| anyhow!("X11 screen {screen_num} is not available"))?
        .root;
    let reply = xproto::get_property(conn, false, root, atom, AtomEnum::WINDOW, 0, 1)
        .context("failed to request _NET_ACTIVE_WINDOW")?
        .reply()
        .context("failed to read _NET_ACTIVE_WINDOW")?;

    Ok(reply.value32().and_then(|mut values| values.next()))
}

fn decode_wm_class_part(value: &[u8]) -> Option<String> {
    let decoded = String::from_utf8_lossy(value).trim().to_string();
    if decoded.is_empty() {
        None
    } else {
        Some(decoded)
    }
}

fn switch_layout_xkb(conn: &RustConnection, layout: Layout) -> Result<()> {
    let group = match layout {
        Layout::EnUs => 0u8,
        Layout::Ru => 1u8,
    };

    xkb::latch_lock_state(
        conn,
        xkb::ID::USE_CORE_KBD.into(),
        xproto::ModMask::from(0u8),
        xproto::ModMask::from(0u8),
        true,
        group.into(),
        xproto::ModMask::from(0u8),
        false,
        0,
    )
    .context("failed to send XKB latch_lock_state request")?
    .check()
    .context("XKB latch_lock_state failed")?;
    conn.flush().context("failed to flush X11 output buffer")?;
    Ok(())
}

fn current_layout_command() -> Result<Layout> {
    let output = Command::new("setxkbmap")
        .arg("-query")
        .output()
        .context("failed to run setxkbmap -query")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let layout_line = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("layout:"))
        .ok_or_else(|| anyhow!("layout line missing in setxkbmap output"))?;

    if layout_line.contains("ru") {
        Ok(Layout::Ru)
    } else {
        Ok(Layout::EnUs)
    }
}

fn switch_layout_command(layout: Layout) -> Result<()> {
    let value = match layout {
        Layout::EnUs => "us",
        Layout::Ru => "ru",
    };

    let status = Command::new("setxkbmap")
        .arg(value)
        .status()
        .with_context(|| format!("failed to switch X11 layout to {value}"))?;

    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("setxkbmap exited with non-zero status"))
    }
}

fn layout_from_group(group: u8) -> Layout {
    if group == 1 {
        Layout::Ru
    } else {
        Layout::EnUs
    }
}

#[cfg(test)]
mod tests {
    use super::{decode_wm_class_part, layout_from_group};
    use myswitcher_core::Layout;

    #[test]
    fn maps_xkb_group_to_layout() {
        assert_eq!(layout_from_group(0), Layout::EnUs);
        assert_eq!(layout_from_group(1), Layout::Ru);
        assert_eq!(layout_from_group(2), Layout::EnUs);
    }

    #[test]
    fn decodes_wm_class_parts() {
        assert_eq!(decode_wm_class_part(b"kitty"), Some("kitty".to_string()));
        assert_eq!(decode_wm_class_part(b""), None);
    }
}
