use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use myswitcher_config::{
    load_json_or_default, load_learning, save_json, AppConfig, AppPaths, BackendMode,
};
use myswitcher_core::{
    Decision, DecisionContext, DecisionEngine, FieldKind, Layout, TinyAssistant,
    TinyFeedbackSample, UserRuleStore,
};
use myswitcher_ipc::{ClientRequest, DaemonResponse, DaemonStatus};
use myswitcher_platform::{is_boundary, probe_platform};
use tracing::debug;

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

/// Текущее Unix-время в секундах — штамп `created_at_unix` правил T2.3.
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

#[derive(Debug)]
pub struct DaemonApp {
    pub config: AppConfig,
    pub config_path: PathBuf,
    pub paths: AppPaths,
    /// Путь хранилища правил пользователя: `<data_dir>/user_rules.json` (T2.3).
    pub user_rules_path: PathBuf,
    pub engine: DecisionEngine,
    pub stats: DaemonStats,
    pub auto_switch: bool,
    pub active_layout: Layout,
    pub backend_name: String,
    pub last_error: Option<String>,
    /// Успешных spawn'ов плеера звука автозамены (T2.6) — для тестов
    /// интеграции и диагностики.
    pub sounds_spawned: u64,
    /// Popup-уведомление об автозамене (T3.1); `None` — когда
    /// `notifications.enabled = false`.
    pub(crate) notifications: Option<crate::notifications::SwitchNotifier>,
    pub(crate) hotkeys: HotkeyBindings,
    pub(crate) runtime_dirty: bool,
    pub(crate) config_dirty: bool,
}

impl DaemonApp {
    pub fn load(config_path: PathBuf, paths: AppPaths, stats: DaemonStats) -> Result<Self> {
        let config = AppConfig::load_or_default(&config_path)?;
        Self::from_config(config, config_path, paths, stats)
    }

