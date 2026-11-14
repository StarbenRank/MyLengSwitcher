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
    /// Активный режим бэкенда — устанавливается вместе с `backend_name`
    /// (T4 (c)); раньше он вычислялся обратным парсингом имени.
    pub backend_mode: BackendMode,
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

        // T3.1/K4: notifier запускается только при включённых уведомлениях —
        // поток-notifier не нужен, когда флаг выключен (дефолт — выключены).
        // Сбой запуска потока — тихий отказ (None + warn), не паника.
        let notifications = if config.notifications.enabled {
            crate::notifications::SwitchNotifier::spawn()
        } else {
            None
        };

        Ok(Self {
            auto_switch: config.general.auto_switch,
            backend_mode: config.backend.mode,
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
        DaemonStatus {
            mode: mode.to_string(),
            auto_switch: self.auto_switch,
            active_layout: self.active_layout.clone(),
            backend_name: self.backend_name.clone(),
            last_error: self.last_error.clone(),
            portable_mode: self.paths.portable_mode,
            platform: probe_platform(self.backend_mode, Some(&self.config.backend)),
        }
    }

    /// Записывает имя и режим активного бэкенда. Режим хранится явным
    /// полем (T4 (c)) и всегда идёт в паре с именем.
    pub fn set_backend(&mut self, name: impl Into<String>, mode: BackendMode) {
        self.backend_name = name.into();
        self.backend_mode = mode;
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

    /// Popup-уведомление о конвертации (T3.1/K4): тело вида «ghbdtn → привет
    /// (EN→RU)» формируется здесь, отправка асинхронная (канал потока-notifier)
    /// и не блокирует цикл ввода; ошибки DBus пропускаются тихо в
    /// notifier-потоке. Вызывается ТОЛЬКО для ручных конвертаций
    /// (DecisionReason::ManualRequest) — авто-замены проходят без попапов.
    pub fn notify_switch(&mut self, original: &str, replacement: &str, from: &Layout, to: &Layout) {
        let Some(notifier) = self.notifications.as_ref() else {
            return;
        };
        let body = crate::notifications::format_switch_body(original, replacement, from, to);
        let timeout_ms = self.config.notifications.timeout_ms;
        notifier.notify(body, timeout_ms);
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

    /// Обработка IPC-запроса. Возвращает ответ и dirty-флаг: T3 (c) —
    /// `flush_dirty` (5 синхронных JSON-записей, дисковый I/O) вызывающий
    /// выполняет ПОСЛЕ освобождения мьютекса (`drop(guard)`), как предписывает
    /// комментарий `handle_convert_last_word` выше («persist() after releasing
    /// any locks»). Под мьютексом остаются только быстрые шаги запроса.
    pub fn handle_request(&mut self, request: ClientRequest, mode: &str) -> (DaemonResponse, bool) {
        let response = match request {
            ClientRequest::Ping => DaemonResponse::Pong,
            ClientRequest::Status => DaemonResponse::Status(self.status(mode)),
            ClientRequest::Stats => DaemonResponse::Stats(self.stats.snapshot()),
            ClientRequest::SetAutoSwitch { enabled } => {
                self.auto_switch = enabled;
                self.config.general.auto_switch = enabled;
                self.config_dirty = true;
                self.runtime_dirty = true;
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
                // K7: force_relayout — внутренний флаг, по IPC не передаётся
                // (serde skip). Ручной запрос конвертации токена (CLI
                // convert-token --manual) — тот же смысл, что DoubleShift:
                // демон форсирует переложение в противоположную раскладку.
                let context = if manual {
                    DecisionContext {
                        force_relayout: true,
                        ..context
                    }
                } else {
                    context
                };
                let decision = self.process_token(&token, context);
                if manual {
                    if let Some(replacement) = decision.replacement.as_deref() {
                        if replacement != token {
                            let layout = decision.target_layout.clone().unwrap_or(context_layout);
                            self.observe_manual_correction(&token, replacement, layout, &decision);
                        }
                    }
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
        };

        // T3 (c): dirty-флаг — вызывающему; сохранение после drop(guard).
        let dirty = self.config_dirty || self.runtime_dirty;
        (response, dirty)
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
        // T3.1/K4: тумблер notifications.enabled подхватывается по
        // ReloadConfig — нотификатор заводится/останавливается вместе с
        // флагом; сбой запуска потока — тихий None + warn.
        match (
            self.config.notifications.enabled,
            self.notifications.is_some(),
        ) {
            (true, false) => self.notifications = crate::notifications::SwitchNotifier::spawn(),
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
        let (response, _dirty) = app.handle_request(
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
        let (response, _dirty) = app.handle_request(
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
        let (response, _dirty) = app.handle_request(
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
        let (response, _dirty) = app.handle_request(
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
        let (response, _dirty) = app.handle_request(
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
        let (response, _dirty) = app.handle_request(ClientRequest::UserRuleList, "idle");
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

        let (response, _dirty) = app.handle_request(
            ClientRequest::UserRuleAdd {
                word: "   ".to_string(),
                target: UserRuleTarget::Ru,
            },
            "idle",
        );
        assert!(matches!(response, DaemonResponse::Error { .. }));
        assert!(app.engine.user_rules.is_empty());
    }

    /// K7: ручной IPC-запрос конвертации токена (CLI convert-token
    /// --manual) форсирует переложение в противоположную раскладку:
    /// валидное слово EN «jerk» заменяется на «оукл» — раньше ранний выход
    /// AlreadyBestCandidate (best==original) давал Keep. Авто-запрос
    /// (manual=false) валидное слово не трогает.
    #[test]
    fn convert_token_ipc_manual_forces_opposite_layout() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        let (response, _dirty) = app.handle_request(
            ClientRequest::ConvertToken {
                token: "jerk".to_string(),
                context: myswitcher_core::DecisionContext {
                    manual: true,
                    ..myswitcher_core::DecisionContext::default()
                },
            },
            "idle",
        );
        match response {
            DaemonResponse::Decision(decision) => {
                assert_eq!(decision.action, DecisionAction::Replace);
                assert_eq!(decision.replacement.as_deref(), Some("оукл"));
                assert_eq!(decision.target_layout, Some(myswitcher_core::Layout::Ru));
                assert!(decision
                    .reasons
                    .iter()
                    .any(|reason| matches!(reason, DecisionReason::ManualRequest)));
            }
            other => panic!("expected Decision, got {other:?}"),
        }

        // Авто-запрос (manual=false) — прежнее поведение: Keep.
        let (response, _dirty) = app.handle_request(
            ClientRequest::ConvertToken {
                token: "jerk".to_string(),
                context: myswitcher_core::DecisionContext::default(),
            },
            "idle",
        );
        match response {
            DaemonResponse::Decision(decision) => {
                assert_eq!(decision.action, DecisionAction::Keep);
            }
            other => panic!("expected Decision, got {other:?}"),
        }
    }

    #[test]
    fn user_rule_remove_missing_word_is_not_an_error() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        let (response, _dirty) = app.handle_request(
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

    /// T3 (c): handle_request не выполняет flush_dirty (дисковый I/O — 5
    /// синхронных JSON-записей) под мьютексом: dirty-флаг возвращается
    /// вызывающему, сохранение выполняется после drop(guard) — как предписывает
    /// комментарий handle_convert_last_word («persist() after releasing any
    /// locks»). До flush конфиг на диск не записан; flush вызывающего
    /// сохраняет состояние и сбрасывает флаги.
    #[test]
    fn handle_request_defers_flush_to_caller_after_lock_release() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        let config_path = temp.path().join("config/config.toml");
        assert!(
            !config_path.exists(),
            "test app must not have a saved config yet"
        );

        let (response, dirty) =
            app.handle_request(ClientRequest::SetAutoSwitch { enabled: false }, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
        assert!(dirty, "SetAutoSwitch must report dirty state to the caller");
        assert!(
            app.config_dirty && app.runtime_dirty,
            "handle_request must leave flushing to the caller"
        );
        assert!(
            !config_path.exists(),
            "handle_request must not save the config under the lock"
        );

        // Вызывающий (run_ipc_server) сохраняет dirty-состояние после drop(guard).
        app.flush_dirty().expect("caller flush must succeed");
        assert!(!app.config_dirty && !app.runtime_dirty);
        let saved = std::fs::read_to_string(&config_path).unwrap();
        assert!(saved.contains("auto_switch = false"), "config: {saved}");

        // Запрос без побочных эффектов при чистых флагах не требует flush.
        let (_, dirty) = app.handle_request(ClientRequest::Stats, "idle");
        assert!(!dirty, "clean state must not request a flush");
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

        let (response, _dirty) = app.handle_request(ClientRequest::ReloadConfig, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
        assert_eq!(app.engine.user_rules.len(), 1);
        assert!(app.engine.user_rules.lookup("РУДДЩ").is_some());
    }

    // learning wiring: конфиг управляет движком и стором.

    /// learning.enabled=false прокидывается из конфига в движок
    /// (`EngineConfig::learning_enabled` через `engine_config`), наблюдение
    /// не растит стор.
    #[test]
    fn learning_disabled_wires_flag_into_engine_and_stops_observation() {
        use myswitcher_core::{Decision, Layout};

        let temp = TempDir::new().expect("failed to create temp dir");
        let mut config = AppConfig::default();
        config.learning.enabled = false;
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        let mut app = DaemonApp::from_config(
            config,
            paths.config_path.clone(),
            paths,
            DaemonStats::default(),
        )
        .expect("failed to build daemon app");

        assert!(
            !app.engine.config.learning_enabled,
            "learning.enabled=false must reach EngineConfig"
        );

        // Ручная поправка при выключенном learning стор не пополняет
        // (гейт наблюдения в observe_manual_correction).
        let decision = Decision::replace(
            "привет".to_string(),
            Some(Layout::Ru),
            1.0,
            vec![DecisionReason::ManualRequest],
            String::new(),
        );
        app.observe_manual_correction("превет", "привет", Layout::Ru, &decision);
        assert!(app.engine.learning.entries.is_empty());
    }

    /// learning.max_entries из конфига действует при загрузке: oversize
    /// learning.json обрезается, лимит запоминается в сторе (with_limit /
    /// enforce_limit).
    #[test]
    fn learning_max_entries_from_config_enforced_on_load() {
        use myswitcher_core::{Layout, LearningStore};

        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");

        // learning.json с 5 записями (без поля лимита — как старый файл);
        // последняя — частая, чтобы детерминированно пережить обрезку.
        let mut store = LearningStore::default();
        for index in 0..5 {
            store.observe(
                &format!("typed-{index}"),
                &format!("corrected-{index}"),
                Layout::Ru,
            );
        }
        store.observe("typed-4", "corrected-4", Layout::Ru);
        store.observe("typed-4", "corrected-4", Layout::Ru);
        myswitcher_config::save_json(&paths.learning_path, &store)
            .expect("failed to write learning.json");

        let mut config = AppConfig::default();
        config.learning.max_entries = 3;
        let app = DaemonApp::from_config(
            config,
            paths.config_path.clone(),
            paths,
            DaemonStats::default(),
        )
        .expect("failed to build daemon app");

        assert_eq!(app.engine.learning.entries.len(), 3);
        assert_eq!(app.engine.learning.max_entries, Some(3));
        assert!(
            app.engine
                .learning
                .entries
                .iter()
                .any(|entry| entry.corrected == "corrected-4"),
            "frequent entries must survive the config-driven limit"
        );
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
