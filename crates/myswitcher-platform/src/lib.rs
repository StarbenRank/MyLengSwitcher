use std::{env, fs};

pub mod capabilities;
pub mod clipboard;
pub mod gnome;
pub mod injection;
pub mod input_abstraction;
pub mod kde;
pub mod layout;
pub mod linux;
pub mod proc_command;
pub mod shared {
    //! Общие помощники бэкендов раскладки (wayland, gnome, x11, kde):
    //! единый запуск команд с дедлайном, токенный матчер имён и классификация,
    //! разбор списка раскладок KDE.

    use anyhow::{anyhow, bail, Result};
    use myswitcher_core::Layout;

    use crate::proc_command::{run_with_deadline, ProcError, ProcOutput, LAYOUT_COMMAND_TIMEOUT};

    /// Запуск команды бэкенда раскладки с дедлайном `LAYOUT_COMMAND_TIMEOUT`.
    /// Единая копия прежнего `run_layout_command` всех четырёх бэкендов
    /// (wayland, gnome, x11, kde).
    pub(crate) fn run_layout_command_shared(command: &[&str], context: &str) -> Result<ProcOutput> {
        run_with_deadline(command, None, LAYOUT_COMMAND_TIMEOUT).map_err(|err| match err {
            ProcError::Timeout { deadline } => {
                anyhow!("command timed out after {deadline:?} ({context})")
            }
            ProcError::Spawn(err) => anyhow!("{context}: {err}"),
        })
    }

    /// F1: совпадение имени из списка композитора с целевой раскладкой
    /// (case-insensitive, по токенам имени): sway отдаёт коды вида "us"/"ru"
    /// (поле `xkb_layout_names`), Hyprland — полные имена вида "English (US)" /
    /// "Russian" (поле layouts/layout в `hyprctl devices -j`). `Other(code)`
    /// матчится только точным кодом — молчаливый fallback на EnUs запрещён.
    /// Тот же матчер используется XKB-путём x11 (F2): коды "us"/"ru" и полные
    /// имена групп вида "English (US)"/"Russian".
    pub(crate) fn layout_name_matches(layout: &Layout, name: &str) -> bool {
        let lowered = name.to_lowercase();
        match layout {
            Layout::EnUs => lowered
                .split(|ch: char| !ch.is_alphanumeric())
                .any(|token| token == "us" || token == "en" || token == "english"),
            Layout::Ru => lowered
                .split(|ch: char| !ch.is_alphanumeric())
                .any(|token| token == "ru" || token == "russian"),
            Layout::Other(code) => lowered == code.to_lowercase(),
        }
    }

    /// Q10: токенная классификация имени раскладки (Ru, затем EnUs, иначе None).
    /// Общая часть `layout_from_name` в wayland: порядок проверок сохраняет
    /// приоритет Ru, а незнакомое имя не проваливается молча в EnUs.
    pub(crate) fn layout_from_name_tokens(name: &str) -> Option<Layout> {
        if layout_name_matches(&Layout::Ru, name) {
            Some(Layout::Ru)
        } else if layout_name_matches(&Layout::EnUs, name) {
            Some(Layout::EnUs)
        } else {
            None
        }
    }

    /// Точный код раскладки GNOME `sources` (без токенизации, регистр не важен):
    /// только коды из таблицы, иначе None.
    pub(crate) fn layout_from_exact_code(code: &str) -> Option<Layout> {
        match code.to_lowercase().as_str() {
            "us" | "en" | "en_us" => Some(Layout::EnUs),
            "ru" | "ru_ru" => Some(Layout::Ru),
            _ => None,
        }
    }

    /// A4: единый параметризованный разбор списка раскладок KDE из вывода
    /// qdbus (`marker = "Argument: (sss) \""`, `quote = '"'`) и gdbus
    /// (`marker = "('"`, `quote = '\''`). `source` — метка бэкенда в тексте
    /// ошибки. Позиция в сыром списке сохраняется: неподдерживаемая раскладка —
    /// None, а не вырез (иначе сырые индексы KDE сдвигаются).
    pub(crate) fn parse_layouts_between(
        raw: &str,
        marker: &str,
        quote: char,
        source: &str,
        classify: fn(&str) -> Option<Layout>,
    ) -> Result<Vec<Option<Layout>>> {
        let mut layouts = Vec::new();
        let mut rest = raw;

        while let Some(index) = rest.find(marker) {
            rest = &rest[index + marker.len()..];
            let Some(end) = rest.find(quote) else {
                break;
            };

            layouts.push(classify(&rest[..end]));

            rest = &rest[end + quote.len_utf8()..];
        }

        if layouts.is_empty() {
            bail!(
                "failed to parse KDE layouts from {source} output: {}",
                raw.trim()
            );
        }

        Ok(layouts)
    }
}
pub mod wayland;
pub mod wayland_window;
pub use wayland_window::{
    spawn_wayland_window_watcher, wayland_active_window, window_identity_status,
    WindowIdentityBackend, WindowIdentityStatus,
};
pub mod window;
pub mod x11;
pub mod primary_watch;
pub use primary_watch::{
    primary_watch_status, spawn_wayland_primary_watcher, PrimaryWatchStatus,
};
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
    x11_button_to_mouse, x11_keycode_to_evdev, Injector, KeyStroke, MouseButton, MouseDragTracker,
    PlatformInputEvent, SharedMouseButtons, UinputInjector, X11TestInjector,
};
pub use input_abstraction::{is_boundary, is_boundary_key};
pub use layout::{create_layout_controller, LayoutController, NoopLayoutController};
pub use linux::StdinDemoBackend;
pub use window::{capture_active_window_context, infer_field_kind, ActiveWindowContext};
pub use x11::{spawn_active_window_watcher, X11WindowIdentity};
pub use x11_capture::{spawn_x11_capture_thread, X11CaptureConfig};

pub(crate) use shared::{
    layout_from_exact_code, layout_from_name_tokens, layout_name_matches, parse_layouts_between,
    run_layout_command_shared,
};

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
