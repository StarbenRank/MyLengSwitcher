use serde::{Deserialize, Serialize};
use std::time::Instant;

use myswitcher_core::{Decision, DecisionAction, DecisionReason};
use myswitcher_ipc::StatsSnapshot;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStats {
    pub corrected_words: u64,
    pub manual_conversions: u64,
    pub skipped_technical: u64,
    pub bypassed_contexts: u64,
    pub backend_failures: u64,
    #[serde(default)]
    pub selected_text_conversions: u64,
    #[serde(default)]
    /// Total keystrokes processed (tracked for crash recovery).
    pub total_keystrokes: u64,
    #[serde(default)]
    /// False positives count (tracked for crash recovery).
    pub false_positives: u64,
    #[serde(default)]
    /// Replacements suppressed by the suppress window (never injected).
    pub suppressed_replacements: u64,
    #[serde(default)]
    /// Replacements that lost the race against continued typing.
    pub raced_replacements: u64,
    #[serde(default)]
    /// Replacements whose injection failed terminally.
    pub failed_replacements: u64,
    /// Daemon start time for uptime calculation.
    #[serde(skip, default = "Instant::now")]
    pub start_time: Instant,
}

impl Default for DaemonStats {
    fn default() -> Self {
        Self {
            corrected_words: 0,
            manual_conversions: 0,
            skipped_technical: 0,
            bypassed_contexts: 0,
            backend_failures: 0,
            selected_text_conversions: 0,
            total_keystrokes: 0,
            false_positives: 0,
            suppressed_replacements: 0,
            raced_replacements: 0,
            failed_replacements: 0,
            start_time: Instant::now(),
        }
    }
}

/// Merge crash-state counters into loaded persistent stats (crash-stats
/// merge). Both sides are CUMULATIVE snapshots of the same counters: the
/// crash-state is built from the live stats (`current_crash_state`) and the
/// same 30s tick that saves it also flushes stats.json, so ADDING would
/// double-count nearly everything (loaded 105 + crash 105). Per-counter
/// `max` is the correct merge: in the common case both are equal, and
/// whenever the last crash tick is ahead of the last stats flush (counters
/// accumulated in between, never persisted) the crash value wins.
/// Pure function for testing.
pub fn merge_crash_stats(
    mut stats: DaemonStats,
    crash: crate::crash_recovery::CrashStats,
) -> DaemonStats {
    stats.corrected_words = stats.corrected_words.max(crash.total_corrections);
    stats.total_keystrokes = stats.total_keystrokes.max(crash.total_keystrokes);
    stats.false_positives = stats.false_positives.max(crash.false_positives);
    stats.suppressed_replacements =
        stats.suppressed_replacements.max(crash.suppressed_replacements);
    stats.raced_replacements = stats.raced_replacements.max(crash.raced_replacements);
    stats.failed_replacements = stats.failed_replacements.max(crash.failed_replacements);
    stats.manual_conversions = stats.manual_conversions.max(crash.manual_conversions);
    stats.skipped_technical = stats.skipped_technical.max(crash.skipped_technical);
    stats.bypassed_contexts = stats.bypassed_contexts.max(crash.bypassed_contexts);
    stats.backend_failures = stats.backend_failures.max(crash.backend_failures);
    stats.selected_text_conversions = stats
        .selected_text_conversions
        .max(crash.selected_text_conversions);
    stats
}

impl DaemonStats {
    /// Учёт ПРИМЕНЁННОЙ замены: вызывается только после того, как инъекция
    /// реально состоялась (ReplacementOutcome::Applied). Решение само по себе
    /// (decision-time) статистику не двигает — иначе подавленная/отменённая
    /// замена считалась бы исправленным словом.
    pub fn record_applied(&mut self, decision: &Decision, manual: bool) {
        match decision.action {
            DecisionAction::Replace => {
                self.corrected_words = self.corrected_words.saturating_add(1);
                if manual {
                    self.manual_conversions = self.manual_conversions.saturating_add(1);
                }
            }
            DecisionAction::Bypass | DecisionAction::Keep => {}
        }
    }

