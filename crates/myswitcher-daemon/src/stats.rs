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
            start_time: Instant::now(),
        }
    }
}

impl DaemonStats {
    pub fn record(&mut self, decision: &Decision, manual: bool) {
        match decision.action {
            DecisionAction::Replace => {
                self.corrected_words = self.corrected_words.saturating_add(1);
                if manual {
                    self.manual_conversions = self.manual_conversions.saturating_add(1);
                }
            }
            DecisionAction::Bypass => {
                self.bypassed_contexts = self.bypassed_contexts.saturating_add(1);
            }
            DecisionAction::Keep => {}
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

    /// Record keystrokes for crash recovery tracking.
    pub fn record_keystrokes(&mut self, count: u64) {
        self.total_keystrokes = self.total_keystrokes.saturating_add(count);
    }

    /// Record a false positive for crash recovery tracking.
    pub fn record_false_positive(&mut self) {
        self.false_positives = self.false_positives.saturating_add(1);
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
        }
    }
}
