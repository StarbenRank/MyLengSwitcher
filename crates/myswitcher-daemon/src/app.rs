use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use myswitcher_config::{
    load_json_or_quarantined, load_learning, save_json, write_atomic, AppConfig, AppPaths,
    BackendConfig, BackendMode, CaptureMode, DAEMON_OWNED_CONFIG_PATHS,
};
use myswitcher_core::{
    Decision, DecisionContext, DecisionEngine, EngineConfig, ExceptionSet, FieldKind, Layout,
    TinyAssistant, TinyFeedbackSample, UserRuleStore,
};
use myswitcher_ipc::{ClientRequest, DaemonResponse, DaemonStatus};
use myswitcher_platform::{
    capture_active_window_context, is_boundary, probe_platform, ActiveWindowContext,
    ClipboardResult, PlatformDiagnostics,
};
use tracing::{debug, warn};

use crate::crash_recovery::{CrashState, CrashStats};
use crate::hotkeys::HotkeyBindings;
use crate::selected_text::{
    commit_selected_text_conversion, convert_selected_text_auto, decide_selected_text,
    store_selection_text, SelectionBufferOutcome,
};
use crate::stats::DaemonStats;

/// Result of a token conversion operation.
#[derive(Debug, Clone)]
pub struct ConversionResult {
    pub original: String,
    pub replacement: String,
    pub target_layout: Layout,
    pub decision: Decision,
}

/// Честный исход попытки замены (typed outcome): статистика и
/// `active_layout` записываются ТОЛЬКО на терминальном [`Self::Applied`];
/// `Suppressed`/`Raced`/`Cancelled` ничего не меняют. `Deferred` —
/// нетерминальное состояние (замена ждёт тишины): она обязана позже
/// разрешиться ровно в один терминальный переход (`Applied` или
/// `Cancelled`/`Failed`), без двойного учёта. `Failed` — прочие ошибки
/// инъекции/смены раскладки (в т.ч. исчерпанная verify-петля): замена не
/// выполнена, corrected_words не растёт (backend_failures учитывается
/// вызывающим отдельно, как раньше). Единственное документированное
/// исключение из Applied-only записи active_layout: после Failed пути
/// границы/отложенной замены делают принудительный resync через
/// sync_layout(Force) — он пишет только подтверждённую опросом раскладку,
/// снимок token_layout никогда не пишется.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplacementOutcome {
    Applied,
    Suppressed,
    Raced,
    Deferred,
    Cancelled,
    Failed,
}

/// Q7: потолок числа пользовательских правил — защита от неограниченного
/// роста user_rules.json и O(n) перебора правил на каждом токене.
pub const MAX_USER_RULES: usize = 1000;

/// Q7: потолок длины слова правила в символах: более длинные токены на
/// границах ввода не встречаются, а гигантские строки раздувают хранилище.
pub const MAX_USER_RULE_WORD_CHARS: usize = 64;

/// TTL кэша результата [`probe_platform`]. `probe_platform` открывает
/// `/dev/uinput` и устройства `/dev/input/event*` на каждый вызов, а GUI
/// опрашивает `Status` раз в секунду — поэтому статус обслуживается из
/// кэша не дольше 5 секунд. Помимо TTL кэш сбрасывается при reload
/// (вместе со сменой `backend_mode`); явный force-refresh для
/// doctor/диагностики — [`DaemonApp::refresh_platform_diagnostics`].
pub const PLATFORM_PROBE_TTL: Duration = Duration::from_secs(5);

/// Замыкание зонда платформы: в проде — [`probe_platform`], в тестах —
/// счётчик вызовов/подмена.
type PlatformProbeFn = Arc<dyn Fn(BackendMode, Option<&BackendConfig>) -> PlatformDiagnostics + Send + Sync>;

/// Обёртка над зондом платформы. Ручной `Debug`, потому что замыкание его не
/// реализует, а `DaemonApp` выводит `Debug`.
struct PlatformProbe(PlatformProbeFn);

impl std::fmt::Debug for PlatformProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlatformProbe")
    }
}

impl PlatformProbe {
    fn production() -> Self {
        Self(Arc::new(probe_platform))
    }

    fn call(&self, mode: BackendMode, backend: Option<&BackendConfig>) -> PlatformDiagnostics {
        (self.0)(mode, backend)
    }
}

/// Запись кэша платформенного зонда: результат и момент его получения.
#[derive(Debug)]
struct PlatformProbeEntry {
    diagnostics: PlatformDiagnostics,
    probed_at: Instant,
}

/// Текущее Unix-время в секундах — штамп `created_at_unix` правил T2.3.
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// Сериализация записей снапшотов между конкурентными сбросами (M2):
/// периодический тик, IPC-обработчик и shutdown могут снимать снапшоты
/// одновременно; без лока младший снапшот мог бы перезаписать старший.
static FLUSH_WRITE_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// F4/F5: общее состояние отложенного сброса. Живёт за `Arc`, потому что
/// статический писатель [`DaemonApp::write_flush_snapshot`] завершает запись
/// вне мьютекса демона и обязан снять dirty-флаги только ПОСЛЕ успеха, а при
/// ошибке сохранить/восстановить их для следующего сброса.
///
/// Каждому снимку под мьютексом демона выдаётся монотонный `seqno`. Писатель
/// сравнивает свой `seqno` с `completed_seqno` последнего УСПЕШНОГО сброса и
/// пропускает запись только если более новый снимок уже завершён
/// (compare-and-skip stale) — старый снимок никогда не затирает новый.
/// Вместе с `seqno` снимок запоминает поколения dirty-флагов: успешная запись
/// снимает флаг только если после снятия снапшота не было новых правок
/// (поколение не изменилось).
#[derive(Debug, Default)]
struct FlushCoordinator {
    inner: parking_lot::Mutex<FlushCoordinatorInner>,
}

#[derive(Debug, Default)]
struct FlushCoordinatorInner {
    next_seqno: u64,
    completed_seqno: u64,
    config_dirty: bool,
    runtime_dirty: bool,
    rules_dirty: bool,
    config_generation: u64,
    runtime_generation: u64,
    rules_generation: u64,
}

impl FlushCoordinator {
    fn mark_config_dirty(&self) {
        let mut inner = self.inner.lock();
        inner.config_dirty = true;
        inner.config_generation = inner.config_generation.wrapping_add(1);
    }

    fn mark_runtime_dirty(&self) {
        let mut inner = self.inner.lock();
        inner.runtime_dirty = true;
        inner.runtime_generation = inner.runtime_generation.wrapping_add(1);
    }

    /// M13: отдельная отметка изменений user_rules.json, чтобы ReloadConfig
    /// знал, что в памяти есть несохранённые правила, а не только stats.
    fn mark_rules_dirty(&self) {
        let mut inner = self.inner.lock();
        inner.runtime_dirty = true;
        inner.runtime_generation = inner.runtime_generation.wrapping_add(1);
        inner.rules_dirty = true;
        inner.rules_generation = inner.rules_generation.wrapping_add(1);
    }

    fn config_dirty(&self) -> bool {
        self.inner.lock().config_dirty
    }

    fn rules_dirty(&self) -> bool {
        self.inner.lock().rules_dirty
    }

    #[cfg(test)]
    fn runtime_dirty(&self) -> bool {
        self.inner.lock().runtime_dirty
    }

    fn any_dirty(&self) -> bool {
        let inner = self.inner.lock();
        inner.config_dirty || inner.runtime_dirty
    }

    /// Выдать снимку следующий монотонный seqno и запомнить поколения
    /// грязных областей, вошедших в снимок. Сам dirty-флаги НЕ снимаются:
    /// только успешная запись имеет право их очистить.
    fn begin_snapshot(&self) -> (u64, Option<u64>, Option<u64>, Option<u64>) {
        let mut inner = self.inner.lock();
        inner.next_seqno = inner.next_seqno.wrapping_add(1);
        let seqno = inner.next_seqno;
        let config_generation = inner.config_dirty.then_some(inner.config_generation);
        let runtime_generation = inner.runtime_dirty.then_some(inner.runtime_generation);
        let rules_generation = inner.rules_dirty.then_some(inner.rules_generation);
        (
            seqno,
            config_generation,
            runtime_generation,
            rules_generation,
        )
    }

    fn completed_seqno(&self) -> u64 {
        self.inner.lock().completed_seqno
    }

    /// Успешная запись: отметить завершённый seqno и снять dirty-флаги тех
    /// областей, чьи поколения не изменились с момента снятия снимка.
    fn complete_snapshot(
        &self,
        seqno: u64,
        config_generation: Option<u64>,
        runtime_generation: Option<u64>,
        rules_generation: Option<u64>,
    ) {
        let mut inner = self.inner.lock();
        inner.completed_seqno = inner.completed_seqno.max(seqno);
        if let Some(generation) = config_generation {
            if inner.config_generation == generation {
                inner.config_dirty = false;
            }
        }
        if let Some(generation) = runtime_generation {
            if inner.runtime_generation == generation {
                inner.runtime_dirty = false;
            }
        }
        if let Some(generation) = rules_generation {
            if inner.rules_generation == generation {
                inner.rules_dirty = false;
            }
        }
    }

    /// F5/D7: ошибка записи не теряет обновление — затронутые области снова
    /// помечаются грязными (поколения не трогаем, чтобы не сломать
    /// compare-and-clear более новых снимков).
    fn restore_dirty(&self, config: bool, runtime: bool) {
        let mut inner = self.inner.lock();
        if config {
            inner.config_dirty = true;
        }
        if runtime {
            inner.runtime_dirty = true;
        }
    }
}

