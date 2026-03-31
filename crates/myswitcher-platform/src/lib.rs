pub mod injection;
pub mod kde;
pub mod key_event;
pub mod layout;
pub mod linux;
pub mod wayland;
pub mod x11;

pub use injection::{safe_inject_text, InjectionSuppressor};
pub use key_event::{is_boundary, KeyEvent, KeyPhase};
pub use layout::{create_layout_controller, LayoutController, NoopLayoutController};
pub use linux::{BackendKind, StdinDemoBackend};
