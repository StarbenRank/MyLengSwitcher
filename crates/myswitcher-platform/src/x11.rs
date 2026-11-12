use std::{
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use anyhow::{anyhow, Context, Result};
use myswitcher_core::Layout;
use x11rb::{
    connection::Connection,
    properties::WmClass,
    protocol::{xkb, xproto, xproto::AtomEnum, Event},
    rust_connection::RustConnection,
};

use crate::layout::LayoutController;

enum X11Backend {
    Xkb(Box<RustConnection>),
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
            .map(|conn| X11Backend::Xkb(Box::new(conn)))
            .unwrap_or(X11Backend::Command);
        Self { backend }
    }
}

pub fn query_active_window_identity() -> Result<Option<X11WindowIdentity>> {
    let (conn, screen_num) =
        RustConnection::connect(None).context("failed to connect to X11 server")?;
    active_window_identity(&conn, screen_num)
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

fn root_window(conn: &RustConnection, screen_num: usize) -> Result<xproto::Window> {
    conn.setup()
        .roots
        .get(screen_num)
        .ok_or_else(|| anyhow!("X11 screen {screen_num} is not available"))
        .map(|screen| screen.root)
}

fn intern_net_active_window(conn: &RustConnection) -> Result<xproto::Atom> {
    xproto::intern_atom(conn, false, b"_NET_ACTIVE_WINDOW")
        .context("failed to intern _NET_ACTIVE_WINDOW atom")?
        .reply()
        .context("failed to resolve _NET_ACTIVE_WINDOW atom")
        .map(|reply| reply.atom)
}

/// Активное окно (EWMH `_NET_ACTIVE_WINDOW` root-окна). Значение 0
/// (X11_WINDOW_NONE — фокус в переходном состоянии между окнами) читается
/// как `None`.
fn active_window(conn: &RustConnection, screen_num: usize) -> Result<Option<xproto::Window>> {
    let root = root_window(conn, screen_num)?;
    let atom = intern_net_active_window(conn)?;
    let reply = xproto::get_property(conn, false, root, atom, AtomEnum::WINDOW, 0, 1)
        .context("failed to request _NET_ACTIVE_WINDOW")?
        .reply()
        .context("failed to read _NET_ACTIVE_WINDOW")?;

    Ok(reply
        .value32()
        .and_then(|mut values| values.next())
        .filter(|window| *window != 0))
}

/// Идентичность активного окна (WM_CLASS): контекст токена и логи.
fn active_window_identity(
    conn: &RustConnection,
    screen_num: usize,
) -> Result<Option<X11WindowIdentity>> {
    let Some(window) = active_window(conn, screen_num)? else {
        return Ok(None);
    };

    let Some(wm_class) = WmClass::get(conn, window)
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

/// Интервал опроса очереди событий в потоке-наблюдателе фокуса. Блокирующее
/// `wait_for_event` сделало бы флаг остановки неотзывчивым в простое, а
/// латентность 50 мс для смены раскладки по фокусу незаметна.
const FOCUS_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Запускает фоновый поток-наблюдатель смены активного окна (T4.1):
/// подписка на `PropertyNotify` root-окна для `_NET_ACTIVE_WINDOW` (EWMH) —
/// Linux-эквивалент WinEventHook FOREGROUND в Caramba. Колбэк вызывается на
/// каждую смену активного окна; `None` — окно не сообщает WM_CLASS.
/// Wayland-эквивалента не существует (ограничение описано в
/// `capabilities::wayland_capabilities`).
pub fn spawn_active_window_watcher(
    stop: Arc<AtomicBool>,
    on_focus_change: impl FnMut(Option<X11WindowIdentity>) + Send + 'static,
) -> Result<()> {
    let (conn, screen_num) = RustConnection::connect(None)
        .context("failed to connect to X11 server for focus tracking")?;
    thread::spawn(move || {
        if let Err(error) = run_active_window_watcher(conn, screen_num, stop, on_focus_change) {
            tracing::warn!("X11 active window watcher stopped: {error:#}");
        }
    });
    Ok(())
}

fn run_active_window_watcher(
    conn: RustConnection,
    screen_num: usize,
    stop: Arc<AtomicBool>,
    mut on_focus_change: impl FnMut(Option<X11WindowIdentity>),
) -> Result<()> {
    let root = root_window(&conn, screen_num)?;
    let atom = intern_net_active_window(&conn)?;

    // PropertyChangeMask на root: менеджер окон обновляет _NET_ACTIVE_WINDOW
    // при смене фокуса, каждое обновление доставляется как PropertyNotify.
    xproto::change_window_attributes(
        &conn,
        root,
        &xproto::ChangeWindowAttributesAux::new().event_mask(xproto::EventMask::PROPERTY_CHANGE),
    )
    .context("failed to subscribe to root window property changes")?
    .check()
    .context("root window property subscription failed")?;
    conn.flush().context("failed to flush X11 output buffer")?;

    let mut last_window = active_window(&conn, screen_num).unwrap_or(None);
    tracing::info!("X11 active window watcher started");

    while !stop.load(Ordering::Relaxed) {
        while let Some(event) = conn.poll_for_event().context("failed to poll X11 events")? {
            if let Event::PropertyNotify(notify) = &event {
                if notify.window != root || notify.atom != atom {
                    continue;
                }
                let current = active_window(&conn, screen_num).unwrap_or(None);
                if focus_change(&mut last_window, current) {
                    let identity = active_window_identity(&conn, screen_num).unwrap_or(None);
                    tracing::debug!(
                        "active window changed: window={:#x}, class={:?}",
                        current.unwrap_or(0),
                        identity.as_ref().and_then(|item| item.class.clone())
                    );
                    on_focus_change(identity);
                }
            }
        }
        thread::sleep(FOCUS_POLL_INTERVAL);
    }

    tracing::info!("X11 active window watcher stopped");
    Ok(())
}

/// Решает, считается ли переход `last → current` сменой активного окна.
/// Отсутствие активного окна (0/X11_WINDOW_NONE) — переходное состояние:
/// само по себе событием не считается, а запомненное окно не заменяется,
/// чтобы возврат к тому же окну не сработал повторно.
fn focus_change(last: &mut Option<xproto::Window>, current: Option<xproto::Window>) -> bool {
    match current {
        Some(window) => {
            let changed = *last != Some(window);
            *last = Some(window);
            changed
        }
        None => false,
    }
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
        Layout::Other(_) => 0u8,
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
        Layout::Other(_) => "us",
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
    use super::{decode_wm_class_part, focus_change, layout_from_group};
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

    /// Логика колбэка наблюдателя фокуса (T4.1) без X11: событием считается
    /// только реальная смена окна; переходное отсутствие активного окна
    /// (X11_WINDOW_NONE) не срабатывает и не затирает запомненное окно.
    #[test]
    fn focus_change_fires_only_on_real_window_switches() {
        let mut last = Some(42u32);
        // Смена окна — событие.
        assert!(focus_change(&mut last, Some(43)));
        assert_eq!(last, Some(43));
        // То же окно повторно (повторные PropertyNotify от WM) — нет.
        assert!(!focus_change(&mut last, Some(43)));
        // Переходное отсутствие окна — не событие, запомненное окно сохранено.
        assert!(!focus_change(&mut last, None));
        assert_eq!(last, Some(43));
        // Возврат к тому же окну после переходного — тоже нет.
        assert!(!focus_change(&mut last, Some(43)));
        // Возврат к предыдущему окну — событие.
        assert!(focus_change(&mut last, Some(42)));

        // Стартовое состояние без активного окна: появление окна — событие.
        let mut last = None;
        assert!(focus_change(&mut last, Some(7)));
        assert_eq!(last, Some(7));
    }
}