/// Снимок грязного состояния демона: всё, что нужно записать на диск, уже
/// сериализовано в памяти (CPU-only под мьютексом), так что запись
/// ([`DaemonApp::write_flush_snapshot`]) выполняется вне мьютекса ввода.
#[derive(Debug, Clone)]
pub struct FlushSnapshot {
    /// config_dirty: записать owned-пути из клона конфига поверх живого диска.
    config: Option<AppConfig>,
    learning_json: Option<String>,
    model_json: Option<String>,
    feedback_json: Option<String>,
    rules_json: Option<String>,
    stats_json: Option<String>,
    paths: AppPaths,
    config_path: PathBuf,
    user_rules_path: PathBuf,
    /// F4: монотонный номер снимка и координатор завершения сбросов.
    coordinator: Arc<FlushCoordinator>,
    seqno: u64,
    config_generation: Option<u64>,
    runtime_generation: Option<u64>,
    rules_generation: Option<u64>,
}

impl FlushSnapshot {
    /// Была ли в снапшоте хоть какая-то грязная работа.
    pub fn dirty(&self) -> bool {
        self.config.is_some()
            || self.learning_json.is_some()
            || self.model_json.is_some()
            || self.feedback_json.is_some()
            || self.rules_json.is_some()
            || self.stats_json.is_some()
    }

    /// F4: монотонный seqno снимка, выданный под мьютексом демона.
    pub fn seqno(&self) -> u64 {
        self.seqno
    }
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
    /// X6: предупреждение о fallback'е хоткея, поднятое в `last_error`.
    /// Нужно reload'у: когда после правки конфига предупреждений не стало,
    /// устаревшее сообщение снимается — пока его не затёрла другая ошибка.
    hotkey_warning: Option<String>,
    /// Успешных spawn'ов плеера звука автозамены (T2.6) — для тестов
    /// интеграции и диагностики.
    pub sounds_spawned: u64,
    /// Popup-уведомление об автозамене (T3.1); `None` — когда
    /// `notifications.enabled = false`.
    pub(crate) notifications: Option<crate::notifications::SwitchNotifier>,
    pub(crate) hotkeys: HotkeyBindings,
    /// F4/F5: dirty-флаги и seqno сбросов — в общем координаторе с писателем.
    flush: Arc<FlushCoordinator>,
    /// Зонд платформы (в проде — `probe_platform`, в тестах — двойник).
    probe_fn: PlatformProbe,
    /// TTL-кэш результата зонда: `status()` не открывает `/dev/uinput`
    /// на каждый опрос; сбрасывается на reload'е.
    probe_cache: parking_lot::Mutex<Option<PlatformProbeEntry>>,
    /// D15: тестовый шов — одноразовая подмена ответа движка в
    /// [`Self::process_token`] для проверки аномального Replace без payload.
    #[cfg(test)]
    pub(crate) forced_decision: Option<Decision>,
}

/// F16: полностью собранное и проверенное состояние reload'а. Строится
/// [`DaemonApp::prepare_reload`] до любых мутаций приложения, поэтому отказ
/// (невалидное значение конфига, ошибка чтения user_rules.json) оставляет
/// `DaemonApp` ровно прежним; успех применяется одним свапом в
/// [`DaemonApp::apply_reload`].
struct PreparedReload {
    config: AppConfig,
    auto_switch: bool,
    engine_config: EngineConfig,
    exceptions: ExceptionSet,
    user_rules: UserRuleStore,
    hotkeys: HotkeyBindings,
    hotkey_warnings: Vec<String>,
}