    /// Наблюдение без замены: решение Keep/Bypass и технические токены.
    /// Это классификация решения, а не факт замены, поэтому corrected_words
    /// не трогается; вызывается путями, где замена не инжектится (IPC-запрос
    /// решения, текстовый поток, ручная конвертация без изменения слова).
    pub fn record_observation(&mut self, decision: &Decision) {
        match decision.action {
            DecisionAction::Bypass => {
                self.bypassed_contexts = self.bypassed_contexts.saturating_add(1);
            }
            DecisionAction::Replace | DecisionAction::Keep => {}
        }

        if decision.reasons.iter().any(|reason| {
            matches!(
                reason,
                DecisionReason::TechnicalToken
                    | DecisionReason::UrlLike
                    | DecisionReason::EmailLike
                    | DecisionReason::FilePathLike
                    | DecisionReason::IdentifierLike
                    | DecisionReason::MixedScript
            )
        }) {
            self.skipped_technical = self.skipped_technical.saturating_add(1);
        }
    }

    /// Record a selected text conversion.
    pub fn record_selected_text_conversion(&mut self) {
        self.selected_text_conversions = self.selected_text_conversions.saturating_add(1);
    }

    /// Record a backend failure: the layout backend could not perform the
    /// requested switch (verify-поллинг T1.4 исчерпал ретраи).
    pub fn record_backend_failure(&mut self) {
        self.backend_failures = self.backend_failures.saturating_add(1);
    }

    /// Record keystrokes for crash recovery tracking.
    pub fn record_keystrokes(&mut self, count: u64) {
        self.total_keystrokes = self.total_keystrokes.saturating_add(count);
    }

    /// Record a false positive for crash recovery tracking.
    pub fn record_false_positive(&mut self) {
        self.false_positives = self.false_positives.saturating_add(1);
    }

    /// Record a replacement suppressed by the suppress window.
    pub fn record_suppressed(&mut self) {
        self.suppressed_replacements = self.suppressed_replacements.saturating_add(1);
    }

    /// Record a replacement that lost the race against continued typing.
    pub fn record_raced(&mut self) {
        self.raced_replacements = self.raced_replacements.saturating_add(1);
    }

    /// Record a terminally failed replacement injection.
    pub fn record_failed(&mut self) {
        self.failed_replacements = self.failed_replacements.saturating_add(1);
    }

