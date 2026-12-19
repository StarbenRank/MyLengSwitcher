//! H11 / X1: активное окно на Wayland.
//!
//! Поток-наблюдатель держит постоянное wayland-соединение и по событиям
//! compositor'а обновляет кэш активного окна;
//! [`crate::window::capture_active_window_context`] читает кэш — guard'ы
//! терминалов/редакторов (`infer_field_kind`), `exceptions.apps` и
//! `app_profiles` работают на Wayland. Смерть соединения (завершение
//! сессии) тихо останавливает поток.
//!
//! Два бэкенда, выбор по объявленным globals:
//! * `zwlr_foreign_toplevel_management_v1` — wlroots-семейство (sway,
//!   Hyprland…);
//! * `org_kde_plasma_window_management` — KWin: zwlr-протокол KWin не
//!   реализует (KWin 6.8.4 глобаль не объявляет), зато отдаёт
//!   plasma-window-management — тот же протокол, которым пользуется панель
//!   Plasma.
//!
//! Ни одного поддержанного протокола — [`WindowIdentityStatus::NoProtocol`]:
//! статус поднимается в `capabilities` (daemon status / doctor / GUI), guard'ы
//! полей считаются выключенными. Раньше это писалось только в debug-лог.
//!
//! Пер-объектное состояние тoplevel'ов ведётся по `ObjectId` — рекомендованный
//! паттерн wayland-client 0.31 для server-created объектов (udata им не
//! привязать).
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tracing::{debug, info, warn};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window::OrgKdePlasmaWindow;
use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::OrgKdePlasmaWindowManagement;
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1;
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::ZwlrForeignToplevelManagerV1;

use crate::capabilities::{detect_session_type, SessionType};

const ZWLR_MANAGER_INTERFACE: &str = "zwlr_foreign_toplevel_manager_v1";
/// Версия интерфейса `ZwlrForeignToplevelManagerV1` из wayland-protocols-wlr.
const ZWLR_MAX_VERSION: u32 = 3;

const KDE_MANAGER_INTERFACE: &str = "org_kde_plasma_window_management";
/// Описание глобали: «This global must be bound with a version at least 17».
const KDE_MIN_VERSION: u32 = 17;
/// Версия интерфейса в wayland-protocols-plasma 0.3 (bind идёт на
/// min(версия compositor'а, это значение); KWin 6.8 отдаёт v21).
const KDE_MAX_VERSION: u32 = 18;

/// Значение `State::Activated` провода wlr-foreign-toplevel (XML enum state;
/// maximized=0, minimized=1, activated=2, fullscreen=3). Сырые u32 из
/// wl_array: сгенерированный тип State в 0.31 не даёт удобного сравнения с
/// чанками массива.
const WLR_STATE_ACTIVATED: u32 = 2;

/// Бит `active` enum'а `state` протокола plasma-window-management
/// (XML: `<entry name="active" value="0x1"/>`).
const KDE_STATE_ACTIVE: u32 = 0x1;

/// Период watchdog-пробуждения watcher'а (D19): stop-флаг обязан
/// перепроверяться не реже ~500 мс, даже если compositor молчит.
const WATCHER_WAKE_INTERVAL: Duration = Duration::from_millis(400);

/// Бэкенд watcher'а — какой протокол compositor'а отдаёт активное окно.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowIdentityBackend {
    /// `zwlr_foreign_toplevel_manager_v1` (wlroots).
    Zwlr,
    /// `org_kde_plasma_window_management` (KWin).
    Kde,
}

impl WindowIdentityBackend {
    pub fn interface(self) -> &'static str {
        match self {
            Self::Zwlr => ZWLR_MANAGER_INTERFACE,
            Self::Kde => KDE_MANAGER_INTERFACE,
        }
    }
}

/// Доступность identity активного окна (X1: раньше отсутствие протокола на
/// Wayland было видно только в debug-логе, а guard'ы полей молча не работали).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowIdentityStatus {
    /// Watcher этого процесса жив и отслеживает активное окно.
    Tracking(WindowIdentityBackend),
    /// Compositor поддерживает протокол, но watcher в этом процессе не
    /// запущен (CLI doctor, GUI-процесс): работающий демон отслеживает сам.
    Supported(WindowIdentityBackend),
    /// Wayland-сессия, но compositor не объявляет ни одного поддержанного
    /// протокола — guard'ы полей выключены.
    NoProtocol,
    /// Протокол объявлен, но соединение/bind завершились ошибкой
    /// (протокольная ошибка, завершение сессии) — guard'ы полей выключены.
    BindFailed,
    /// Не Wayland-сессия — статус неприменим (X11-путь identity свой).
    NotApplicable,
}