/// X6: статистика демона. Битый stats.json карантинится в `stats.json.bad`
/// и старт продолжается на пустой статистике — один испорченный sidecar
/// не должен держать демон в systemd restart loop.
pub fn load_stats(path: &Path) -> Result<DaemonStats> {
    load_json_or_quarantined::<DaemonStats>(path)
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
        // X6: неподдерживаемый хоткей — откат к дефолту действия +
        // предупреждение (лог и первый warning — в last_error, его видит
        // `myswitcher status`), а не фатальная ошибка старта.
        let (hotkeys, hotkey_warnings) = HotkeyBindings::from_config(&config.hotkeys);
        for warning in &hotkey_warnings {
            warn!("{warning}");
        }
        // X6: learning грузится через load_json_or_quarantined внутри
        // load_learning; остальные sidecar'ы — так же напрямую: битый
        // JSON переименовывается в .bad, старт продолжается на дефолтах.
        let mut learning = load_learning(&paths.learning_path)?;
        learning.enforce_limit(config.learning.max_entries);
        let mut tiny_assistant = load_json_or_quarantined::<TinyAssistant>(&paths.ml_model_path)?;
        if paths.ml_feedback_path.exists() {
            tiny_assistant.feedback =
                load_json_or_quarantined::<Vec<TinyFeedbackSample>>(&paths.ml_feedback_path)?;
        }
        // T2.3: правила пользователя живут в data_dir и грузятся в движок.
        let user_rules_path = paths.data_dir.join("user_rules.json");
        let user_rules = load_json_or_quarantined::<UserRuleStore>(&user_rules_path)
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
            // X6: первое предупреждение о хоткеях — в last_error, чтобы
            // `myswitcher status` называл причину отката к дефолту.
            last_error: hotkey_warnings.first().cloned(),
            hotkey_warning: hotkey_warnings.first().cloned(),
            sounds_spawned: 0,
            notifications,
            hotkeys,
            flush: Arc::new(FlushCoordinator::default()),
            probe_fn: PlatformProbe::production(),
            probe_cache: parking_lot::Mutex::new(None),
            #[cfg(test)]
            forced_decision: None,
        })
    }

    /// F4/F5: reads dirty-флагов для тестов (в проде состояние читается
    /// через [`Self::flush`] напрямую: `handle_request` и писатель).
    #[cfg(test)]
    fn runtime_dirty(&self) -> bool {
        self.flush.runtime_dirty()
    }

    #[cfg(test)]
    fn config_dirty(&self) -> bool {
        self.flush.config_dirty()
    }

    /// F4: seqno последнего успешно завершённого сброса (0 — ещё не было).
    #[cfg(test)]
    fn completed_flush_seqno(&self) -> u64 {
        self.flush.completed_seqno()
    }

    pub fn status(&self, mode: &str) -> DaemonStatus {
        DaemonStatus {
            mode: mode.to_string(),
            auto_switch: self.auto_switch,
            active_layout: self.active_layout.clone(),
            backend_name: self.backend_name.clone(),
            last_error: self.last_error.clone(),
            portable_mode: self.paths.portable_mode,
            platform: self.platform_diagnostics(false),
            capture_mode: match self.config.backend.capture_mode {
                CaptureMode::Passive => "passive".to_string(),
                CaptureMode::Grab => "grab".to_string(),
            },
        }
    }

    /// Явный force-refresh платформенного зонда для doctor/диагностики:
    /// минует TTL, обновляет кэш и возвращает свежий результат.
    pub fn refresh_platform_diagnostics(&self) -> PlatformDiagnostics {
        self.platform_diagnostics(true)
    }

    /// Платформенная диагностика через кэш с TTL [`PLATFORM_PROBE_TTL`].
    /// `force_refresh = false` отдаёт закэшированное значение, если оно
    /// моложе TTL; иначе (или при force) зовёт зонд и перезаписывает кэш.
    fn platform_diagnostics(&self, force_refresh: bool) -> PlatformDiagnostics {
        if !force_refresh {
            let cache = self.probe_cache.lock();
            if let Some(entry) = cache.as_ref() {
                if entry.probed_at.elapsed() < PLATFORM_PROBE_TTL {
                    return entry.diagnostics.clone();
                }
            }
        }
        let diagnostics = self
            .probe_fn
            .call(self.backend_mode, Some(&self.config.backend));
        let mut cache = self.probe_cache.lock();
        *cache = Some(PlatformProbeEntry {
            diagnostics: diagnostics.clone(),
            probed_at: Instant::now(),
        });
        diagnostics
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

    /// Решение движка — ЧИСТОЕ: ни статистика, ни `active_layout` здесь не
    /// пишутся. Запись происходит только когда вызывающий путь узнаёт
    /// фактический исход инъекции и вызывает `record_applied` /
    /// `record_suppressed` / `record_raced` / `record_cancelled`
    /// (см. [`ReplacementOutcome`]). Иначе suppression/гонка/отмена после
    /// решения оставляли бы в статистике исправленное слово, которого на
    /// экране нет.
    pub fn process_token(&mut self, token: &str, context: DecisionContext) -> Decision {
        // D15: тестовый шов — подмена решения движка (однократная).
        #[cfg(test)]
        if let Some(decision) = self.forced_decision.take() {
            return decision;
        }

        if !self.auto_switch && !context.manual {
            return Decision::keep(
                myswitcher_core::DecisionReason::AlreadyBestCandidate,
                "automatic switching is disabled",
            );
        }

        self.engine.decide(token, &context)
    }

    /// Замена реально применена: единственный путь, пишущий corrected_words
    /// и `active_layout` (= целевая раскладка подтверждённой инъекции).
    pub fn record_applied(
        &mut self,
        decision: &Decision,
        manual: bool,
        target_layout: &Layout,
    ) {
        self.stats.record_applied(decision, manual);
        self.active_layout = target_layout.clone();
        self.flush.mark_runtime_dirty();
    }

    /// Singleshift: замена применена, но решения движка нет (жест — чистый
    /// remap в противоположную раскладку), поэтому corrected_words не
    /// трогается (прежнее поведение); `active_layout` ставится только здесь.
    pub fn record_applied_singleshift(&mut self, target_layout: &Layout) {
        self.active_layout = target_layout.clone();
        self.flush.mark_runtime_dirty();
    }

    /// Инъекция подавлена suppress-окном: замена не выполнена, но частота
    /// подавлений учитывается в статистике; `active_layout`/`corrected_words`
    /// не меняются.
    pub fn record_suppressed(&mut self) {
        self.stats.record_suppressed();
        self.flush.mark_runtime_dirty();
    }

    /// Набор продолжил опередить инъекцию: замена не выполнена, но частота
    /// гонок учитывается в статистике; `active_layout`/`corrected_words`
    /// не меняются.
    pub fn record_raced(&mut self) {
        self.stats.record_raced();
        self.flush.mark_runtime_dirty();
    }

    /// Замена отложена до тишины (нетерминально): ничего не записывается;
    /// позднее разрешится ровно в один `Applied`/`Cancelled`.
    pub fn record_deferred(&mut self) {}

    /// Отложенная замена отменена до исполнения: ничего не записывается.
    pub fn record_cancelled(&mut self) {}

    /// Прочий сбой инъекции: частота учитывается в статистике;
    /// corrected_words/`active_layout` не меняются
    /// (last_error и backend_failures — предмет вызывающего пути).
    pub fn record_failed(&mut self) {
        self.stats.record_failed();
        self.flush.mark_runtime_dirty();
    }

    // M3: record_outcome удалён — единственный его вызывающий был мёртвой
    // веткой match'а по константе («театральная диспетчеризация»): каждый
    // путь входа обязан вызывать record_* напрямую по наблюдаемому исходу.

    /// Классификация решения без замены (Keep/Bypass/технический токен) для
    /// путей без инъекции; corrected_words не трогает.
    pub fn record_decision_observation(&mut self, decision: &Decision) {
        self.stats.record_observation(decision);
        self.flush.mark_runtime_dirty();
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

        // D6: последний токен потока (без завершающей границы) проходит тот
        // же путь решения, что и слова перед границей — иначе stdin-demo
        // расходился бы с поведением демона на последнем слове. Для пустого
        // остатка resolve_buffered_token возвращает пустую строку.
        output.push_str(&self.resolve_buffered_token(&token));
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
                self.flush.mark_config_dirty();
                self.flush.mark_runtime_dirty();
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
                // M3 (наблюдаемый исход): IPC-запрос — ЧИСТОЕ наблюдение.
                // Демон по нему ничего не инжектит (replacement применяет
                // клиент), поэтому ни счётчики (corrected_words, ручные
                // конверсии, обучение), ни active_layout не двигаются —
                // раньше здесь писался «Applied», которого никто не
                // наблюдал, и active_layout расходился с экраном.
                DaemonResponse::Decision(decision)
            }
            // Q6: IPC-сервер перехватывает ConvertSelection до захвата
            // мьютекса и зовёт [`handle_convert_selection_ipc`] (внешние
            // подпроцессы clipboard — вне лока). Эта ветка — синхронный
            // fallback для вызовов handle_request с уже занятым &mut DaemonApp.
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
                // Q7: пустые, содержащие пробельные символы (токены режутся
                // на границах — такое правило никогда не совпадёт), слишком
                // длинные слова и слова сверх потолка числа правил отклоняются
                // честной ошибкой.
                if word.trim().is_empty() {
                    DaemonResponse::Error {
                        message: "user rule word must not be empty".to_string(),
                    }
                } else if word.chars().any(char::is_whitespace) {
                    DaemonResponse::Error {
                        message: "user rule word must not contain whitespace".to_string(),
                    }
                } else if word.chars().count() > MAX_USER_RULE_WORD_CHARS {
                    DaemonResponse::Error {
                        message: format!(
                            "user rule word must be at most {MAX_USER_RULE_WORD_CHARS} characters"
                        ),
                    }
                } else if self.engine.user_rules.len() >= MAX_USER_RULES
                    && self.engine.user_rules.lookup(&word).is_none()
                {
                    DaemonResponse::Error {
                        message: format!("user rule limit reached ({MAX_USER_RULES})"),
                    }
                } else {
                    // M2/P2-8: правило добавлено в память честно; персистенция
                    // отложена в flush-механизм (rules_json в снапшоте) —
                    // диск I/O под мьютексом запросов не выполняется, а сбой
                    // записиsurface'ится через last_error при flush.
                    self.engine.user_rules.add(&word, target, now_unix());
                    self.mark_rules_dirty();
                    DaemonResponse::UserRuleAdded {
                        added: true,
                        total: self.engine.user_rules.len(),
                    }
                }
            }
            ClientRequest::UserRuleRemove { word } => {
                let removed = self.engine.user_rules.remove(&word);
                if removed {
                    self.mark_rules_dirty();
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
        let dirty = self.flush.any_dirty();
        (response, dirty)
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

    /// Снимок грязного состояния для записи ВНЕ мьютекса демона (M2): диск
    /// I/O (конфиг, 5 JSON-сателлитов) не должен выполняться под мьютексом,
    /// который цикл ввода берёт на каждом нажатии. Сериализация снапшота —
    /// CPU-only под локом.
    ///
    /// F4/F5: здесь НИЧЕГО не снимается — dirty-флаги очищает только
    /// писатель после УСПЕШНОЙ записи, а до сериализации им ничего не грозит:
    /// ошибка сериализации или записи сохраняет dirty-состояние для
    /// следующего сброса. Каждому снимку выдаётся монотонный seqno; более
    /// свежие правки во время записи поднимут поколение и переживут её.
    pub fn take_flush_snapshot(&mut self) -> Result<FlushSnapshot> {
        // Всё CPU-только и под мьютексом демона: правки, пришедшие во время
        // записи, попадут в следующий снимок, а их поколения не совпадут с
        // этим снимком, поэтому успешная запись их dirty-флаги не снимет.
        let (seqno, config_generation, runtime_generation, rules_generation) =
            self.flush.begin_snapshot();
        let mut snapshot = FlushSnapshot {
            config: None,
            learning_json: None,
            model_json: None,
            feedback_json: None,
            rules_json: None,
            stats_json: None,
            paths: self.paths.clone(),
            config_path: self.config_path.clone(),
            user_rules_path: self.user_rules_path.clone(),
            coordinator: Arc::clone(&self.flush),
            seqno,
            config_generation,
            runtime_generation,
            rules_generation,
        };
        // F5/D7: сначала полностью сериализуем в строки, и только потом
        // что-либо меняем; при ошибке сериализации dirty-флаги остаются как
        // были (не сбрасываем и не теряем обновление).
        if config_generation.is_some() {
            snapshot.config = Some(self.config.clone());
        }
        if runtime_generation.is_some() {
            snapshot.learning_json =
                Some(serde_json::to_string(&self.engine.learning).context("serialize learning")?);
            snapshot.model_json = Some(
                serde_json::to_string(&self.engine.tiny_assistant).context("serialize ml model")?,
            );
            snapshot.feedback_json = Some(
                serde_json::to_string(&self.engine.tiny_assistant.feedback)
                    .context("serialize ml feedback")?,
            );
            snapshot.rules_json = Some(
                serde_json::to_string(&self.engine.user_rules).context("serialize user rules")?,
            );
            snapshot.stats_json =
                Some(serde_json::to_string(&self.stats).context("serialize stats")?);
        }
        Ok(snapshot)
    }

    /// Запись снапшота вне мьютекса демона. Записи сериализуются статическим
    /// локом: два конкурентных сброса (периодический тик / IPC / shutdown)
    /// иначе могли бы записать снапшоты не в том порядке. Владелец путей
    /// конфига: демон пишет поверх АКТУАЛЬНОГО диска только свои owned-пути
    /// (general.auto_switch); окно read-merge-write сериализуется
    /// конфиг-локом (save_owned_only берёт lock_config_writes; тот же лок
    /// держит GUI merge-save). Ручной редактор файла лок не берёт: его
    /// правка, попавшая между чтением и rename, всё ещё может проиграть гонку.
    ///
    /// F4: compare-and-skip stale — под локом писателей сравниваем seqno
    /// снимка с seqno последнего ЗАВЕРШЁННОГО сброса; пропускаем только если
    /// более новый снимок уже успешно записан. Старый снимок поверх нового
    /// не пишется, а более старый никогда не считается «свежее» просто
    /// потому, что пришёл позже.
    pub fn write_flush_snapshot(snapshot: FlushSnapshot) -> Result<()> {
        Self::write_flush_snapshot_with(snapshot, |snapshot| {
            if let Some(config) = &snapshot.config {
                config.save_owned_only(&snapshot.config_path, DAEMON_OWNED_CONFIG_PATHS)?;
            }
            for (path, payload) in [
                (&snapshot.paths.learning_path, &snapshot.learning_json),
                (&snapshot.paths.ml_model_path, &snapshot.model_json),
                (&snapshot.paths.ml_feedback_path, &snapshot.feedback_json),
                (&snapshot.user_rules_path, &snapshot.rules_json),
                (&snapshot.paths.stats_path, &snapshot.stats_json),
            ] {
                if let Some(payload) = payload {
                    write_atomic(path, payload)?;
                }
            }
            Ok(())
        })
    }

    /// F4/F5: общая упорядоченная обёртка писателя с инжектируемой функцией
    /// записи (тестовый дубль). Стрелка сравнения, запись и обновление
    /// `completed_seqno` идут под одним `FLUSH_WRITE_LOCK`, поэтому два
    /// писателя не могут завершиться не в порядке seqno.
    fn write_flush_snapshot_with<F>(snapshot: FlushSnapshot, mut writer: F) -> Result<()>
    where
        F: FnMut(&FlushSnapshot) -> Result<()>,
    {
        let _write_lock = FLUSH_WRITE_LOCK.lock();
        if snapshot.coordinator.completed_seqno() > snapshot.seqno {
            // Строго более новый снимок уже успешно лёг на диск — старый
            // пропускаем (повторная запись того же seqno допустима).
            return Ok(());
        }
        match writer(&snapshot) {
            Ok(()) => {
                snapshot.coordinator.complete_snapshot(
                    snapshot.seqno,
                    snapshot.config_generation,
                    snapshot.runtime_generation,
                    snapshot.rules_generation,
                );
                Ok(())
            }
            Err(error) => {
                // F5/D7: ошибка записи не теряет обновление — dirty-состояние
                // восстанавливается (если бы флаги снимались до записи, здесь
                // они возвращаются; сейчас они и не снимались).
                snapshot.coordinator.restore_dirty(
                    snapshot.config_generation.is_some(),
                    snapshot.runtime_generation.is_some(),
                );
                Err(error)
            }
        }
    }

    /// Удобная обёртка «снимок + запись» для мест без конкуренции (тесты,
    /// stdin-demo). Продакшн-циклы (периодический сброс, IPC, shutdown)
    /// обязаны вызывать [`Self::take_flush_snapshot`] под локом и
    /// [`Self::write_flush_snapshot`] вне его — запись I/O не держит мьютекс
    /// ввода (M2).
    pub fn flush_dirty(&mut self) -> Result<bool> {
        let snapshot = self.take_flush_snapshot()?;
        let dirty = snapshot.dirty();
        if dirty {
            Self::write_flush_snapshot(snapshot)?;
        }
        Ok(dirty)
    }

    pub fn mark_runtime_dirty(&mut self) {
        self.flush.mark_runtime_dirty();
    }

    fn mark_rules_dirty(&mut self) {
        self.flush.mark_rules_dirty();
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
        self.flush.mark_runtime_dirty();
    }

    pub fn observe_false_positive_feedback(&mut self, typed: &str, decision: &Decision) {
        self.stats.record_false_positive();
        self.engine.observe_false_positive(typed, decision);
        self.flush.mark_runtime_dirty();
    }

    pub fn toggle_auto_switch(&mut self) -> bool {
        self.auto_switch = !self.auto_switch;
        self.config.general.auto_switch = self.auto_switch;
        self.flush.mark_config_dirty();
        self.flush.mark_runtime_dirty();
        self.auto_switch
    }

    pub fn switch_layout_state(&mut self, layout: Layout) {
        self.active_layout = layout;
        self.flush.mark_runtime_dirty();
    }

    /// F16: прочитать и проверить ПОЛНОЕ новое состояние reload'а, ничего не
    /// меняя в `self`. Ошибка на любом шаге (validate(), чтение
    /// user_rules.json) возвращается наружу до единого присваивания.
    fn prepare_reload(&self) -> Result<PreparedReload> {
        // parse-ошибка config.toml по-прежнему карантинится в .bad
        // и даёт дефолтный конфиг; ошибка validate() — отказ reload'а.
        let mut config = AppConfig::load_or_default(&self.config_path)?;
        config.validate()?;
        // M13: незаписанное in-memory значение auto_switch (SetAutoSwitch,
        // хоткей, crash-recovery) приоритетнее устаревшего диска до flush.
        if self.flush.config_dirty() {
            config.general.auto_switch = self.config.general.auto_switch;
        }
        // M14: работающий бэкенд и привязанный сокет не переключаются
        // reload'ом — смена требует рестарта демона, иначе status/диагностика
        // и фактический бэкенд расходятся.
        let mut changed_backend = Vec::new();
        if config.backend.mode != self.config.backend.mode {
            changed_backend.push("backend.mode");
        }
        if config.backend.socket_path != self.config.backend.socket_path {
            changed_backend.push("backend.socket_path");
        }
        // capture_mode is fixed for the lifetime of the running backend
        // (devices are opened/EVIOCGRABbed at startup), so reload cannot
        // switch it; changing it requires a daemon restart.
        if config.backend.capture_mode != self.config.backend.capture_mode {
            changed_backend.push("backend.capture_mode");
        }
        if !changed_backend.is_empty() {
            anyhow::bail!(
                "reload cannot change {} while the daemon is running; restart required",
                changed_backend.join(", ")
            );
        }
        // T2.3: подхватываем ручные правки user_rules.json по ReloadConfig.
        // X6: битый user_rules.json карантинится в .bad, reload не падает.
        // Ошибка ЧТЕНИЯ (не парсинга) — отказ до мутаций, без полуобновления.
        let disk_rules = load_json_or_quarantined::<UserRuleStore>(&self.user_rules_path)
            .with_context(|| format!("failed to reload {}", self.user_rules_path.display()))?;
        // M13: pending in-memory правила (IPC add/remove до flush) не теряются
        // при reload; ручные правки диска подхватываются, когда pending нет.
        let user_rules = if self.flush.rules_dirty() {
            self.engine.user_rules.clone()
        } else {
            disk_rules
        };
        // X6: неподдерживаемый хоткей при reload — откат к дефолту +
        // предупреждение, без ошибки и паники.
        let (hotkeys, hotkey_warnings) = HotkeyBindings::from_config(&config.hotkeys);
        // F16: производные значения считаются из полного нового конфига
        // заранее (как на старте в from_config) — effective-флаги,
        // движок, исключения, хоткеи, правила.
        let effective = config.effective_flags();
        Ok(PreparedReload {
            auto_switch: effective.auto_switch,
            engine_config: config.engine_config(),
            exceptions: config.exception_set(),
            config,
            user_rules,
            hotkeys,
            hotkey_warnings,
        })
    }

    /// F16: атомарная подстановка заранее подготовленного состояния: все
    /// присваивания ниже непроваливаемы, поэтому приложения не бывает
    /// «наполовину обновлённым».
    fn apply_reload(&mut self, staged: PreparedReload) {
        let PreparedReload {
            config,
            auto_switch,
            engine_config,
            exceptions,
            user_rules,
            hotkeys,
            hotkey_warnings,
        } = staged;
        self.config = config;
        self.auto_switch = auto_switch;
        // M14: backend_mode соответствует работающему бэкенду; prepare_reload
        // уже отклонил смену backend.mode/socket_path/capture_mode
        // (restart required).
        // Зонд зависит от backend_mode и backend.* конфига: сброс кэша,
        // чтобы следующий status() переснял диагностику.
        *self.probe_cache.lock() = None;
        self.engine.config = engine_config;
        self.engine.exceptions = exceptions;
        self.engine.user_rules = user_rules;
        self.engine
            .learning
            .enforce_limit(self.config.learning.max_entries);
        for warning in &hotkey_warnings {
            warn!("{warning}");
        }
        if let Some(first) = hotkey_warnings.first() {
            self.last_error = Some(first.clone());
        } else if self.hotkey_warning.is_some() && self.last_error == self.hotkey_warning {
            // Пользователь починил конфиг: устаревшего предупреждения в
            // статусе больше нет — пока его не затёрла другая ошибка.
            self.last_error = None;
        }
        self.hotkey_warning = hotkey_warnings.first().cloned();
        self.hotkeys = hotkeys;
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
        self.flush.mark_runtime_dirty();
    }

    fn reload(&mut self) -> Result<()> {
        let staged = self.prepare_reload()?;
        self.apply_reload(staged);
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

        // Текстовый поток: replacement этой строкой и применяется к выходу —
        // Applied только при отличающейся замене, прочее — наблюдение.
        // D11: локально возможны только Applied и Cancelled (Suppressed /
        // Raced / Deferred / Failed рождаются лишь в путях инъекции), поэтому
        // мёртвых ветвей нет.
        let applied = matches!(
            (&decision.replacement, &decision.action),
            (Some(replacement), myswitcher_core::DecisionAction::Replace)
                if *replacement != token
        );
        if applied {
            let target_layout = decision
                .target_layout
                .clone()
                .unwrap_or_else(|| self.active_layout.clone());
            self.record_applied(&decision, false, &target_layout);
        } else {
            self.record_cancelled();
            self.record_decision_observation(&decision);
        }

        decision.replacement.unwrap_or_else(|| token.to_string())
    }

    /// Собрать снимок состояния для crash-state (M2): чистая сборка под
    /// мьютексом демона; запись файла ([`CrashRecoveryManager::save_state`])
    /// вызывающий делает ВНЕ лока.
    pub fn current_crash_state(&self) -> CrashState {
        let snapshot = self.stats.snapshot();
        CrashState {
            timestamp: chrono::Utc::now(),
            active_layout: self.active_layout.clone(),
            auto_switch_enabled: self.auto_switch,
            backend_name: self.backend_name.clone(),
            stats: CrashStats {
                total_corrections: snapshot.total_corrections,
                total_keystrokes: snapshot.total_keystrokes,
                false_positives: snapshot.false_positives,
                uptime_seconds: snapshot.uptime_seconds,
                suppressed_replacements: snapshot.suppressed_replacements,
                raced_replacements: snapshot.raced_replacements,
                failed_replacements: snapshot.failed_replacements,
                manual_conversions: snapshot.manual_conversions,
                skipped_technical: snapshot.skipped_technical,
                bypassed_contexts: snapshot.bypassed_contexts,
                backend_failures: snapshot.backend_failures,
                selected_text_conversions: snapshot.selected_text_conversions,
            },
        }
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
            self.flush.mark_config_dirty();
            self.flush.mark_runtime_dirty();
        }
        changed
    }
}

