use std::path::PathBuf;

use anyhow::{Context, Result};
use myswitcher_config::{
    load_json_or_default, load_learning, save_json, AppConfig, AppPaths, BackendMode,
};
use myswitcher_core::{
    Decision, DecisionContext, DecisionEngine, FieldKind, Layout, TinyAssistant, TinyFeedbackSample,
};
use myswitcher_ipc::{ClientRequest, DaemonResponse, DaemonStatus};
use myswitcher_platform::{is_boundary, probe_platform};

use crate::crash_recovery::{CrashRecoveryManager, CrashState, CrashStats};
use crate::hotkeys::HotkeyBindings;
use crate::selected_text::convert_selected_text_auto;
use crate::stats::DaemonStats;

/// Result of a token conversion operation.
#[derive(Debug, Clone)]
pub struct ConversionResult {
    pub original: String,
    pub replacement: String,
    pub target_layout: Layout,
    pub decision: Decision,
}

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
    pub(crate) hotkeys: HotkeyBindings,
    pub(crate) runtime_dirty: bool,
    pub(crate) config_dirty: bool,
}

impl DaemonApp {
    pub fn load(config_path: PathBuf, paths: AppPaths, stats: DaemonStats) -> Result<Self> {
        let config = AppConfig::load_or_default(&config_path)?;
        let hotkeys = HotkeyBindings::from_config(&config.hotkeys)
            .context("failed to parse configured hotkeys")?;
        let mut learning = load_learning(&paths.learning_path)?;
        learning.enforce_limit(config.learning.max_entries);
        let mut tiny_assistant = load_json_or_default::<TinyAssistant>(&paths.ml_model_path)?;
        if paths.ml_feedback_path.exists() {
            tiny_assistant.feedback =
                load_json_or_default::<Vec<TinyFeedbackSample>>(&paths.ml_feedback_path)?;
        }
        let engine = DecisionEngine::with_tiny_assistant(
            config.engine_config(),
            config.exception_set(),
            learning,
            tiny_assistant,
        );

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
            hotkeys,
            runtime_dirty: false,
            config_dirty: false,
        })
    }

    pub fn status(&self, mode: &str) -> DaemonStatus {
        let effective_mode = self.effective_backend_mode();
        DaemonStatus {
            mode: mode.to_string(),
            auto_switch: self.auto_switch,
            active_layout: self.active_layout,
            backend_name: self.backend_name.clone(),
            last_error: self.last_error.clone(),
            portable_mode: self.paths.portable_mode,
            platform: probe_platform(effective_mode, Some(&self.config.backend)),
        }
    }

    pub fn set_backend_name(&mut self, name: impl Into<String>) {
        self.backend_name = name.into();
    }

    fn effective_backend_mode(&self) -> BackendMode {
        let name = self.backend_name.to_ascii_lowercase();
        if name.starts_with("evdev") {
            BackendMode::Evdev
        } else if name.starts_with("x11") {
            BackendMode::X11
        } else if name.starts_with("kde")
            || name.starts_with("wayland")
            || name.starts_with("sway")
            || name.starts_with("hyprland")
        {
            BackendMode::Wayland
        } else if name.starts_with("stdin-demo") {
            BackendMode::StdinDemo
        } else {
            self.config.backend.mode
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
        self.runtime_dirty = true;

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
                self.config_dirty = true;
                self.runtime_dirty = true;
                if let Err(error) = self.flush_dirty() {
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
                let manual = context.manual;
                let context_layout = context.active_layout;
                let decision = self.process_token(&token, context);
                if manual {
                    if let Some(replacement) = decision.replacement.as_deref() {
                        if replacement != token {
                            let layout = decision.target_layout.unwrap_or(context_layout);
                            self.observe_manual_correction(&token, replacement, layout, &decision);
                        }
                    }
                }
                if let Err(error) = self.flush_dirty() {
                    self.last_error = Some(error.to_string());
                }
                DaemonResponse::Decision(decision)
            }
            ClientRequest::ConvertSelection => match convert_selected_text_auto(self) {
                Ok(text) => {
                    if let Err(error) = self.flush_dirty() {
                        self.last_error = Some(error.to_string());
                    }
                    DaemonResponse::SelectedTextConversion { text }
                }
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

    /// Handle last word conversion from the current token buffer.
    ///
    /// This is called when the user presses the Pause hotkey to convert
    /// the word they just typed.
    ///
    /// # Arguments
    /// * `token` - The current token buffer from the input state
    /// * `token_layout` - The layout that was active when the token was typed
    ///
    /// # Returns
    /// * `Ok(ConversionResult)` - The conversion result with replacement and target layout
    /// * `Err(String)` - Error message if conversion failed
    ///
    /// # Important
    /// This method does NOT persist the learning store. The caller is responsible
    /// for calling `persist()` after releasing any locks to avoid holding the
    /// mutex during disk I/O operations.
    pub fn handle_convert_last_word(
        &mut self,
        token: &str,
        context: DecisionContext,
    ) -> Result<ConversionResult, String> {
        if token.is_empty() {
            return Err("No token to convert".to_string());
        }

        // Process the token through the decision engine
        let token_layout = context.active_layout;
        let decision = self.process_token(token, context);

        let converted = decision
            .replacement
            .clone()
            .unwrap_or_else(|| token.to_string());

        // If a replacement was made, update learning store
        if let Some(replacement) = decision.replacement.as_deref() {
            if replacement != token {
                let target_layout = decision.target_layout.unwrap_or(token_layout);
                return Ok(ConversionResult {
                    original: token.to_string(),
                    replacement: replacement.to_string(),
                    target_layout,
                    decision,
                });
            }
        }

        Ok(ConversionResult {
            original: token.to_string(),
            replacement: converted,
            target_layout: token_layout,
            decision,
        })
    }

    pub fn persist(&self) -> Result<()> {
        save_json(&self.paths.learning_path, &self.engine.learning)
            .context("failed to persist learning store")?;
        save_json(&self.paths.ml_model_path, &self.engine.tiny_assistant)
            .context("failed to persist tiny model")?;
        save_json(
            &self.paths.ml_feedback_path,
            &self.engine.tiny_assistant.feedback,
        )
        .context("failed to persist tiny feedback")?;
        save_json(&self.paths.stats_path, &self.stats).context("failed to persist stats")
    }

    pub fn flush_dirty(&mut self) -> Result<bool> {
        let mut flushed = false;

        if self.config_dirty {
            self.config.save(&self.config_path)?;
            self.config_dirty = false;
            flushed = true;
        }

        if self.runtime_dirty {
            self.persist()?;
            self.runtime_dirty = false;
            flushed = true;
        }

        Ok(flushed)
    }

    pub fn mark_runtime_dirty(&mut self) {
        self.runtime_dirty = true;
    }

    pub fn observe_manual_correction(
        &mut self,
        typed: &str,
        replacement: &str,
        layout: Layout,
        decision: &Decision,
    ) {
        if !self.config.learning.enabled || !self.config.learning.observe_manual_corrections {
            return;
        }

        self.engine
            .observe_user_choice(typed, replacement, layout, Some(decision));
        self.engine
            .learning
            .enforce_limit(self.config.learning.max_entries);
        self.runtime_dirty = true;
    }

    pub fn observe_false_positive_feedback(&mut self, typed: &str, decision: &Decision) {
        self.stats.record_false_positive();
        self.engine.observe_false_positive(typed, decision);
        self.runtime_dirty = true;
    }

    pub fn toggle_auto_switch(&mut self) -> bool {
        self.auto_switch = !self.auto_switch;
        self.config.general.auto_switch = self.auto_switch;
        self.config_dirty = true;
        self.runtime_dirty = true;
        self.auto_switch
    }

    pub fn switch_layout_state(&mut self, layout: Layout) {
        self.active_layout = layout;
        self.runtime_dirty = true;
    }

    fn reload(&mut self) -> Result<()> {
        self.config = AppConfig::load_or_default(&self.config_path)?;
        self.auto_switch = self.config.general.auto_switch;
        self.engine.config = self.config.engine_config();
        self.engine.exceptions = self.config.exception_set();
        self.engine
            .learning
            .enforce_limit(self.config.learning.max_entries);
        self.hotkeys = HotkeyBindings::from_config(&self.config.hotkeys)
            .context("failed to parse configured hotkeys")?;
        self.runtime_dirty = true;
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
