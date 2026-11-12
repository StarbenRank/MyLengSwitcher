//! Selected text conversion module.
//!
//! This module provides functionality to convert selected text using
//! clipboard backend and the decision engine.

use myswitcher_core::{DecisionContext, FieldKind, Layout};
use myswitcher_platform::{
    capture_active_window_context, ClipboardError, ClipboardResult, DEFAULT_SELECTION_TIMEOUT_MS,
};

use crate::app::DaemonApp;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedTextConversion {
    pub original: String,
    pub replacement: String,
    pub target_layout: Layout,
}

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
    Ok(prepare_selected_text_conversion(app)?
        .map(|conversion| conversion.replacement)
        .unwrap_or_default())
}

pub fn prepare_selected_text_conversion(
    app: &mut DaemonApp,
) -> ClipboardResult<Option<SelectedTextConversion>> {
    let backend =
        myswitcher_platform::get_clipboard_backend().ok_or(ClipboardError::NotAvailable)?;
    let selection = backend.get_selection(DEFAULT_SELECTION_TIMEOUT_MS)?;

    if selection.trim().is_empty() {
        return Ok(None);
    }

    let active_window = capture_active_window_context();
    let decision = app.process_token(
        &selection,
        DecisionContext {
            active_layout: app.active_layout.clone(),
            previous_token: None,
            app_name: active_window
                .as_ref()
                .and_then(|item| item.app_name.clone()),
            window_class: active_window
                .as_ref()
                .and_then(|item| item.window_class.clone()),
            field_kind: active_window
                .as_ref()
                .map(|item| item.field_kind)
                .unwrap_or(FieldKind::Normal),
            manual: true,
        },
    );

    let replacement = decision
        .replacement
        .clone()
        .unwrap_or_else(|| selection.clone());
    let target_layout = decision
        .target_layout
        .clone()
        .unwrap_or_else(|| app.active_layout.clone());

    if replacement != selection {
        let _ = backend.set_selection(&replacement);
        let _ = backend.set_clipboard(&replacement);
        app.observe_manual_correction(&selection, &replacement, target_layout.clone(), &decision);
    }

    app.stats.record_selected_text_conversion();
    app.mark_runtime_dirty();

    Ok(Some(SelectedTextConversion {
        original: selection,
        replacement,
        target_layout,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotkeys::HotkeyBindings;
    use crate::stats::DaemonStats;
    use myswitcher_config::{AppConfig, AppPaths};
    use myswitcher_core::{EngineConfig, ExceptionSet, Layout, LearningStore};
    use std::path::PathBuf;

    #[allow(dead_code)]
    fn create_test_app() -> DaemonApp {
        let config = AppConfig::default();
        let hotkeys = HotkeyBindings::from_config(&config.hotkeys).unwrap();
        let paths = AppPaths {
            portable_mode: false,
            portable_root: None,
            config_dir: PathBuf::from("/tmp/myswitcher_test"),
            data_dir: PathBuf::from("/tmp/myswitcher_test"),
            state_dir: PathBuf::from("/tmp/myswitcher_test"),
            log_dir: PathBuf::from("/tmp/myswitcher_test"),
            socket_path: PathBuf::from("/tmp/myswitcher_test.sock"),
            config_path: PathBuf::from("/tmp/myswitcher_test/config.toml"),
            learning_path: PathBuf::from("/tmp/myswitcher_test/learning.json"),
            stats_path: PathBuf::from("/tmp/myswitcher_test/stats.json"),
            ml_model_path: PathBuf::from("/tmp/myswitcher_test/tiny_model.json"),
            ml_feedback_path: PathBuf::from("/tmp/myswitcher_test/ml_feedback.json"),
            crash_state_path: PathBuf::from("/tmp/myswitcher_test/crash_state.json"),
        };

        DaemonApp {
            config,
            config_path: PathBuf::from("/tmp/myswitcher_test/config.toml"),
            paths,
            user_rules_path: PathBuf::from("/tmp/myswitcher_test/user_rules.json"),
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
            sounds_spawned: 0,
            notifications: None,
            hotkeys,
            runtime_dirty: false,
            config_dirty: false,
        }
    }

    #[test]
    fn test_convert_selected_text_auto_signature() {
        // Verify function signature exists
        let _fn_ptr: fn(&mut DaemonApp) -> ClipboardResult<String> = convert_selected_text_auto;
    }

    #[test]
    fn test_prepare_selected_text_conversion_signature() {
        let _fn_ptr: fn(&mut DaemonApp) -> ClipboardResult<Option<SelectedTextConversion>> =
            prepare_selected_text_conversion;
    }
}
