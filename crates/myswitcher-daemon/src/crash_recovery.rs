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
//! 2. **Crash Detection & Recovery**: On startup, `main.rs` loads the file
//!    through the config crate's `load_json_or_quarantined` (unreadable or
//!    corrupt files are quarantined to `<path>.bad`, never deleted) — this
//!    module only writes and clears it. Второй
//!    (мёртвый) загрузчик с удаляющим fallback'ом удалён.
//!
//! 3. **Graceful Shutdown**: On normal termination, the crash state is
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
    /// Replacements suppressed by the suppress window (cumulative).
    #[serde(default)]
    pub suppressed_replacements: u64,
    /// Replacements that lost the race against continued typing (cumulative).
    #[serde(default)]
    pub raced_replacements: u64,
    /// Replacements whose injection failed terminally (cumulative).
    #[serde(default)]
    pub failed_replacements: u64,
    /// Manual conversions recorded (cumulative).
    #[serde(default)]
    pub manual_conversions: u64,
    /// Technical token observations skipped (cumulative).
    #[serde(default)]
    pub skipped_technical: u64,
    /// Bypassed context observations (cumulative).
    #[serde(default)]
    pub bypassed_contexts: u64,
    /// Backend layout switch/verification failures (cumulative).
    #[serde(default)]
    pub backend_failures: u64,
    /// Selected-text conversions recorded (cumulative).
    #[serde(default)]
    pub selected_text_conversions: u64,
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
            backend_name: String::new(),
            stats: CrashStats::default(),
        }
    }
}

/// F10: тонкий хук fsync родительского каталога после атомарного rename
/// (и после remove в `clear_crash_state`). Без него запись каталога может
/// потеряться при отключении питания. Тест-пин `persist_fsyncs_parent_dir`
/// считает успешные вызовы хука.
fn fsync_parent_dir(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let dir = fs::File::open(parent)
        .with_context(|| format!("failed to open parent directory {}", parent.display()))?;
    dir.sync_all()
        .with_context(|| format!("failed to sync parent directory {}", parent.display()))?;
    #[cfg(test)]
    PARENT_DIR_FSYNC_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

#[cfg(test)]
static PARENT_DIR_FSYNC_CALLS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Manager for crash recovery state.
///
/// This manager handles saving and clearing crash state files (loading on
/// startup happens in `main.rs` via the config crate's quarantine loader).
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
        // D7: сериализуем состояние в строку ДО создания каталога/временного
        // файла и любых изменений на диске — ошибка сериализации не оставляет
        // мусора и не трогает предыдущую улику краша.
        let payload = serde_json::to_string_pretty(state)
            .context("failed to serialize crash state")?;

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
            writer
                .write_all(payload.as_bytes())
                .context("failed to write temp file")?;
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

        // F10: rename переживает потерю питания только после fsync родителя.
        fsync_parent_dir(&self.crash_path)?;

        Ok(())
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
        // D1: один best-effort remove без предварительной exists()-проверки:
        // исчезновение файла между проверкой и удалением (NotFound) — успех.
        match fs::remove_file(&self.crash_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to remove crash state {}", self.crash_path.display())
                });
            }
        }
        // Q15d/F10: удаление тоже переживает потерю питания только после
        // fsync родительского каталога.
        fsync_parent_dir(&self.crash_path)?;
        Ok(())
    }
}