/// Q6: внешние (подпроцессные) операции IPC-пути `ConvertSelection`,
/// вынесенные за мьютекс `DaemonApp`. Production-реализация
/// ([`PlatformSelectionSubprocess`]) зовёт clipboard-бэкенд
/// (`xclip`/`xsel`/`wl-paste`) и зонд активного окна; тесты подставляют
/// заглушку, проверяющую, что лок действительно отпущен.
pub trait SelectionSubprocess {
    /// Фаза 1: чтение primary selection (внешний подпроцесс, до 500 мс).
    fn capture_selection(&self) -> ClipboardResult<Option<String>>;

    /// Контекст активного окна для решения движка (внешний зонд).
    fn capture_active_window(&self) -> Option<ActiveWindowContext>;

    /// Фаза 3: запись replacement в primary selection (внешний подпроцесс).
    fn store_selection(&self, replacement: &str) -> SelectionBufferOutcome;
}

/// Q6: production-реализация шва [`SelectionSubprocess`] — реальные функции
/// `selected_text`/platform без изменения их семантики.
pub struct PlatformSelectionSubprocess;

impl SelectionSubprocess for PlatformSelectionSubprocess {
    fn capture_selection(&self) -> ClipboardResult<Option<String>> {
        crate::selected_text::capture_selection_text()
    }

