//! неблокирующий периодический опрос демона для GUI.
//!
//! Раньше `update()` синхронно `block_on`-ил Status/Stats с таймаутами IPC
//! до 12 с: подвисший демон замораживал окно. Теперь запросы выполняет один
//! фоновый поток (single-flight: одновременно не больше одного запроса),
//! результат приходит через ограниченный канал и применяется в `update()`
//! без ожидания. У каждого запроса свой короткий дедлайн.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, Result};
use myswitcher_ipc::{request, ClientRequest, DaemonResponse, DaemonStatus};

/// Период периодического опроса демона (раз в секунду, как раньше).
pub const GUI_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Верхняя граница одного IPC-запроса опроса: заметно короче read-timeout
/// IPC (8 с) и не блокирует UI, потому что выполняется в фоновом потоке.
pub const GUI_POLL_TIMEOUT: Duration = Duration::from_millis(750);
/// Ограниченная очередь результатов: если окно не забирает обновления,
/// они не копятся бесконечно и не блокируют воркер.
const POLL_QUEUE_CAPACITY: usize = 8;
/// Кусок сна, чтобы остановка воркера при закрытии окна не ждала интервал.
const STOP_SLEEP_SLICE: Duration = Duration::from_millis(50);

/// запрос статуса демона одним IPC-раундтрипом. Не-Status ответ
/// (Error или чужой вариант) — ошибка: вызывающий обязан сбросить кеш
/// статуса, а не продолжать верить прошлому снимку.
pub async fn request_status(socket_path: &Path) -> Result<DaemonStatus> {
    match request(socket_path, &ClientRequest::Status).await? {
        DaemonResponse::Status(status) => Ok(status),
        DaemonResponse::Error { message } => {
            Err(anyhow!("daemon error response to Status: {message}"))
        }
        other => Err(anyhow!("unexpected response to Status: {other:?}")),
    }
}

/// общая монотонная эпоха локальных изменений `auto_switch`.
/// GUI увеличивает её при каждом локальном переключении (IPC Ack /
/// офлайн-сохранение), а поллер снимает значение в момент старта Status-
/// запроса и возвращает его с результатом, чтобы `apply_status_result`
/// отбросил устаревший ответ, начатый до локального переключения.
pub type AutoSwitchEpoch = Arc<AtomicU64>;

/// Создать новую нулевую эпоху auto_switch, общую для GUI и поллера.
pub fn new_auto_switch_epoch() -> AutoSwitchEpoch {
    Arc::new(AtomicU64::new(0))
}

/// Текущее значение монотонной эпохи auto_switch.
pub fn auto_switch_epoch_current(epoch: &AtomicU64) -> u64 {
    epoch.load(Ordering::SeqCst)
}

/// Монотонно увеличить эпоху auto_switch; возвращает новое значение.
pub fn bump_auto_switch_epoch(epoch: &AtomicU64) -> u64 {
    epoch.fetch_add(1, Ordering::SeqCst) + 1
}

/// Тип периодического запроса.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollKind {
    Status,
    Stats,
}

/// Результат фонового опроса для применения в `update()`.
#[derive(Debug)]
pub enum PollUpdate {
    /// `epoch` — значение `AutoSwitchEpoch` в момент старта Status-запроса.
    Status {
        epoch: u64,
        result: Result<DaemonStatus>,
    },
    Stats(Result<DaemonResponse>),
}

/// M25: воркер фонового опроса Status/Stats (single-flight).
pub struct GuiPoller {
    updates: Receiver<PollUpdate>,
    stop: Arc<AtomicBool>,
}

