pub mod capabilities;
pub mod clipboard;
pub mod injection;
pub mod kde;
pub mod key_event;
pub mod layout;
pub mod linux;
pub mod wayland;
pub mod window;
pub mod x11;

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
pub use key_event::{is_boundary, KeyEvent, KeyPhase};
pub use layout::{create_layout_controller, LayoutController, NoopLayoutController};
pub use linux::{BackendKind, StdinDemoBackend};
pub use window::{capture_active_window_context, infer_field_kind, ActiveWindowContext};