    /// Calculate uptime in seconds.
    pub fn uptime_seconds(&self) -> u64 {
        self.start_time.elapsed().as_secs()
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            corrected_words: self.corrected_words,
            manual_conversions: self.manual_conversions,
            skipped_technical: self.skipped_technical,
            bypassed_contexts: self.bypassed_contexts,
            backend_failures: self.backend_failures,
            selected_text_conversions: self.selected_text_conversions,
            total_corrections: self.corrected_words,
            total_keystrokes: self.total_keystrokes,
            false_positives: self.false_positives,
            uptime_seconds: self.uptime_seconds(),
            suppressed_replacements: self.suppressed_replacements,
            raced_replacements: self.raced_replacements,
            failed_replacements: self.failed_replacements,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keystrokes_accumulates_and_reaches_snapshot() {
        let mut stats = DaemonStats::default();
        assert_eq!(stats.total_keystrokes, 0);

        stats.record_keystrokes(1);
        stats.record_keystrokes(41);
        assert_eq!(stats.total_keystrokes, 42);
        assert_eq!(stats.snapshot().total_keystrokes, 42);
    }

    #[test]
    fn suppressed_raced_failed_each_increment_exactly_once() {
        let mut stats = DaemonStats::default();
        stats.record_suppressed();
        assert_eq!(stats.suppressed_replacements, 1);
        assert_eq!(stats.snapshot().suppressed_replacements, 1);
        stats.record_raced();
        assert_eq!(stats.raced_replacements, 1);
        assert_eq!(stats.snapshot().raced_replacements, 1);
        stats.record_failed();
        assert_eq!(stats.failed_replacements, 1);
        assert_eq!(stats.snapshot().failed_replacements, 1);
        // Each path touches only its own counter.
        assert_eq!(stats.suppressed_replacements, 1);
        assert_eq!(stats.raced_replacements, 1);
        assert_eq!(stats.corrected_words, 0);
    }

    #[test]
    fn merge_crash_stats_takes_per_counter_max_without_double_counting() {
        use crate::crash_recovery::CrashStats;
        // Common case: the same tick flushed stats.json and saved the crash
        // state, so both snapshots agree (105 == 105). Merging must NOT add
        // (210) — per-counter max keeps 105.
        let stats = DaemonStats {
            corrected_words: 105,
            manual_conversions: 4,
            total_keystrokes: 100,
            false_positives: 2,
            suppressed_replacements: 7,
            ..DaemonStats::default()
        };
        let merged = merge_crash_stats(
            stats.clone(),
            CrashStats {
                total_corrections: 105,
                total_keystrokes: 100,
                false_positives: 2,
                uptime_seconds: 99,
                suppressed_replacements: 7,
                raced_replacements: 0,
                failed_replacements: 0,
                ..CrashStats::default()
            },
        );
        assert_eq!(merged.corrected_words, 105, "equal snapshots must not double-count");
        assert_eq!(merged.total_keystrokes, 100);
        assert_eq!(merged.false_positives, 2);
        assert_eq!(merged.manual_conversions, 4);

        // Crash tick ahead of the last stats flush: the larger crash value
        // wins per counter; counters where loaded stats are ahead keep the
        // loaded value.
        let merged = merge_crash_stats(
            stats,
            CrashStats {
                total_corrections: 130,
                total_keystrokes: 30,
                false_positives: 5,
                uptime_seconds: 99,
                suppressed_replacements: 3,
                raced_replacements: 9,
                failed_replacements: 1,
                manual_conversions: 12,
                skipped_technical: 4,
                bypassed_contexts: 2,
                backend_failures: 6,
                selected_text_conversions: 8,
            },
        );
        assert_eq!(merged.corrected_words, 130);
        assert_eq!(merged.total_keystrokes, 100);
        assert_eq!(merged.false_positives, 5);
        assert_eq!(merged.suppressed_replacements, 7);
        assert_eq!(merged.raced_replacements, 9);
        assert_eq!(merged.failed_replacements, 1);
        assert_eq!(merged.manual_conversions, 12);
        assert_eq!(merged.skipped_technical, 4);
        assert_eq!(merged.bypassed_contexts, 2);
        assert_eq!(merged.backend_failures, 6);
        assert_eq!(merged.selected_text_conversions, 8);
    }

    #[test]
    fn merge_crash_stats_max_merges_new_l2_counters_and_keeps_larger_loaded() {
        use crate::crash_recovery::CrashStats;
        let stats = DaemonStats {
            manual_conversions: 10,
            skipped_technical: 20,
            bypassed_contexts: 30,
            backend_failures: 40,
            selected_text_conversions: 50,
            ..DaemonStats::default()
        };
        let merged = merge_crash_stats(
            stats,
            CrashStats {
                manual_conversions: 5,
                skipped_technical: 25,
                bypassed_contexts: 15,
                backend_failures: 45,
                selected_text_conversions: 35,
                ..CrashStats::default()
            },
        );
        assert_eq!(merged.manual_conversions, 10);
        assert_eq!(merged.skipped_technical, 25);
        assert_eq!(merged.bypassed_contexts, 30);
        assert_eq!(merged.backend_failures, 45);
        assert_eq!(merged.selected_text_conversions, 50);
    }

    #[test]
    fn record_keystrokes_saturates_instead_of_overflowing() {
        let mut stats = DaemonStats {
            total_keystrokes: u64::MAX,
            ..DaemonStats::default()
        };
        stats.record_keystrokes(10);
        assert_eq!(stats.total_keystrokes, u64::MAX);
    }
}
