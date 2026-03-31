//! Integration tests for crash recovery functionality.
//!
//! These tests verify that the crash recovery manager correctly saves,
//! loads, and manages crash state for daemon recovery after unexpected termination.

use myswitcher_core::Layout;
use myswitcher_daemon::crash_recovery::{CrashRecoveryManager, CrashState, CrashStats};
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

/// Create a temporary test directory for crash recovery tests.
fn setup_test_dir() -> (TempDir, PathBuf) {
    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let state_dir = temp_dir.path().join("state");
    fs::create_dir_all(&state_dir).expect("failed to create state dir");
    (temp_dir, state_dir)
}

/// Test that CrashStats can be created with default values.
#[test]
fn test_crash_stats_default() {
    let stats = CrashStats::default();
    assert_eq!(stats.total_corrections, 0);
    assert_eq!(stats.total_keystrokes, 0);
    assert_eq!(stats.false_positives, 0);
    assert_eq!(stats.uptime_seconds, 0);
}

/// Test that CrashStats can be created with custom values.
#[test]
fn test_crash_stats_creation() {
    let stats = CrashStats {
        total_corrections: 100,
        total_keystrokes: 5000,
        false_positives: 5,
        uptime_seconds: 3600,
    };
    assert_eq!(stats.total_corrections, 100);
    assert_eq!(stats.total_keystrokes, 5000);
    assert_eq!(stats.false_positives, 5);
    assert_eq!(stats.uptime_seconds, 3600);
}

/// Test that CrashState can be created.
#[test]
fn test_crash_state_creation() {
    let stats = CrashStats::default();
    let state = CrashState {
        timestamp: chrono::Utc::now(),
        active_layout: Layout::Ru,
        auto_switch_enabled: true,
        current_token: String::from("test"),
        backend_name: String::from("evdev"),
        stats,
    };
    assert_eq!(state.active_layout, Layout::Ru);
    assert!(state.auto_switch_enabled);
    assert_eq!(state.current_token, "test");
    assert_eq!(state.backend_name, "evdev");
}

/// Test that CrashRecoveryManager can be created.
#[test]
fn test_crash_recovery_manager_creation() {
    let (_temp_dir, state_dir) = setup_test_dir();
    let manager = CrashRecoveryManager::new(state_dir.clone());
    assert!(manager.has_crash_state().is_ok());
    assert!(!manager.has_crash_state().unwrap());
}

/// Test that save_state creates the crash state file.
#[test]
fn test_save_state_creates_file() {
    let (_temp_dir, state_dir) = setup_test_dir();
    let manager = CrashRecoveryManager::new(state_dir.clone());

    let stats = CrashStats {
        total_corrections: 10,
        total_keystrokes: 100,
        false_positives: 1,
        uptime_seconds: 60,
    };

    let state = CrashState {
        timestamp: chrono::Utc::now(),
        active_layout: Layout::EnUs,
        auto_switch_enabled: true,
        current_token: String::new(),
        backend_name: String::from("test"),
        stats,
    };

    manager.save_state(&state).expect("failed to save state");

    let crash_path = state_dir.join("crash_state.json");
    assert!(
        crash_path.exists(),
        "crash_state.json should exist after save"
    );
}

/// Test that load_crash_state returns the saved state.
#[test]
fn test_load_crash_state_returns_saved_state() {
    let (_temp_dir, state_dir) = setup_test_dir();
    let manager = CrashRecoveryManager::new(state_dir.clone());

    let original_stats = CrashStats {
        total_corrections: 25,
        total_keystrokes: 250,
        false_positives: 2,
        uptime_seconds: 120,
    };

    let original_state = CrashState {
        timestamp: chrono::Utc::now(),
        active_layout: Layout::Ru,
        auto_switch_enabled: false,
        current_token: String::from("привет"),
        backend_name: String::from("evdev"),
        stats: original_stats.clone(),
    };

    manager
        .save_state(&original_state)
        .expect("failed to save state");

    let loaded_state = manager
        .load_crash_state()
        .expect("failed to load state")
        .expect("crash state should exist");

    assert_eq!(loaded_state.active_layout, original_state.active_layout);
    assert_eq!(
        loaded_state.auto_switch_enabled,
        original_state.auto_switch_enabled
    );
    assert_eq!(loaded_state.current_token, original_state.current_token);
    assert_eq!(loaded_state.backend_name, original_state.backend_name);
    assert_eq!(
        loaded_state.stats.total_corrections,
        original_stats.total_corrections
    );
}

