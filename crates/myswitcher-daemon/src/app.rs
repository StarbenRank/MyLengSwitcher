use std::path::PathBuf;

use anyhow::{Context, Result};
use myswitcher_config::{load_learning, save_json, AppConfig, AppPaths};
use myswitcher_core::{Decision, DecisionContext, DecisionEngine, FieldKind, Layout};
use myswitcher_ipc::{ClientRequest, DaemonResponse, DaemonStatus};
use myswitcher_platform::is_boundary;

use crate::crash_recovery::{CrashRecoveryManager, CrashState, CrashStats};
use crate::health::BackendHealth;
use crate::selected_text::convert_selected_text_auto;
use crate::stats::DaemonStats;

#[derive(Debug)]
pub struct DaemonApp {
    pub config: AppConfig,
    pub config_path: PathBuf,
    pub paths: AppPaths,
    pub engine: DecisionEngine,
    pub stats: DaemonStats,
    pub auto_switch: bool,
    pub active_layout: Layout,
    pub backend_name: String,
    pub last_error: Option<String>,
    pub health_tracker: Option<BackendHealth>,
}

impl DaemonApp {
    pub fn load(config_path: PathBuf, paths: AppPaths, stats: DaemonStats) -> Result<Self> {
        let config = AppConfig::load_or_default(&config_path)?;
        let learning = load_learning(&paths.learning_path)?;
        let engine = DecisionEngine::new(config.engine_config(), config.exception_set(), learning);

        Ok(Self {
            auto_switch: config.general.auto_switch,
            config,
            config_path,
            paths,
            engine,
            stats,
            active_layout: Layout::EnUs,
            backend_name: "idle".to_string(),
            last_error: None,
            health_tracker: None,
        })
    }

    pub fn status(&self, mode: &str) -> DaemonStatus {
        DaemonStatus {
            mode: mode.to_string(),
            auto_switch: self.auto_switch,
            active_layout: self.active_layout,
            backend_name: self.backend_name.clone(),
            last_error: self.last_error.clone(),
        }
    }

    pub fn set_backend_name(&mut self, name: impl Into<String>) {
        self.backend_name = name.into();
    }

    /// Set the backend health tracker.
    ///
    /// This is called by the interactive backend when it starts.
    pub fn set_health_tracker(&mut self, health: BackendHealth) {
        self.health_tracker = Some(health);
    }

    /// Get the current health status.
    ///
    /// Returns `true` if the backend is healthy, `false` otherwise.
    /// Returns `true` if no health tracker is set (assumes healthy).
    pub fn is_backend_healthy(&self) -> bool {
        self.health_tracker
            .as_ref()
            .map(|h| h.is_healthy())
            .unwrap_or(true)
    }

    /// Get health statistics.
    ///
    /// Returns `None` if no health tracker is set.
    pub fn get_health_stats(&self) -> Option<crate::health::HealthStats> {
        self.health_tracker.as_ref().map(|h| h.get_stats())
    }

    /// Mark a backend success event.
    pub fn mark_backend_success(&self) {
        if let Some(ref health) = self.health_tracker {
            health.mark_success();
        }
    }

    /// Mark a backend failure event.
    pub fn mark_backend_failure(&self) {
        if let Some(ref health) = self.health_tracker {
            health.mark_failure();
        }
    }

    /// Attempt backend recovery.
    ///
    /// Returns `true` if recovery was attempted.
    pub fn attempt_backend_recovery(&self) -> bool {
        if let Some(ref health) = self.health_tracker {
            health.attempt_recovery()
        } else {
            false
        }
    }

    pub fn process_token(&mut self, token: &str, context: DecisionContext) -> Decision {
        if !self.auto_switch && !context.manual {
            return Decision::keep(
                myswitcher_core::DecisionReason::AlreadyBestCandidate,
                "automatic switching is disabled",
            );
        }

        let decision = self.engine.decide(token, &context);
        self.stats.record(&decision, context.manual);

        if let Some(replacement) = decision.replacement.as_deref() {
            if context.manual {
                let layout = decision.target_layout.unwrap_or(context.active_layout);
                self.engine.observe_user_choice(token, replacement, layout);
            }
        }

        if let Some(layout) = decision.target_layout {
            self.active_layout = layout;
        }

        decision
    }

