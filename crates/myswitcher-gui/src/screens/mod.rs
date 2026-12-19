//! Screen modules for the redesigned GUI.
//!
//! Each screen is implemented as an inherent method block on
//! `crate::app::MySwitcherGui` (or a render function taking it) and uses the
//! design system in `crate::design`.

pub mod about;
pub mod advanced;
pub mod advanced_extra;
pub mod diagnostics;
pub mod features;
pub mod home;
pub mod onboarding;