/// Test that has_crash_state returns true after save.
#[test]
fn test_has_crash_state_after_save() {
    let (_temp_dir, state_dir) = setup_test_dir();
    let manager = CrashRecoveryManager::new(state_dir.clone());

    assert!(!manager.has_crash_state().unwrap());

    let state = CrashState {
        timestamp: chrono::Utc::now(),
        active_layout: Layout::EnUs,
        auto_switch_enabled: true,
        current_token: String::new(),
        backend_name: String::from("test"),
        stats: CrashStats::default(),
    };

    manager.save_state(&state).expect("failed to save state");
    assert!(manager.has_crash_state().unwrap());
}

/// Test that clear_crash_state removes the file.
#[test]
fn test_clear_crash_state_removes_file() {
    let (_temp_dir, state_dir) = setup_test_dir();
    let manager = CrashRecoveryManager::new(state_dir.clone());

    let state = CrashState::default();
    manager.save_state(&state).expect("failed to save state");
    assert!(manager.has_crash_state().unwrap());

    manager.clear_crash_state().expect("failed to clear state");
    assert!(!manager.has_crash_state().unwrap());
}

/// Test that load_crash_state returns None when no state exists.
#[test]
fn test_load_crash_state_returns_none_when_missing() {
    let (_temp_dir, state_dir) = setup_test_dir();
    let manager = CrashRecoveryManager::new(state_dir.clone());

    let result = manager.load_crash_state().expect("load should not fail");
    assert!(
        result.is_none(),
        "should return None when no crash state exists"
    );
}

/// Test serialization and deserialization preserves all fields.
#[test]
fn test_crash_state_serialization_roundtrip() {
    let (_temp_dir, state_dir) = setup_test_dir();
    let manager = CrashRecoveryManager::new(state_dir.clone());

    let original = CrashState {
        timestamp: chrono::Utc::now(),
        active_layout: Layout::EnUs,
        auto_switch_enabled: true,
        current_token: String::from("hello"),
        backend_name: String::from("stdin-demo"),
        stats: CrashStats {
            total_corrections: 42,
            total_keystrokes: 1000,
            false_positives: 3,
            uptime_seconds: 7200,
        },
    };

    manager.save_state(&original).expect("failed to save state");
    let loaded = manager
        .load_crash_state()
        .expect("failed to load state")
        .expect("state should exist");

    assert_eq!(loaded.active_layout, original.active_layout);
    assert_eq!(loaded.auto_switch_enabled, original.auto_switch_enabled);
    assert_eq!(loaded.current_token, original.current_token);
    assert_eq!(loaded.backend_name, original.backend_name);
    assert_eq!(
        loaded.stats.total_corrections,
        original.stats.total_corrections
    );
    assert_eq!(
        loaded.stats.total_keystrokes,
        original.stats.total_keystrokes
    );
    assert_eq!(loaded.stats.false_positives, original.stats.false_positives);
    assert_eq!(loaded.stats.uptime_seconds, original.stats.uptime_seconds);
}

/// Test that CrashState implements Default.
#[test]
fn test_crash_state_default() {
    let state = CrashState::default();
    assert_eq!(state.active_layout, Layout::EnUs);
    assert!(!state.auto_switch_enabled);
    assert!(state.current_token.is_empty());
    assert!(state.backend_name.is_empty());
    assert_eq!(state.stats.total_corrections, 0);
}
