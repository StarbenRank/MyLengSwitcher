//! Wave A3: метаданные primary selection без чтения содержимого.
//!
//! Демон слушает события `ext-data-control-v1` (KWin Wayland) только для
//! того, чтобы знать, есть ли сейчас primary selection. Содержимое
//! (`ext_data_control_offer_v1.receive`) не запрашивается никогда: офферы
//! сразу уничтожаются, MIME-типы не разбираются, истории нет. Текст
//! primary читается существующим `wl-paste --primary` только по явному
//! DoubleShift.
//!
//! При недоступности протокола/соединения watcher возвращает `false` —
//! демон остаётся на прежнем gesture-гейте свежести выделения. Потеря
//! соединения после успешного старта переподключается с ограниченным
//! backoff'ом, не роняя бэкенд ввода.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_registry;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
    self, ExtDataControlDeviceV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::{
    self, ExtDataControlOfferV1,
};

use crate::capabilities::{detect_session_type, SessionType};

const MANAGER_INTERFACE: &str = "ext_data_control_manager_v1";
const MANAGER_MAX_VERSION: u32 = 1;
const SEAT_MAX_VERSION: u32 = 1;

/// Период пробуждения watcher'а: stop-флаг проверяется не реже ~400 мс,
/// даже если compositor молчит (паттерн `wayland_window.rs`).
const WATCHER_WAKE_INTERVAL: Duration = Duration::from_millis(400);

/// Ограниченный backoff переподключения (чистый график тестируется).
const RETRY_MIN_INTERVAL: Duration = Duration::from_millis(250);
const RETRY_MAX_INTERVAL: Duration = Duration::from_secs(5);
const RETRY_STEP: Duration = Duration::from_millis(50);

/// Диагностический статус watcher'а primary selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimaryWatchStatus {
    /// Watcher жив и отслеживает события primary selection.
    Tracking,
    /// Wayland-сессия, но compositor не объявляет ext_data_control_manager_v1.
    NoProtocol,
    /// Соединение/bind/dispatch завершились ошибкой.
    BindFailed,
    /// Не Wayland-сессия — watcher неприменим.
    NotApplicable,
    /// Watcher остановлен (stop-флаг).
    Stopped,
}

type PresenceCallback = Arc<dyn Fn(Option<bool>, bool) + Send + Sync>;

static PRIMARY_WATCH_STATUS: OnceLock<Mutex<PrimaryWatchStatus>> = OnceLock::new();

fn status_cell() -> &'static Mutex<PrimaryWatchStatus> {
    PRIMARY_WATCH_STATUS.get_or_init(|| Mutex::new(PrimaryWatchStatus::NotApplicable))
}

fn set_status(status: PrimaryWatchStatus) {
    if let Ok(mut cell) = status_cell().lock() {
        *cell = status;
    }
}

/// Текущий статус watcher'а primary selection (для диагностики/документации).
pub fn primary_watch_status() -> PrimaryWatchStatus {
    status_cell()
        .lock()
        .map(|cell| *cell)
        .unwrap_or(PrimaryWatchStatus::NotApplicable)
}

/// Чистая машина присутствия primary selection. Каждое событие
/// `primary_selection(Some(offer))` — это новое выделение (новый offer),
/// поэтому `true` отдаётся всегда: даже если предыдущее состояние уже было
/// `true` (без raw BTN_LEFT / в чужом приложении), демон обязан сбросить
/// устаревший токен. Дедуплицируются только подряд идущие `false`.
/// Первое событие обязательно отдаётся (в т.ч. `false`), чтобы демон узнал,
/// что watcher активен, и перестал пользоваться fallback-гейтом жеста.
#[derive(Debug, Default)]
struct PrimaryWatchMachine {
    known: Option<bool>,
}

impl PrimaryWatchMachine {
    fn new() -> Self {
        Self::default()
    }

    /// Возвращает `Some((present, initial))`: `initial=true` — первое
    /// событие (re)connect-сессии (state sync, не новое выделение).
    fn observe(&mut self, present: bool) -> Option<(bool, bool)> {
        let initial = self.known.is_none();
        if present {
            self.known = Some(true);
            return Some((true, initial));
        }
        if self.known == Some(false) {
            return None;
        }
        self.known = Some(false);
        Some((false, initial))
    }

    #[cfg(test)]
    fn reset(&mut self) {
        self.known = None;
    }
}