impl GuiPoller {
    /// Запустить один фоновый воркер для `socket_path` с заданными периодом и
    /// дедлайном на запрос.
    pub fn spawn(
        socket_path: PathBuf,
        interval: Duration,
        timeout: Duration,
        epoch: AutoSwitchEpoch,
    ) -> Self {
        Self::spawn_with(interval, epoch, move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to create GUI poll runtime");
            move |kind| match kind {
                PollKind::Status => {
                    let result = runtime.block_on(async {
                        tokio::time::timeout(timeout, request_status(&socket_path)).await
                    });
                    PollUpdate::Status {
                        epoch: 0,
                        result: map_timeout(result, timeout, "Status"),
                    }
                }
                PollKind::Stats => {
                    let result = runtime.block_on(async {
                        tokio::time::timeout(
                            timeout,
                            request(&socket_path, &ClientRequest::Stats),
                        )
                        .await
                    });
                    PollUpdate::Stats(map_timeout(result, timeout, "Stats"))
                }
            }
        })
    }

    fn spawn_with<C, F>(interval: Duration, epoch: AutoSwitchEpoch, make_client: C) -> Self
    where
        C: FnOnce() -> F + Send + 'static,
        F: FnMut(PollKind) -> PollUpdate,
    {
        let (sender, updates) = mpsc::sync_channel(POLL_QUEUE_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let _ = thread::Builder::new()
            .name("myswitcher-gui-poll".to_string())
            .spawn(move || {
                let mut client = make_client();
                while !stop_worker.load(Ordering::SeqCst) {
                    if sleep_interruptible(interval, &stop_worker) {
                        break;
                    }
                    for kind in [PollKind::Status, PollKind::Stats] {
                        if stop_worker.load(Ordering::SeqCst) {
                            break;
                        }
                        // Снимок эпохи берётся до старта запроса: ответ,
                        // начатый раньше локального переключения, помечается
                        // старой эпохой и не перетирает свежее зеркало.
                        let started_epoch = epoch.load(Ordering::SeqCst);
                        let update = match client(kind) {
                            PollUpdate::Status { result, .. } => PollUpdate::Status {
                                epoch: started_epoch,
                                result,
                            },
                            other => other,
                        };
                        if stop_worker.load(Ordering::SeqCst) {
                            break;
                        }
                        match sender.try_send(update) {
                            Ok(()) | Err(TrySendError::Full(_)) => {}
                            Err(TrySendError::Disconnected(_)) => return,
                        }
                    }
                }
            });
        Self { updates, stop }
    }

    /// Неблокирующее получение готового результата опроса.
    pub fn try_recv(&self) -> Option<PollUpdate> {
        self.updates.try_recv().ok()
    }
}

