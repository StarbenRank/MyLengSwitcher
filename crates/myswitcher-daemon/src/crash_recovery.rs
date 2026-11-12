//! Crash Recovery Manager for MySwitcher daemon.
//!
//! This module provides functionality to save and restore daemon state
//! in case of unexpected crashes or termination. The crash state is
//! periodically saved to disk and can be used to recover the daemon's
//! previous state after a restart.
//!
//! # Architecture
//!
//! The crash recovery system works as follows:
//!
//! 1. **Periodic Saving**: Every 30 seconds (`CRASH_SAVE_INTERVAL` in
//!    `main.rs`), the current daemon state is serialized to
//!    `~/.local/state/myswitcher/crash_state.json`.
//!
//! 2. **Crash Detection**: On startup, the daemon checks for the presence
//!    of a crash state file. If found, it indicates a previous crash.
//!
//! 3. **State Recovery**: The daemon can load the crash state to restore
//!    the previous configuration and continue operation.
//!
//! 4. **Graceful Shutdown**: On normal termination, the crash state is
//!    cleared to avoid false crash detection on next startup.
//!
//! # File Format
//!
//! The crash state file is a JSON document with the following structure:
//!
//! ```json
//! {
//!   "timestamp": "2024-01-15T10:30:00Z",
//!   "active_layout": "en_us",
//!   "auto_switch_enabled": true,
//!   "current_token": "",
//!   "backend_name": "evdev",
//!   "stats": {
//!     "total_corrections": 100,
//!     "total_keystrokes": 5000,
//!     "false_positives": 5,
//!     "uptime_seconds": 3600
//!   }
//! }
//! ```

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use myswitcher_core::Layout;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// Statistics tracked for crash recovery and diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CrashStats {
    /// Total number of corrections made by the daemon.
    pub total_corrections: u64,
    /// Total number of keystrokes processed.
    pub total_keystrokes: u64,
    /// Number of false positive corrections detected.
    pub false_positives: u64,
    /// Total uptime in seconds since daemon start.
    pub uptime_seconds: u64,
}

/// The complete crash state saved to disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrashState {
    /// Timestamp when the state was last saved.
    pub timestamp: DateTime<Utc>,
    /// The active keyboard layout at the time of save.
    pub active_layout: Layout,
    /// Whether automatic switching was enabled.
    pub auto_switch_enabled: bool,
    /// Token currently being assembled when the snapshot was taken.
    #[serde(default)]
    pub current_token: String,
    /// The name of the active backend.
    pub backend_name: String,
    /// Statistics snapshot.
    pub stats: CrashStats,
}

impl Default for CrashState {
    fn default() -> Self {
        Self {
            timestamp: Utc::now(),
            active_layout: Layout::EnUs,
            auto_switch_enabled: false,
            current_token: String::new(),
            backend_name: String::new(),
            stats: CrashStats::default(),
        }
    }
}

/// Manager for crash recovery state.
///
/// This manager handles saving, loading, and clearing crash state files.
/// It implements `Drop` to automatically clear the crash state on normal
/// shutdown, preventing false crash detection on restart.
pub struct CrashRecoveryManager {
    /// Path to the crash state file.
    crash_path: PathBuf,
}

impl CrashRecoveryManager {
    /// Create a new crash recovery manager.
    ///
    /// # Arguments
    ///
    /// * `state_dir` - The directory where crash state should be stored.
    ///   Typically `~/.local/state/myswitcher/`.
    ///
    /// # Returns
    ///
    /// A new `CrashRecoveryManager` instance.
    pub fn new(state_dir: PathBuf) -> Self {
        let crash_path = state_dir.join("crash_state.json");
        Self { crash_path }
    }

    /// Get the path to the crash state file.
    pub fn crash_path(&self) -> &Path {
        &self.crash_path
    }