impl WindowIdentityStatus {
    /// Рабочая ли identity окна (guard'ы полей могут срабатывать).
    pub fn is_available(self) -> bool {
        matches!(self, Self::Tracking(_) | Self::Supported(_))
    }
}

/// Идентичность активного окна: `app_id` — класс приложения (desktop-file id
/// для native-окон, WM_CLASS для XWayland; для XWayland-окон без app_id —
/// X11 resource name) — тот же смысл, что window_class в X11-пути. `title` —
/// заголовок; в классификацию полей не подаётся, только diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaylandActiveWindow {
    pub app_id: String,
    pub title: String,
}

#[derive(Default, Clone)]
struct ToplevelEntry {
    app_id: String,
    /// X11 resource name — только у XWayland-окон (protocol ≥ 16).
    resource_name: String,
    title: String,
    activated: bool,
    /// Штамп последнего активирования (монотонный счётчик watcher'а; 0 —
    /// окно не активно). Решает, какое из на миг одновременно активных
    /// окон публикуется — см. [`activated_window`].
    activated_at: u64,
    /// Коммит целостного состояния приходил после последнего изменения
    /// (`done` у zwlr, `initial_state` у KDE) — состояние целостно.
    complete: bool,
    closed: bool,
}

impl ToplevelEntry {
    /// Идентификатор приложения: app_id, а для XWayland-окон без него —
    /// resource name.
    fn app_identity(&self) -> &str {
        if self.app_id.is_empty() {
            self.resource_name.as_str()
        } else {
            self.app_id.as_str()
        }
    }
}

/// Кэш активного окна, общий между watcher-потоком и запросами.
static WAYLAND_ACTIVE: OnceLock<Mutex<Option<WaylandActiveWindow>>> = OnceLock::new();

/// Статус, выставленный watcher'ом этого процесса.
static WATCHER_STATUS: OnceLock<Mutex<Option<WindowIdentityStatus>>> = OnceLock::new();

/// Кэш probes реестра для процессов без watcher'а (CLI doctor, GUI): состав
/// глобалей за жизнь процесса не меняется. Провальный probe (BindFailed) не
/// кэшируется — следующий вызов повторяет соединение.
static REGISTRY_PROBE: OnceLock<Mutex<Option<WindowIdentityStatus>>> = OnceLock::new();

fn shared_cache() -> &'static Mutex<Option<WaylandActiveWindow>> {
    WAYLAND_ACTIVE.get_or_init(|| Mutex::new(None))
}

fn watcher_status() -> &'static Mutex<Option<WindowIdentityStatus>> {
    WATCHER_STATUS.get_or_init(|| Mutex::new(None))
}

fn set_watcher_status(status: WindowIdentityStatus) {
    if let Ok(mut cell) = watcher_status().lock() {
        *cell = Some(status);
    }
}

fn registry_probe_cache() -> &'static Mutex<Option<WindowIdentityStatus>> {
    REGISTRY_PROBE.get_or_init(|| Mutex::new(None))
}

/// Статус после выхода watcher-потока: поток мёртв — этот процесс окно
/// больше не отслеживает, кэш очищен. `Supported` здесь лгал бы
/// (capabilities сообщали бы доступность при пустом кэше), поэтому всегда
/// `BindFailed` — и после ошибки dispatch'а, и после штатной остановки.
fn watcher_exit_status(_dispatch_failed: bool) -> WindowIdentityStatus {
    WindowIdentityStatus::BindFailed
}

/// Исход probe'а реестра: ошибка соединения отличается от пустого списка
/// глобалей — иначе транзиентный отказ навсегда кэшировался как NoProtocol.
enum RegistryProbeOutcome {
    Backend(WindowIdentityBackend),
    EmptyGlobals,
    ConnectFailed(String),
}

