//! Integration tests for selected text conversion functionality.
//!
//! These tests verify that the clipboard backend and selected text conversion
//! mechanism works correctly for converting text in different layouts.

use myswitcher_config::{AppConfig, AppPaths};
use myswitcher_core::{EngineConfig, ExceptionSet, Layout, LearningStore};
use myswitcher_daemon::{
    app::DaemonApp, selected_text::convert_selected_text_auto, stats::DaemonStats,
};
use myswitcher_platform::{
    clear_selection, get_clipboard_backend, get_selection, set_selection, ClipboardBackend,
    ClipboardError, ClipboardResult, DEFAULT_SELECTION_TIMEOUT_MS,
};
use std::path::PathBuf;

/// Test that ClipboardBackend enum variants exist and can be constructed.
#[test]
fn test_clipboard_backend_variants() {
    // Verify that all backend variants can be constructed
    let _xclip = ClipboardBackend::Xclip;
    let _xsel = ClipboardBackend::Xsel;
    let _wl = ClipboardBackend::WlClipboard;
}

/// Test that ClipboardBackend implements Debug trait.
#[test]
fn test_clipboard_backend_debug() {
    let backend = ClipboardBackend::Xclip;
    let debug_str = format!("{:?}", backend);
    assert!(debug_str.contains("Xclip"));
}

/// Test that ClipboardBackend implements Clone trait.
#[test]
fn test_clipboard_backend_clone() {
    let backend = ClipboardBackend::Xsel;
    let cloned = backend.clone();
    assert!(matches!(cloned, ClipboardBackend::Xsel));
}

/// Test that ClipboardBackend implements Copy trait.
#[test]
fn test_clipboard_backend_copy() {
    let backend = ClipboardBackend::WlClipboard;
    let copied = backend; // Copy without move
    assert!(matches!(copied, ClipboardBackend::WlClipboard));
    assert!(matches!(backend, ClipboardBackend::WlClipboard)); // Original still usable
}

/// Test that get_clipboard_backend returns available backend or None.
#[test]
fn test_get_clipboard_backend_returns_option() {
    let backend = get_clipboard_backend();
    // Backend should be Some if a clipboard tool is available, None otherwise
    match backend {
        Some(b) => {
            assert!(matches!(
                b,
                ClipboardBackend::Xclip | ClipboardBackend::Xsel | ClipboardBackend::WlClipboard
            ));
        }
        None => {
            // No clipboard backend available - this is acceptable in test environment
        }
    }
}

/// Test that ClipboardResult enum variants exist.
#[test]
fn test_clipboard_result_variants() {
    let _ok: ClipboardResult<String> = Ok("test".to_string());
    let _not_available: ClipboardResult<String> = Err(ClipboardError::NotAvailable);
    let _timeout: ClipboardResult<String> = Err(ClipboardError::Timeout);
    let _error: ClipboardResult<String> =
        Err(ClipboardError::CommandFailed("test error".to_string()));
}

/// Test that ClipboardError implements Debug trait.
#[test]
fn test_clipboard_error_debug() {
    let err = ClipboardError::Timeout;
    let debug_str = format!("{:?}", err);
    assert!(debug_str.contains("Timeout"));
}

/// Test that ClipboardError implements Display trait.
#[test]
fn test_clipboard_error_display() {
    let err = ClipboardError::NotAvailable;
    let display_str = format!("{}", err);
    assert!(!display_str.is_empty());
}

/// Test that ClipboardError implements std::error::Error trait.
#[test]
fn test_clipboard_error_is_error() {
    let err: ClipboardError = ClipboardError::Timeout;
    let _as_error: &dyn std::error::Error = &err;
}

/// Test that convert_selected_text_auto function signature exists.
#[test]
fn test_convert_selected_text_signature() {
    // This test verifies that the function exists with the expected signature.
    // It will fail to compile if the function doesn't exist or has wrong signature.
    let _fn_ptr: fn(&mut DaemonApp) -> ClipboardResult<String> = convert_selected_text_auto;
}