/// Чистый backoff переподключения watcher'а.
#[derive(Debug)]
struct PrimaryWatchBackoff {
    next: Duration,
}

impl PrimaryWatchBackoff {
    fn new() -> Self {
        Self {
            next: RETRY_MIN_INTERVAL,
        }
    }

    fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(RETRY_MAX_INTERVAL);
        delay
    }

    fn reset(&mut self) {
        self.next = RETRY_MIN_INTERVAL;
    }
}

/// Ошибка установки/переустановки соединения watcher'а (для классификации
/// статуса и лога без утечки содержимого).
enum PrimarySessionError {
    Connect(String),
    Roundtrip(String),
    NoProtocol,
    MissingSeat,
    FinishedDuringSetup,
}

impl std::fmt::Display for PrimarySessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(error) => write!(f, "connect_to_env: {error}"),
            Self::Roundtrip(error) => write!(f, "registry roundtrip: {error}"),
            Self::NoProtocol => write!(f, "compositor does not advertise {MANAGER_INTERFACE}"),
            Self::MissingSeat => write!(f, "compositor did not advertise wl_seat"),
            Self::FinishedDuringSetup => write!(f, "data control finished during setup"),
        }
    }
}

struct PrimaryState {
    seat_global: Option<(u32, u32)>,
    manager_global: Option<(u32, u32)>,
    machine: PrimaryWatchMachine,
    callback: PresenceCallback,
    pending_offers: HashMap<ObjectId, ExtDataControlOfferV1>,
    finished: bool,
}

impl PrimaryState {
    fn new(callback: PresenceCallback) -> Self {
        Self {
            seat_global: None,
            manager_global: None,
            machine: PrimaryWatchMachine::new(),
            callback,
            pending_offers: HashMap::new(),
            finished: false,
        }
    }

    fn discard_offer(&mut self, offer: ExtDataControlOfferV1) {
        self.pending_offers.remove(&offer.id());
        offer.destroy();
    }

