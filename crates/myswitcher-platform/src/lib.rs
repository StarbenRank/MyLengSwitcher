use std::{env, fs};

pub mod capabilities;
pub mod clipboard;
pub mod gnome;
pub mod injection;
pub mod input_abstraction;
pub mod kde;
pub mod layout;
pub mod linux;
pub mod wayland;
pub mod window;
pub mod x11;
pub mod x11_capture;

pub use capabilities::{
    desktop_environment, detect_session_type, detect_wayland_flavor, has_readable_input_device,
    has_writable_uinput, is_kde_session, probe_clipboard_capability, probe_platform,
    BackendCapabilities, ClipboardCapability, PlatformDiagnostics, SessionType, SupportLevel,
    WaylandFlavor,
};
/// Доступность бинарника: найден в PATH, это файл с правом исполнения.
/// Прямой скан PATH без shell (`sh -lc`) — единая точка правды для всех
/// проверок утилит в крейте (как `is_available_in_path` в daemon/sounds.rs).
pub(crate) fn command_exists(binary: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Some(paths) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&paths).any(|dir| {
        let candidate = dir.join(binary);
        candidate.is_file()
            && fs::metadata(&candidate)
                .map(|meta| meta.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    })
}

pub use clipboard::{
    get_clipboard_backend, ClipboardBackend, ClipboardError, ClipboardResult,
    DEFAULT_SELECTION_TIMEOUT_MS,
};
pub use injection::{safe_inject_text, InjectionSuppressor};
pub use input_abstraction::{
    accept_test_input, char_to_keystroke, effective_caps_lock, evdev_button_to_platform,
    evdev_to_platform, is_own_virtual_keyboard, key_to_char, query_physical_caps_lock,
    x11_button_to_mouse, x11_keycode_to_evdev, Injector, KeyStroke, MouseButton,
    PlatformInputEvent, UinputInjector, X11TestInjector,
};
pub use input_abstraction::{is_boundary, is_boundary_key};
pub use layout::{create_layout_controller, LayoutController, NoopLayoutController};
pub use linux::StdinDemoBackend;
pub use window::{capture_active_window_context, infer_field_kind, ActiveWindowContext};
pub use x11::{spawn_active_window_watcher, X11WindowIdentity};
pub use x11_capture::{spawn_x11_capture_thread, X11CaptureConfig};

#[cfg(test)]
mod tests {
    use super::command_exists;

    #[test]
    fn command_exists_finds_shell_in_path() {
        assert!(command_exists("sh"));
    }

    #[test]
    fn command_exists_rejects_unknown_binary() {
        assert!(!command_exists("myswitcher-no-such-binary-xyz"));
    }
}