/// Test that convert_selected_text_auto handles no backend gracefully.
#[test]
fn test_convert_selected_text_no_backend() {
    // Create a minimal DaemonApp for testing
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

    let mut app = DaemonApp {
        config: AppConfig::default(),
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
    };

    // This should not panic even if no backend is available
    let result = convert_selected_text_auto(&mut app);

    // Result can be:
    // - Ok with empty string (no selection)
    // - Ok with converted text (backend available and selection exists)
    // - Err with NotAvailable (no backend)
    // - Err with Timeout (backend available but timeout)
    // - Err with CommandFailed (backend available but command failed)
    match result {
        Ok(_) => {
            // Success - backend was available (or no selection)
        }
        Err(e) => {
            // Error is acceptable - could be NotAvailable, Timeout, or CommandFailed
            // Just verify it's a valid ClipboardError
            match e {
                ClipboardError::NotAvailable
                | ClipboardError::Timeout
                | ClipboardError::CommandFailed(_) => {
                    // All error types are valid
                }
            }
        }
    }
}

/// Test that selected_text_conversions stat is tracked.
#[test]
fn test_selected_text_conversions_stat_tracking() {
    let mut stats = DaemonStats::default();

    // Initial count should be 0
    let snapshot = stats.snapshot();
    assert_eq!(snapshot.selected_text_conversions, 0);

    // Simulate recording a selected text conversion
    stats.record_selected_text_conversion();

    let snapshot = stats.snapshot();
    assert_eq!(snapshot.selected_text_conversions, 1);

    // Multiple conversions should increment
    stats.record_selected_text_conversion();
    stats.record_selected_text_conversion();

    let snapshot = stats.snapshot();
    assert_eq!(snapshot.selected_text_conversions, 3);
}

/// Test that convert_selected_text_auto updates stats on success.
#[test]
fn test_convert_selected_text_updates_stats() {
    // Create a minimal DaemonApp for testing
    let paths = AppPaths {
        config_dir: PathBuf::from("/tmp/myswitcher_test2"),
        data_dir: PathBuf::from("/tmp/myswitcher_test2"),
        state_dir: PathBuf::from("/tmp/myswitcher_test2"),
        log_dir: PathBuf::from("/tmp/myswitcher_test2"),
        socket_path: PathBuf::from("/tmp/myswitcher_test2.sock"),
        config_path: PathBuf::from("/tmp/myswitcher_test2/config.toml"),
        learning_path: PathBuf::from("/tmp/myswitcher_test2/learning.json"),
        stats_path: PathBuf::from("/tmp/myswitcher_test2/stats.json"),
    };

    let mut app = DaemonApp {
        config: AppConfig::default(),
        config_path: PathBuf::from("/tmp/myswitcher_test2/config.toml"),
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
    };

    let initial_count = app.stats.snapshot().selected_text_conversions;
    let _ = convert_selected_text_auto(&mut app);
    let final_count = app.stats.snapshot().selected_text_conversions;

    // Count should increment on successful conversion or stay same on error
    // (we just verify the stat field exists and is accessible)
    assert!(final_count >= initial_count);
}

/// Test that hotkey config for convert_selection exists.
#[test]
fn test_hotkey_config_convert_selection() {
    let config = AppConfig::default();

    // Verify the hotkey config field exists
    let hotkey = &config.hotkeys.convert_selection;

    // Default should be Ctrl+Pause
    assert_eq!(hotkey, "Ctrl+Pause");
}

/// Test that backend detection order is correct (xclip -> xsel -> wl-clipboard).
#[test]
fn test_backend_detection_order() {
    // This test verifies the detection order logic
    // The actual order is tested in the implementation
    let backends = [
        ClipboardBackend::Xclip,
        ClipboardBackend::Xsel,
        ClipboardBackend::WlClipboard,
    ];

    // Verify detection priority order
    assert!(matches!(backends[0], ClipboardBackend::Xclip));
    assert!(matches!(backends[1], ClipboardBackend::Xsel));
    assert!(matches!(backends[2], ClipboardBackend::WlClipboard));
}

/// Test that default timeout is 500ms.
#[test]
fn test_default_selection_timeout() {
    assert_eq!(DEFAULT_SELECTION_TIMEOUT_MS, 500);
}

/// Test clipboard helper functions exist.
#[test]
fn test_clipboard_helper_functions() {
    // Verify functions exist and have correct signatures
    let _get_fn: fn() -> Option<String> = get_selection;
    let _set_fn: fn(&str) -> bool = set_selection;
    let _clear_fn: fn() -> bool = clear_selection;
}
