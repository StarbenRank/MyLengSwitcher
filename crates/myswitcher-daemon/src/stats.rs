use serde::{Deserialize, Serialize};

use myswitcher_core::{Decision, DecisionAction, DecisionReason};
use myswitcher_ipc::StatsSnapshot;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DaemonStats {
    pub corrected_words: u64,
    pub manual_conversions: u64,
    pub skipped_technical: u64,
    pub bypassed_contexts: u64,
    pub backend_failures: u64,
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

        if decision
            .reasons
            .iter()
            .any(|reason| matches!(reason, DecisionReason::TechnicalToken))
        {
            self.skipped_technical = self.skipped_technical.saturating_add(1);
        }
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            corrected_words: self.corrected_words,
            manual_conversions: self.manual_conversions,
            skipped_technical: self.skipped_technical,
            bypassed_contexts: self.bypassed_contexts,
            backend_failures: self.backend_failures,
        }
    }
}