    /// Build the app from an already-loaded config. `main` uses this to reuse
    /// the startup snapshot for logging and dictionary settings instead of
    /// reading the file twice.
    pub fn from_config(
        config: AppConfig,
        config_path: PathBuf,
        paths: AppPaths,
        stats: DaemonStats,
    ) -> Result<Self> {
        let hotkeys = HotkeyBindings::from_config(&config.hotkeys)
            .context("failed to parse configured hotkeys")?;
        let mut learning = load_learning(&paths.learning_path)?;
        learning.enforce_limit(config.learning.max_entries);
        let mut tiny_assistant = load_json_or_default::<TinyAssistant>(&paths.ml_model_path)?;
        if paths.ml_feedback_path.exists() {
            tiny_assistant.feedback =
                load_json_or_default::<Vec<TinyFeedbackSample>>(&paths.ml_feedback_path)?;
        }
        // T2.3: правила пользователя живут в data_dir и грузятся в движок.
        let user_rules_path = paths.data_dir.join("user_rules.json");
        let user_rules = load_json_or_default::<UserRuleStore>(&user_rules_path)
            .with_context(|| format!("failed to load {}", user_rules_path.display()))?;
        let mut engine = DecisionEngine::with_tiny_assistant(
            config.engine_config(),
            config.exception_set(),
            learning,
            tiny_assistant,
        );
        engine.user_rules = user_rules;

        // T3.1: notifier запускается только при включённых уведомлениях —
        // поток-notifier не нужен, когда флаг выключен.
        let notifications = config
            .notifications
            .enabled
            .then(crate::notifications::SwitchNotifier::spawn);

        Ok(Self {
            auto_switch: config.general.auto_switch,
            config,
            config_path,
            paths,
            user_rules_path,
            engine,
            stats,
            active_layout: Layout::EnUs,
            backend_name: "idle".to_string(),
            last_error: None,
            sounds_spawned: 0,
            notifications,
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
            active_layout: self.active_layout.clone(),
            backend_name: self.backend_name.clone(),
            last_error: self.last_error.clone(),
            portable_mode: self.paths.portable_mode,
            platform: probe_platform(effective_mode, Some(&self.config.backend)),
        }
    }

    pub fn set_backend_name(&mut self, name: impl Into<String>) {
        self.backend_name = name.into();
    }

    /// Звук автозамены (T2.6): spawn внешнего плеера без ожидания. Ошибки
    /// воспроизведения пишутся тихо в `last_error` и не влияют на ввод.
    pub fn play_switch_sound(&mut self) {
        if !self.config.sounds.enabled {
            return;
        }
        match crate::sounds::play(&self.config.sounds, &self.paths.data_dir) {
            Ok(()) => self.sounds_spawned = self.sounds_spawned.saturating_add(1),
            Err(error) => {
                debug!("switch sound skipped: {error:#}");
                self.last_error = Some(format!("sound playback failed: {error:#}"));
            }
        }
    }

    /// Popup-уведомление об автозамене (T3.1): тело вида «ghbdtn → привет
    /// (EN→RU)» формируется здесь, отправка асинхронная (канал потока-notifier)
    /// и не блокирует цикл ввода; ошибки DBus пропускаются тихо в notifier-потоке.
    pub fn notify_switch(&mut self, original: &str, replacement: &str, from: &Layout, to: &Layout) {
        let Some(notifier) = self.notifications.as_ref() else {
            return;
        };
        let body = crate::notifications::format_switch_body(original, replacement, from, to);
        let timeout_ms = self.config.notifications.timeout_ms;
        notifier.notify(body, timeout_ms);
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

        if let Some(layout) = decision.target_layout.clone() {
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
            // Ack only; the IPC server then hands control back to the main
            // loop, which runs the same graceful path as SIGTERM (backend
            // stop, final flush, crash-state and socket cleanup).
            ClientRequest::Shutdown => DaemonResponse::Ack {
                message: "shutdown requested".to_string(),
            },
            ClientRequest::ConvertToken { token, context } => {
                let manual = context.manual;
                let context_layout = context.active_layout.clone();
                let decision = self.process_token(&token, context);
                if manual {
                    if let Some(replacement) = decision.replacement.as_deref() {
                        if replacement != token {
                            let layout = decision.target_layout.clone().unwrap_or(context_layout);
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
            // T2.3: CRUD словаря пользователя. Изменения сразу сохраняются в
            // user_rules.json (data_dir), чтобы правило пережило рестарт.
            ClientRequest::UserRuleAdd { word, target } => {
                if word.trim().is_empty() {
                    DaemonResponse::Error {
                        message: "user rule word must not be empty".to_string(),
                    }
                } else {
                    self.engine.user_rules.add(&word, target, now_unix());
                    self.persist_user_rules();
                    DaemonResponse::UserRuleAdded {
                        added: true,
                        total: self.engine.user_rules.len(),
                    }
                }
            }
            ClientRequest::UserRuleRemove { word } => {
                let removed = self.engine.user_rules.remove(&word);
                if removed {
                    self.persist_user_rules();
                }
                DaemonResponse::UserRuleRemoved {
                    removed,
                    total: self.engine.user_rules.len(),
                }
            }
            ClientRequest::UserRuleList => {
                DaemonResponse::UserRules(self.engine.user_rules.rules().to_vec())
            }
        }
    }

    /// Сохраняет словарь пользователя (T2.3); ошибка пишется в `last_error`,
    /// но запрос об ошибкой протокола не считается.
    fn persist_user_rules(&mut self) {
        if let Err(error) = save_json(&self.user_rules_path, &self.engine.user_rules)
            .context("failed to persist user rules")
        {
            self.last_error = Some(format!("{error:#}"));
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
        let token_layout = context.active_layout.clone();
        let decision = self.process_token(token, context);

        let converted = decision
            .replacement
            .clone()
            .unwrap_or_else(|| token.to_string());

        // If a replacement was made, update learning store
        if let Some(replacement) = decision.replacement.as_deref() {
            if replacement != token {
                let target_layout = decision.target_layout.clone().unwrap_or(token_layout);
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
        save_json(&self.user_rules_path, &self.engine.user_rules)
            .context("failed to persist user rules")?;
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
        // T2.3: подхватываем ручные правки user_rules.json по ReloadConfig.
        self.engine.user_rules = load_json_or_default::<UserRuleStore>(&self.user_rules_path)
            .with_context(|| format!("failed to reload {}", self.user_rules_path.display()))?;
        self.engine
            .learning
            .enforce_limit(self.config.learning.max_entries);
        self.hotkeys = HotkeyBindings::from_config(&self.config.hotkeys)
            .context("failed to parse configured hotkeys")?;
        // T3.1: тумблер notifications.enabled подхватывается по ReloadConfig —
        // нотификатор заводится/останавливается вместе с флагом.
        match (
            self.config.notifications.enabled,
            self.notifications.is_some(),
        ) {
            (true, false) => {
                self.notifications = Some(crate::notifications::SwitchNotifier::spawn())
            }
            (false, true) => self.notifications = None,
            _ => {}
        }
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
                active_layout: self.active_layout.clone(),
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
            active_layout: self.active_layout.clone(),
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

    /// T4.3: восстановление после краша — вернуть флаг авто-режима из
    /// crash-state. Зеркало в конфиге синхронизируется, чтобы ReloadConfig
    /// не сбросил восстановленное значение; dirty-флаги выставляются только
    /// при реальном расхождении. Возвращает `true`, если значение изменилось.
    pub fn restore_from_crash_state(&mut self, state: &CrashState) -> bool {
        let changed = self.auto_switch != state.auto_switch_enabled
            || self.config.general.auto_switch != state.auto_switch_enabled;
        self.auto_switch = state.auto_switch_enabled;
        self.config.general.auto_switch = state.auto_switch_enabled;
        if changed {
            self.config_dirty = true;
            self.runtime_dirty = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::DaemonApp;
    use crate::stats::DaemonStats;
    use myswitcher_config::{AppConfig, AppPaths};
    use myswitcher_core::{DecisionAction, DecisionReason, UserRuleTarget};
    use myswitcher_ipc::{ClientRequest, DaemonResponse};
    use tempfile::TempDir;

    fn test_paths(root: &std::path::Path) -> AppPaths {
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let state_dir = root.join("state");
        let log_dir = root.join("logs");
        AppPaths {
            portable_mode: false,
            portable_root: None,
            socket_path: state_dir.join("myswitcherd.sock"),
            config_path: config_dir.join("config.toml"),
            learning_path: data_dir.join("learning.json"),
            stats_path: state_dir.join("stats.json"),
            ml_model_path: data_dir.join("tiny_model.json"),
            ml_feedback_path: data_dir.join("ml_feedback.json"),
            crash_state_path: state_dir.join("crash_state.json"),
            config_dir,
            data_dir,
            state_dir,
            log_dir,
        }
    }

    fn test_app(temp: &TempDir) -> DaemonApp {
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        DaemonApp::from_config(
            AppConfig::default(),
            paths.config_path.clone(),
            paths,
            DaemonStats::default(),
        )
        .expect("failed to build daemon app")
    }

    /// Приёмка T2.3: полный IPC round-trip — add → decide (замена
    /// форсируется) → remove → обычный путь; регистр исходника переносится.
    #[test]
    fn user_rule_ipc_round_trip_add_decide_remove() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        let rules_path = temp.path().join("data/user_rules.json");

        // 1. add: правило сохраняется и сразу попадает в файл.
        let response = app.handle_request(
            ClientRequest::UserRuleAdd {
                word: "vbh".to_string(),
                target: UserRuleTarget::Ru,
            },
            "idle",
        );
        match response {
            DaemonResponse::UserRuleAdded { added, total } => {
                assert!(added);
                assert_eq!(total, 1);
            }
            other => panic!("expected UserRuleAdded, got {other:?}"),
        }
        assert!(rules_path.exists(), "user_rules.json must be persisted");

        // 2. decide: замена форсируется без порогов.
        let response = app.handle_request(
            ClientRequest::ConvertToken {
                token: "vbh".to_string(),
                context: myswitcher_core::DecisionContext::default(),
            },
            "idle",
        );
        match response {
            DaemonResponse::Decision(decision) => {
                assert_eq!(decision.action, DecisionAction::Replace);
                assert_eq!(decision.replacement.as_deref(), Some("мир"));
                assert!(decision
                    .reasons
                    .iter()
                    .any(|reason| matches!(reason, DecisionReason::UserRule)));
            }
            other => panic!("expected Decision, got {other:?}"),
        }

        // Регистр исходника переносится: Vbh → Мир.
        let response = app.handle_request(
            ClientRequest::ConvertToken {
                token: "Vbh".to_string(),
                context: myswitcher_core::DecisionContext::default(),
            },
            "idle",
        );
        match response {
            DaemonResponse::Decision(decision) => {
                assert_eq!(decision.replacement.as_deref(), Some("Мир"));
            }
            other => panic!("expected Decision, got {other:?}"),
        }

        // Хранилище перечитывается с диска новым экземпляром демона.
        let reloaded = DaemonApp::from_config(
            AppConfig::default(),
            temp.path().join("config/config.toml"),
            test_paths(temp.path()),
            DaemonStats::default(),
        )
        .expect("failed to reload daemon app");
        assert_eq!(reloaded.engine.user_rules.len(), 1);

        // 3. remove: правило удаляется (без учёта регистра).
        let response = app.handle_request(
            ClientRequest::UserRuleRemove {
                word: "VBH".to_string(),
            },
            "idle",
        );
        match response {
            DaemonResponse::UserRuleRemoved { removed, total } => {
                assert!(removed);
                assert_eq!(total, 0);
            }
            other => panic!("expected UserRuleRemoved, got {other:?}"),
        }

        // 4. обычный путь: причины UserRule больше нет.
        let response = app.handle_request(
            ClientRequest::ConvertToken {
                token: "vbh".to_string(),
                context: myswitcher_core::DecisionContext::default(),
            },
            "idle",
        );
        match response {
            DaemonResponse::Decision(decision) => {
                assert!(!decision
                    .reasons
                    .iter()
                    .any(|reason| matches!(reason, DecisionReason::UserRule)));
            }
            other => panic!("expected Decision, got {other:?}"),
        }

        // 5. list: пусто после удаления.
        let response = app.handle_request(ClientRequest::UserRuleList, "idle");
        match response {
            DaemonResponse::UserRules(rules) => assert!(rules.is_empty()),
            other => panic!("expected UserRules, got {other:?}"),
        }

        // Файл пустого хранилища — голый JSON-массив.
        let raw = std::fs::read_to_string(&rules_path).unwrap();
        assert_eq!(raw.trim(), "[]", "unexpected file content: {raw}");
    }

    #[test]
    fn user_rule_add_rejects_blank_word() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        let response = app.handle_request(
            ClientRequest::UserRuleAdd {
                word: "   ".to_string(),
                target: UserRuleTarget::Ru,
            },
            "idle",
        );
        assert!(matches!(response, DaemonResponse::Error { .. }));
        assert!(app.engine.user_rules.is_empty());
    }

    #[test]
    fn user_rule_remove_missing_word_is_not_an_error() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        let response = app.handle_request(
            ClientRequest::UserRuleRemove {
                word: "ghost".to_string(),
            },
            "idle",
        );
        match response {
            DaemonResponse::UserRuleRemoved { removed, total } => {
                assert!(!removed);
                assert_eq!(total, 0);
            }
            other => panic!("expected UserRuleRemoved, got {other:?}"),
        }
    }

    #[test]
    fn reload_picks_up_manual_user_rules_edits() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        // Ручная правка user_rules.json в обход IPC.
        let edited = r#"[{"word":"руддщ","target":"en","created_at_unix":42}]"#;
        let rules_path: PathBuf = temp.path().join("data/user_rules.json");
        std::fs::create_dir_all(rules_path.parent().unwrap()).unwrap();
        std::fs::write(&rules_path, edited).unwrap();

        let response = app.handle_request(ClientRequest::ReloadConfig, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
        assert_eq!(app.engine.user_rules.len(), 1);
        assert!(app.engine.user_rules.lookup("РУДДЩ").is_some());
    }

    /// Приёмка T4.3: crash-state восстанавливает флаг авто-режима — и в
    /// рабочее состояние, и в зеркало конфига (с сохранением на диск).
    #[test]
    fn crash_state_restores_auto_switch_flag() {
        use crate::crash_recovery::{CrashState, CrashStats};
        use chrono::Utc;
        use myswitcher_core::Layout;

        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        // Конфиг по умолчанию: авто-режим включён.
        assert!(app.auto_switch);

        let crashed = CrashState {
            timestamp: Utc::now(),
            active_layout: Layout::Ru,
            auto_switch_enabled: false,
            current_token: String::new(),
            backend_name: "evdev".to_string(),
            stats: CrashStats::default(),
        };
        assert!(app.restore_from_crash_state(&crashed));
        assert!(!app.auto_switch);
        assert!(!app.config.general.auto_switch);
        assert!(app.config_dirty && app.runtime_dirty);

        // Восстановленное значение переживает сохранение конфига на диск.
        app.flush_dirty().expect("failed to flush restored state");
        let saved = std::fs::read_to_string(temp.path().join("config/config.toml")).unwrap();
        assert!(saved.contains("auto_switch = false"), "config: {saved}");

        // Обратное направление: краш с включённым флагом при выключенном
        // рабочем состоянии.
        let recovered = CrashState {
            auto_switch_enabled: true,
            ..crashed
        };
        assert!(app.restore_from_crash_state(&recovered));
        assert!(app.auto_switch);
        assert!(app.config.general.auto_switch);

        // Идемпотентность: повтор без расхождения не помечает состояние грязным.
        app.flush_dirty().expect("failed to flush");
        assert!(!app.restore_from_crash_state(&recovered));
        assert!(!app.config_dirty);
        assert!(!app.runtime_dirty);
    }
}