    /// Save the current daemon state to the crash state file.
    ///
    /// This method uses atomic write via temp file + rename to ensure
    /// the crash state file is not corrupted if the daemon crashes
    /// during the write operation.
    ///
    /// # Arguments
    ///
    /// * `state` - The current daemon state to save.
    ///
    /// # Returns
    ///
    /// * `Ok(())` if the state was saved successfully.
    /// * `Err(anyhow::Error)` if saving failed.
    pub fn save_state(&self, state: &CrashState) -> Result<()> {
        // Ensure the state directory exists
        if let Some(parent) = self.crash_path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create state directory {}", parent.display())
            })?;
        }

        // Atomic write via temp file + rename
        let write_dir = self.crash_path.parent().unwrap_or_else(|| Path::new("."));
        let temp_file = NamedTempFile::new_in(write_dir)
            .with_context(|| "failed to create temp file for crash state")?;

        {
            let mut writer = temp_file.as_file();
            serde_json::to_writer_pretty(&mut writer, state)
                .context("failed to serialize crash state")?;
            writer.flush().context("failed to flush temp file")?;
            writer
                .sync_all()
                .context("failed to sync temp file to disk")?;
        }

        // Atomic rename
        temp_file.persist(&self.crash_path).with_context(|| {
            format!(
                "failed to persist crash state to {}",
                self.crash_path.display()
            )
        })?;

        Ok(())
    }

    /// Check if a crash state file exists.
    ///
    /// # Returns
    ///
    /// * `Ok(true)` if a crash state file exists.
    /// * `Ok(false)` if no crash state file exists.
    /// * `Err(anyhow::Error)` if checking failed.
    pub fn has_crash_state(&self) -> Result<bool> {
        Ok(self.crash_path.exists())
    }

    /// Load the crash state from disk.
    ///
    /// # Returns
    ///
    /// * `Ok(Some(CrashState))` if a crash state was loaded successfully.
    /// * `Ok(None)` if no crash state exists.
    /// * `Err(anyhow::Error)` if loading failed.
    pub fn load_crash_state(&self) -> Result<Option<CrashState>> {
        if !self.crash_path.exists() {
            return Ok(None);
        }

        let content = fs::read_to_string(&self.crash_path).with_context(|| {
            format!(
                "failed to read crash state from {}",
                self.crash_path.display()
            )
        })?;
        let state: CrashState = serde_json::from_str(&content).with_context(|| {
            format!(
                "failed to parse crash state from {}",
                self.crash_path.display()
            )
        })?;
        Ok(Some(state))
    }

    /// Clear the crash state file.
    ///
    /// This should be called on graceful shutdown to prevent false
    /// crash detection on the next startup.
    ///
    /// # Returns
    ///
    /// * `Ok(())` if the state was cleared successfully.
    /// * `Err(anyhow::Error)` if clearing failed.
    pub fn clear_crash_state(&self) -> Result<()> {
        if self.crash_path.exists() {
            fs::remove_file(&self.crash_path).with_context(|| {
                format!("failed to remove crash state {}", self.crash_path.display())
            })?;
        }
        Ok(())
    }
}

impl Drop for CrashRecoveryManager {
    /// Clear the crash state on normal shutdown.
    ///
    /// This prevents false crash detection when the daemon terminates
    /// gracefully. If the daemon crashes, the `Drop` implementation
    /// may not run, leaving the crash state for recovery on next startup.
    fn drop(&mut self) {
        if let Err(error) = self.clear_crash_state() {
            // Log the error but don panic in Drop
            eprintln!("warning: failed to clear crash state on drop: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn setup_test_dir() -> (TempDir, PathBuf) {
        let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
        let state_dir = temp_dir.path().join("state");
        fs::create_dir_all(&state_dir).expect("failed to create state dir");
        (temp_dir, state_dir)
    }

    #[test]
    fn test_crash_stats_default() {
        let stats = CrashStats::default();
        assert_eq!(stats.total_corrections, 0);
        assert_eq!(stats.total_keystrokes, 0);
        assert_eq!(stats.false_positives, 0);
        assert_eq!(stats.uptime_seconds, 0);
    }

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

    #[test]
    fn test_crash_state_creation() {
        let stats = CrashStats::default();
        let state = CrashState {
            timestamp: Utc::now(),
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

    #[test]
    fn test_crash_state_default() {
        let state = CrashState::default();
        assert_eq!(state.active_layout, Layout::EnUs);
        assert!(!state.auto_switch_enabled);
        assert!(state.current_token.is_empty());
        assert!(state.backend_name.is_empty());
        assert_eq!(state.stats.total_corrections, 0);
    }

    #[test]
    fn test_manager_creation() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());
        assert!(manager.has_crash_state().is_ok());
        assert!(!manager.has_crash_state().unwrap());
    }

    #[test]
    fn test_save_state_creates_file() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());

        let state = CrashState::default();
        manager.save_state(&state).expect("failed to save state");

        assert!(manager.crash_path().exists());
    }

    #[test]
    fn test_load_crash_state_returns_saved_state() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());

        let original = CrashState {
            timestamp: Utc::now(),
            active_layout: Layout::Ru,
            auto_switch_enabled: false,
            current_token: String::from("привет"),
            backend_name: String::from("evdev"),
            stats: CrashStats {
                total_corrections: 25,
                total_keystrokes: 250,
                false_positives: 2,
                uptime_seconds: 120,
            },
        };

        manager.save_state(&original).expect("failed to save state");

        let loaded = manager
            .load_crash_state()
            .expect("failed to load state")
            .expect("crash state should exist");

        assert_eq!(loaded.active_layout, original.active_layout);
        assert_eq!(loaded.auto_switch_enabled, original.auto_switch_enabled);
        assert_eq!(loaded.current_token, original.current_token);
        assert_eq!(loaded.backend_name, original.backend_name);
    }

    #[test]
    fn test_has_crash_state_after_save() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());

        assert!(!manager.has_crash_state().unwrap());

        manager
            .save_state(&CrashState::default())
            .expect("failed to save state");
        assert!(manager.has_crash_state().unwrap());
    }

    #[test]
    fn test_clear_crash_state_removes_file() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());

        manager
            .save_state(&CrashState::default())
            .expect("failed to save state");
        assert!(manager.has_crash_state().unwrap());

        manager.clear_crash_state().expect("failed to clear state");
        assert!(!manager.has_crash_state().unwrap());
    }

    #[test]
    fn test_load_crash_state_returns_none_when_missing() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());

        let result = manager.load_crash_state().expect("load should not fail");
        assert!(result.is_none());
    }

    #[test]
    fn test_serialization_roundtrip() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());

        let original = CrashState {
            timestamp: Utc::now(),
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
}
