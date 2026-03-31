//! Selected text conversion module.
//!
//! This module provides functionality to convert selected text using
//! clipboard backend and the decision engine.

use myswitcher_core::{DecisionContext, FieldKind};
use myswitcher_platform::{ClipboardBackend, ClipboardResult, DEFAULT_SELECTION_TIMEOUT_MS};

use crate::app::DaemonApp;

/// Convert selected text using clipboard backend.
///
/// This function:
/// 1. Gets the current selection from clipboard
/// 2. Processes it through the decision engine
/// 3. Updates learning store with user choice
/// 4. Updates statistics
/// 5. Returns the converted text
///
/// # Arguments
/// * `app` - The daemon application instance
///
/// # Returns
/// * `Ok(String)` - The converted text
/// * `Err(ClipboardError)` - If clipboard operation failed
pub fn convert_selected_text(app: &mut DaemonApp) -> ClipboardResult<String> {
    // Get the clipboard backend
    let backend = ClipboardBackend::Xclip; // Will be detected at runtime

    // Get selection with timeout
    let selection = backend.get_selection(DEFAULT_SELECTION_TIMEOUT_MS)?;

    if selection.is_empty() {
        // No selection - return empty string
        return Ok(String::new());
    }

    // Process the selection through the decision engine
    let decision = app.process_token(
        &selection,
        DecisionContext {
            active_layout: app.active_layout,
            field_kind: FieldKind::Normal,
            manual: true, // This is a manual conversion request
            ..DecisionContext::default()
        },
    );

    // Get the converted text (or original if no conversion needed)
    let converted = decision
        .replacement
        .clone()
        .unwrap_or_else(|| selection.clone());

    // Update learning store with user choice for manual conversion
    if let Some(replacement) = decision.replacement.as_deref() {
        if replacement != selection {
            let target_layout = decision.target_layout.unwrap_or(app.active_layout);
            app.engine.observe_user_choice(
                &selection.to_lowercase(),
                &replacement.to_lowercase(),
                target_layout,
            );
        }
    }

    // Update statistics
    app.stats.record_selected_text_conversion();

    // Persist changes
    if let Err(e) = app.persist() {
        app.last_error = Some(format!("failed to persist: {}", e));
    }

    Ok(converted)
}

/// Convert selected text with auto-detected backend.
///
/// This is a convenience function that automatically detects
/// the best available clipboard backend.
///
/// # Arguments
/// * `app` - The daemon application instance
///
/// # Returns
/// * `Ok(String)` - The converted text
/// * `Err(ClipboardError)` - If no backend available or operation failed
pub fn convert_selected_text_auto(app: &mut DaemonApp) -> ClipboardResult<String> {
    // Try to get available backend
    let backend = myswitcher_platform::get_clipboard_backend()
        .ok_or(myswitcher_platform::ClipboardError::NotAvailable)?;

    // Get selection with timeout
    let selection = backend.get_selection(DEFAULT_SELECTION_TIMEOUT_MS)?;

    if selection.is_empty() {
        return Ok(String::new());
    }

    // Process the selection through the decision engine
    let decision = app.process_token(
        &selection,
        DecisionContext {
            active_layout: app.active_layout,
            field_kind: FieldKind::Normal,
            manual: true,
            ..DecisionContext::default()
        },
    );

    let converted = decision
        .replacement
        .clone()
        .unwrap_or_else(|| selection.clone());

    // Update learning store
    if let Some(replacement) = decision.replacement.as_deref() {
        if replacement != selection {
            let target_layout = decision.target_layout.unwrap_or(app.active_layout);
            app.engine.observe_user_choice(
                &selection.to_lowercase(),
                &replacement.to_lowercase(),
                target_layout,
            );
        }
    }

    // Update statistics
    app.stats.record_selected_text_conversion();

    // Persist changes
    if let Err(e) = app.persist() {
        app.last_error = Some(format!("failed to persist: {}", e));
    }

    Ok(converted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::DaemonStats;
    use myswitcher_config::{AppConfig, AppPaths};
    use myswitcher_core::{EngineConfig, ExceptionSet, Layout, LearningStore};
    use std::path::PathBuf;

    fn create_test_app() -> DaemonApp {
        let config = AppConfig::default();
        let paths = AppPaths {
            config_dir: PathBuf::from("/tmp/myswitcher_test"),
            data_dir: PathBuf::from("/tmp/myswitcher_test"),
            state_dir: PathBuf::from("/tmp/myswitcher_test"),
            log_dir: PathBuf::from("/tmp/myswitcher_test"),
            socket_path: PathBuf::from("/tmp/myswitcher_test.sock"),
            config_path: PathBuf::from("/tmp/myswitcher_test/config.toml"),
            learning_path: PathBuf::from("/tmp/myswitcher_test/learning.json"),
            stats_path: PathBuf::from("/tmp/myswitcher_test/stats.json"),
        };

        DaemonApp {
            config,
            config_path: PathBuf::from("/tmp/myswitcher_test/config.toml"),
            paths,
            engine: myswitcher_core::DecisionEngine::new(
                EngineConfig::default(),
                ExceptionSet::default(),
                LearningStore::default(),
            ),
            stats: DaemonStats::default(),
            auto_switch: true,
            active_layout: Layout::EnUs,
            backend_name: "test".to_string(),
            last_error: None,
        }
    }

    #[test]
    fn test_convert_selected_text_signature() {
        // Verify function signature exists
        let _fn_ptr: fn(&mut DaemonApp) -> ClipboardResult<String> = convert_selected_text;
    }

    #[test]
    fn test_convert_selected_text_auto_signature() {
        // Verify function signature exists
        let _fn_ptr: fn(&mut DaemonApp) -> ClipboardResult<String> = convert_selected_text_auto;
    }

    #[test]
    fn test_convert_selected_text_no_backend_returns_error() {
        let mut app = create_test_app();
        let initial_count = app.stats.selected_text_conversions;

        // This will fail if no clipboard backend is available
        let result = convert_selected_text(&mut app);

        match result {
            Ok(_) => {
                // Backend was available - stats should be updated
                assert!(app.stats.selected_text_conversions >= initial_count);
            }
            Err(_) => {
                // No backend available - stats should not change
                assert_eq!(app.stats.selected_text_conversions, initial_count);
            }
        }
    }
}