/// Статус по исходу probe'а и флаг «можно кэшировать»: провальный probe не
/// кэшируется, чтобы следующий вызов мог повторить соединение.
fn probe_status(
    outcome: &RegistryProbeOutcome,
    is_wayland: bool,
) -> (WindowIdentityStatus, bool) {
    match outcome {
        RegistryProbeOutcome::Backend(backend) => {
            (WindowIdentityStatus::Supported(*backend), true)
        }
        RegistryProbeOutcome::EmptyGlobals if is_wayland => {
            (WindowIdentityStatus::NoProtocol, true)
        }
        RegistryProbeOutcome::EmptyGlobals => (WindowIdentityStatus::NotApplicable, true),
        RegistryProbeOutcome::ConnectFailed(_) if is_wayland => {
            (WindowIdentityStatus::BindFailed, false)
        }
        RegistryProbeOutcome::ConnectFailed(_) => (WindowIdentityStatus::NotApplicable, true),
    }
}

/// Последнее известное активное окно (кэш watcher'а). `None` — watcher не
/// запущен, compositor ещё не прислал состояние или активного окна нет.
pub fn wayland_active_window() -> Option<WaylandActiveWindow> {
    shared_cache().lock().ok()?.clone()
}

/// Доступность identity активного окна. В процессе с watcher'ом (демон)
/// отвечает его живой статус; в остальных (CLI, GUI) — кэшированный probe
/// реестра: compositor поддерживает протокол или нет.
pub fn window_identity_status() -> WindowIdentityStatus {
    if let Ok(cell) = watcher_status().lock() {
        if let Some(status) = *cell {
            return status;
        }
    }
    if let Ok(cell) = registry_probe_cache().lock() {
        if let Some(status) = *cell {
            return status;
        }
    }
    if detect_session_type() != SessionType::Wayland {
        let status = WindowIdentityStatus::NotApplicable;
        if let Ok(mut cell) = registry_probe_cache().lock() {
            *cell = Some(status);
        }
        return status;
    }
    let outcome = probe_registry();
    if let RegistryProbeOutcome::ConnectFailed(error) = &outcome {
        warn!(
            "active window identity probe failed: {error} (field guards are OFF; will retry on next probe)"
        );
    }
    let (status, cacheable) = probe_status(&outcome, true);
    if cacheable {
        if let Ok(mut cell) = registry_probe_cache().lock() {
            *cell = Some(status);
        }
    }
    status
}

/// Чистый редьюсер состояния тoplevel'ов в активное окно (для юнит-тестов).
/// Кандидаты — активные тoplevel'ы с целостным состоянием; публикуется
/// ПОСЛЕДНЕЕ активированное. На миг активными бывают два окна сразу
/// (compositor присылает изменение состояния по одному событию:
/// активирование нового может прийти раньше деактивации прежнего), и
/// «первый попавшийся» из HashMap в этом окне отдал бы guard'ам полей
/// прежнее окно. Окно без идентификатора приложения (бывает при
/// burst-создании до app_id-события) активным окном не считается.
fn activated_window(entries: &[ToplevelEntry]) -> Option<WaylandActiveWindow> {
    entries
        .iter()
        // D21: окна без identity отбрасываются ДО max_by_key — иначе самое
        // свежее ещё не размеченное окно перекрывало бы ранее активное
        // идентифицированное и возвращалось None.
        .filter(|entry| {
            entry.activated && entry.complete && !entry.closed && !entry.app_identity().is_empty()
        })
        .max_by_key(|entry| entry.activated_at)
        .map(|entry| WaylandActiveWindow {
            app_id: entry.app_identity().to_string(),
            title: entry.title.clone(),
        })
}

/// Штамп активирования: монотонный счётчик watcher'а.
fn next_activation(counter: &mut u64) -> u64 {
    *counter = counter.saturating_add(1);
    *counter
}

/// Применить событие активации к записи тoplevel'а.
/// D18: `activated_at` штампуется только на переходе inactive->active;
/// повторное событие состояния у уже активного окна штамп не обновляет,
/// иначе оно перебивало бы только что активированное окно в
/// [`activated_window`].
fn apply_activation_state(entry: &mut ToplevelEntry, activated: bool, counter: &mut u64) {
    let was_activated = entry.activated;
    entry.activated = activated;
    if !activated {
        entry.activated_at = 0;
    } else if !was_activated {
        entry.activated_at = next_activation(counter);
    }
}