    fn notify(&mut self, present: bool) {
        if let Some((change, initial)) = self.machine.observe(present) {
            (self.callback)(Some(change), initial);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for PrimaryState {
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
                MANAGER_INTERFACE => state.manager_global = Some((name, version)),
                "wl_seat" => state.seat_global = Some((name, version)),
                _ => {}
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for PrimaryState {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: <WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlManagerV1, ()> for PrimaryState {
    fn event(
        _: &mut Self,
        _: &ExtDataControlManagerV1,
        _: <ExtDataControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtDataControlOfferV1, ()> for PrimaryState {
    fn event(
        _: &mut Self,
        _: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Намеренно не разбираем MIME-типы и никогда не зовём `receive`:
        // watcher'у нужен только сам факт primary_selection.
        if let ext_data_control_offer_v1::Event::Offer { .. } = event {}
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for PrimaryState {
    // wayland-client 0.31 требует специализации event_created_child для
    // server-created объектов из событий (opcode 0 — data_offer). Без неё
    // первое же событие data_offer паникует "Missing event_created_child
    // specialization for event opcode 0 of ext_data_control_device_v1"
    // (не-unwinding panic в C-диспетчере -> SIGABRT всего процесса).
    event_created_child!(PrimaryState, ExtDataControlDeviceV1, [
        0 => (ExtDataControlOfferV1, ()),
    ]);

    fn event(
        state: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                // Server-created оффер: держим proxy до события
                // selection/primary_selection, чтобы не уничтожить объект
                // до ссылки на него; содержимое не запрашиваем.
                state.pending_offers.insert(id.id(), id);
            }
            ext_data_control_device_v1::Event::Selection { id: Some(offer) } => {
                // Обычный CLIPBOARD не отслеживаем; оффер сразу уничтожаем.
                state.discard_offer(offer);
            }
            ext_data_control_device_v1::Event::Selection { id: None } => {}
            ext_data_control_device_v1::Event::PrimarySelection { id } => {
                let present = id.is_some();
                if let Some(offer) = id {
                    state.discard_offer(offer);
                }
                state.notify(present);
            }
            ext_data_control_device_v1::Event::Finished => {
                state.finished = true;
            }
            _ => {}
        }
    }
}

struct PrimarySession {
    connection: Connection,
    event_queue: EventQueue<PrimaryState>,
    state: PrimaryState,
    _registry: wl_registry::WlRegistry,
    _seat: WlSeat,
    _manager: ExtDataControlManagerV1,
    _device: ExtDataControlDeviceV1,
}

fn connect_primary_session(callback: PresenceCallback) -> Result<PrimarySession, PrimarySessionError> {
    let connection = Connection::connect_to_env().map_err(|error| {
        PrimarySessionError::Connect(error.to_string())
    })?;
    let mut event_queue = connection.new_event_queue();
    let qh = event_queue.handle();
    let registry = connection.display().get_registry(&qh, ());
    let mut state = PrimaryState::new(callback);

    event_queue.roundtrip(&mut state).map_err(|error| {
        PrimarySessionError::Roundtrip(error.to_string())
    })?;

    let (manager_name, manager_version) = state
        .manager_global
        .ok_or(PrimarySessionError::NoProtocol)?;
    let (seat_name, seat_version) = state
        .seat_global
        .ok_or(PrimarySessionError::MissingSeat)?;

    let seat: WlSeat = registry.bind(
        seat_name,
        seat_version.min(SEAT_MAX_VERSION),
        &qh,
        (),
    );
    let manager: ExtDataControlManagerV1 = registry.bind(
        manager_name,
        manager_version.min(MANAGER_MAX_VERSION),
        &qh,
        (),
    );
    let device: ExtDataControlDeviceV1 = manager.get_data_device(&seat, &qh, ());

    // Второй roundtrip: bind + первичное событие primary_selection (спека:
    // первый primary_selection приходит при bind устройства, если
    // compositor поддерживает primary selection).
    event_queue.roundtrip(&mut state).map_err(|error| {
        PrimarySessionError::Roundtrip(error.to_string())
    })?;
    if state.finished {
        return Err(PrimarySessionError::FinishedDuringSetup);
    }

    Ok(PrimarySession {
        connection,
        event_queue,
        state,
        _registry: registry,
        _seat: seat,
        _manager: manager,
        _device: device,
    })
}

fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(RETRY_STEP));
    }
}

/// Запустить фоновый watcher primary selection. `on_change` получает только
/// метаданные: `Some(present)` (без текста/оффера) или `None` — watcher
/// потерял соединение/недоступен, демон возвращается на gesture-fallback.
/// Соединение устанавливается и переустанавливается внутри потока watcher'а
/// (асинхронно: не блокирует ни старт демона, ни бэкенд-цикл ввода). `false` —
/// Wayland-сессии нет или не удалось запустить поток.
pub fn spawn_wayland_primary_watcher(
    stop: Arc<AtomicBool>,
    on_change: impl Fn(Option<bool>, bool) + Send + Sync + 'static,
) -> bool {
    if detect_session_type() != SessionType::Wayland {
        set_status(PrimaryWatchStatus::NotApplicable);
        debug!("primary selection watcher not started: not a wayland session");
        return false;
    }
    if stop.load(Ordering::Relaxed) {
        return false;
    }
    let callback: PresenceCallback = Arc::new(on_change);

    match thread::Builder::new()
        .name("wayland-primary-watch".to_string())
        .spawn(move || {
            let mut current: Option<PrimarySession> = None;
            let mut backoff = PrimaryWatchBackoff::new();
            let mut connected_once = false;
            let mut reconnect_failures: u64 = 0;

            while !stop.load(Ordering::Relaxed) {
                if current.is_none() {
                    if connected_once {
                        sleep_interruptible(backoff.next_delay(), &stop);
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    match connect_primary_session(callback.clone()) {
                        Ok(session) => {
                            if connected_once {
                                info!("wayland primary selection watcher reconnected");
                            } else {
                                info!(
                                    "wayland primary selection watcher started (metadata only)"
                                );
                                connected_once = true;
                            }
                            reconnect_failures = 0;
                            set_status(PrimaryWatchStatus::Tracking);
                            backoff.reset();
                            current = Some(session);
                            continue;
                        }
                        Err(error) => {
                            // watcher недоступен/оборвался: снимаем present у
                            // демона -> он возвращается на gesture-гейт.
                            callback(None, false);
                            let status = match error {
                                PrimarySessionError::NoProtocol => {
                                    PrimaryWatchStatus::NoProtocol
                                }
                                _ => PrimaryWatchStatus::BindFailed,
                            };
                            set_status(status);
                            if !connected_once {
                                warn!(
                                    "primary selection watcher unavailable: {error} (falling back to gesture selection gate)"
                                );
                                break;
                            }
                            reconnect_failures = reconnect_failures.saturating_add(1);
                            if reconnect_failures == 1 || reconnect_failures.is_multiple_of(10) {
                                warn!(
                                    "primary selection watcher reconnect failed ({reconnect_failures}): {error}"
                                );
                            }
                            continue;
                        }
                    }
                }

                let session = current.take().expect("current session checked above");
                let PrimarySession {
                    connection,
                    mut event_queue,
                    mut state,
                    _registry,
                    _seat,
                    _manager,
                    _device,
                } = session;

                // D19-паттерн: blocking_dispatch не имеет таймаута; watchdog
                // делает дешёвый roundtrip раз в ~400 мс, чтобы stop
                // проверялся и при молчании compositor'а.
                let watchdog_running = Arc::new(AtomicBool::new(true));
                let wake_connection = connection.clone();
                let wake_running = watchdog_running.clone();
                let wake_stop = stop.clone();
                if let Err(error) = thread::Builder::new()
                    .name("wayland-primary-wake".to_string())
                    .spawn(move || {
                        while wake_running.load(Ordering::Relaxed)
                            && !wake_stop.load(Ordering::Relaxed)
                        {
                            thread::sleep(WATCHER_WAKE_INTERVAL);
                            if !wake_running.load(Ordering::Relaxed)
                                || wake_stop.load(Ordering::Relaxed)
                            {
                                break;
                            }
                            if wake_connection.roundtrip().is_err() {
                                break;
                            }
                        }
                    })
                {
                    warn!("failed to spawn primary selection watcher watchdog: {error}");
                }

                while !stop.load(Ordering::Relaxed) {
                    match event_queue.blocking_dispatch(&mut state) {
                        Ok(_) => {
                            if state.finished {
                                warn!(
                                    "primary selection watcher: data control finished; reconnecting"
                                );
                                break;
                            }
                        }
                        Err(error) => {
                            warn!(
                                "primary selection watcher connection lost: {error}; reconnecting"
                            );
                            break;
                        }
                    }
                }
                watchdog_running.store(false, Ordering::Relaxed);
                drop(_device);
                drop(_manager);
                drop(_seat);
                drop(_registry);
                drop(event_queue);
                drop(connection);
                drop(state);

                if stop.load(Ordering::Relaxed) {
                    break;
                }
                // Соединения нет, пока переподключаемся — fallback на жест.
                callback(None, false);
                set_status(PrimaryWatchStatus::BindFailed);
            }

            if stop.load(Ordering::Relaxed) {
                set_status(PrimaryWatchStatus::Stopped);
            }
            debug!("wayland primary selection watcher stopped");
        })
    {
        Ok(_) => true,
        Err(error) => {
            warn!("failed to spawn wayland primary selection watcher: {error}");
            set_status(PrimaryWatchStatus::BindFailed);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        PrimaryWatchBackoff, PrimaryWatchMachine, RETRY_MAX_INTERVAL, RETRY_MIN_INTERVAL,
    };

    #[test]
    fn machine_notifies_every_present_and_dedups_consecutive_absent() {
        let mut machine = PrimaryWatchMachine::new();
        assert_eq!(machine.observe(false), Some((false, true)));
        assert_eq!(machine.observe(false), None);
        assert_eq!(machine.observe(true), Some((true, false)));
        // Новый primary_selection(Some(offer)) при уже present=true — это
        // новое выделение, демон обязан сбросить stale-токен.
        assert_eq!(machine.observe(true), Some((true, false)));
        assert_eq!(machine.observe(true), Some((true, false)));
        assert_eq!(machine.observe(false), Some((false, false)));
        assert_eq!(machine.observe(false), None);
        // Сброс (переподключение) снова отдаёт первое событие как initial.
        machine.reset();
        assert_eq!(machine.observe(false), Some((false, true)));
        assert_eq!(machine.observe(true), Some((true, false)));
    }

    #[test]
    fn backoff_doubles_to_cap_and_resets() {
        let mut backoff = PrimaryWatchBackoff::new();
        assert_eq!(backoff.next_delay(), RETRY_MIN_INTERVAL);
        assert_eq!(backoff.next_delay(), RETRY_MIN_INTERVAL * 2);
        assert_eq!(backoff.next_delay(), RETRY_MIN_INTERVAL * 4);
        let mut last = Duration::ZERO;
        for _ in 0..10 {
            last = backoff.next_delay();
        }
        assert_eq!(last, RETRY_MAX_INTERVAL);
        backoff.reset();
        assert_eq!(backoff.next_delay(), RETRY_MIN_INTERVAL);
    }
}