    fn capture_active_window(&self) -> Option<ActiveWindowContext> {
        capture_active_window_context()
    }

    fn store_selection(&self, replacement: &str) -> SelectionBufferOutcome {
        store_selection_text(replacement)
    }
}

/// Q6: обработка IPC-запроса `ConvertSelection` с разнесением фаз по
/// мьютексу `DaemonApp`. Под локом остаются только быстрые in-memory шаги:
/// решение движка (фаза 2) и применение результата/статистики (фаза 4).
/// Чтение и запись primary selection (внешние подпроцессы
/// `xclip`/`xsel`/`wl-paste`) и захват активного окна идут БЕЗ мьютекса, а
/// `DaemonApp` целиком не клонируется. Ответ и dirty-флаг совпадают с
/// синхронной веткой [`DaemonApp::handle_request`].
pub fn handle_convert_selection_ipc(
    app: &parking_lot::Mutex<DaemonApp>,
    subprocess: &dyn SelectionSubprocess,
) -> (DaemonResponse, bool) {
    // Фаза 1 (вне мьютекса): чтение выделения.
    let selection = match subprocess.capture_selection() {
        Ok(Some(selection)) => selection,
        Ok(None) => {
            let guard = app.lock();
            let dirty = guard.flush.any_dirty();
            return (
                DaemonResponse::SelectedTextConversion {
                    text: String::new(),
                },
                dirty,
            );
        }
        Err(error) => {
            let mut guard = app.lock();
            guard.last_error = Some(format!("clipboard error: {}", error));
            let dirty = guard.flush.any_dirty();
            return (
                DaemonResponse::Error {
                    message: format!("failed to convert selection: {}", error),
                },
                dirty,
            );
        }
    };

    // Контекст активного окна — тоже вне мьютекса.
    let active_window = subprocess.capture_active_window();

    // Фаза 2 (короткий лок): решение движка и целевая раскладка.
    let planned = {
        let mut guard = app.lock();
        decide_selected_text(&mut guard, &selection, active_window)
    };

    // Фаза 3 (вне мьютекса): запись replacement в primary selection.
    let buffers = (planned.replacement != selection)
        .then(|| subprocess.store_selection(&planned.replacement));

    // Фаза 4 (короткий лок): применение результата и статистики.
    let mut guard = app.lock();
    match buffers.as_ref() {
        Some(outcome) => {
            commit_selected_text_conversion(
                &mut guard,
                &selection,
                &planned.replacement,
                planned.target_layout.clone(),
                &planned.decision,
                Some(outcome),
            );
            if outcome.succeeded() {
                guard.stats.record_selected_text_conversion();
            } else {
                guard.record_failed();
            }
        }
        None => guard.record_decision_observation(&planned.decision),
    }
    let dirty = guard.flush.any_dirty();
    (
        DaemonResponse::SelectedTextConversion {
            text: planned.replacement,
        },
        dirty,
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::DaemonApp;
    use crate::stats::DaemonStats;
    use myswitcher_config::{AppConfig, AppPaths, BackendMode};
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

    // X6: битые sidecar'ы и неподдерживаемый хоткей не валят старт:
    // from_config возвращает Ok, предупреждения о хоткеях — в last_error,
    // битые JSON переименованы в .bad.
    #[test]
    fn from_config_survives_corrupt_sidecars_and_unsupported_hotkey() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        for name in ["learning.json", "tiny_model.json", "user_rules.json"] {
            std::fs::write(paths.data_dir.join(name), "{\"broken\": [")
                .expect("write corrupt sidecar");
        }
        std::fs::write(&paths.stats_path, "{\"broken\": [").expect("write corrupt stats");

        let mut config = AppConfig::default();
        config.hotkeys.convert_last_word = "foo+bar".to_string();
        let app = DaemonApp::from_config(
            config,
            paths.config_path.clone(),
            paths.clone(),
            DaemonStats::default(),
        )
        .expect("corrupt sidecars and bad hotkey must not fail startup");

        // X6: статистику грузит main — через ту же карантинную загрузку;
        // проверяется здесь, на уровне загрузчика.
        let stats = super::load_stats(&paths.stats_path).expect("corrupt stats must not fail");
        assert_eq!(stats.total_keystrokes, 0, "quarantined stats start empty");
        assert!(!paths.stats_path.exists(), "stats must be quarantined away");
        assert!(
            bad_sibling(&paths.stats_path).exists(),
            "stats.json.bad must hold the corrupt original"
        );

        let last_error = app
            .last_error
            .as_deref()
            .expect("hotkey fallback warning must surface in last_error");
        assert!(
            last_error.contains("convert_last_word") && last_error.contains("foo+bar"),
            "last_error must name the fallback: {last_error}"
        );
        assert!(
            app.hotkeys.convert_last_word.is_double_shift(),
            "unsupported spec must fall back to the default binding"
        );
        for name in ["learning.json", "tiny_model.json", "user_rules.json"] {
            assert!(
                !paths.data_dir.join(name).exists(),
                "{name} must be quarantined away"
            );
            assert!(
                paths.data_dir.join(format!("{name}.bad")).exists(),
                "{name}.bad must hold the corrupt original"
            );
        }

        // Reload с тем же неподдерживаемым хоткеем не падает и не паникует.
        let mut app = app;
        std::fs::write(
            &paths.config_path,
            "[hotkeys]\nconvert_last_word = \"foo+bar\"\n",
        )
        .expect("write config with bad hotkey");
        // Предупреждение старта снято: assertions ниже доказательны только
        // если его заново выставит сам reload.
        app.last_error = None;
        app.reload().expect("reload with bad hotkey must not fail");
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|error| error.contains("convert_last_word")),
            "reload must surface the hotkey warning in last_error"
        );
        assert!(app.hotkeys.convert_last_word.is_double_shift());
    }

    /// Путь «карантинной» копии: имя файла + «.bad» (как в rename_to_bad).
    fn bad_sibling(path: &std::path::Path) -> PathBuf {
        let mut bad = path.as_os_str().to_owned();
        bad.push(".bad");
        PathBuf::from(bad)
    }

    // после починки хоткея в конфиге reload снимает устаревшее
    // предупреждение — статус не должно вечно показывать снятый fallback.
    #[test]
    fn reload_with_fixed_hotkey_clears_stale_fallback_warning() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");

        let mut config = AppConfig::default();
        config.hotkeys.convert_last_word = "foo+bar".to_string();
        let mut app = DaemonApp::from_config(
            config,
            paths.config_path.clone(),
            paths.clone(),
            DaemonStats::default(),
        )
        .expect("bad hotkey must not fail startup");
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|error| error.contains("convert_last_word"))
        );

        // Пустой конфиг — валидные дефолтные хоткеи.
        std::fs::write(&paths.config_path, "").expect("write valid config");
        app.reload().expect("reload with valid config must not fail");
        assert!(
            app.last_error.is_none(),
            "a fixed hotkey must clear the stale fallback warning: {:?}",
            app.last_error
        );
        assert!(app.hotkeys.convert_last_word.is_double_shift());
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
        // M2: персистенция отложена во flush (handle_request не делает
        // дисковый I/O под мьютексом) — сбрасываем снапшот, затем проверяем.
        app.flush_dirty().expect("flush after rule add must succeed");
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

        // M2: персистенция удаления тоже отложена во flush — сбрасываем
        // снапшот, затем проверяем файл.
        app.flush_dirty()
            .expect("flush after rule remove must succeed");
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

    /// Q7: слово с любым пробельным символом не может совпасть с токеном
    /// (токены режутся на границах) — отклоняется честной ошибкой.
    #[test]
    fn user_rule_add_rejects_whitespace() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        for word in ["two words", " vbh", "vbh ", "vbh\n", "a\tb"] {
            let (response, _dirty) = app.handle_request(
                ClientRequest::UserRuleAdd {
                    word: word.to_string(),
                    target: UserRuleTarget::Ru,
                },
                "idle",
            );
            assert!(
                matches!(response, DaemonResponse::Error { .. }),
                "word {word:?} must be rejected, got {response:?}"
            );
        }
        assert!(
            app.engine.user_rules.is_empty(),
            "rejected rules must not enter the store"
        );
    }

    /// Q7: число правил ограничено MAX_USER_RULES; на потолке новое слово
    /// отклоняется, а upsert существующего правила по-прежнему разрешён.
    #[test]
    fn user_rule_add_caps_count() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        for index in 0..super::MAX_USER_RULES {
            let (response, _dirty) = app.handle_request(
                ClientRequest::UserRuleAdd {
                    word: format!("w{index}"),
                    target: UserRuleTarget::Ru,
                },
                "idle",
            );
            assert!(
                matches!(response, DaemonResponse::UserRuleAdded { added: true, .. }),
                "rule #{index} must be accepted, got {response:?}"
            );
        }
        assert_eq!(app.engine.user_rules.len(), super::MAX_USER_RULES);

        let (response, _dirty) = app.handle_request(
            ClientRequest::UserRuleAdd {
                word: "overflow".to_string(),
                target: UserRuleTarget::Ru,
            },
            "idle",
        );
        assert!(
            matches!(response, DaemonResponse::Error { .. }),
            "rule beyond the cap must be rejected, got {response:?}"
        );
        assert_eq!(app.engine.user_rules.len(), super::MAX_USER_RULES);

        // Повторное добавление (upsert) существующего слова размер не растит.
        let (response, _dirty) = app.handle_request(
            ClientRequest::UserRuleAdd {
                word: "W0".to_string(),
                target: UserRuleTarget::En,
            },
            "idle",
        );
        assert!(
            matches!(
                response,
                DaemonResponse::UserRuleAdded { added: true, total }
                    if total == super::MAX_USER_RULES
            ),
            "existing rule must stay updatable at the cap, got {response:?}"
        );
        assert_eq!(app.engine.user_rules.len(), super::MAX_USER_RULES);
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
            app.config_dirty() && app.runtime_dirty(),
            "handle_request must leave flushing to the caller"
        );
        assert!(
            !config_path.exists(),
            "handle_request must not save the config under the lock"
        );

        // Вызывающий (run_ipc_server) сохраняет dirty-состояние после drop(guard).
        app.flush_dirty().expect("caller flush must succeed");
        assert!(!app.config_dirty() && !app.runtime_dirty());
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

    /// F16/D10: отклонённый reload (валидный TOML, но значение не проходит
    /// validate()) не меняет состояние приложения: ни конфиг, ни движок,
    /// ни производные флаги/хоткеи/backend_mode, ни dirty-флаги.
    #[test]
    fn reload_invalid_value_leaves_state_unchanged() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        let mut app = DaemonApp::from_config(
            AppConfig::default(),
            paths.config_path.clone(),
            paths.clone(),
            DaemonStats::default(),
        )
        .expect("failed to build daemon app");

        // Сначала валидный reload — состояние заведомо не дефолтное.
        let mut valid = AppConfig::default();
        valid.general.auto_switch = false;
        valid.engine.min_auto_len = Some(5);
        valid.engine.enable_typo_fix = Some(false);
        valid.sounds.volume = 40;
        valid.save(&paths.config_path).expect("save valid config");
        app.reload().expect("valid reload must succeed");
        app.flush_dirty().expect("flush after valid reload must succeed");
        assert!(!app.auto_switch);
        assert_eq!(app.engine.config.min_auto_len, 5);
        assert!(!app.engine.config.enable_typo_fix);
        assert_eq!(app.backend_mode, BackendMode::Evdev);
        let hotkeys_before = app.hotkeys.clone();

        // Валидный TOML, но sounds.volume вне 0..=100 — validate() отклоняет.
        let mut invalid = AppConfig::default();
        invalid.general.auto_switch = true;
        invalid.engine.min_auto_len = Some(9);
        invalid.engine.enable_typo_fix = Some(true);
        invalid.backend.mode = BackendMode::Wayland;
        invalid.sounds.volume = 101;
        invalid.save(&paths.config_path).expect("save invalid config");

        let (response, dirty) = app.handle_request(ClientRequest::ReloadConfig, "idle");
        match response {
            DaemonResponse::Error { message } => assert!(
                message.contains("sounds.volume"),
                "unexpected validation error: {message}"
            ),
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(!dirty, "rejected reload must not request a flush");

        // Ни одно поле не сдвинулось.
        assert_eq!(app.config.backend.mode, BackendMode::Evdev);
        assert_eq!(app.config.engine.min_auto_len, Some(5));
        assert_eq!(app.config.sounds.volume, 40);
        assert!(!app.auto_switch);
        assert_eq!(app.engine.config.min_auto_len, 5);
        assert!(!app.engine.config.enable_typo_fix);
        assert_eq!(app.backend_mode, BackendMode::Evdev);
        assert_eq!(app.hotkeys, hotkeys_before);
        assert_eq!(app.engine.exceptions, app.config.exception_set());
        assert!(!app.config_dirty() && !app.runtime_dirty());
    }

    /// M14: смена backend.mode / backend.socket_path требует рестарта:
    /// ReloadConfig отклоняет её явной ошибкой restart required, не меняя
    /// работающий backend_mode и состояние приложения.
    #[test]
    fn reload_rejects_backend_mode_and_socket_change_until_restart() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        let mut app = DaemonApp::from_config(
            AppConfig::default(),
            paths.config_path.clone(),
            paths.clone(),
            DaemonStats::default(),
        )
        .expect("failed to build daemon app");
        assert_eq!(app.backend_mode, BackendMode::Evdev);

        let mut x11 = AppConfig::default();
        x11.backend.mode = BackendMode::X11;
        x11.save(&paths.config_path).expect("save x11 config");
        let (response, dirty) = app.handle_request(ClientRequest::ReloadConfig, "idle");
        match response {
            DaemonResponse::Error { message } => {
                assert!(
                    message.contains("restart required")
                        && message.contains("backend.mode"),
                    "unexpected error: {message}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(!dirty, "rejected backend change must not request a flush");
        assert_eq!(app.config.backend.mode, BackendMode::Evdev);
        assert_eq!(app.backend_mode, BackendMode::Evdev);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|error| error.contains("restart required")),
            "last_error must explain restart requirement: {:?}",
            app.last_error
        );

        let mut socket_changed = AppConfig::default();
        socket_changed.backend.socket_path = Some(temp.path().join("other.sock"));
        socket_changed
            .save(&paths.config_path)
            .expect("save socket change config");
        let error = app
            .reload()
            .expect_err("socket_path change must reject reload");
        assert!(
            error.to_string().contains("restart required")
                && error.to_string().contains("backend.socket_path"),
            "unexpected error: {error:#}"
        );
        assert_eq!(app.backend_mode, BackendMode::Evdev);
        assert_eq!(app.config.backend.socket_path, None);

        // Тот же backend без смены mode/socket перезагружается штатно.
        AppConfig::default()
            .save(&paths.config_path)
            .expect("restore default config");
        app.reload().expect("same-backend reload must succeed");
        assert_eq!(app.backend_mode, BackendMode::Evdev);
    }

    /// Смена backend.capture_mode требует рестарта демона: ReloadConfig её
    /// отклоняет (restart required, backend.capture_mode), не меняя
    /// состояние/конфиг; reload с тем же capture_mode проходит штатно.
    #[test]
    fn reload_rejects_capture_mode_change_until_restart() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        let mut app = DaemonApp::from_config(
            AppConfig::default(),
            paths.config_path.clone(),
            paths.clone(),
            DaemonStats::default(),
        )
        .expect("failed to build daemon app");
        assert_eq!(
            app.config.backend.capture_mode,
            myswitcher_config::CaptureMode::Passive
        );

        let mut grab = AppConfig::default();
        grab.backend.capture_mode = myswitcher_config::CaptureMode::Grab;
        grab.general.auto_switch = false;
        grab.save(&paths.config_path).expect("save grab config");
        let (response, dirty) = app.handle_request(ClientRequest::ReloadConfig, "idle");
        match response {
            DaemonResponse::Error { message } => {
                assert!(
                    message.contains("restart required")
                        && message.contains("backend.capture_mode"),
                    "unexpected error: {message}"
                );
            }
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(!dirty, "rejected capture_mode change must not request a flush");
        assert_eq!(
            app.config.backend.capture_mode,
            myswitcher_config::CaptureMode::Passive
        );
        assert!(app.config.general.auto_switch);
        assert_eq!(app.backend_mode, BackendMode::Evdev);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|error| error.contains("restart required")),
            "last_error must explain restart requirement: {:?}",
            app.last_error
        );
        assert!(!app.config_dirty() && !app.runtime_dirty());

        // Тот же capture_mode (passive) с другим изменением перезагружается.
        let mut same = AppConfig::default();
        same.sounds.volume = 40;
        same.save(&paths.config_path).expect("save same capture_mode config");
        app.reload().expect("same capture_mode reload must succeed");
        assert_eq!(
            app.config.backend.capture_mode,
            myswitcher_config::CaptureMode::Passive
        );
        assert_eq!(app.config.sounds.volume, 40);
    }

    /// status() сообщает фактический capture_mode: passive по умолчанию и
    /// grab, если он сконфигурирован.
    #[test]
    fn status_reports_capture_mode_passive_by_default_and_grab_when_configured() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        let passive = DaemonApp::from_config(
            AppConfig::default(),
            paths.config_path.clone(),
            paths.clone(),
            DaemonStats::default(),
        )
        .expect("failed to build daemon app");
        assert_eq!(passive.status("idle").capture_mode, "passive");

        let mut grab_config = AppConfig::default();
        grab_config.backend.capture_mode = myswitcher_config::CaptureMode::Grab;
        let grab = DaemonApp::from_config(
            grab_config,
            paths.config_path.clone(),
            paths.clone(),
            DaemonStats::default(),
        )
        .expect("failed to build grab daemon app");
        assert_eq!(grab.status("idle").capture_mode, "grab");
    }

    /// M13: ReloadConfig не теряет defer'ed in-memory изменения (auto_switch
    /// и user rules) до их flush на диск.
    #[test]
    fn reload_preserves_pending_auto_switch_and_user_rules() {
        use myswitcher_core::UserRuleTarget;

        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        let (response, _dirty) =
            app.handle_request(ClientRequest::SetAutoSwitch { enabled: false }, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
        let (response, _dirty) = app.handle_request(
            ClientRequest::UserRuleAdd {
                word: "vbh".to_string(),
                target: UserRuleTarget::Ru,
            },
            "idle",
        );
        assert!(matches!(
            response,
            DaemonResponse::UserRuleAdded { added: true, .. }
        ));
        assert!(
            app.config_dirty() && app.runtime_dirty(),
            "pending state must be dirty before reload"
        );

        let (response, _dirty) = app.handle_request(ClientRequest::ReloadConfig, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
        assert!(
            !app.auto_switch && !app.config.general.auto_switch,
            "pending auto_switch=false must survive reload"
        );
        assert_eq!(
            app.engine.user_rules.len(),
            1,
            "pending user rule must survive reload"
        );
        assert!(app.engine.user_rules.lookup("vbh").is_some());

        app.flush_dirty().expect("flush pending state after reload");
        let saved_config =
            std::fs::read_to_string(temp.path().join("config/config.toml")).unwrap();
        assert!(saved_config.contains("auto_switch = false"), "config: {saved_config}");
        let saved_rules =
            std::fs::read_to_string(temp.path().join("data/user_rules.json")).unwrap();
        assert!(saved_rules.contains("vbh"), "rules: {saved_rules}");
    }

    /// M13: восстановленный из crash-state auto_switch переживает ReloadConfig.
    #[test]
    fn reload_preserves_crash_recovered_auto_switch() {
        use crate::crash_recovery::{CrashState, CrashStats};
        use chrono::Utc;
        use myswitcher_core::Layout;

        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        let recovered = CrashState {
            timestamp: Utc::now(),
            active_layout: Layout::Ru,
            auto_switch_enabled: false,
            backend_name: "evdev".to_string(),
            stats: CrashStats::default(),
        };
        assert!(app.restore_from_crash_state(&recovered));
        assert!(!app.auto_switch);

        // На диске всё ещё дефолт (auto_switch = true).
        let (response, _dirty) = app.handle_request(ClientRequest::ReloadConfig, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
        assert!(
            !app.auto_switch && !app.config.general.auto_switch,
            "crash-recovered auto_switch=false must survive reload"
        );
    }

    /// L2: current_crash_state переносит все persistent-счётчики статистики.
    #[test]
    fn current_crash_state_carries_all_counters() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        let decision = myswitcher_core::Decision::replace(
            "привет".to_string(),
            Some(myswitcher_core::Layout::Ru),
            1.0,
            vec![DecisionReason::ManualRequest],
            String::new(),
        );
        app.stats.record_applied(&decision, true);
        app.stats.record_observation(&myswitcher_core::Decision::bypass(
            DecisionReason::UnsafeField,
            "test",
        ));
        app.stats.record_selected_text_conversion();
        app.stats.record_backend_failure();

        let crash = app.current_crash_state();
        assert_eq!(crash.stats.manual_conversions, 1);
        assert_eq!(crash.stats.bypassed_contexts, 1);
        assert_eq!(crash.stats.selected_text_conversions, 1);
        assert_eq!(crash.stats.backend_failures, 1);
        assert_eq!(crash.stats.total_corrections, 1);
    }

    /// F16: ошибка чтения user_rules.json — тоже отказ reload'а, и он
    /// атомарен: ранее применённые поля конфига/движка не остаются
    /// полуобновлёнными.
    #[test]
    fn reload_user_rules_read_error_leaves_state_unchanged() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        let mut app = DaemonApp::from_config(
            AppConfig::default(),
            paths.config_path.clone(),
            paths.clone(),
            DaemonStats::default(),
        )
        .expect("failed to build daemon app");
        app.flush_dirty().expect("flush initial state must succeed");

        // user_rules.json — каталог: path.exists() == true, read_to_string
        // падает с ошибкой чтения (не parse-ошибка, карантин не спасает).
        let rules_path = paths.data_dir.join("user_rules.json");
        std::fs::create_dir_all(&rules_path).expect("create directory in place of rules file");

        let mut updated = AppConfig::default();
        updated.general.auto_switch = false;
        updated.save(&paths.config_path).expect("save updated config");

        let error = app
            .reload()
            .expect_err("unreadable user_rules.json must reject reload");
        assert!(
            error.to_string().contains("user_rules.json"),
            "unexpected error: {error:#}"
        );
        assert_eq!(app.config.backend.mode, BackendMode::Evdev);
        assert_eq!(app.backend_mode, BackendMode::Evdev);
        assert!(app.auto_switch);
        assert!(!app.config_dirty() && !app.runtime_dirty());
    }

    /// F16: parse-ошибка config.toml по-прежнему карантинится в .bad, а
    /// reload продолжается на дефолтах (текущее поведение сохранено).
    #[test]
    fn reload_malformed_toml_quarantines_and_uses_defaults() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        let paths = test_paths(temp.path());

        let mut changed = AppConfig::default();
        changed.general.auto_switch = false;
        changed.save(&paths.config_path).expect("save config");
        app.reload().expect("valid reload must succeed");
        assert!(!app.auto_switch);

        std::fs::write(&paths.config_path, "[general\nauto_switch = ")
            .expect("write broken toml");
        app.reload()
            .expect("malformed toml must quarantine, not fail reload");
        assert!(
            !paths.config_path.exists(),
            "broken config must be quarantined away"
        );
        assert!(
            bad_sibling(&paths.config_path).exists(),
            "config.toml.bad must keep the original"
        );
        assert!(app.auto_switch, "default config applies after quarantine");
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

    /// Честный исход: одно решение движка (даже Replace) НЕ двигает ни
    /// статистику, ни active_layout — это делает только record_applied;
    /// suppressed/raced/cancelled ничего не меняют.
    #[test]
    fn process_token_decision_alone_records_nothing() {
        use myswitcher_core::{DecisionContext, Layout};

        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        assert_eq!(app.active_layout, Layout::EnUs);

        let decision = app.process_token("ghbdtn", DecisionContext::default());
        assert_eq!(decision.action, DecisionAction::Replace);
        assert_eq!(app.stats.corrected_words, 0);
        assert_eq!(app.stats.manual_conversions, 0);
        assert_eq!(
            app.active_layout,
            Layout::EnUs,
            "decision alone must not move active_layout"
        );

        app.record_suppressed();
        app.record_raced();
        app.record_cancelled();
        assert_eq!(app.stats.corrected_words, 0);
        assert_eq!(app.active_layout, Layout::EnUs);
        // Suppressed/raced paths increment their honest counters exactly once.
        assert_eq!(app.stats.suppressed_replacements, 1);
        assert_eq!(app.stats.raced_replacements, 1);
        assert_eq!(app.stats.failed_replacements, 0);
        assert_eq!(app.stats.snapshot().suppressed_replacements, 1);
        assert_eq!(app.stats.snapshot().raced_replacements, 1);
        assert!(app.runtime_dirty());

        app.record_applied(&decision, false, &Layout::Ru);
        assert_eq!(app.stats.corrected_words, 1);
        assert_eq!(app.active_layout, Layout::Ru);

        // Повторные нетерминальные/отменённые записи счёт не двигают.
        app.record_suppressed();
        app.record_cancelled();
        assert_eq!(app.stats.corrected_words, 1);
        assert_eq!(app.active_layout, Layout::Ru);
    }

    /// D6: последний токен stdin-demo потока (без завершающей границы)
    /// конвертируется так же, как слово перед границей.
    #[test]
    fn stdin_demo_last_token_converted_like_rest() {
        use myswitcher_core::Layout;

        // Контроль: слово с завершающей границей (пробел).
        let boundary_temp = TempDir::new().expect("failed to create temp dir");
        let mut with_boundary = test_app(&boundary_temp);
        assert_eq!(with_boundary.process_text_stream("ghbdtn "), "привет ");
        assert_eq!(with_boundary.stats.corrected_words, 1);
        assert_eq!(with_boundary.active_layout, Layout::Ru);

        // Последний токен без границы: тот же путь решения и та же замена.
        let tail_temp = TempDir::new().expect("failed to create temp dir");
        let mut without_boundary = test_app(&tail_temp);
        assert_eq!(without_boundary.process_text_stream("ghbdtn"), "привет");
        assert_eq!(without_boundary.stats.corrected_words, 1);
        assert_eq!(without_boundary.active_layout, Layout::Ru);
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
        assert!(app.config_dirty() && app.runtime_dirty());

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
        assert!(!app.config_dirty());
        assert!(!app.runtime_dirty());
    }

    /// F4: seqno растут монотонно; писатель пропускает устаревший снимок
    /// только если более новый УЖЕ успешно завершён (compare-and-skip
    /// stale), а инжектированный дубль «падает-затем-успевает» проверяет
    /// порядок: старый снимок не может затереть новый.
    #[test]
    fn flush_seqno_compare_and_skip_stale() {
        use super::FlushSnapshot;

        struct FlakyWriter {
            fail_first: bool,
            calls: usize,
            written: Vec<FlushSnapshot>,
        }

        impl FlakyWriter {
            fn write(&mut self, snapshot: &FlushSnapshot) -> anyhow::Result<()> {
                self.calls += 1;
                if self.fail_first && self.calls == 1 {
                    anyhow::bail!("injected write failure");
                }
                self.written.push(snapshot.clone());
                Ok(())
            }
        }

        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);

        // Старый снимок (seqno 1) — статистика пустая.
        app.mark_runtime_dirty();
        let stale = app.take_flush_snapshot().expect("stale snapshot");
        assert_eq!(stale.seqno(), 1, "first snapshot gets seqno 1");
        assert!(stale.dirty());

        // Новый снимок (seqno 2) — с более свежим обновлением.
        app.record_suppressed();
        let fresh = app.take_flush_snapshot().expect("fresh snapshot");
        assert!(
            fresh.seqno() > stale.seqno(),
            "seqno must increase monotonically: {} vs {}",
            fresh.seqno(),
            stale.seqno()
        );
        assert_eq!(fresh.seqno(), 2);
        assert_eq!(app.completed_flush_seqno(), 0);

        let mut writer = FlakyWriter {
            fail_first: true,
            calls: 0,
            written: Vec::new(),
        };

        // Первая попытка (старый снимок) падает: dirty-состояние сохранено,
        // completed_seqno не двигается, на диск ничего не записано.
        let error = super::DaemonApp::write_flush_snapshot_with(stale.clone(), |snapshot| {
            writer.write(snapshot)
        })
        .expect_err("failing writer must surface an error");
        assert!(error.to_string().contains("injected write failure"));
        assert_eq!(writer.calls, 1);
        assert!(app.runtime_dirty(), "failed write must preserve dirty state");
        assert_eq!(app.completed_flush_seqno(), 0);
        assert!(!app.paths.stats_path.exists());

        // Вторая попытка (новый снимок) успешна: seqno завершён, dirty снят
        // только после успеха; на «диск» (дубль) лёг именно новый снимок.
        super::DaemonApp::write_flush_snapshot_with(fresh.clone(), |snapshot| {
            writer.write(snapshot)
        })
        .expect("second write must succeed");
        assert_eq!(writer.calls, 2);
        assert_eq!(writer.written.len(), 1);
        assert_eq!(writer.written[0].seqno(), fresh.seqno());
        let payload = writer.written[0]
            .stats_json
            .as_deref()
            .expect("fresh snapshot carries stats json");
        assert!(
            payload.contains("\"suppressed_replacements\":1"),
            "fresh snapshot must contain the newest stats: {payload}"
        );
        assert!(!app.runtime_dirty(), "dirty clears only after successful write");
        assert_eq!(app.completed_flush_seqno(), fresh.seqno());

        // Устаревший снимок после успешного нового: писатель обязан
        // пропустить запись до вызова дубля (старое не затирает новое).
        super::DaemonApp::write_flush_snapshot_with(stale, |snapshot| {
            writer.write(snapshot)
        })
        .expect("stale snapshot must be skipped without error");
        assert_eq!(
            writer.calls, 2,
            "stale snapshot must not reach the writer double"
        );
        assert_eq!(writer.written.len(), 1);
        assert_eq!(writer.written[0].seqno(), fresh.seqno());
        assert_eq!(app.completed_flush_seqno(), fresh.seqno());
    }

    /// F5/D7: ошибка записи восстанавливает (не теряет) dirty-состояние;
    /// следующая успешная попытка записывает обновление и только тогда
    /// снимает флаги.
    #[test]
    fn flush_failure_restores_dirty() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        let config_path = temp.path().join("config/config.toml");

        // Грязные config и runtime.
        let (response, dirty) =
            app.handle_request(ClientRequest::SetAutoSwitch { enabled: false }, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
        assert!(dirty);
        assert!(app.config_dirty() && app.runtime_dirty());

        let snapshot = app.take_flush_snapshot().expect("snapshot before failure");
        assert!(snapshot.dirty());

        // Инжектированная ошибка записи: флаги не потеряны.
        let result = super::DaemonApp::write_flush_snapshot_with(snapshot, |_| {
            anyhow::bail!("injected disk write failure")
        });
        assert!(result.is_err(), "write failure must be reported");
        assert!(
            app.config_dirty() && app.runtime_dirty(),
            "write failure must restore/preserve dirty state"
        );
        assert!(!config_path.exists(), "failed write must not land on disk");
        assert_eq!(app.completed_flush_seqno(), 0);

        // Повторный реальный flush записывает обновление и снимает флаги
        // только после успеха.
        assert!(app.flush_dirty().expect("retry flush must succeed"));
        assert!(
            !app.config_dirty() && !app.runtime_dirty(),
            "dirty clears only after successful write"
        );
        assert_eq!(app.completed_flush_seqno(), 2);
        let saved = std::fs::read_to_string(&config_path).expect("config must be written");
        assert!(saved.contains("auto_switch = false"), "config: {saved}");
        let stats = std::fs::read_to_string(&app.paths.stats_path)
            .expect("stats sidecar must be written");
        assert!(
            stats.contains("\"total_keystrokes\""),
            "runtime snapshot must land on disk: {stats}"
        );
    }

    /// Синтетическая диагностика для двойника зонда (без обращения к
    /// `/dev/uinput` и `/dev/input`).
    fn fake_diagnostics(preferred_mode: &str) -> myswitcher_platform::PlatformDiagnostics {
        use myswitcher_platform::{
            BackendCapabilities, ClipboardCapability, PlatformDiagnostics, SessionType,
            SupportLevel,
        };
        PlatformDiagnostics {
            preferred_mode: preferred_mode.to_string(),
            session_type: SessionType::Headless,
            desktop_environment: None,
            compositor: None,
            backend: BackendCapabilities {
                backend_name: "test-backend".to_string(),
                support_level: SupportLevel::Full,
                layout_query: true,
                layout_switch: true,
                raw_input_capture: true,
                text_injection: true,
                active_window_info: true,
                clipboard_selection: true,
                requires_input_devices: true,
                notes: Vec::new(),
            },
            clipboard: ClipboardCapability {
                available: true,
                backend: Some("test".to_string()),
                selected_text_supported: true,
                details: String::new(),
                missing_tools: Vec::new(),
            },
            evdev_access: true,
            uinput_access: true,
        }
    }

    /// B2: status() обслуживается из TTL-кэша — два опроса в пределах TTL
    /// дают ровно один вызов зонда; force-refresh для doctor'а зовёт зонд
    /// явно.
    #[test]
    fn b2_status_serves_cache_within_ttl() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_hook = Arc::clone(&calls);
        app.probe_fn = super::PlatformProbe(Arc::new(move |mode, _backend| {
            calls_for_hook.fetch_add(1, Ordering::SeqCst);
            fake_diagnostics(&format!("{mode:?}").to_ascii_lowercase())
        }));

        let first = app.status("idle");
        let second = app.status("idle");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "two status calls within TTL must invoke the probe once"
        );
        assert_eq!(first.platform, second.platform);
        assert_eq!(first.platform.preferred_mode, "evdev");

        // IPC Status тоже идёт через кэш.
        let (response, _dirty) = app.handle_request(ClientRequest::Status, "idle");
        assert!(matches!(response, DaemonResponse::Status(_)));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "IPC Status within TTL must not re-probe"
        );

        // Явный force-refresh для diagnostics/doctor минует TTL.
        let refreshed = app.refresh_platform_diagnostics();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(refreshed.preferred_mode, "evdev");
    }

    /// B2: reload сбрасывает кэш зонда — следующий status() переснимает
    /// диагностику (backend.mode при этом не меняется без рестарта).
    #[test]
    fn b2_reload_refreshes_probe() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let temp = TempDir::new().expect("failed to create temp dir");
        let mut app = test_app(&temp);
        let paths = test_paths(temp.path());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_hook = Arc::clone(&calls);
        app.probe_fn = super::PlatformProbe(Arc::new(move |mode, _backend| {
            calls_for_hook.fetch_add(1, Ordering::SeqCst);
            fake_diagnostics(&format!("{mode:?}").to_ascii_lowercase())
        }));

        let before = app.status("idle");
        assert_eq!(before.platform.preferred_mode, "evdev");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let mut updated = AppConfig::default();
        updated.sounds.volume = 40;
        updated
            .save(&paths.config_path)
            .expect("save updated non-backend config");
        let (response, _dirty) = app.handle_request(ClientRequest::ReloadConfig, "idle");
        assert!(matches!(response, DaemonResponse::Ack { .. }));

        let after = app.status("idle");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "reload must invalidate cached probe result"
        );
        assert_eq!(after.platform.preferred_mode, "evdev");
    }

}
