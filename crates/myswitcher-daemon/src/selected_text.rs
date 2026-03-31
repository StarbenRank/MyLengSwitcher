//! Selected text conversion module.
//!
//! This module provides functionality to convert selected text using
//! clipboard backend and the decision engine.

use myswitcher_core::{DecisionContext, FieldKind};
use myswitcher_platform::{ClipboardResult, DEFAULT_SELECTION_TIMEOUT_MS};

use crate::app::DaemonApp;

/// Convert selected text using auto-detected clipboard backend.
///
/// This function:
/// 1. Gets the current selection from clipboard using auto-detected backend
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
            health_tracker: None,
        }
    }

    #[test]
    fn test_convert_selected_text_auto_signature() {
        // Verify function signature exists
        let _fn_ptr: fn(&mut DaemonApp) -> ClipboardResult<String> = convert_selected_text_auto;
    }
}
