//! MySwitcher daemon library.
//!
//! This crate provides the core daemon functionality for MySwitcher,
//! including the decision engine integration, stats tracking, and
//! selected text conversion.

pub mod app;
pub mod crash_recovery;
pub mod health;
pub mod hotkeys;
pub mod interactive;
pub mod notifications;
pub mod selected_text;
pub mod sounds;
pub mod stats;