// H10: Drop-очистки crash-state больше НЕТ. Раньше Drop удалял файл при
// ЛЮБОМ завершении процесса — включая аварийный выход на старте (ошибка
// бэкенда), когда улика краша ещё не разобрана. Очистка теперь только
// явная — в graceful-shutdown пути main() после финального flush.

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
            ..CrashStats::default()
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
            backend_name: String::from("evdev"),
            stats,
        };
        assert_eq!(state.active_layout, Layout::Ru);
        assert!(state.auto_switch_enabled);
        assert_eq!(state.backend_name, "evdev");
    }

    #[test]
    fn test_crash_state_default() {
        let state = CrashState::default();
        assert_eq!(state.active_layout, Layout::EnUs);
        assert!(!state.auto_switch_enabled);
        assert!(state.backend_name.is_empty());
        assert_eq!(state.stats.total_corrections, 0);
    }

    #[test]
    fn test_manager_creation() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());
        assert!(!manager.crash_path().exists());
        assert!(manager.crash_path().ends_with("crash_state.json"));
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
    fn test_save_then_clear_removes_file() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());

        manager
            .save_state(&CrashState::default())
            .expect("failed to save state");
        assert!(manager.crash_path().exists());

        manager.clear_crash_state().expect("failed to clear state");
        assert!(!manager.crash_path().exists());
    }

    #[test]
    fn test_serialization_roundtrip() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir.clone());

        let original = CrashState {
            timestamp: Utc::now(),
            active_layout: Layout::EnUs,
            auto_switch_enabled: true,
            backend_name: String::from("stdin-demo"),
            stats: CrashStats {
                total_corrections: 42,
                total_keystrokes: 1000,
                false_positives: 3,
                uptime_seconds: 7200,
                ..CrashStats::default()
            },
        };

        manager.save_state(&original).expect("failed to save state");
        // Загрузка в проде идёт через конфиговый `load_json_or_quarantined`;
        // здесь проверяется сам сериализованный формат.
        let content = fs::read_to_string(manager.crash_path()).expect("saved file must be readable");
        let loaded: CrashState =
            serde_json::from_str(&content).expect("saved state must parse back");

        assert_eq!(loaded.active_layout, original.active_layout);
        assert_eq!(loaded.auto_switch_enabled, original.auto_switch_enabled);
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

    /// D1: clear_crash_state — одиночный best-effort remove; отсутствие
    /// файла (в т.ч. гонка с параллельным удалителем) даёт Ok.
    #[test]
    fn crash_recovery_remove_tolerates_missing() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir);
        manager
            .clear_crash_state()
            .expect("missing crash state must be tolerated");
        manager
            .save_state(&CrashState::default())
            .expect("failed to save state");
        manager.clear_crash_state().expect("first clear failed");
        assert!(!manager.crash_path().exists());
        manager
            .clear_crash_state()
            .expect("second clear must tolerate NotFound race");
    }

    /// F10: после атомарного persist (temp write + rename) каталог файла
    /// синхронизируется (open dir + sync_all), иначе rename не переживёт
    /// потерю питания.
    #[test]
    fn persist_fsyncs_parent_dir() {
        use std::sync::atomic::Ordering;

        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir);
        let before = PARENT_DIR_FSYNC_CALLS.load(Ordering::SeqCst);
        manager
            .save_state(&CrashState::default())
            .expect("failed to save state");
        let after = PARENT_DIR_FSYNC_CALLS.load(Ordering::SeqCst);
        assert!(
            after > before,
            "save_state must fsync the parent directory after rename"
        );
    }

    /// D7/F5: счётчики исходов, участвующие в crash-stats max-merge
    /// (commit fd1baab), переживают сохранение/чтение без потерь.
    #[test]
    fn crash_stats_max_merge_counters_roundtrip() {
        let (_temp_dir, state_dir) = setup_test_dir();
        let manager = CrashRecoveryManager::new(state_dir);
        let original = CrashState {
            stats: CrashStats {
                total_corrections: 11,
                total_keystrokes: 222,
                false_positives: 3,
                uptime_seconds: 4444,
                suppressed_replacements: 5,
                raced_replacements: 6,
                failed_replacements: 7,
                manual_conversions: 8,
                skipped_technical: 9,
                bypassed_contexts: 10,
                backend_failures: 11,
                selected_text_conversions: 12,
            },
            ..CrashState::default()
        };
        manager.save_state(&original).expect("failed to save state");
        let content =
            fs::read_to_string(manager.crash_path()).expect("saved file must be readable");
        let loaded: CrashState =
            serde_json::from_str(&content).expect("saved state must parse back");
        assert_eq!(loaded.stats.suppressed_replacements, 5);
        assert_eq!(loaded.stats.raced_replacements, 6);
        assert_eq!(loaded.stats.failed_replacements, 7);
        assert_eq!(loaded.stats.manual_conversions, 8);
        assert_eq!(loaded.stats.skipped_technical, 9);
        assert_eq!(loaded.stats.bypassed_contexts, 10);
        assert_eq!(loaded.stats.backend_failures, 11);
        assert_eq!(loaded.stats.selected_text_conversions, 12);
        assert_eq!(loaded.stats.total_corrections, 11);
        assert_eq!(loaded.stats.total_keystrokes, 222);
        assert_eq!(loaded.stats.false_positives, 3);
        assert_eq!(loaded.stats.uptime_seconds, 4444);
    }

    /// L2: старые crash_state.json без новых счётчиков читаются с нулями
    /// (serde(default) сохраняет обратную совместимость формата).
    #[test]
    fn crash_stats_old_json_defaults_new_counters_to_zero() {
        let json = r#"{"total_corrections":1,"total_keystrokes":2,"false_positives":3,"uptime_seconds":4}"#;
        let stats: CrashStats = serde_json::from_str(json).expect("old CrashStats must parse");
        assert_eq!(stats.total_corrections, 1);
        assert_eq!(stats.manual_conversions, 0);
        assert_eq!(stats.skipped_technical, 0);
        assert_eq!(stats.bypassed_contexts, 0);
        assert_eq!(stats.backend_failures, 0);
        assert_eq!(stats.selected_text_conversions, 0);
    }
}