/// Запустить поток-наблюдатель. `false` — wayland-сессии нет, соединение не
/// удалось или compositor не поддерживает ни один протокол: guard'ы остаются
/// X11-поведением, причина — в [`window_identity_status`].
pub fn spawn_wayland_window_watcher(stop: Arc<AtomicBool>) -> bool {
    let session = match connect_session() {
        Ok(session) => session,
        Err(error) => {
            // Причина обязана быть видна на warn-уровне: устаревший
            // WAYLAND_SOCKET и отказ соединения иначе выглядели бы как
            // безмолвный BindFailed в статусе.
            if detect_session_type() == SessionType::Wayland {
                warn!(
                    "active window identity unavailable: wayland connection failed: {error} (field guards are OFF)"
                );
                set_watcher_status(WindowIdentityStatus::BindFailed);
            } else {
                debug!("wayland window watcher not started: not a wayland session: {error}");
                set_watcher_status(WindowIdentityStatus::NotApplicable);
            }
            return false;
        }
    };

    let WatcherSession {
        connection,
        mut event_queue,
        registry,
        mut state,
    } = session;

    let Some(backend) = choose_backend(&state) else {
        warn!(
            "active window identity unavailable: compositor advertises neither {ZWLR_MANAGER_INTERFACE} nor {KDE_MANAGER_INTERFACE} (field guards are OFF)"
        );
        set_watcher_status(WindowIdentityStatus::NoProtocol);
        return false;
    };

    // Proxy менеджера держится в state: события приходят только живым proxy.
    match backend {
        WindowIdentityBackend::Zwlr => {
            let (name, version) = state.zwlr_global.expect("zwlr global recorded");
            let manager: ZwlrForeignToplevelManagerV1 =
                registry.bind(name, version.min(ZWLR_MAX_VERSION), &event_queue.handle(), ());
            state.manager = Some(ManagerProxy::Zwlr(manager));
        }
        WindowIdentityBackend::Kde => {
            let (name, version) = state.kde_global.expect("kde global recorded");
            let manager: OrgKdePlasmaWindowManagement =
                registry.bind(name, version.min(KDE_MAX_VERSION), &event_queue.handle(), ());
            state.manager = Some(ManagerProxy::Kde(manager));
        }
    }

    // Второй roundtrip: compositor отвечает на bind (первичный список окон);
    // отказ bind'а — протокольная ошибка соединения.
    if let Err(error) = event_queue.roundtrip(&mut state) {
        warn!("active window identity unavailable: {error} (field guards are OFF)");
        set_watcher_status(WindowIdentityStatus::BindFailed);
        return false;
    }

    let spawn_result = std::thread::Builder::new()
        .name("wayland-window-watcher".to_string())
        .spawn(move || {
            // Соединение и registry живут вместе с очередью потока.
            let _connection = connection;
            let _registry = registry;
            info!(
                "wayland window watcher started ({})",
                backend.interface()
            );
            // Tracking ставит сам поток перед циклом dispatch'а: spawner
            // после удачного spawn'а статус не пишет, поэтому мгновенная
            // смерть потока не может быть затёрта устаревшим Tracking.
            set_watcher_status(WindowIdentityStatus::Tracking(backend));
            // D19: у blocking_dispatch нет таймаута, и без событий compositor'а
            // поток не замечал бы stop. Watchdog-поток раз в
            // WATCHER_WAKE_INTERVAL делает дешёвый roundtrip (wl_display.sync):
            // compositor отвечает в сокет, blocking_dispatch возвращается, и
            // цикл перепроверяет stop. Чтение сокета синхронизировано
            // ReadEventsGuard между watcher'ом и watchdog'ом.
            let watchdog_running = Arc::new(AtomicBool::new(true));
            let wake_connection = _connection.clone();
            let wake_running = watchdog_running.clone();
            let wake_stop = stop.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("wayland-window-wake".to_string())
                .spawn(move || {
                    while wake_running.load(Ordering::Relaxed)
                        && !wake_stop.load(Ordering::Relaxed)
                    {
                        std::thread::sleep(WATCHER_WAKE_INTERVAL);
                        if !wake_running.load(Ordering::Relaxed)
                            || wake_stop.load(Ordering::Relaxed)
                        {
                            break;
                        }
                        if wake_connection.roundtrip().is_err() {
                            // Соединение умерло: watcher сам увидит ошибку и выйдет.
                            break;
                        }
                    }
                })
            {
                warn!("failed to spawn wayland window watchdog: {error}");
            }
            // blocking_dispatch ждёт события compositor'а — активный цикл
            // не нужен; выход по stop или смерти соединения.
            let mut dispatch_failed = false;
            while !stop.load(Ordering::Relaxed) {
                if let Err(error) = event_queue.blocking_dispatch(&mut state) {
                    warn!(
                        "wayland window watcher stopped: connection lost: {error} (field guards are OFF)"
                    );
                    dispatch_failed = true;
                    break;
                }
            }
            watchdog_running.store(false, Ordering::Relaxed);
            if let Ok(mut cache) = shared_cache().lock() {
                *cache = None;
            }
            // Watcher этого процесса мёртв: кэш пуст, Supported врал бы.
            set_watcher_status(watcher_exit_status(dispatch_failed));
            debug!("wayland window watcher stopped");
        });
    match spawn_result {
        // Tracking выставит сам поток перед dispatch-циклом (см. выше).
        Ok(_) => true,
        Err(error) => {
            warn!("failed to spawn wayland window watcher: {error}");
            set_watcher_status(WindowIdentityStatus::BindFailed);
            false
        }
    }
}

