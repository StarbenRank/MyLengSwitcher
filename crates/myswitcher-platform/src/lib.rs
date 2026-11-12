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
pub use clipboard::{
    clear_selection, get_clipboard_backend, get_selection, set_selection, ClipboardBackend,
    ClipboardError, ClipboardResult, DEFAULT_SELECTION_TIMEOUT_MS,
};
pub use injection::{safe_inject_text, InjectionSuppressor};
pub use input_abstraction::is_boundary;
pub use input_abstraction::{
    accept_test_input, char_to_keystroke, evdev_button_to_platform, evdev_to_platform,
    is_own_virtual_keyboard, key_to_char, x11_button_to_mouse, x11_keycode_to_evdev, Injector,
    MouseButton, PlatformInputEvent, UinputInjector, X11TestInjector,
};
pub use layout::{create_layout_controller, LayoutController, NoopLayoutController};
pub use linux::{BackendKind, StdinDemoBackend};
pub use window::{capture_active_window_context, infer_field_kind, ActiveWindowContext};
pub use x11::{spawn_active_window_watcher, X11WindowIdentity};
pub use x11_capture::{spawn_x11_capture_thread, X11CaptureConfig};
