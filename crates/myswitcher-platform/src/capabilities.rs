use std::{
    env,
    fs::{self, File, OpenOptions},
    path::Path,
};

use myswitcher_config::{BackendConfig, BackendMode};
use serde::{Deserialize, Serialize};

use crate::clipboard::{get_clipboard_backend, ClipboardBackend};
use crate::wayland_window::{window_identity_status, WindowIdentityStatus};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionType {
    X11,
    Wayland,
    Headless,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SupportLevel {
    Full,
    Partial,
    ManualOnly,
    Unsupported,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WaylandFlavor {
    Kde,
    Gnome,
    Sway,
    Hyprland,
    Generic,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardCapability {
    pub available: bool,
    pub backend: Option<String>,
    pub selected_text_supported: bool,
    pub details: String,
    pub missing_tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub backend_name: String,
    pub support_level: SupportLevel,
    pub layout_query: bool,
    pub layout_switch: bool,
    pub raw_input_capture: bool,
    pub text_injection: bool,
    pub active_window_info: bool,
    pub clipboard_selection: bool,
    pub requires_input_devices: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlatformDiagnostics {
    pub preferred_mode: String,
    pub session_type: SessionType,
    pub desktop_environment: Option<String>,
    pub compositor: Option<String>,
    pub backend: BackendCapabilities,
    pub clipboard: ClipboardCapability,
    pub evdev_access: bool,
    pub uinput_access: bool,
}

pub fn detect_session_type() -> SessionType {
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        SessionType::Wayland
    } else if env::var_os("DISPLAY").is_some() {
        SessionType::X11
    } else {
        SessionType::Headless
    }
}

pub fn detect_wayland_flavor() -> Option<WaylandFlavor> {
    if detect_session_type() != SessionType::Wayland {
        return None;
    }

    if is_kde_session() {
        Some(WaylandFlavor::Kde)
    } else if is_gnome_session() {
        Some(WaylandFlavor::Gnome)
    } else if env::var_os("SWAYSOCK").is_some() {
        Some(WaylandFlavor::Sway)
    } else if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        Some(WaylandFlavor::Hyprland)
    } else {
        Some(WaylandFlavor::Generic)
    }
}

pub fn is_gnome_session() -> bool {
    desktop_environment()
        .map(|value| value.to_ascii_lowercase().contains("gnome"))
        .unwrap_or(false)
}

pub fn is_kde_session() -> bool {
    desktop_environment()
        .map(|value| {
            let lowered = value.to_ascii_lowercase();
            lowered.contains("kde") || lowered.contains("plasma")
        })
        .unwrap_or(false)
}

pub fn desktop_environment() -> Option<String> {
    env::var("XDG_CURRENT_DESKTOP")
        .ok()
        .or_else(|| env::var("XDG_SESSION_DESKTOP").ok())
        .or_else(|| env::var("DESKTOP_SESSION").ok())
}

pub fn compositor_name() -> Option<String> {
    match detect_wayland_flavor() {
        Some(WaylandFlavor::Kde) => Some("kde-plasma".to_string()),
        Some(WaylandFlavor::Gnome) => Some("gnome-shell".to_string()),
        Some(WaylandFlavor::Sway) => Some("sway".to_string()),
        Some(WaylandFlavor::Hyprland) => Some("hyprland".to_string()),
        Some(WaylandFlavor::Generic) => Some("generic-wayland".to_string()),
        None if detect_session_type() == SessionType::X11 => Some("x11".to_string()),
        _ => None,
    }
}

pub fn probe_platform(
    preferred_mode: BackendMode,
    backend: Option<&BackendConfig>,
) -> PlatformDiagnostics {
    let session_type = detect_session_type();
    let clipboard = probe_clipboard_capability();
    let evdev_access = has_readable_input_device();
    let uinput_access = has_writable_uinput();

    PlatformDiagnostics {
        preferred_mode: format!("{preferred_mode:?}").to_ascii_lowercase(),
        session_type,
        desktop_environment: desktop_environment(),
        compositor: compositor_name(),
        backend: resolve_backend_capabilities(
            preferred_mode,
            session_type,
            backend,
            &clipboard,
            evdev_access,
            uinput_access,
        ),
        clipboard,
        evdev_access,
        uinput_access,
    }
}

pub fn has_readable_input_device() -> bool {
    let input_dir = Path::new("/dev/input");
    if !input_dir.exists() {
        return false;
    }

    let Ok(entries) = fs::read_dir(input_dir) else {
        return false;
    };

    entries.flatten().any(|entry| {
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        name.starts_with("event") && File::open(entry.path()).is_ok()
    })
}

pub fn has_writable_uinput() -> bool {
    let uinput = Path::new("/dev/uinput");
    uinput.exists() && OpenOptions::new().write(true).open(uinput).is_ok()
}

pub fn probe_clipboard_capability() -> ClipboardCapability {
    let mut missing_tools = Vec::new();
    for tool in ["xclip", "xsel", "wl-copy", "wl-paste"] {
        if !crate::command_exists(tool) {
            missing_tools.push(tool.to_string());
        }
    }

    let backend = get_clipboard_backend();
    let details = match backend {
        Some(ClipboardBackend::Xclip) => "xclip primary selection backend detected".to_string(),
        Some(ClipboardBackend::Xsel) => "xsel primary selection backend detected".to_string(),
        Some(ClipboardBackend::WlClipboard) => "wl-clipboard backend detected".to_string(),
        None => "no supported clipboard backend detected (xclip/xsel/wl-copy+wl-paste)".to_string(),
    };

    ClipboardCapability {
        available: backend.is_some(),
        backend: backend.map(|item| format!("{item:?}").to_ascii_lowercase()),
        // true только для бэкендов с настоящим primary selection
        // (xclip/xsel/wl-paste); arboard CLIPBOARD выделение не читает.
        selected_text_supported: backend.is_some_and(ClipboardBackend::supports_primary_selection),
        details,
        missing_tools,
    }
}

fn resolve_backend_capabilities(
    preferred_mode: BackendMode,
    session_type: SessionType,
    backend: Option<&BackendConfig>,
    clipboard: &ClipboardCapability,
    evdev_access: bool,
    uinput_access: bool,
) -> BackendCapabilities {
    match preferred_mode {
        BackendMode::StdinDemo => BackendCapabilities {
            backend_name: "stdin-demo".to_string(),
            support_level: SupportLevel::ManualOnly,
            layout_query: false,
            layout_switch: false,
            raw_input_capture: false,
            text_injection: false,
            active_window_info: false,
            clipboard_selection: false,
            requires_input_devices: false,
            notes: vec!["diagnostic/demo backend only".to_string()],
        },
        BackendMode::X11 => {
            if backend.map(|item| !item.enable_x11).unwrap_or(false) {
                disabled_backend_capabilities(
                    "x11-disabled",
                    "X11 backend is disabled by configuration (backend.enable_x11=false)",
                    clipboard,
                )
            } else {
                x11_capabilities(session_type, clipboard)
            }
        }
        BackendMode::X11Capture => {
            if backend.map(|item| !item.enable_x11).unwrap_or(false) {
                disabled_backend_capabilities(
                    "x11-capture-disabled",
                    "X11 backend is disabled by configuration (backend.enable_x11=false)",
                    clipboard,
                )
            } else {
                x11_capture_capabilities(session_type, clipboard)
            }
        }
        BackendMode::Wayland => {
            if backend.map(|item| !item.enable_wayland).unwrap_or(false) {
                disabled_backend_capabilities(
                    "wayland-disabled",
                    "Wayland backend is disabled by configuration (backend.enable_wayland=false)",
                    clipboard,
                )
            } else {
                wayland_capabilities(backend, clipboard)
            }
        }
        BackendMode::Evdev => evdev_capabilities(
            session_type,
            backend,
            clipboard,
            evdev_access,
            uinput_access,
        ),
    }
}

fn disabled_backend_capabilities(
    backend_name: &str,
    note: &str,
    clipboard: &ClipboardCapability,
) -> BackendCapabilities {
    BackendCapabilities {
        backend_name: backend_name.to_string(),
        support_level: SupportLevel::Unsupported,
        layout_query: false,
        layout_switch: false,
        raw_input_capture: false,
        text_injection: false,
        active_window_info: false,
        clipboard_selection: clipboard.available,
        requires_input_devices: false,
        notes: vec![note.to_string()],
    }
}

fn x11_capabilities(
    session_type: SessionType,
    clipboard: &ClipboardCapability,
) -> BackendCapabilities {
    if session_type != SessionType::X11 {
        return BackendCapabilities {
            backend_name: "x11-unavailable".to_string(),
            support_level: SupportLevel::Unsupported,
            layout_query: false,
            layout_switch: false,
            raw_input_capture: false,
            text_injection: false,
            active_window_info: false,
            clipboard_selection: clipboard.available,
            requires_input_devices: false,
            notes: vec!["X11 backend requested outside an X11 session".to_string()],
        };
    }

    BackendCapabilities {
        backend_name: if env::var_os("DISPLAY").is_some() {
            "x11-xkb".to_string()
        } else {
            "x11-command".to_string()
        },
        support_level: SupportLevel::Full,
        layout_query: true,
        layout_switch: true,
        raw_input_capture: false,
        text_injection: false,
        active_window_info: true,
        clipboard_selection: clipboard.available,
        requires_input_devices: false,
        notes: vec!["X11 layout control is provided through XKB with command fallback".to_string()],
    }
}

fn x11_capture_capabilities(
    session_type: SessionType,
    clipboard: &ClipboardCapability,
) -> BackendCapabilities {
    if session_type != SessionType::X11 {
        return BackendCapabilities {
            backend_name: "x11-capture-unavailable".to_string(),
            support_level: SupportLevel::Unsupported,
            layout_query: false,
            layout_switch: false,
            raw_input_capture: false,
            text_injection: false,
            active_window_info: false,
            clipboard_selection: clipboard.available,
            requires_input_devices: false,
            notes: vec!["X11 capture backend requested outside an X11 session".to_string()],
        };
    }

    BackendCapabilities {
        backend_name: "x11-capture".to_string(),
        support_level: SupportLevel::Full,
        layout_query: true,
        layout_switch: true,
        raw_input_capture: true,
        text_injection: true,
        active_window_info: true,
        clipboard_selection: clipboard.available,
        requires_input_devices: false,
        notes: vec![
            "Zero-privilege X11 capture via RECORD extension with XTest injection".to_string(),
        ],
    }
}

/// Ограничение Wayland (T4.1, паритет Caramba #8): смена активного окна в
/// сброс слова по фокусу и в `features.switch_to_en_on_focus` не проброшена —
/// обе вещи работают только в X11 (PropertyNotify `_NET_ACTIVE_WINDOW`, см.
/// `x11::spawn_active_window_watcher`). Само активное окно на Wayland
/// отслеживается — для guard'ов полей, см. [`apply_window_identity`].
const WAYLAND_FOCUS_LIMITATION: &str = "window focus change events are unavailable on Wayland: focus-based token reset and features.switch_to_en_on_focus require X11";

fn wayland_capabilities(
    backend: Option<&BackendConfig>,
    clipboard: &ClipboardCapability,
) -> BackendCapabilities {
    let Some(flavor) = detect_wayland_flavor() else {
        return BackendCapabilities {
            backend_name: "wayland-unavailable".to_string(),
            support_level: SupportLevel::Unsupported,
            layout_query: false,
            layout_switch: false,
            raw_input_capture: false,
            text_injection: false,
            active_window_info: false,
            clipboard_selection: clipboard.available,
            requires_input_devices: false,
            notes: vec![
                "Wayland backend requested outside a Wayland session".to_string(),
                WAYLAND_FOCUS_LIMITATION.to_string(),
            ],
        };
    };

    let mut capabilities = wayland_flavor_capabilities(flavor, backend, clipboard);
    apply_window_identity(&mut capabilities);
    capabilities
}

/// X1: guard'ы полей (терминал/редактор), `exceptions.apps` и `app_profiles`
/// работают только при доступной identity активного окна. Её отдаёт не каждый
/// Wayland-compositor — доступность показывается явно (daemon status / doctor /
/// GUI), а не глушится, как раньше.
const WINDOW_IDENTITY_UNAVAILABLE: &str = "window identity unavailable on this compositor: terminal/editor field guards and per-app exceptions are OFF (auto-replacement also runs in terminals, editors and password fields)";

fn apply_window_identity(capabilities: &mut BackendCapabilities) {
    match window_identity_status() {
        WindowIdentityStatus::Tracking(backend) => {
            capabilities.active_window_info = true;
            capabilities.notes.push(format!(
                "active window identity is tracked via {}",
                backend.interface()
            ));
        }
        WindowIdentityStatus::Supported(backend) => {
            capabilities.active_window_info = true;
            capabilities.notes.push(format!(
                "active window identity is available via {}",
                backend.interface()
            ));
        }
        unavailable @ (WindowIdentityStatus::NoProtocol | WindowIdentityStatus::BindFailed) => {
            capabilities.active_window_info = false;
            let reason = match unavailable {
                WindowIdentityStatus::NoProtocol => "no supported toplevel protocol is advertised",
                _ => "binding the toplevel protocol failed",
            };
            capabilities.notes.push(format!("{WINDOW_IDENTITY_UNAVAILABLE} ({reason})"));
            // Без guard'ов «полной» поддержку не называем.
            if capabilities.support_level == SupportLevel::Full {
                capabilities.support_level = SupportLevel::Partial;
            }
        }
        WindowIdentityStatus::NotApplicable => {}
    }
}

fn wayland_flavor_capabilities(
    flavor: WaylandFlavor,
    backend: Option<&BackendConfig>,
    clipboard: &ClipboardCapability,
) -> BackendCapabilities {
    match flavor {
        WaylandFlavor::Kde => {
            let has_dbus = crate::command_exists("qdbus6") || crate::command_exists("gdbus");
            BackendCapabilities {
                backend_name: "kde-dbus".to_string(),
                support_level: if has_dbus {
                    SupportLevel::Partial
                } else {
                    SupportLevel::ManualOnly
                },
                layout_query: has_dbus,
                layout_switch: has_dbus,
                raw_input_capture: false,
                text_injection: false,
                active_window_info: false,
                clipboard_selection: clipboard.available,
                requires_input_devices: false,
                notes: vec![
                    "KDE Plasma Wayland is handled through org.kde.keyboard DBus".to_string(),
                    format!(
                        "configured DBus service={}",
                        backend
                            .map(|item| item.kde_dbus_service.as_str())
                            .unwrap_or("org.kde.keyboard")
                    ),
                    WAYLAND_FOCUS_LIMITATION.to_string(),
                ],
            }
        }
        WaylandFlavor::Gnome => {
            let has_gsettings = crate::command_exists("gsettings");
            BackendCapabilities {
                backend_name: "gnome-gsettings".to_string(),
                support_level: if has_gsettings {
                    SupportLevel::Partial
                } else {
                    SupportLevel::ManualOnly
                },
                layout_query: has_gsettings,
                layout_switch: has_gsettings,
                raw_input_capture: false,
                text_injection: false,
                active_window_info: false,
                clipboard_selection: clipboard.available,
                requires_input_devices: false,
                notes: vec![
                    "GNOME Wayland layout control via gsettings org.gnome.desktop.input-sources"
                        .to_string(),
                    WAYLAND_FOCUS_LIMITATION.to_string(),
                ],
            }
        }
        WaylandFlavor::Sway => BackendCapabilities {
            backend_name: "sway-ipc".to_string(),
            support_level: if crate::command_exists("swaymsg") {
                SupportLevel::Partial
            } else {
                SupportLevel::ManualOnly
            },
            layout_query: false,
            layout_switch: crate::command_exists("swaymsg"),
            raw_input_capture: false,
            text_injection: false,
            active_window_info: false,
            clipboard_selection: clipboard.available,
            requires_input_devices: false,
            notes: vec![
                "Sway support is compositor-specific and limited to layout switching".to_string(),
                WAYLAND_FOCUS_LIMITATION.to_string(),
            ],
        },
        WaylandFlavor::Hyprland => BackendCapabilities {
            backend_name: "hyprland-ipc".to_string(),
            support_level: if crate::command_exists("hyprctl") {
                SupportLevel::Partial
            } else {
                SupportLevel::ManualOnly
            },
            layout_query: false,
            layout_switch: crate::command_exists("hyprctl"),
            raw_input_capture: false,
            text_injection: false,
            active_window_info: false,
            clipboard_selection: clipboard.available,
            requires_input_devices: false,
            notes: vec![
                "Hyprland support is compositor-specific and limited to layout switching"
                    .to_string(),
                WAYLAND_FOCUS_LIMITATION.to_string(),
            ],
        },
        WaylandFlavor::Generic => BackendCapabilities {
            backend_name: "wayland-generic".to_string(),
            support_level: SupportLevel::ManualOnly,
            layout_query: false,
            layout_switch: false,
            raw_input_capture: false,
            text_injection: false,
            active_window_info: false,
            clipboard_selection: clipboard.available,
            requires_input_devices: false,
            notes: vec![
                "Generic Wayland has no trustworthy global hook or layout API".to_string(),
                WAYLAND_FOCUS_LIMITATION.to_string(),
            ],
        },
    }
}

fn evdev_capabilities(
    session_type: SessionType,
    backend: Option<&BackendConfig>,
    clipboard: &ClipboardCapability,
    evdev_access: bool,
    uinput_access: bool,
) -> BackendCapabilities {
    let x11_enabled = backend.map(|item| item.enable_x11).unwrap_or(true);
    let wayland_enabled = backend.map(|item| item.enable_wayland).unwrap_or(true);

    if !evdev_access || !uinput_access {
        return match session_type {
            SessionType::Wayland => {
                if !wayland_enabled {
                    return disabled_backend_capabilities(
                        "degraded/wayland-disabled",
                        "Wayland backend is disabled by configuration (backend.enable_wayland=false)",
                        clipboard,
                    );
                }
                let mut base = wayland_capabilities(backend, clipboard);
                base.backend_name = format!("degraded/{}", base.backend_name);
                base.notes
                    .push("full mode requires /dev/input and /dev/uinput access".to_string());
                base
            }
            SessionType::X11 => {
                if !x11_enabled {
                    return disabled_backend_capabilities(
                        "degraded/x11-disabled",
                        "X11 backend is disabled by configuration (backend.enable_x11=false)",
                        clipboard,
                    );
                }
                let mut base = x11_capabilities(session_type, clipboard);
                base.backend_name = format!("degraded/{}", base.backend_name);
                base.support_level = SupportLevel::Partial;
                base.notes.push(
                    "evdev capture disabled because /dev/input or /dev/uinput is unavailable"
                        .to_string(),
                );
                base
            }
            SessionType::Headless => BackendCapabilities {
                backend_name: "evdev-unavailable".to_string(),
                support_level: SupportLevel::Unsupported,
                layout_query: false,
                layout_switch: false,
                raw_input_capture: false,
                text_injection: false,
                active_window_info: false,
                clipboard_selection: false,
                requires_input_devices: true,
                notes: vec!["no graphical session and no full evdev access".to_string()],
            },
        };
    }

    match session_type {
        SessionType::Wayland => {
            if !wayland_enabled {
                return disabled_backend_capabilities(
                    "evdev/wayland-disabled",
                    "Wayland backend is disabled by configuration (backend.enable_wayland=false)",
                    clipboard,
                );
            }
            let mut notes = vec!["evdev/uinput full-access mode is available".to_string()];
            let helper = wayland_capabilities(backend, clipboard);
            notes.extend(helper.notes);
            BackendCapabilities {
                backend_name: format!("evdev/{}", helper.backend_name),
                // X1: «полная» поддержка — только когда identity активного
                // окна доступна, иначе guard'ы полей не работают.
                support_level: if helper.layout_switch && helper.active_window_info {
                    SupportLevel::Full
                } else {
                    SupportLevel::Partial
                },
                layout_query: helper.layout_query,
                layout_switch: helper.layout_switch,
                raw_input_capture: true,
                text_injection: true,
                active_window_info: helper.active_window_info,
                clipboard_selection: clipboard.available,
                requires_input_devices: true,
                notes,
            }
        }
        SessionType::X11 => {
            if !x11_enabled {
                return disabled_backend_capabilities(
                    "evdev/x11-disabled",
                    "X11 backend is disabled by configuration (backend.enable_x11=false)",
                    clipboard,
                );
            }
            BackendCapabilities {
                backend_name: "evdev/x11-xkb".to_string(),
                support_level: SupportLevel::Full,
                layout_query: true,
                layout_switch: true,
                raw_input_capture: true,
                text_injection: true,
                active_window_info: true,
                clipboard_selection: clipboard.available,
                requires_input_devices: true,
                notes: vec!["evdev capture is paired with X11 XKB layout control".to_string()],
            }
        }
        SessionType::Headless => BackendCapabilities {
            backend_name: "evdev/headless".to_string(),
            support_level: SupportLevel::Partial,
            layout_query: false,
            layout_switch: false,
            raw_input_capture: true,
            text_injection: true,
            active_window_info: false,
            clipboard_selection: false,
            requires_input_devices: true,
            notes: vec![
                "headless mode can capture devices but has no desktop layout integration"
                    .to_string(),
            ],
        },
    }
}