impl Drop for GuiPoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn sleep_interruptible(interval: Duration, stop: &AtomicBool) -> bool {
    let mut remaining = interval;
    while !remaining.is_zero() {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        let slice = remaining.min(STOP_SLEEP_SLICE);
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
    stop.load(Ordering::SeqCst)
}

fn map_timeout<T>(
    result: std::result::Result<Result<T>, tokio::time::error::Elapsed>,
    timeout: Duration,
    operation: &str,
) -> Result<T> {
    match result {
        Ok(inner) => inner,
        Err(_) => Err(anyhow!("{operation} request timed out after {timeout:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        anyhow, auto_switch_epoch_current, bump_auto_switch_epoch, new_auto_switch_epoch,
        GuiPoller, PollKind, PollUpdate,
    };
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    #[test]
    fn poller_spawn_is_nonblocking_and_worker_single_flight() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let active_worker = Arc::clone(&active);
        let max_worker = Arc::clone(&max_active);
        let calls_worker = Arc::clone(&calls);

        let started = Instant::now();
        let epoch = new_auto_switch_epoch();
        let poller = GuiPoller::spawn_with(Duration::from_millis(1), epoch, move || {
            move |kind: PollKind| {
                let now = active_worker.fetch_add(1, Ordering::SeqCst) + 1;
                max_worker.fetch_max(now, Ordering::SeqCst);
                calls_worker.fetch_add(1, Ordering::SeqCst);
                let _ = release_rx.recv();
                active_worker.fetch_sub(1, Ordering::SeqCst);
                match kind {
                    PollKind::Status => PollUpdate::Status {
                        epoch: 0,
                        result: Err(anyhow!("fake status failure")),
                    },
                    PollKind::Stats => PollUpdate::Stats(Err(anyhow!("fake stats failure"))),
                }
            }
        });
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "spawn must return without waiting for IPC"
        );
        assert!(poller.try_recv().is_none());

        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Запрос висит: try_recv не блокирует и новых параллельных вызовов нет.
        assert!(poller.try_recv().is_none());
        assert_eq!(active.load(Ordering::SeqCst), 1);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);

        // Отпускаем Status и Stats по очереди — оба результата доходят.
        release_tx.send(()).expect("release status");
        release_tx.send(()).expect("release stats");
        let mut got_status = false;
        let mut got_stats = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while (!got_status || !got_stats) && Instant::now() < deadline {
            match poller.try_recv() {
                Some(PollUpdate::Status { result, .. }) => {
                    assert!(result.is_err());
                    got_status = true;
                }
                Some(PollUpdate::Stats(result)) => {
                    assert!(result.is_err());
                    got_stats = true;
                }
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        assert!(got_status && got_stats, "both poll updates must be delivered");
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "at most one poll request may be in flight"
        );
    }

    #[test]
    fn poller_status_carries_epoch_captured_when_request_started() {
        let epoch = new_auto_switch_epoch();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let poller = GuiPoller::spawn_with(
            Duration::from_millis(1),
            Arc::clone(&epoch),
            move || {
                move |kind: PollKind| {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                    match kind {
                        PollKind::Status => PollUpdate::Status {
                            epoch: 0,
                            result: Err(anyhow!("fake status failure")),
                        },
                        PollKind::Stats => PollUpdate::Stats(Err(anyhow!("fake stats failure"))),
                    }
                }
            },
        );

        // Первый Status стартовал на эпохе 0 и висит в запросе.
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first Status request must start");
        assert_eq!(auto_switch_epoch_current(&epoch), 0);

        // Локальное переключение происходит, пока Status в полёте.
        assert_eq!(bump_auto_switch_epoch(&epoch), 1);

        // Отпускаем Status #1, затем Stats #1, затем ждём старта Status #2.
        release_tx.send(()).expect("release first Status");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first Stats request must start");
        release_tx.send(()).expect("release first Stats");
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second Status request must start");

        // Первый Status несёт эпоху старта (0), а не текущую (1).
        let mut first_status_epoch = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while first_status_epoch.is_none() && Instant::now() < deadline {
            match poller.try_recv() {
                Some(PollUpdate::Status { epoch, .. }) => first_status_epoch = Some(epoch),
                Some(PollUpdate::Stats(_)) => {}
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        assert_eq!(
            first_status_epoch,
            Some(0),
            "Status started before the local toggle must carry the old epoch"
        );

        // Второй Status стартовал уже после переключения — эпоха 1.
        release_tx.send(()).expect("release second Status");
        let mut second_status_epoch = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while second_status_epoch.is_none() && Instant::now() < deadline {
            if let Some(PollUpdate::Status { epoch, .. }) = poller.try_recv() {
                second_status_epoch = Some(epoch);
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(
            second_status_epoch,
            Some(1),
            "Status started after the local toggle must carry the new epoch"
        );
    }

    #[test]
    fn poller_delivers_bounded_errors_for_missing_socket() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-poller-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir for poller test");
        let socket_path = dir.join("daemon.sock");

        let poller = GuiPoller::spawn(
            PathBuf::from(&socket_path),
            Duration::from_millis(1),
            Duration::from_millis(100),
            new_auto_switch_epoch(),
        );
        let started = Instant::now();
        let mut got_status = false;
        let mut got_stats = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while (!got_status || !got_stats) && Instant::now() < deadline {
            match poller.try_recv() {
                Some(PollUpdate::Status { result, .. }) => {
                    assert!(result.is_err());
                    got_status = true;
                }
                Some(PollUpdate::Stats(result)) => {
                    assert!(result.is_err());
                    got_stats = true;
                }
                None => std::thread::sleep(Duration::from_millis(2)),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got_status && got_stats, "missing socket must yield errors");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "poll failures must not block the UI thread"
        );
    }
}