struct WatcherSession {
    connection: Connection,
    event_queue: EventQueue<WatcherState>,
    registry: wl_registry::WlRegistry,
    state: WatcherState,
}

/// Открывает соединение и собирает список globals (один roundtrip).
/// Ошибка возвращается с причиной (connect / roundtrip) — вызывающие логируют
/// её на warn-уровне, а не глотают.
fn connect_session() -> Result<WatcherSession, String> {
    let connection = Connection::connect_to_env()
        .map_err(|error| format!("connect_to_env: {error}"))?;
    let mut event_queue = connection.new_event_queue();
    let qh = event_queue.handle();
    let registry = connection.display().get_registry(&qh, ());
    let mut state = WatcherState::default();
    event_queue
        .roundtrip(&mut state)
        .map_err(|error| format!("registry roundtrip: {error}"))?;
    Ok(WatcherSession {
        connection,
        event_queue,
        registry,
        state,
    })
}

/// Probe для процессов без watcher'а: какой протокол отдаёт compositor.
fn probe_registry() -> RegistryProbeOutcome {
    match connect_session() {
        Ok(session) => match choose_backend(&session.state) {
            Some(backend) => RegistryProbeOutcome::Backend(backend),
            None => RegistryProbeOutcome::EmptyGlobals,
        },
        Err(error) => RegistryProbeOutcome::ConnectFailed(error),
    }
}

/// Чистый выбор бэкенда по объявленным globals: zwlr приоритетнее (стандарт),
/// иначе plasma-window-management не ниже требуемой протоколом версии.
fn choose_backend(state: &WatcherState) -> Option<WindowIdentityBackend> {
    if state.zwlr_global.is_some() {
        return Some(WindowIdentityBackend::Zwlr);
    }
    state
        .kde_global
        .filter(|(_, version)| *version >= KDE_MIN_VERSION)
        .map(|_| WindowIdentityBackend::Kde)
}

/// Proxy менеджера живёт в state (у destroyed client-side объекта события
/// отбрасываются), поэтому поля только держат объект, чтения не требуют.
#[allow(dead_code)]
enum ManagerProxy {
    Zwlr(ZwlrForeignToplevelManagerV1),
    Kde(OrgKdePlasmaWindowManagement),
}

#[derive(Default)]
struct WatcherState {
    /// Объявленные globals: (name, version).
    zwlr_global: Option<(u32, u32)>,
    kde_global: Option<(u32, u32)>,
    manager: Option<ManagerProxy>,
    /// state-записи тoplevel'ов по ObjectId.
    toplevels: HashMap<ObjectId, ToplevelEntry>,
    /// Счётчик активирований — источник штампов `activated_at`.
    activation_counter: u64,
}

