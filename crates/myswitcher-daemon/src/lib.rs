//! MySwitcher daemon library.
//!
//! This crate provides the core daemon functionality for MySwitcher,
//! including the decision engine integration, stats tracking, and
//! selected text conversion.

pub mod app;
pub mod interactive;
pub mod selected_text;
pub mod stats;

pub use app::DaemonApp;
pub use stats::DaemonStats;