    pub fn process_text_stream(&mut self, input: &str) -> String {
        let mut output = String::with_capacity(input.len());
        let mut token = String::new();

        for ch in input.chars() {
            if is_boundary(ch) {
                output.push_str(&self.resolve_buffered_token(&token));
                token.clear();
                output.push(ch);
            } else {
                token.push(ch);
            }
        }

        output.push_str(&token);
        output
    }

    pub fn handle_request(&mut self, request: ClientRequest, mode: &str) -> DaemonResponse {
        match request {
            ClientRequest::Ping => DaemonResponse::Pong,
            ClientRequest::Status => DaemonResponse::Status(self.status(mode)),
            ClientRequest::Stats => DaemonResponse::Stats(self.stats.snapshot()),
            ClientRequest::SetAutoSwitch { enabled } => {
                self.auto_switch = enabled;
                self.config.general.auto_switch = enabled;
                if let Err(error) = self.config.save(&self.config_path) {
                    self.last_error = Some(error.to_string());
                }
                if let Err(error) = self.persist() {
                    self.last_error = Some(error.to_string());
                }
                DaemonResponse::Ack {
                    message: format!("auto_switch={enabled}"),
                }
            }
            ClientRequest::ReloadConfig => match self.reload() {
                Ok(()) => DaemonResponse::Ack {
                    message: "configuration reloaded".to_string(),
                },
                Err(error) => {
                    self.last_error = Some(error.to_string());
                    DaemonResponse::Error {
                        message: error.to_string(),
                    }
                }
            },
            ClientRequest::Shutdown => DaemonResponse::Ack {
                message: "shutdown requested".to_string(),
            },
            ClientRequest::ConvertToken { token, context } => {
                let decision = self.process_token(&token, context);
                if let Err(error) = self.persist() {
                    self.last_error = Some(error.to_string());
                }
                DaemonResponse::Decision(decision)
            }
            ClientRequest::ConvertSelection => match convert_selected_text_auto(self) {
                Ok(text) => DaemonResponse::SelectedTextConversion { text },
                Err(e) => {
                    self.last_error = Some(format!("clipboard error: {}", e));
                    DaemonResponse::Error {
                        message: format!("failed to convert selection: {}", e),
                    }
                }
            },
        }
    }

    /// Handle selected text conversion directly (not via IPC).
    ///
    /// This is a convenience method for keyboard hotkey handlers.
    pub fn handle_convert_selection(&mut self) -> Result<String, String> {
        convert_selected_text_auto(self).map_err(|e| e.to_string())
    }

    pub fn persist(&self) -> Result<()> {
        save_json(&self.paths.learning_path, &self.engine.learning)
            .context("failed to persist learning store")?;
        save_json(&self.paths.stats_path, &self.stats).context("failed to persist stats")
    }

    fn reload(&mut self) -> Result<()> {
        self.config = AppConfig::load_or_default(&self.config_path)?;
        self.auto_switch = self.config.general.auto_switch;
        self.engine.config = self.config.engine_config();
        self.engine.exceptions = self.config.exception_set();
        Ok(())
    }

    fn resolve_buffered_token(&mut self, token: &str) -> String {
        if token.is_empty() {
            return String::new();
        }

        let decision = self.process_token(
            token,
            DecisionContext {
                active_layout: self.active_layout,
                field_kind: FieldKind::Normal,
                ..DecisionContext::default()
            },
        );

        decision.replacement.unwrap_or_else(|| token.to_string())
    }

    /// Save the current daemon state for crash recovery.
    ///
    /// This method creates a snapshot of the current daemon state
    /// and saves it using the provided crash recovery manager.
    ///
    /// # Arguments
    ///
    /// * `manager` - The crash recovery manager to use for saving.
    ///
    /// # Returns
    ///
    /// * `Ok(())` if the state was saved successfully.
    /// * `Err(anyhow::Error)` if saving failed.
    pub fn save_crash_state(&self, manager: &CrashRecoveryManager) -> Result<()> {
        let state = CrashState {
            timestamp: chrono::Utc::now(),
            active_layout: self.active_layout,
            auto_switch_enabled: self.auto_switch,
            current_token: String::new(),
            backend_name: self.backend_name.clone(),
            stats: CrashStats {
                total_corrections: self.stats.snapshot().total_corrections,
                total_keystrokes: self.stats.snapshot().total_keystrokes,
                false_positives: self.stats.snapshot().false_positives,
                uptime_seconds: self.stats.snapshot().uptime_seconds,
            },
        };
        manager.save_state(&state)
    }
}