impl WatcherState {
    fn commit_active_window(&self) {
        let entries: Vec<ToplevelEntry> = self.toplevels.values().cloned().collect();
        let activated = activated_window(&entries);
        if let Ok(mut cache) = shared_cache().lock() {
            if *cache != activated {
                // Только идентификатор приложения: заголовки окон в лог не пишем.
                debug!(app_id = ?activated.as_ref().map(|window| window.app_id.as_str()), "active window changed");
                *cache = activated;
            }
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for WatcherState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                ZWLR_MANAGER_INTERFACE => state.zwlr_global = Some((name, version)),
                KDE_MANAGER_INTERFACE => state.kde_global = Some((name, version)),
                _ => {}
            }
        }
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for WatcherState {
    fn event(
        state: &mut Self,
        manager: &ZwlrForeignToplevelManagerV1,
        event: <ZwlrForeignToplevelManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_manager_v1::Event as ManagerEvent;
        match event {
            // Server-created хэндл приходит уже созданным; udata ему не
            // привязать — состояние ведём по ObjectId.
            ManagerEvent::Toplevel { toplevel } => {
                state.toplevels.insert(toplevel.id(), ToplevelEntry::default());
            }
            ManagerEvent::Finished => {
                // Композитор закончил поддержку протокола — кэш пустеет.
                let _ = manager;
                state.toplevels.clear();
                state.commit_active_window();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for WatcherState {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: <ZwlrForeignToplevelHandleV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::Event as HandleEvent;
        // Поля state заимствуются раздельно: запись тoplevel'а и счётчик
        // активирований не пересекаются.
        let WatcherState {
            toplevels,
            activation_counter,
            ..
        } = state;
        let Some(entry) = toplevels.get_mut(&handle.id()) else {
            return;
        };
        match event {
            HandleEvent::AppId { app_id } => entry.app_id = app_id,
            HandleEvent::Title { title } => entry.title = title,
            HandleEvent::State { state: states } => {
                // wl_array: u32-чанки little-endian.
                let words: Vec<u32> = states
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|chunk| u32::from_le_bytes(*chunk))
                    .collect();
                let activated = words.contains(&WLR_STATE_ACTIVATED);
                apply_activation_state(entry, activated, activation_counter);
            }
            HandleEvent::Done => entry.complete = true,
            HandleEvent::Closed => {
                entry.closed = true;
                toplevels.remove(&handle.id());
            }
            _ => {}
        }
        state.commit_active_window();
    }
}

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for WatcherState {
    fn event(
        state: &mut Self,
        manager: &OrgKdePlasmaWindowManagement,
        event: <OrgKdePlasmaWindowManagement as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window_management::Event as ManagerEvent;
        // KWin анонсирует окна (uuid) — хэндл под каждый создаётся запросом.
        // Подписка read-only: requests, меняющие состояние окна, не шлём.
        let window = match event {
            ManagerEvent::WindowWithUuid { uuid, .. } => manager.get_window_by_uuid(uuid, qh, ()),
            ManagerEvent::Window { id } => manager.get_window(id, qh, ()),
            _ => return,
        };
        state.toplevels.insert(window.id(), ToplevelEntry::default());
    }
}

impl Dispatch<OrgKdePlasmaWindow, ()> for WatcherState {
    fn event(
        state: &mut Self,
        window: &OrgKdePlasmaWindow,
        event: <OrgKdePlasmaWindow as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols_plasma::plasma_window_management::client::org_kde_plasma_window::Event as WindowEvent;
        // Поля state заимствуются раздельно: запись тoplevel'а и счётчик
        // активирований не пересекаются.
        let WatcherState {
            toplevels,
            activation_counter,
            ..
        } = state;
        let Some(entry) = toplevels.get_mut(&window.id()) else {
            return;
        };
        match event {
            WindowEvent::AppIdChanged { app_id } => entry.app_id = app_id,
            WindowEvent::ResourceNameChanged { resource_name } => {
                entry.resource_name = resource_name
            }
            WindowEvent::TitleChanged { title } => entry.title = title,
            // Полный bitfield состояния окна (не дельта).
            WindowEvent::StateChanged { flags } => {
                let activated = flags & KDE_STATE_ACTIVE != 0;
                apply_activation_state(entry, activated, activation_counter);
            }
            // Все начальные свойства присланы — состояние целостно.
            WindowEvent::InitialState => entry.complete = true,
            WindowEvent::Unmapped => {
                entry.closed = true;
                toplevels.remove(&window.id());
            }
            _ => {}
        }
        state.commit_active_window();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        activated_window, apply_activation_state, choose_backend, next_activation, probe_status,
        watcher_exit_status, RegistryProbeOutcome, ToplevelEntry, WatcherState,
        WindowIdentityBackend, WindowIdentityStatus,
    };

    fn entry(app_id: &str, title: &str, activated: bool, complete: bool) -> ToplevelEntry {
        ToplevelEntry {
            app_id: app_id.to_string(),
            resource_name: String::new(),
            title: title.to_string(),
            activated,
            activated_at: u64::from(activated),
            complete,
            closed: false,
        }
    }

    fn state_with(zwlr: Option<u32>, kde: Option<u32>) -> WatcherState {
        WatcherState {
            zwlr_global: zwlr.map(|version| (1, version)),
            kde_global: kde.map(|version| (2, version)),
            ..WatcherState::default()
        }
    }

    #[test]
    fn activated_toplevel_becomes_active_window() {
        let entries = vec![
            entry("org.kde.kate", "kate — file", false, true),
            entry("org.kde.konsole", "konsole", true, true),
        ];
        let window = activated_window(&entries).expect("activated window must be found");
        assert_eq!(window.app_id, "org.kde.konsole");
        assert_eq!(window.title, "konsole");
    }

    #[test]
    fn no_activated_toplevel_means_no_window() {
        let entries = vec![entry("org.kde.kate", "kate", false, true)];
        assert!(activated_window(&entries).is_none());
        assert!(activated_window(&[]).is_none());
    }

    #[test]
    fn incomplete_state_is_not_published() {
        // Новосозданный тoplevel: app_id/title/state ещё не все дошли
        // (коммита не приходил) — публикация держится до коммита.
        let entries = vec![ToplevelEntry {
            app_id: "pending".to_string(),
            resource_name: String::new(),
            title: String::new(),
            activated: true,
            activated_at: 1,
            complete: false,
            closed: false,
        }];
        assert!(activated_window(&entries).is_none());
    }

    #[test]
    fn newest_activation_wins_when_two_windows_are_momentarily_active() {
        // Активирование нового окна пришло раньше деактивации прежнего:
        // публикуется самое свежее активирование независимо от порядка
        // записей в HashMap — не случайное из двух.
        let mut old = entry("org.kde.konsole", "konsole", true, true);
        old.activated_at = 7;
        let mut new = entry("org.kde.kate", "kate", true, true);
        new.activated_at = 8;
        for entries in [
            vec![old.clone(), new.clone()],
            vec![new.clone(), old.clone()],
        ] {
            let window =
                activated_window(&entries).expect("one of the active windows must be published");
            assert_eq!(window.app_id, "org.kde.kate");
        }

        // Прежнее окно деактивировано — остаётся только новое.
        old.activated = false;
        old.activated_at = 0;
        let window = activated_window(&[old, new]).expect("the new window stays active");
        assert_eq!(window.app_id, "org.kde.kate");

        // Счётчик активирований монотонный.
        let mut counter = 0u64;
        assert_eq!(next_activation(&mut counter), 1);
        assert_eq!(next_activation(&mut counter), 2);
    }

    #[test]
    fn empty_app_id_is_not_published() {
        // Burst-создание до app_id-события.
        let entries = vec![entry("", "", true, true)];
        assert!(activated_window(&entries).is_none());
    }

    #[test]
    fn activation_fallback_when_identity_empty() {
        // D21: самое свежее окно ещё без app_id/resource_name — вместо None
        // публикуется ранее активное идентифицированное окно.
        let mut identified = entry("org.kde.konsole", "konsole", true, true);
        identified.activated_at = 3;
        let mut unidentified = entry("", "", true, true);
        unidentified.activated_at = 9;
        for entries in [
            vec![identified.clone(), unidentified.clone()],
            vec![unidentified, identified],
        ] {
            let window = activated_window(&entries)
                .expect("identified active window must be published");
            assert_eq!(window.app_id, "org.kde.konsole");
        }
    }

    #[test]
    fn activation_stamp_only_on_transition() {
        // D18: повторное событие activated=true у уже активного окна не
        // перештамповывает activated_at.
        let mut counter = 0u64;
        let mut first = entry("org.kde.kate", "kate", false, true);
        let mut second = entry("org.kde.konsole", "konsole", false, true);

        apply_activation_state(&mut first, true, &mut counter);
        let first_stamp = first.activated_at;
        assert!(first_stamp > 0);
        // Несвязанное событие состояния у всё ещё активного первого окна.
        apply_activation_state(&mut first, true, &mut counter);
        assert_eq!(first.activated_at, first_stamp);

        // Второе окно активируется позже — его штамп старше первого.
        apply_activation_state(&mut second, true, &mut counter);
        assert!(first.activated_at < second.activated_at);
        let entries = vec![first.clone(), second.clone()];
        assert_eq!(
            activated_window(&entries).expect("second is active").app_id,
            "org.kde.konsole"
        );

        // Старое окно снова получает activated=true, но штамп не меняется:
        // новое окно остаётся выбором.
        apply_activation_state(&mut first, true, &mut counter);
        assert_eq!(first.activated_at, first_stamp);
        assert!(first.activated_at < second.activated_at);
        let entries = vec![first.clone(), second.clone()];
        assert_eq!(
            activated_window(&entries).expect("second stays active").app_id,
            "org.kde.konsole"
        );

        // Деактивация обнуляет штамп, следующая активация штампует заново.
        apply_activation_state(&mut first, false, &mut counter);
        assert_eq!(first.activated_at, 0);
        apply_activation_state(&mut first, true, &mut counter);
        assert!(first.activated_at > second.activated_at);
    }

    #[test]
    fn xwayland_window_without_app_id_falls_back_to_resource_name() {
        let mut entries = vec![entry("", "xterm", true, true)];
        entries[0].resource_name = "xterm".to_string();
        let window = activated_window(&entries).expect("resource name identifies the window");
        assert_eq!(window.app_id, "xterm");
    }

    #[test]
    fn choose_backend_matrix() {
        // zwlr имеет приоритет над kde при наличии обоих.
        assert_eq!(
            choose_backend(&state_with(Some(3), Some(21))),
            Some(WindowIdentityBackend::Zwlr)
        );
        // KDE требует минимальную версию протокола.
        assert_eq!(
            choose_backend(&state_with(None, Some(21))),
            Some(WindowIdentityBackend::Kde)
        );
        assert_eq!(
            choose_backend(&state_with(None, Some(17))),
            Some(WindowIdentityBackend::Kde)
        );
        // Старый KWin: версия ниже требуемой протоколом — bind не делаем.
        assert_eq!(choose_backend(&state_with(None, Some(16))), None);
        // Без протоколов backend отсутствует.
        assert_eq!(choose_backend(&WatcherState::default()), None);
    }

    #[test]
    fn availability_follows_status_kind() {
        assert!(WindowIdentityStatus::Tracking(WindowIdentityBackend::Kde).is_available());
        assert!(WindowIdentityStatus::Supported(WindowIdentityBackend::Zwlr).is_available());
        assert!(!WindowIdentityStatus::NoProtocol.is_available());
        assert!(!WindowIdentityStatus::BindFailed.is_available());
    }

    #[test]
    fn watcher_exit_is_bind_failed_not_supported() {
        // Мёртвый watcher не должен сообщать доступность: кэш пуст,
        // guard'ы обязаны видеть unavailable, а не Supported/Tracking.
        for dispatch_failed in [true, false] {
            let status = watcher_exit_status(dispatch_failed);
            assert_eq!(status, WindowIdentityStatus::BindFailed);
            assert!(!status.is_available());
        }
    }

    #[test]
    fn probe_connect_failure_is_bind_failed_and_not_cached() {
        let outcome = RegistryProbeOutcome::ConnectFailed("connect_to_env: refused".to_string());
        let (status, cacheable) = probe_status(&outcome, true);
        assert_eq!(status, WindowIdentityStatus::BindFailed);
        assert!(!cacheable, "failed probe must be retried by a later call");
    }

    #[test]
    fn probe_empty_globals_is_no_protocol_and_cached() {
        let (status, cacheable) = probe_status(&RegistryProbeOutcome::EmptyGlobals, true);
        assert_eq!(status, WindowIdentityStatus::NoProtocol);
        assert!(cacheable);
        // Вне Wayland-сессии пустой список неприменим, а не NoProtocol.
        let (status, cacheable) = probe_status(&RegistryProbeOutcome::EmptyGlobals, false);
        assert_eq!(status, WindowIdentityStatus::NotApplicable);
        assert!(cacheable);
    }

    #[test]
    fn probe_backend_is_supported_and_cached() {
        let (status, cacheable) = probe_status(
            &RegistryProbeOutcome::Backend(WindowIdentityBackend::Kde),
            true,
        );
        assert_eq!(
            status,
            WindowIdentityStatus::Supported(WindowIdentityBackend::Kde)
        );
        assert!(cacheable);
    }
}
