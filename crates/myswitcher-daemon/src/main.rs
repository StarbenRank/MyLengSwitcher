use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::Write,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            net::{SocketAddr as UnixSocketAddr, UnixDatagram},
        },
    },
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc, LazyLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use myswitcher_config::{
    load_json_or_quarantined, lock_config_writes, AppConfig, AppPaths, BackendMode, DebugConfig,
};
use myswitcher_core::lexicon;
use myswitcher_daemon::{
    app::{handle_convert_selection_ipc, DaemonApp, PlatformSelectionSubprocess},
    crash_recovery::{CrashRecoveryManager, CrashState},
    interactive::spawn_backend_thread,
    watchdog::{self, HeartbeatMonitor, HeartbeatTick},
};
use myswitcher_ipc::{ClientRequest, DaemonResponse};
use myswitcher_platform::StdinDemoBackend;
use parking_lot::Mutex;
use tokio::{
    net::UnixListener,
    signal,
    signal::unix::{signal as unix_signal, SignalKind},
    task::JoinSet,
    time,
};
use tracing::{error, info, warn};
use tracing_subscriber::fmt::writer::MakeWriter;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "myswitcherd")]
struct Args {
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = RunMode::Configured)]
    mode: RunMode,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RunMode {
    Configured,
    Idle,
    StdinDemo,
}

impl RunMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Configured => "configured",
            Self::Idle => "idle",
            Self::StdinDemo => "stdin-demo",
        }
    }
}

/// Interval for periodic crash state saving.
const CRASH_SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// M12: сколько ждать завершения потока бэкенда перед финальным сбросом.
const BACKEND_STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// H4: single instance через advisory flock на `<socket>.lock`, файл
/// удерживается на всё время жизни демона (ядро снимает лок при падении).
const INSTANCE_LOCK_SUFFIX: &str = ".lock";

/// H3: одиночная ошибка accept() логируется и повторяется; лишь
/// затяжная серия ошибок считается фатальной для IPC-сервера.
const MAX_CONSECUTIVE_ACCEPT_ERRORS: usize = 10;
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(50);

/// M24: потолок одновременно выполняемых blocking-операций (подпроцессы
/// clipboard, state/fsync-записи) вне tokio worker-потоков.
const MAX_BLOCKING_IO_TASKS: usize = 4;

/// M24: ограниченный пул для блокирующих операций: spawn_blocking не
/// должен бесконтрольно занимать blocking pool и async worker-потоки.
static BLOCKING_IO_SEMAPHORE: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_BLOCKING_IO_TASKS)));

/// T5a: таймаут записи в systemd notify-сокет — нотификатор не должен
/// блокировать старт или останов демона.
const NOTIFY_WRITE_TIMEOUT: Duration = Duration::from_millis(200);

/// T5a: верхняя граница «застоя» backend-heartbeat для systemd watchdog.
const MAX_SYSTEMD_WATCHDOG_STALL: Duration = Duration::from_secs(1);

const SD_NOTIFY_READY: &[u8] = b"READY=1";
const SD_NOTIFY_WATCHDOG: &[u8] = b"WATCHDOG=1";

/// T5a: разобранный адрес `NOTIFY_SOCKET` (абстрактный `@name` или путь).
#[derive(Debug, Clone, PartialEq, Eq)]
enum NotifySocketTarget {
    Pathname(Vec<u8>),
    Abstract(Vec<u8>),
}

fn parse_notify_socket(raw: &OsStr) -> Option<NotifySocketTarget> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if let Some(name) = bytes.strip_prefix(b"@") {
        if name.is_empty() {
            return None;
        }
        Some(NotifySocketTarget::Abstract(name.to_vec()))
    } else {
        Some(NotifySocketTarget::Pathname(bytes.to_vec()))
    }
}

fn notify_socket_addr(target: &NotifySocketTarget) -> Option<UnixSocketAddr> {
    match target {
        NotifySocketTarget::Pathname(bytes) => {
            UnixSocketAddr::from_pathname(Path::new(OsStr::from_bytes(bytes))).ok()
        }
        NotifySocketTarget::Abstract(name) => UnixSocketAddr::from_abstract_name(name).ok(),
    }
}

fn send_sd_notify(
    socket: &UnixDatagram,
    addr: &UnixSocketAddr,
    message: &[u8],
) -> std::io::Result<()> {
    socket.send_to_addr(message, addr).map(|_| ())
}

/// T5a: интервал проверки heartbeat и таймаут его застоя для systemd
/// watchdog. `period` — рекомендуемый период пинга (`WATCHDOG_USEC / 2`).
fn systemd_watchdog_intervals(period: Duration) -> (Duration, Duration) {
    let check_interval = (period / 2).max(Duration::from_millis(50));
    let stall_timeout = period.min(MAX_SYSTEMD_WATCHDOG_STALL);
    (check_interval, stall_timeout)
}

/// T5a: фоновый цикл `WATCHDOG=1`: шлём пинг только пока глобальный
/// heartbeat бэкенда продолжает двигаться; при застое перестаём слать,
/// чтобы systemd мог перезапустить зависший daemon.
fn run_systemd_watchdog_loop(
    socket: UnixDatagram,
    addr: UnixSocketAddr,
    ping_period: Duration,
    heartbeat: Arc<std::sync::atomic::AtomicU64>,
    stop: Arc<AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    let (check_interval, stall_timeout) = systemd_watchdog_intervals(ping_period);
    let mut monitor =
        HeartbeatMonitor::new(heartbeat.load(Ordering::Relaxed), Instant::now());
    let mut stalled = false;
    while !stop.load(Ordering::Relaxed) {
        let deadline = Instant::now() + check_interval;
        while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(remaining.min(Duration::from_millis(10)));
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let now = Instant::now();
        let value = heartbeat.load(Ordering::Relaxed);
        match monitor.poll(value, now, stall_timeout) {
            HeartbeatTick::Healthy => {
                if stalled {
                    info!("backend heartbeat recovered; resuming systemd WATCHDOG notifications");
                    stalled = false;
                }
                if let Err(error) = send_sd_notify(&socket, &addr, SD_NOTIFY_WATCHDOG) {
                    warn!(
                        "systemd watchdog notification failed: {error}; stopping WATCHDOG pings"
                    );
                    return;
                }
            }
            HeartbeatTick::Stalled => {
                if !stalled {
                    warn!("backend heartbeat stalled; pausing systemd WATCHDOG notifications until it recovers");
                    stalled = true;
                }
            }
        }
    }
}

/// T5a: `sd_notify`-нотификатор systemd (READY=1 и WATCHDOG=1). Полностью
/// no-op без `NOTIFY_SOCKET`; при некорректных env/socket один warn и
/// продолжение работы без уведомлений; поток detached и не блокирует
/// старт/останов.
fn spawn_systemd_notifier(stop: Arc<AtomicBool>) {
    let Some(raw_socket) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let Some(target) = parse_notify_socket(&raw_socket) else {
        warn!("systemd notify: invalid NOTIFY_SOCKET; continuing without notifications");
        return;
    };
    let Some(addr) = notify_socket_addr(&target) else {
        warn!("systemd notify: invalid NOTIFY_SOCKET address; continuing without notifications");
        return;
    };
    let watchdog_env = std::env::var("WATCHDOG_USEC").ok();
    let ping_period = watchdog_env
        .as_deref()
        .and_then(|value| watchdog::systemd_watchdog_period(Some(value)));
    if watchdog_env.is_some() && ping_period.is_none() {
        warn!("systemd watchdog: invalid or too small WATCHDOG_USEC; watchdog pings disabled");
    }
    let spawned = std::thread::Builder::new()
        .name("systemd-notify".to_string())
        .spawn(move || {
            let socket = match UnixDatagram::unbound() {
                Ok(socket) => socket,
                Err(error) => {
                    warn!(
                        "systemd notify: failed to create socket: {error}; continuing without notifications"
                    );
                    return;
                }
            };
            let _ = socket.set_write_timeout(Some(NOTIFY_WRITE_TIMEOUT));
            if let Err(error) = send_sd_notify(&socket, &addr, SD_NOTIFY_READY) {
                warn!(
                    "systemd notify: failed to send READY=1: {error}; continuing without notifications"
                );
                return;
            }
            if let Some(period) = ping_period {
                run_systemd_watchdog_loop(
                    socket,
                    addr,
                    period,
                    watchdog::global_heartbeat(),
                    stop,
                );
            }
        });
    if let Err(error) = spawned {
        warn!(
            "systemd notify: failed to spawn notifier thread: {error}; continuing without notifications"
        );
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let paths = AppPaths::resolve()?;
    paths.ensure()?;

    // The config is read before anything else: debug.level / log_to_file and
    // the dictionary settings must be applied before the first log line and
    // the first lexicon lookup. The same snapshot is handed to DaemonApp.
    let config_path = args
        .config
        .clone()
        .unwrap_or_else(|| paths.config_path.clone());
    // F13: первая запись дефолтного конфига — под lock_config_writes на
    // стороне вызова: GUI может писать тот же файл параллельно. Лок берётся
    // ровно один раз здесь, а не внутри config::save (save_owned_only лок
    // уже держит сам — вложенный flock мёртво встал бы по H4).
    save_default_config_if_absent(&config_path)?;
    let config = AppConfig::load_or_default(&config_path)?;

    init_logging(&config.debug, &paths.log_dir)?;
    lexicon::configure(config.dictionaries.lexicon_settings(&paths.data_dir));

    // T4.3: путь сокета нужен до создания DaemonApp — проверка single
    // instance выполняется до любых побочных эффектов (crash-state и т.п.).
    let socket_path = config
        .backend
        .socket_path
        .clone()
        .unwrap_or_else(|| paths.socket_path.clone());

    // H4: single instance — advisory flock на `<socket>.lock`, удерживаемый
    // до конца жизни процесса (ядро освобождает его при падении, поэтому
    // зависший/занятый демон не классифицируется как мёртвый по Ping).
    let _instance_lock = match ensure_single_instance(&socket_path)? {
        Some(lock) => lock,
        None => return Ok(()),
    };

    // Прогрев словарей до старта бэкенда: холодная
    // загрузка словарей (~90 мс на этой машине) и построение индекса
    // автокоррекции не должны оплачиваться первым нажатием. После проверки
    // single instance: выходящая копия словари не грузит.
    lexicon::warmup();
    if lexicon::are_dictionaries_loaded() {
        info!("dictionaries warmed up");
    } else {
        warn!("external dictionaries not found; built-in fallback words are in use");
    }

    // Initialize crash recovery manager
    let crash_manager = Arc::new(CrashRecoveryManager::new(paths.state_dir.clone()));

    // Check for previous crash. T4.3: состояние запоминается до создания
    // DaemonApp, чтобы восстановить auto_switch_enabled из crash-state.
    // X6: битый crash_state.json — это «нет crash state», а не фатальный
    // старт: load_json_or_quarantined переименует его в .bad (улика
    // сохраняется) и вернёт None. Предупреждение печатается в stderr до
    // инициализации логирования — это приемлемо.
    let previous_crash_state: Option<CrashState> =
        match load_json_or_quarantined(&paths.crash_state_path) {
            Ok(state) => state,
            Err(error) => {
                warn!(
                    "failed to load crash state {} ({error:#}); starting without crash recovery",
                    paths.crash_state_path.display()
                );
                None
            }
        };
    if let Some(state) = &previous_crash_state {
        warn!(
            "crash detected: previous session ended at {}, layout={:?}, backend={}",
            state.timestamp, state.active_layout, state.backend_name
        );
        info!(
            "crash stats: corrections={}, keystrokes={}, false_positives={}, uptime={}s",
            state.stats.total_corrections,
            state.stats.total_keystrokes,
            state.stats.false_positives,
            state.stats.uptime_seconds
        );
    }

    // X6: битый stats.json карантинится в .bad, старт продолжается на
    // пустой статистике вместо restart loop.
    let mut stats = myswitcher_daemon::app::load_stats(&paths.stats_path)?;
    // Crash-stats merge: both loaded stats and crash-state are cumulative
    // snapshots of the same counters (the same tick saves both), so merge
    // per-counter max — never add. This recovers counters accumulated
    // between the last stats flush and the last crash tick without
    // double-counting the common case where both snapshots agree.
    if let Some(state) = &previous_crash_state {
        stats = myswitcher_daemon::stats::merge_crash_stats(stats, state.stats.clone());
        info!(
            "merged crash stats into loaded stats (per-counter max): corrections={}, keystrokes={}, false_positives={}",
            stats.corrected_words, stats.total_keystrokes, stats.false_positives
        );
    }
    let app = Arc::new(Mutex::new(DaemonApp::from_config(
        config,
        config_path,
        paths.clone(),
        stats,
    )?));
    let backend_stop = Arc::new(AtomicBool::new(false));

    {
        let mut app = app.lock();
        let backend_mode = match args.mode {
            RunMode::StdinDemo => BackendMode::StdinDemo,
            RunMode::Configured | RunMode::Idle => app.config.backend.mode,
        };
        app.set_backend(args.mode.as_str(), backend_mode);
        // T4.3: восстановление после краша — флаг авто-режима возвращается
        // из crash-state (раньше он только логировался).
        // H4 (прецедент): crash-state перекрывает config.toml ТОЛЬКО если он
        // СВЕЖЕЕ файла конфига. Офлайн-выключение GUI (демон был мёртв,
        // H4-запись owned-пути) обновляет config.toml ПОСЛЕ последнего
        // crash-тика — устаревший снимок краша не должен вернуть
        // auto_switch обратно.
        if let Some(state) = &previous_crash_state {
            let crash_newer = std::fs::metadata(&app.config_path)
                .and_then(|meta| meta.modified())
                .map(|config_modified| {
                    let crash_at: std::time::SystemTime = state.timestamp.into();
                    config_modified < crash_at
                })
                .unwrap_or(true);
            if crash_newer {
                if app.restore_from_crash_state(state) {
                    info!("restored auto_switch={} from crash state", app.auto_switch);
                }
            } else {
                info!(
                    "crash state is older than config.toml; auto_switch stays as configured on disk"
                );
            }
        }
    }

    // Set to true by the IPC server after a ClientRequest::Shutdown has been
    // acknowledged, so main can run the same graceful path as SIGTERM.
    let (ipc_shutdown_tx, mut ipc_shutdown_rx) = tokio::sync::watch::channel(false);
    // H3: main держит собственный клон отправителя, поэтому падение/паника
    // IPC-сервера не закрывает канал и не выглядит как запрос Shutdown.
    let _ipc_shutdown_guard = ipc_shutdown_tx.clone();
    let owned_socket: Arc<Mutex<Option<SocketIdentity>>> = Arc::new(Mutex::new(None));

    // F8: in-flight задачи IPC-соединений живут в общем JoinSet, чтобы на
    // остановке их можно было дренировать до финального flush'а.
    let connection_tasks: ConnectionTasks = Arc::new(tokio::sync::Mutex::new(JoinSet::new()));
    let mut server = tokio::spawn(run_ipc_server(
        socket_path.clone(),
        app.clone(),
        args.mode.as_str().to_string(),
        ipc_shutdown_tx,
        Arc::clone(&connection_tasks),
        Arc::clone(&owned_socket),
    ));

    let configured_backend_mode = { app.lock().config.backend.mode };
    let effective_backend_mode = match args.mode {
        RunMode::Configured => Some(configured_backend_mode),
        RunMode::Idle => None,
        RunMode::StdinDemo => Some(BackendMode::StdinDemo),
    };

    // Хэндл основного потока бэкенда для orderly-shutdown (M2): стоп →
    // ограниченный join → только потом финальный flush и очистка crash-state.
    let mut backend_handle: Option<std::thread::JoinHandle<()>> = None;

    if matches!(effective_backend_mode, Some(BackendMode::StdinDemo)) {
        let mut backend = StdinDemoBackend;
        let input = backend.read_text()?;
        if !input.is_empty() {
            let corrected = {
                let mut app = app.lock();
                app.process_text_stream(&input)
            };
            print!("{corrected}");
        }
        // M24: сброс dirty-состояния (диск/fsync) — в blocking-пуле, не на
        // tokio worker-потоке.
        let flush_app = Arc::clone(&app);
        run_blocking_io(move || {
            let mut app = flush_app.lock();
            app.flush_dirty()
        })
        .await?;
        let clear_manager = Arc::clone(&crash_manager);
        if let Err(error) =
            run_blocking_io(move || clear_manager.clear_crash_state()).await
        {
            warn!("failed to clear crash state on stdin-demo exit: {error:#}");
        }
        // T4 (b): пустой ввод (EOF без символов) — корректное завершение
        // демона в stdin-demo режиме, а не простой с пустым бэкендом.
        server.abort();
        let _ = server.await;
        let _ = remove_socket_if_owned(&socket_path, owned_socket.lock().take());
        return Ok(());
    } else if let Some(preferred_mode) = effective_backend_mode {
        match spawn_backend_thread(app.clone(), preferred_mode, backend_stop.clone()) {
            Ok(handle) => backend_handle = Some(handle),
            Err(error) => {
                error!("failed to start interactive backend: {error:#}");
                let mut guard = app.lock();
                guard.last_error = Some(error.to_string());
                guard.set_backend("backend-error", preferred_mode);
            }
        }
    }

    info!("myswitcherd is running; socket={}", socket_path.display());

    // T5a: READY=1 и периодические WATCHDOG=1 для systemd; no-op без
    // NOTIFY_SOCKET и никогда не блокирует старт/останов.
    spawn_systemd_notifier(Arc::clone(&backend_stop));

    // Start periodic crash state saving with proper shutdown handling
    let crash_save_app = app.clone();
    let crash_save_manager = Arc::clone(&crash_manager);

    // Channel for stopping periodic task
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();

    let save_handle = tokio::spawn({
        let crash_save_manager = Arc::clone(&crash_save_manager);
        let crash_save_app = Arc::clone(&crash_save_app);
        let training_interval = {
            let app = crash_save_app.lock();
            Duration::from_millis(app.config.tiny_nn.background_training_interval_ms.max(1000))
        };
        async move {
            let mut interval = time::interval(CRASH_SAVE_INTERVAL);
            let mut training = time::interval(training_interval);
            tokio::pin!(stop_rx);
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        // M2: под мьютексом демона — только CPU (сборка
                        // crash-state и сериализация снапшота); записи на диск
                        // — вне лока, чтобы цикл ввода не ждал дисковый I/O
                        // (и конфиг-лок) на каждом нажатии.
                        let crash_state = { crash_save_app.lock().current_crash_state() };
                        let manager = Arc::clone(&crash_save_manager);
                        if let Err(error) =
                            run_blocking_io(move || manager.save_state(&crash_state)).await
                        {
                            error!("failed to save crash state: {error:#}");
                        }
                        let snapshot = { crash_save_app.lock().take_flush_snapshot() };
                        match snapshot {
                            Ok(snapshot) if snapshot.dirty() => {
                                if let Err(error) =
                                    run_blocking_io(move || DaemonApp::write_flush_snapshot(snapshot))
                                        .await
                                {
                                    error!("failed to flush daemon state: {error:#}");
                                    crash_save_app.lock().last_error = Some(error.to_string());
                                }
                            }
                            Ok(_) => {}
                            Err(error) => error!("failed to snapshot daemon state: {error:#}"),
                        }
                    }
                    _ = training.tick() => {
                        let trained = { crash_save_app.lock().engine.train_pending_feedback() };
                        if trained > 0 {
                            {
                                let mut app = crash_save_app.lock();
                                app.mark_runtime_dirty();
                            }
                            let snapshot = { crash_save_app.lock().take_flush_snapshot() };
                            match snapshot {
                                Ok(snapshot) if snapshot.dirty() => {
                                    match run_blocking_io(move || {
                                        DaemonApp::write_flush_snapshot(snapshot)
                                    })
                                    .await
                                    {
                                        Ok(()) => info!(
                                            "applied {trained} pending tiny-model feedback samples"
                                        ),
                                        Err(error) => {
                                            error!(
                                                "failed to persist tiny model after training: {error:#}"
                                            );
                                            crash_save_app.lock().last_error =
                                                Some(error.to_string());
                                        }
                                    }
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    error!("failed to snapshot daemon state: {error:#}");
                                }
                            }
                        }
                    }
                    _ = &mut stop_rx => {
                        // Received stop signal - exit the loop
                        info!("stopping periodic crash save task");
                        break;
                    }
                }
            }
        }
    });

    // Wait for shutdown signal
    let mut sigint = unix_signal(SignalKind::interrupt())?;
    let mut sigterm = unix_signal(SignalKind::terminate())?;

    let mut server_exited = false;
    tokio::select! {
        _ = signal::ctrl_c() => {
            info!("received ctrl-c");
        }
        _ = sigint.recv() => {
            info!("received SIGINT");
        }
        _ = sigterm.recv() => {
            info!("received SIGTERM");
        }
        changed = ipc_shutdown_rx.changed() => {
            if changed.is_ok() && *ipc_shutdown_rx.borrow() {
                info!("received shutdown request over IPC");
            } else {
                warn!("ipc shutdown signal channel closed without a shutdown request");
            }
        }
        result = &mut server => {
            server_exited = true;
            match result {
                Ok(Ok(())) => {
                    warn!("ipc server task exited unexpectedly without a shutdown signal");
                }
                Ok(Err(error)) => {
                    error!("ipc server task failed: {error:#}");
                }
                Err(error) if error.is_cancelled() => {}
                Err(error) => {
                    error!("ipc server task join error: {error}");
                }
            }
        }
    }

    // Graceful shutdown — фиксированный порядок (M2/H10): остановить всех
    // писателей состояния, затем финальный сброс, затем очистка crash-state
    // (очистка ТОЛЬКО здесь: Drop-очистки у CrashRecoveryManager больше нет,
    // чтобы аварийный выход на старте не уничтожал улику краша).
    // 1. IPC-сервер: больше никаких новых запросов — accept-цикл
    // прерывается, затем in-flight обработчики соединений дренируются с
    // ограниченным таймаутом (F8): их ответы и flush'и должны завершиться
    // ДО финального сброса, иначе последние stats теряются.
    if !server_exited {
        server.abort();
        if let Err(error) = server.await {
            if !error.is_cancelled() {
                warn!("ipc server task join error on shutdown: {error}");
            }
        }
    }
    {
        let mut tasks = connection_tasks.lock().await;
        let abandoned = drain_connection_tasks(&mut tasks, IPC_DRAIN_TIMEOUT).await;
        if abandoned > 0 {
            warn!(
                "{abandoned} in-flight ipc handler(s) did not finish within {IPC_DRAIN_TIMEOUT:?}; aborted"
            );
        }
    }
    // 2. Периодический save-тик: больше никаких фоновых сбросов.
    let _ = stop_tx.send(()); // Send stop signal
    save_handle.await.ok();
    // 3. Бэкенд: стоп-флаг + ограниченное ожидание выхода — инъекция не
    // должна пересекаться с финальным flush. Петли бэкенда выходят в
    // пределах recv_timeout (100 мс); 3 с — запас на хвост текущего события.
    backend_stop.store(true, std::sync::atomic::Ordering::Relaxed);
    if let Some(handle) = backend_handle.take() {
        if matches!(
            join_backend_bounded(handle, BACKEND_STOP_TIMEOUT).await,
            BoundedJoin::TimedOut
        ) {
            warn!("backend thread did not exit within {BACKEND_STOP_TIMEOUT:?}; continuing shutdown");
        }
    }
    // 4. Финальный сброс: снапшот под локом, запись I/O — вне мьютекса ввода
    // и в blocking-пуле (M24).
    let flush_snapshot = { app.lock().take_flush_snapshot() };
    match flush_snapshot {
        Ok(snapshot) => {
            if snapshot.dirty() {
                if let Err(error) =
                    run_blocking_io(move || DaemonApp::write_flush_snapshot(snapshot)).await
                {
                    error!("failed to persist state on shutdown: {error:#}");
                }
            }
            // 5. Очистка crash-state — последней операцией: remove + fsync
            // родительского каталога (sync_all) в crash_recovery.
            let manager = Arc::clone(&crash_manager);
            if let Err(error) =
                run_blocking_io(move || manager.clear_crash_state()).await
            {
                warn!("failed to clear crash state on shutdown: {error:#}");
            }
        }
        Err(error) => error!("failed to snapshot state on shutdown: {error:#}"),
    }

    // H3: сокет удаляется только если путь всё ещё сокет с нашим dev/ino.
    let _ = remove_socket_if_owned(&socket_path, owned_socket.lock().take());
    info!("myswitcherd shutdown complete");
    Ok(())
}

/// F13: записать дефолтный конфиг, только если файла ещё нет, — под
/// `lock_config_writes` на всё окно проверка+запись, чтобы конкурентная
/// запись GUI не гонялась с первым стартом. Наличие перепроверяется уже
/// под локом: файл, созданный GUI в окно между внешней проверкой и локом,
/// не перезаписывается дефолтом.
fn save_default_config_if_absent(config_path: &Path) -> Result<()> {
    if config_path.exists() {
        return Ok(());
    }
    let _lock = lock_config_writes(config_path)?;
    if config_path.exists() {
        return Ok(());
    }
    AppConfig::default().save(config_path)
}

/// Apply `debug.level` and `debug.log_to_file` from the config.
///
/// `RUST_LOG` keeps priority over `debug.level` for advanced per-target
/// filtering; the config level is the default otherwise. With
/// `log_to_file = true` lines go to `<log_dir>/myswitcherd.log` (in addition
/// to stdout, so journald keeps collecting them for systemd services).
fn init_logging(debug: &DebugConfig, log_dir: &Path) -> Result<()> {
    let level = debug.level.trim().to_ascii_lowercase();
    let filter = if std::env::var_os("RUST_LOG").is_some() {
        EnvFilter::from_default_env()
    } else {
        config_level_filter(&level)
    };

    if !debug.log_to_file {
        tracing_subscriber::fmt().with_env_filter(filter).init();
        return Ok(());
    }

    let log_path = log_dir.join("myswitcherd.log");
    let file = open_log_file(&log_path)?;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(FileLogWriter::new(file))
        .init();
    Ok(())
}

/// M22: лог содержит только метаданные, но файл всё равно открывается
/// owner-only (0600) и ужесточается для ранее созданного файла.
fn open_log_file(log_path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to set log file permissions {}", log_path.display()))?;
    Ok(file)
}

fn config_level_filter(level: &str) -> EnvFilter {
    // validate() only lets documented levels through; note that EnvFilter
    // treats an unknown bare word as a *target* with TRACE level, so the
    // level must be checked here rather than relying on parse errors.
    if matches!(level, "trace" | "debug" | "info" | "warn" | "error" | "off") {
        EnvFilter::new(level)
    } else {
        EnvFilter::new("info")
    }
}

/// Minimal `MakeWriter` appending log lines to a shared file without
/// introducing a tracing-appender dependency.
struct FileLogWriter {
    file: Arc<std::sync::Mutex<std::fs::File>>,
}

impl FileLogWriter {
    fn new(file: std::fs::File) -> Self {
        Self {
            file: Arc::new(std::sync::Mutex::new(file)),
        }
    }
}

impl<'a> MakeWriter<'a> for FileLogWriter {
    type Writer = FileLogWriterHandle;

    fn make_writer(&'a self) -> Self::Writer {
        FileLogWriterHandle(self.file.clone())
    }
}

struct FileLogWriterHandle(Arc<std::sync::Mutex<std::fs::File>>);

impl Write for FileLogWriterHandle {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flush()
    }
}

/// H4: путь lock-файла single instance — рядом с сокетом (`<socket>.lock`).
fn instance_lock_path(socket_path: &Path) -> PathBuf {
    let mut lock = socket_path.as_os_str().to_os_string();
    lock.push(INSTANCE_LOCK_SUFFIX);
    PathBuf::from(lock)
}

/// H4: взять эксклюзивный advisory flock на `<socket>.lock`. Лок держится
/// открытым файлом на всё время жизни демона (ядро снимает его при падении),
/// поэтому живой/зависший демон не может быть ошибочно признан мёртвым.
fn acquire_instance_lock(socket_path: &Path) -> Result<Option<File>> {
    let lock_path = instance_lock_path(socket_path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("failed to open instance lock {}", lock_path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to secure instance lock {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => {
            info!(
                "myswitcherd is already running (instance lock {} is held); not starting a second copy",
                lock_path.display()
            );
            Ok(None)
        }
        Err(std::fs::TryLockError::Error(error)) => Err(error).with_context(|| {
            format!("failed to lock instance lock {}", lock_path.display())
        }),
    }
}

/// H4: мёртвый сокет удаляется только когда мы уже держим instance flock
/// (живого демона нет) и путь является именно Unix-сокетом — обычный файл
/// или симлинк не трогаем (bind честно сообщит о занятом пути).
fn remove_stale_socket(socket_path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(socket_path) {
        Ok(metadata) if metadata.file_type().is_socket() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("failed to inspect socket path {}", socket_path.display())
            });
        }
    }
    match std::fs::remove_file(socket_path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error)
            .with_context(|| format!("failed to remove stale socket {}", socket_path.display())),
    }
}

/// H4: single instance демона через flock. `Ok(None)` — лок уже держит
/// живой (возможно, зависший) демон, вторая копия не запускается; `Ok(Some)`
/// — лок наш и удерживается вызывающим до конца работы.
fn ensure_single_instance(socket_path: &Path) -> Result<Option<File>> {
    let Some(lock) = acquire_instance_lock(socket_path)? else {
        return Ok(None);
    };
    if remove_stale_socket(socket_path)? {
        warn!(
            "removed stale socket {} (instance lock acquired; previous daemon is gone)",
            socket_path.display()
        );
    }
    Ok(Some(lock))
}

/// H3: dev/ino сокета, которым владеет этот демон после bind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    dev: u64,
    ino: u64,
}

fn capture_socket_identity(socket_path: &Path) -> Option<SocketIdentity> {
    let metadata = std::fs::symlink_metadata(socket_path).ok()?;
    if !metadata.file_type().is_socket() {
        return None;
    }
    Some(SocketIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

/// H3: удалить сокет только при подтверждённом владении — путь всё ещё
/// Unix-сокет и его dev/ino совпадают с созданным нами после bind. Чужой
/// сокет (например, новой копии демона) и не-сокет не трогаются.
fn remove_socket_if_owned(socket_path: &Path, owned: Option<SocketIdentity>) -> bool {
    let Some(owned) = owned else {
        return false;
    };
    let Some(current) = capture_socket_identity(socket_path) else {
        return false;
    };
    if current != owned {
        warn!(
            "refusing to unlink socket {}: ownership changed (expected dev={} ino={}, found dev={} ino={})",
            socket_path.display(),
            owned.dev,
            owned.ino,
            current.dev,
            current.ino
        );
        return false;
    }
    match std::fs::remove_file(socket_path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            warn!(
                "failed to remove owned socket {}: {error}",
                socket_path.display()
            );
            false
        }
    }
}

/// Q8: дедлайн чтения запроса от клиента — подключившийся и молчащий
/// клиент не держит задачу соединения (и её permit) вечно.
const IPC_READ_DEADLINE: Duration = Duration::from_secs(10);

/// Дедлайн записи ответа клиенту: больше чтения не нужно
/// — легитимный клиент забирает ответ за миллисекунды; медленный, но живой
/// клиент успевает, «мертвый» освобождает слот соединения.
const IPC_WRITE_DEADLINE: Duration = Duration::from_secs(2);

/// Запись ответа с дедлайном. Отдельная функция с
/// параметром дедлайна — чтобы герметичный тест проверял таймаут без правки
/// константы.
async fn write_daemon_response_with_deadline(
    stream: &mut tokio::net::UnixStream,
    frame_mode: myswitcher_ipc::FrameMode,
    response: &DaemonResponse,
    deadline: Duration,
) -> anyhow::Result<()> {
    match time::timeout(
        deadline,
        myswitcher_ipc::write_daemon_response(stream, frame_mode, response),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => anyhow::bail!("ipc response write timed out after {deadline:?}"),
    }
}

/// Q8: потолок одновременно обслуживаемых IPC-соединений; permit берётся
/// до spawn'а задачи соединения, лишние подключения ждут в backlog.
const MAX_IPC_CONNECTIONS: usize = 32;

/// F8: сколько ждать завершения in-flight IPC-обработчиков после остановки
/// accept-цикла, прежде чем прервать оставшиеся и перейти к финальному flush.
const IPC_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// F8: общий набор in-flight задач соединений: accept-цикл спавнит в него
/// задачи, main дренирует его на остановке перед финальным сбросом.
type ConnectionTasks = Arc<tokio::sync::Mutex<JoinSet<()>>>;

/// F8: дождаться всех in-flight задач соединений, но не дольше `timeout`.
/// По истечении таймаута оставшиеся задачи прерываются (`abort_all`) и
/// JoinSet домалывается до пустого, чтобы после возврата в нём не оставалось
/// задач. Возвращает число прерванных по таймауту задач.
async fn drain_connection_tasks(tasks: &mut JoinSet<()>, timeout: Duration) -> usize {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut aborted = 0usize;
    loop {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {
                aborted = tasks.len();
                tasks.abort_all();
                while tasks.join_next().await.is_some() {}
                break;
            }
        }
    }
    aborted
}

/// M12: результат ограниченного join'а потока бэкенда.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoundedJoin {
    Joined,
    TimedOut,
}

/// M12: неблокирующий для tokio-worker'ов bounded join потока бэкенда:
/// polling `is_finished()` с асинхронным сном; после таймаута handle
/// отпускается (поток detached), shutdown продолжается без вечного join.
async fn join_backend_bounded(
    handle: std::thread::JoinHandle<()>,
    timeout: Duration,
) -> BoundedJoin {
    let deadline = tokio::time::Instant::now() + timeout;
    while !handle.is_finished() {
        if tokio::time::Instant::now() >= deadline {
            drop(handle);
            return BoundedJoin::TimedOut;
        }
        time::sleep(Duration::from_millis(10)).await;
    }
    if handle.join().is_err() {
        warn!("backend thread panicked during shutdown");
    }
    BoundedJoin::Joined
}

/// M24: блокирующая операция в spawn_blocking под семафорным лимитом.
/// Permit берётся до spawn'а, чтобы очередь не занимала blocking-потоки.
async fn run_blocking_with<F, T>(
    semaphore: Arc<tokio::sync::Semaphore>,
    task: F,
) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let permit = semaphore
        .acquire_owned()
        .await
        .map_err(|_| anyhow::anyhow!("blocking I/O limiter closed"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        task()
    })
    .await
    .context("blocking task join failed")?
}

async fn run_blocking_io<F, T>(task: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    run_blocking_with(Arc::clone(&*BLOCKING_IO_SEMAPHORE), task).await
}

/// H3: одиночная ошибка accept() не фатальна, только затяжная серия.
fn accept_error_is_fatal(consecutive_errors: usize) -> bool {
    consecutive_errors >= MAX_CONSECUTIVE_ACCEPT_ERRORS
}

async fn run_ipc_server(
    socket_path: PathBuf,
    app: Arc<Mutex<DaemonApp>>,
    mode: String,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    connection_tasks: ConnectionTasks,
    owned_socket: Arc<Mutex<Option<SocketIdentity>>>,
) -> Result<()> {
    // H9: слепого unlink существующего сокета больше НЕТ — single instance
    // подтверждён flock'ом в ensure_single_instance, мёртвый сокет удалён там
    // же только как S_ISSOCK. Файл, появившийся между проверкой и bind,
    // принадлежит выигравшему гонку демону — bind с EADDRINUSE честно
    // сообщит о конкуренции вместо отбирания чужого сокета.
    let listener = UnixListener::bind(&socket_path).with_context(|| {
        format!(
            "failed to bind {} (another daemon may have won the startup race)",
            socket_path.display()
        )
    })?;
    // Сокет только для владельца — режим 0o600 не зависит от umask.
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to set permissions on {}", socket_path.display()))?;
    // H3: фиксируем dev/ino созданного сокета — main удалит его только если
    // путь всё ещё указывает на этот же сокет.
    *owned_socket.lock() = capture_socket_identity(&socket_path);

    let connections = Arc::new(tokio::sync::Semaphore::new(MAX_IPC_CONNECTIONS));
    let mut consecutive_accept_errors = 0usize;

    loop {
        let (mut stream, _) = match listener.accept().await {
            Ok(accepted) => {
                consecutive_accept_errors = 0;
                accepted
            }
            Err(error) => {
                consecutive_accept_errors += 1;
                if accept_error_is_fatal(consecutive_accept_errors) {
                    return Err(error).with_context(|| {
                        format!(
                            "ipc accept failed {consecutive_accept_errors} consecutive times"
                        )
                    });
                }
                warn!(
                    "ipc accept failed ({consecutive_accept_errors}/{MAX_CONSECUTIVE_ACCEPT_ERRORS}): {error}; retrying"
                );
                time::sleep(ACCEPT_ERROR_BACKOFF).await;
                continue;
            }
        };
        let app = app.clone();
        let mode = mode.clone();
        let shutdown_tx = shutdown_tx.clone();
        // Q8: permit берётся до spawn'а задачи соединения; при исчерпании
        // accept ждёт освобождения, не накапливая задачи.
        let permit = match connections.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => break,
        };

        connection_tasks.lock().await.spawn(async move {
            let _permit = permit;
            let mut wants_shutdown = false;
            // H8: режим соединения определяется запросом клиента (framed или
            // legacy-JSON); ответ пишется в том же режиме.
            // Q8: чтение запроса ограничено дедлайном; по истечении
            // соединение закрывается без ответа.
            let response_and_mode = match time::timeout(
                IPC_READ_DEADLINE,
                myswitcher_ipc::read_client_request(&mut stream),
            )
            .await
            {
                Ok(Ok((request, frame_mode))) => {
                    wants_shutdown = matches!(request, ClientRequest::Shutdown);
                    // T3 (c): под мьютексом — только быстрые шаги запроса;
                    // flush выполняется после drop(guard) по dirty-флагу
                    // (M2: снапшот под локом, запись I/O — вне).
                    // Q6: ConvertSelection перехватывается ДО захвата лока:
                    // внешние подпроцессы clipboard (xclip/xsel/wl-paste) идут
                    // без мьютекса DaemonApp, лок берётся лишь на короткие
                    // in-memory шаги — путь ввода не встаёт в очередь за IPC.
                    let (response, needs_flush) = match request {
                        ClientRequest::ConvertSelection => {
                            // M24: clipboard-подпроцессы уходят в blocking-пул;
                            // мьютекс DaemonApp внутри по-прежнему не держится.
                            let app_for_blocking = Arc::clone(&app);
                            match run_blocking_io(move || -> Result<(DaemonResponse, bool)> {
                                Ok(handle_convert_selection_ipc(
                                    &app_for_blocking,
                                    &PlatformSelectionSubprocess,
                                ))
                            })
                            .await
                            {
                                Ok(result) => result,
                                Err(error) => {
                                    error!(
                                        "convert-selection blocking task failed: {error:#}"
                                    );
                                    (
                                        DaemonResponse::Error {
                                            message: error.to_string(),
                                        },
                                        false,
                                    )
                                }
                            }
                        }
                        request => {
                            let mut app = app.lock();
                            app.handle_request(request, &mode)
                        }
                    };
                    if needs_flush {
                        let flushed = { app.lock().take_flush_snapshot() };
                        match flushed {
                            Ok(snapshot) if snapshot.dirty() => {
                                // M24: state/fsync-запись вне async worker'а.
                                if let Err(error) = run_blocking_io(move || {
                                    DaemonApp::write_flush_snapshot(snapshot)
                                })
                                .await
                                {
                                    error!(
                                        "failed to flush daemon state after ipc request: {error:#}"
                                    );
                                    app.lock().last_error = Some(error.to_string());
                                }
                            }
                            Ok(_) => {}
                            Err(error) => {
                                error!(
                                    "failed to snapshot daemon state after ipc request: {error:#}"
                                );
                            }
                        }
                    }
                    (response, frame_mode)
                }
                Ok(Err(error)) => {
                    error!("ipc decode error: {error:#}");
                    (
                        DaemonResponse::Error {
                            message: error.to_string(),
                        },
                        // Ошибка чтения — режима нет; legacy-ответ в EOF-семантике
                        // безопасен для обоих видов клиентов (framed-клиент
                        // увидит ошибку парсинга и разорвёт соединение).
                        myswitcher_ipc::FrameMode::Legacy,
                    )
                }
                Err(_) => {
                    warn!(
                        "ipc connection closed: no request within {:?}",
                        IPC_READ_DEADLINE
                    );
                    return;
                }
            };

            let (response, frame_mode) = response_and_mode;
            // ответ ограничен дедлайном записи — клиент,
            // не читающий ответ, иначе держит слот соединения и семафор до
            // бесконечности (32 таких клиента останавливают accept-цикл).
            // По таймауту соединение закрывается: permit освобождается.
            if let Err(error) = write_daemon_response_with_deadline(
                &mut stream,
                frame_mode,
                &response,
                IPC_WRITE_DEADLINE,
            )
            .await
            {
                error!("ipc write error: {error:#}");
            }

            if wants_shutdown {
                // The Ack is already on the wire; hand control back to main
                // so it runs the same graceful path as on SIGTERM.
                info!("ipc shutdown acknowledged; initiating graceful shutdown");
                let _ = shutdown_tx.send(true);
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use myswitcher_daemon::stats::DaemonStats;
    use myswitcher_ipc::DaemonResponse;
    use tempfile::TempDir;
    use tracing_subscriber::filter::LevelFilter;

    #[test]
    fn config_level_filter_maps_levels_and_falls_back_to_info() {
        assert_eq!(
            config_level_filter("debug").max_level_hint(),
            Some(LevelFilter::DEBUG)
        );
        assert_eq!(
            config_level_filter("error").max_level_hint(),
            Some(LevelFilter::ERROR)
        );
        // Unknown level must not fail daemon start.
        assert_eq!(
            config_level_filter("verbose").max_level_hint(),
            Some(LevelFilter::INFO)
        );
    }

    #[test]
    fn notify_socket_target_parsing_handles_pathname_abstract_and_invalid() {
        assert_eq!(
            parse_notify_socket(OsStr::new("/run/user/1000/notify.sock")),
            Some(NotifySocketTarget::Pathname(
                b"/run/user/1000/notify.sock".to_vec()
            ))
        );
        assert_eq!(
            parse_notify_socket(OsStr::new("@myswitcherd-notify")),
            Some(NotifySocketTarget::Abstract(b"myswitcherd-notify".to_vec()))
        );
        assert_eq!(parse_notify_socket(OsStr::new("")), None);
        assert_eq!(parse_notify_socket(OsStr::new("@")), None);
    }

    #[test]
    fn notify_socket_addr_maps_abstract_and_pathname() {
        let abstract_addr =
            notify_socket_addr(&NotifySocketTarget::Abstract(b"myswitcher-test".to_vec()))
                .expect("abstract notify address must resolve");
        assert_eq!(
            abstract_addr.as_abstract_name(),
            Some(&b"myswitcher-test"[..])
        );

        let path_addr = notify_socket_addr(&NotifySocketTarget::Pathname(
            b"/tmp/myswitcher-notify.sock".to_vec(),
        ))
        .expect("pathname notify address must resolve");
        assert_eq!(
            path_addr.as_pathname(),
            Some(Path::new("/tmp/myswitcher-notify.sock"))
        );
    }

    #[test]
    fn systemd_watchdog_intervals_follow_period_with_one_second_stall_cap() {
        assert_eq!(
            systemd_watchdog_intervals(Duration::from_secs(1)),
            (Duration::from_millis(500), Duration::from_secs(1))
        );
        assert_eq!(
            systemd_watchdog_intervals(Duration::from_secs(5)),
            (Duration::from_millis(2500), Duration::from_secs(1))
        );
        assert_eq!(
            systemd_watchdog_intervals(Duration::from_millis(200)),
            (Duration::from_millis(100), Duration::from_millis(200))
        );
    }

    #[test]
    fn systemd_watchdog_small_usec_stays_below_timeout_and_above_heartbeat_cadence() {
        for raw in ["100000", "150000", "199999", "200000", "399999"] {
            let timeout = Duration::from_micros(raw.parse::<u64>().unwrap());
            if let Some(period) = watchdog::systemd_watchdog_period(Some(raw)) {
                let (check_interval, stall_timeout) = systemd_watchdog_intervals(period);
                assert!(
                    period <= timeout / 2,
                    "WATCHDOG_USEC={raw}us: period {period:?} must stay within half of {timeout:?}"
                );
                assert!(
                    check_interval < timeout,
                    "WATCHDOG_USEC={raw}us: check interval {check_interval:?} must stay below {timeout:?}"
                );
                assert!(
                    stall_timeout < timeout,
                    "WATCHDOG_USEC={raw}us: stall timeout {stall_timeout:?} must stay below {timeout:?}"
                );
                assert!(
                    stall_timeout > watchdog::PROGRESS_PULSE_INTERVAL,
                    "WATCHDOG_USEC={raw}us: stall timeout {stall_timeout:?} must stay above heartbeat cadence"
                );
                assert!(
                    check_interval + stall_timeout < timeout,
                    "WATCHDOG_USEC={raw}us: detection budget must leave time to ping"
                );
            }
        }

        let period =
            watchdog::systemd_watchdog_period(Some("400000")).expect("400ms timeout is supported");
        let timeout = Duration::from_micros(400_000);
        let (check_interval, stall_timeout) = systemd_watchdog_intervals(period);
        assert!(period <= timeout / 2);
        assert!(check_interval < timeout);
        assert!(stall_timeout < timeout);
        assert!(stall_timeout > watchdog::PROGRESS_PULSE_INTERVAL);
        assert!(check_interval + stall_timeout < timeout);

        // Normal WatchdogSec=2s / 6s behavior stays unchanged.
        assert_eq!(
            watchdog::systemd_watchdog_period(Some("2000000")),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            systemd_watchdog_intervals(Duration::from_secs(1)),
            (Duration::from_millis(500), Duration::from_secs(1))
        );
        assert_eq!(
            watchdog::systemd_watchdog_period(Some("6000000")),
            Some(Duration::from_millis(3000))
        );
        assert_eq!(
            systemd_watchdog_intervals(Duration::from_millis(3000)),
            (Duration::from_millis(1500), Duration::from_secs(1))
        );
    }

    /// T5a: временный застой heartbeat лишь приостанавливает WATCHDOG=1;
    /// после восстановления heartbeat пинги возобновляются, иначе systemd
    /// убивает уже оживший демон по WatchdogSec.
    #[test]
    fn systemd_watchdog_pauses_while_stalled_and_resumes_after_heartbeat_recovers() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let temp = TempDir::new().expect("failed to create temp dir");
        let sock_path = temp.path().join("notify.sock");
        let receiver = std::os::unix::net::UnixDatagram::bind(&sock_path)
            .expect("failed to bind notify receiver");
        receiver
            .set_read_timeout(Some(Duration::from_millis(20)))
            .expect("failed to set read timeout");
        let addr = UnixSocketAddr::from_pathname(&sock_path).expect("notify socket address");

        let heartbeat = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let sender = UnixDatagram::unbound().expect("failed to create notify socket");
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let thread = {
            let heartbeat = Arc::clone(&heartbeat);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let _ = started_tx.send(());
                run_systemd_watchdog_loop(
                    sender,
                    addr,
                    Duration::from_millis(100),
                    heartbeat,
                    stop,
                )
            })
        };
        started_rx.recv().expect("watchdog thread did not start");

        let mut buf = [0u8; 64];
        let mut initial_pings = 0usize;
        let initial_deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < initial_deadline {
            if let Ok(n) = receiver.recv(&mut buf) {
                assert_eq!(&buf[..n], SD_NOTIFY_WATCHDOG);
                initial_pings += 1;
            }
        }
        assert!(
            initial_pings >= 1,
            "watchdog loop must send WATCHDOG=1 while heartbeat is healthy"
        );

        let quiet_deadline = Instant::now() + Duration::from_millis(200);
        let mut pings_while_stalled = 0usize;
        while Instant::now() < quiet_deadline {
            if receiver.recv(&mut buf).is_ok() {
                pings_while_stalled += 1;
            }
        }
        assert_eq!(
            pings_while_stalled, 0,
            "watchdog loop must pause WATCHDOG=1 while heartbeat is stalled"
        );

        // Heartbeat recovers; the notifier must resume sending WATCHDOG=1.
        heartbeat.fetch_add(1, Ordering::Relaxed);
        receiver
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("failed to set resume read timeout");
        let resume_deadline = Instant::now() + Duration::from_millis(500);
        let mut resumed = false;
        while Instant::now() < resume_deadline {
            if let Ok(n) = receiver.recv(&mut buf) {
                assert_eq!(&buf[..n], SD_NOTIFY_WATCHDOG);
                resumed = true;
                break;
            }
        }
        stop.store(true, Ordering::Release);
        thread.join().expect("watchdog loop thread panicked");
        assert!(
            resumed,
            "watchdog loop must resume WATCHDOG=1 after heartbeat recovery instead of exiting"
        );
    }

    #[test]
    fn file_log_writer_appends_lines() {
        use tracing_subscriber::fmt::writer::MakeWriter as _;

        let dir = TempDir::new().unwrap();
        let log_path = dir.path().join("myswitcherd.log");

        {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .unwrap();
            let writer = FileLogWriter::new(file);
            let mut handle = writer.make_writer();
            handle.write_all(b"first line\n").unwrap();
            handle.write_all(b"second line\n").unwrap();
        }

        let content = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(content, "first line\nsecond line\n");
    }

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

    fn new_connection_tasks() -> ConnectionTasks {
        Arc::new(tokio::sync::Mutex::new(JoinSet::new()))
    }

    fn new_socket_identity() -> Arc<Mutex<Option<SocketIdentity>>> {
        Arc::new(Mutex::new(None))
    }

    async fn wait_for_socket(socket_path: &std::path::Path) {
        for _ in 0..200 {
            if socket_path.exists() {
                return;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        panic!("ipc server did not bind the socket in time");
    }

    /// Q8: дедлайн чтения IPC и потолок соединений зафиксированы константами,
    /// а сокет после bind получает режим 0o600 независимо от umask.
    #[tokio::test]
    async fn ipc_read_deadline_exists() {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(IPC_READ_DEADLINE, Duration::from_secs(10));
        assert_eq!(MAX_IPC_CONNECTIONS, 32);

        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        let app = Arc::new(Mutex::new(
            DaemonApp::from_config(
                AppConfig::default(),
                paths.config_path.clone(),
                paths.clone(),
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ));

        let socket_path = temp.path().join("perm.sock");
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(run_ipc_server(
            socket_path.clone(),
            app,
            "idle".to_string(),
            shutdown_tx,
            new_connection_tasks(),
            new_socket_identity(),
        ));
        wait_for_socket(&socket_path).await;
        let mode = std::fs::metadata(&socket_path)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "ipc socket must be owner-only");

        server.abort();
        let _ = std::fs::remove_file(&socket_path);
    }

    /// запись ответа ограничена дедлайном — клиент, не
    /// читающий ответ, не может удерживать слот соединения дольше
    /// IPC_WRITE_DEADLINE.
    #[tokio::test]
    async fn ipc_response_write_times_out_when_client_never_reads() {
        let start = Instant::now();
        let (client, mut server) = tokio::net::UnixStream::pair()
            .expect("create unix socket pair");
        // Payload больше суммарных буферов unix-сокета: запись блокируется,
        // пока клиент не читает.
        let response = DaemonResponse::Error {
            message: "x".repeat(512 * 1024),
        };
        let error = write_daemon_response_with_deadline(
            &mut server,
            myswitcher_ipc::FrameMode::Framed,
            &response,
            Duration::from_millis(150),
        )
        .await
        .expect_err("a non-reading client must hit the write deadline");
        assert!(
            error.to_string().contains("timed out"),
            "the error must name the write timeout: {error:#}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the write must fail fast, not hang"
        );
        drop(client);
    }

    /// живой клиент читает ответ — дедлайн не мешает.
    #[tokio::test]
    async fn ipc_response_write_succeeds_for_reading_client() {
        let (mut client, mut server) = tokio::net::UnixStream::pair()
            .expect("create unix socket pair");
        let response = DaemonResponse::Ack {
            message: "ok".to_string(),
        };
        let writer = tokio::spawn(async move {
            write_daemon_response_with_deadline(
                &mut server,
                myswitcher_ipc::FrameMode::Framed,
                &response,
                Duration::from_millis(150),
            )
            .await
        });
        let read_back: DaemonResponse = myswitcher_ipc::read_message_framed(&mut client)
            .await
            .expect("client must read the framed response");
        assert!(matches!(read_back, DaemonResponse::Ack { .. }));
        writer
            .await
            .expect("writer task")
            .expect("write within the deadline must succeed");
    }

    #[tokio::test]
    async fn ipc_shutdown_round_trip_acks_and_fires_shutdown_signal() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");

        let app = Arc::new(Mutex::new(
            DaemonApp::from_config(
                AppConfig::default(),
                paths.config_path.clone(),
                paths.clone(),
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ));

        let socket_path = temp.path().join("test.sock");
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(run_ipc_server(
            socket_path.clone(),
            app.clone(),
            "idle".to_string(),
            shutdown_tx,
            new_connection_tasks(),
            new_socket_identity(),
        ));
        wait_for_socket(&socket_path).await;

        let response = myswitcher_ipc::request(&socket_path, &ClientRequest::Shutdown)
            .await
            .expect("failed to send shutdown request");
        match response {
            DaemonResponse::Ack { message } => {
                assert!(
                    message.contains("shutdown"),
                    "unexpected ack message: {message}"
                );
            }
            other => panic!("expected Ack for shutdown request, got {other:?}"),
        }

        // After the Ack the daemon must leave the accept loop and enter the
        // graceful shutdown path: main observes this channel flipping to true
        // instead of waiting for SIGTERM.
        tokio::time::timeout(Duration::from_secs(5), shutdown_rx.wait_for(|flag| *flag))
            .await
            .expect("shutdown signal did not fire after Ack")
            .expect("shutdown sender was dropped without sending");

        server.abort();
        let _ = std::fs::remove_file(&socket_path);
    }

    #[tokio::test]
    async fn ipc_ping_does_not_fire_shutdown_signal() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");

        let app = Arc::new(Mutex::new(
            DaemonApp::from_config(
                AppConfig::default(),
                paths.config_path.clone(),
                paths.clone(),
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ));

        let socket_path = temp.path().join("test.sock");
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(run_ipc_server(
            socket_path.clone(),
            app.clone(),
            "idle".to_string(),
            shutdown_tx,
            new_connection_tasks(),
            new_socket_identity(),
        ));
        wait_for_socket(&socket_path).await;

        let response = myswitcher_ipc::request(&socket_path, &ClientRequest::Ping)
            .await
            .expect("failed to send ping request");
        assert!(
            matches!(response, DaemonResponse::Pong),
            "expected Pong, got {response:?}"
        );

        // A regular request must keep the daemon running: no shutdown signal.
        assert!(
            tokio::time::timeout(
                Duration::from_millis(500),
                shutdown_rx.wait_for(|flag| *flag)
            )
            .await
            .is_err(),
            "shutdown signal fired for a non-shutdown request"
        );

        server.abort();
        let _ = std::fs::remove_file(&socket_path);
    }

    /// F8: in-flight обработчик IPC-соединения должен дождаться завершения
    /// (и своего flush'а) ДО финального сброса состояния при остановке, а не
    /// обрываться вместе с accept-циклом.
    #[tokio::test]
    async fn shutdown_drains_inflight_handler() {
        let mut tasks = JoinSet::new();
        let log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let handler_log = Arc::clone(&log);
        tasks.spawn(async move {
            handler_log.lock().unwrap().push("handler-started");
            time::sleep(Duration::from_millis(100)).await;
            handler_log.lock().unwrap().push("handler-finished");
        });

        let abandoned = drain_connection_tasks(&mut tasks, Duration::from_secs(2)).await;
        // «Финальный flush», который в main идёт сразу после дренажа.
        log.lock().unwrap().push("final-flush");

        assert_eq!(abandoned, 0);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["handler-started", "handler-finished", "final-flush"],
            "final flush must run only after the slow in-flight handler finishes"
        );
    }

    /// F8: после дренажа JoinSet пуст — ни завершившихся, ни зависших
    /// (прерванных по таймауту) задач соединений не остаётся.
    #[tokio::test]
    async fn shutdown_leaves_no_tasks() {
        // Штатный случай: задачи успевают завершиться до таймаута.
        let mut tasks = JoinSet::new();
        for _ in 0..3 {
            tasks.spawn(async {
                time::sleep(Duration::from_millis(10)).await;
            });
        }
        assert_eq!(
            drain_connection_tasks(&mut tasks, Duration::from_secs(2)).await,
            0
        );
        assert!(
            tasks.is_empty(),
            "join set must be drained empty after shutdown"
        );
        assert!(tasks.join_next().await.is_none());

        // Зависший обработчик: по таймауту прерывается, набор всё равно пуст.
        let mut tasks = JoinSet::new();
        tasks.spawn(async {
            std::future::pending::<()>().await;
        });
        let abandoned = drain_connection_tasks(&mut tasks, Duration::from_millis(50)).await;
        assert_eq!(abandoned, 1);
        assert!(
            tasks.is_empty(),
            "timed-out handler must be aborted and drained"
        );
        assert!(tasks.join_next().await.is_none());
    }

    /// H4: живой/зависший демон держит flock на `<socket>.lock` — вторая
    /// копия не стартует даже без ответа на Ping и не удаляет его сокет.
    #[test]
    fn held_instance_lock_blocks_second_daemon_without_removing_socket() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let socket_path = temp.path().join("live.sock");
        let first = ensure_single_instance(&socket_path)
            .expect("first instance check failed")
            .expect("first instance must acquire the lock");
        // Сокет слушает «зависший» демон (accept никогда не вызывается).
        let listener =
            std::os::unix::net::UnixListener::bind(&socket_path).expect("bind test socket");

        let started = std::time::Instant::now();
        let second = ensure_single_instance(&socket_path).expect("second instance check failed");
        assert!(
            second.is_none(),
            "held instance lock must block a second daemon"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "flock check must not wait for a Ping timeout"
        );
        assert!(socket_path.exists(), "live socket must not be removed");

        drop(second);
        drop(listener);
        drop(first);
        let _ = std::fs::remove_file(&socket_path);
    }

    /// H4: протухший lock-файл без держателя не блокирует старт; мёртвый
    /// сокет удаляется только после получения flock.
    #[test]
    fn stale_lockfile_allows_start_and_dead_socket_is_removed() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let socket_path = temp.path().join("dead.sock");
        let lock_path = instance_lock_path(&socket_path);
        std::fs::write(&lock_path, "stale lock bytes").expect("seed stale lockfile");

        // Биндим и сразу бросаем слушатель: файл сокета остаётся, слушателя нет.
        let listener = std::os::unix::net::UnixListener::bind(&socket_path)
            .expect("failed to bind placeholder socket");
        drop(listener);
        assert!(socket_path.exists());

        let lock = ensure_single_instance(&socket_path)
            .expect("single instance check failed")
            .expect("stale lock must not block startup");
        assert!(!socket_path.exists(), "dead socket file must be removed");
        drop(lock);
    }

    /// H4: обычный файл (не сокет) на пути сокета никогда не удаляется.
    #[test]
    fn non_socket_path_is_never_unlinked() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let socket_path = temp.path().join("not-a-socket");
        std::fs::write(&socket_path, "user data").expect("seed non-socket file");

        let lock = ensure_single_instance(&socket_path)
            .expect("single instance check failed")
            .expect("lock must be acquired");
        assert_eq!(
            std::fs::read_to_string(&socket_path).expect("non-socket file must survive"),
            "user data"
        );
        drop(lock);
    }

    /// H4: свободный путь — старт продолжается без изменений.
    #[test]
    fn absent_socket_proceeds_without_changes() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let socket_path = temp.path().join("absent.sock");

        let lock = ensure_single_instance(&socket_path)
            .expect("single instance check failed")
            .expect("lock must be acquired");
        assert!(!socket_path.exists());
        drop(lock);
    }

    /// H3: канал shutdown не закрывается при падении задачи IPC-сервера
    /// (main держит собственный sender), поэтому смерть сервера не выглядит
    /// как запрос Shutdown; явный send(true) по-прежнему будит main.
    #[tokio::test]
    async fn ipc_shutdown_channel_does_not_fire_on_server_sender_drop() {
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let main_guard = tx.clone();
        let server_tx = tx;
        drop(server_tx);
        assert!(
            time::timeout(Duration::from_millis(50), rx.changed())
                .await
                .is_err(),
            "dropping the server sender must not wake the shutdown path"
        );
        main_guard.send(true).expect("send shutdown");
        assert!(rx.changed().await.is_ok());
        assert!(*rx.borrow());
    }

    /// H3: удаление сокета требует совпадения dev/ino и типа S_ISSOCK;
    /// подменённый обычный файл и отсутствующее владение не трогаются.
    #[test]
    fn socket_cleanup_requires_matching_owned_inode_and_socket_type() {
        let temp = TempDir::new().expect("failed to create temp dir");

        let owned_socket = temp.path().join("owned.sock");
        let listener =
            std::os::unix::net::UnixListener::bind(&owned_socket).expect("bind owned socket");
        let owned = capture_socket_identity(&owned_socket).expect("socket identity");
        assert!(remove_socket_if_owned(&owned_socket, Some(owned)));
        assert!(!owned_socket.exists(), "owned socket must be removed");
        drop(listener);

        let replaced = temp.path().join("replaced.sock");
        let listener =
            std::os::unix::net::UnixListener::bind(&replaced).expect("bind replaced socket");
        let owned = capture_socket_identity(&replaced).expect("socket identity");
        std::fs::remove_file(&replaced).expect("replace socket path");
        std::fs::write(&replaced, "new owner file").expect("write regular file");

        assert!(
            !remove_socket_if_owned(&replaced, Some(owned)),
            "replaced path must not be unlinked"
        );
        assert_eq!(
            std::fs::read_to_string(&replaced).expect("file must survive"),
            "new owner file"
        );
        assert!(!remove_socket_if_owned(&replaced, None));
        assert!(replaced.exists());
        drop(listener);
    }

    #[test]
    fn single_accept_error_is_retried_only_persistent_series_is_fatal() {
        assert!(!accept_error_is_fatal(0));
        assert!(!accept_error_is_fatal(1));
        assert!(!accept_error_is_fatal(MAX_CONSECUTIVE_ACCEPT_ERRORS - 1));
        assert!(accept_error_is_fatal(MAX_CONSECUTIVE_ACCEPT_ERRORS));
    }

    /// M12: зависший поток бэкенда не блокирует shutdown дольше таймаута:
    /// handle отпускается (detach), финальный flush/crash-cleanup продолжаются.
    #[tokio::test]
    async fn bounded_backend_join_detaches_after_timeout() {
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = release_rx.recv_timeout(Duration::from_millis(300));
        });
        let started = std::time::Instant::now();
        let outcome = join_backend_bounded(handle, Duration::from_millis(30)).await;
        assert_eq!(outcome, BoundedJoin::TimedOut);
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "shutdown must not wait for the hung backend thread"
        );
        let _ = release_tx.send(());
    }

    #[tokio::test]
    async fn bounded_backend_join_joins_finished_thread() {
        let handle = std::thread::spawn(|| {});
        let outcome = join_backend_bounded(handle, Duration::from_secs(1)).await;
        assert_eq!(outcome, BoundedJoin::Joined);
    }

    /// M24: blocking-пул ограничен семафором; значения доходят из замыканий,
    /// одновременно выполняется не больше лимита задач.
    #[tokio::test]
    async fn blocking_io_helper_bounds_concurrency_and_returns_values() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc as StdArc;

        let semaphore = StdArc::new(tokio::sync::Semaphore::new(2));
        let active = StdArc::new(AtomicUsize::new(0));
        let max_active = StdArc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for value in 0..8usize {
            let semaphore = StdArc::clone(&semaphore);
            let active = StdArc::clone(&active);
            let max_active = StdArc::clone(&max_active);
            tasks.push(tokio::spawn(async move {
                run_blocking_with(semaphore, move || {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    max_active.fetch_max(current, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(value)
                })
                .await
                .expect("blocking task must succeed")
            }));
        }
        let mut values = Vec::new();
        for task in tasks {
            values.push(task.await.expect("join test task"));
        }
        values.sort_unstable();
        assert_eq!(values, (0..8).collect::<Vec<_>>());
        assert!(
            max_active.load(Ordering::SeqCst) <= 2,
            "blocking concurrency must be bounded by the semaphore"
        );
    }

    /// лог-файл создаётся owner-only (0600) и ужесточается, даже если
    /// ранее существовал с более широкими правами.
    #[test]
    fn log_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().expect("failed to create temp dir");
        let fresh = temp.path().join("fresh.log");
        let _file = open_log_file(&fresh).expect("create log file");
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let preexisting = temp.path().join("preexisting.log");
        std::fs::write(&preexisting, "old\n").expect("seed log file");
        std::fs::set_permissions(&preexisting, std::fs::Permissions::from_mode(0o644))
            .expect("chmod preexisting log");
        let _file = open_log_file(&preexisting).expect("open preexisting log");
        assert_eq!(
            std::fs::metadata(&preexisting)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    // F13: первый старт пишет дефолтный конфиг; существующий файл хелпер
    // не трогает (в т.ч. созданный GUI под локом в окно гонки).
    #[test]
    fn save_default_config_if_absent_writes_default_and_preserves_existing() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let config_path = temp.path().join("config.toml");

        save_default_config_if_absent(&config_path).expect("first-run save failed");
        let written = std::fs::read_to_string(&config_path).expect("config not written");
        let expected_path = temp.path().join("expected.toml");
        AppConfig::default()
            .save(&expected_path)
            .expect("default save failed");
        let expected = std::fs::read_to_string(&expected_path).expect("expected not written");
        assert_eq!(written, expected);

        std::fs::write(&config_path, "sentinel = true\n").expect("seed existing config failed");
        save_default_config_if_absent(&config_path).expect("second save failed");
        let after = std::fs::read_to_string(&config_path).expect("config vanished");
        assert_eq!(after, "sentinel = true\n");
    }

    /// Q6: во время «подпроцесса» ConvertSelection мьютекс DaemonApp
    /// отпущен — повторная попытка захвата (внутри заглушки) успешна.
    /// Раньше IPC-задача держала лок через handle_request на всё время
    /// xclip/wl-paste, и путь ввода вставал в очередь.
    #[test]
    fn mutex_released_during_selection_subprocess() {
        use std::cell::{Cell, RefCell};
        use std::sync::Arc;

        use myswitcher_core::UserRuleTarget;
        use myswitcher_daemon::app::SelectionSubprocess;
        use myswitcher_daemon::selected_text::SelectionBufferOutcome;
        use myswitcher_platform::{ActiveWindowContext, ClipboardResult};

        struct LockCheckingSubprocess {
            app: Arc<Mutex<DaemonApp>>,
            selection: String,
            stored: RefCell<Vec<String>>,
            lock_checks: Cell<usize>,
        }

        impl LockCheckingSubprocess {
            fn assert_mutex_released(&self, phase: &str) {
                match self.app.try_lock() {
                    Some(guard) => {
                        drop(guard);
                        self.lock_checks.set(self.lock_checks.get() + 1);
                    }
                    None => panic!(
                        "DaemonApp mutex must be released while the selection subprocess runs ({phase})"
                    ),
                }
            }
        }

        impl SelectionSubprocess for LockCheckingSubprocess {
            fn capture_selection(&self) -> ClipboardResult<Option<String>> {
                self.assert_mutex_released("capture_selection");
                Ok(Some(self.selection.clone()))
            }

            fn capture_active_window(&self) -> Option<ActiveWindowContext> {
                self.assert_mutex_released("capture_active_window");
                None
            }

            fn store_selection(&self, replacement: &str) -> SelectionBufferOutcome {
                self.assert_mutex_released("store_selection");
                self.stored.borrow_mut().push(replacement.to_string());
                SelectionBufferOutcome::default()
            }
        }

        let temp = TempDir::new().expect("failed to create temp dir");
        let paths = test_paths(temp.path());
        paths.ensure().expect("failed to create test dirs");
        let app = Arc::new(Mutex::new(
            DaemonApp::from_config(
                AppConfig::default(),
                paths.config_path.clone(),
                paths,
                DaemonStats::default(),
            )
            .expect("failed to build daemon app"),
        ));
        // Детерминированное правило: vbh → мир (EN→RU).
        app.lock().engine.user_rules.add("vbh", UserRuleTarget::Ru, 0);
        let subprocess = LockCheckingSubprocess {
            app: Arc::clone(&app),
            selection: "vbh".to_string(),
            stored: RefCell::new(Vec::new()),
            lock_checks: Cell::new(0),
        };

        let (response, dirty) = handle_convert_selection_ipc(app.as_ref(), &subprocess);

        assert_eq!(
            subprocess.lock_checks.get(),
            3,
            "all three external phases must run with the DaemonApp mutex released"
        );
        assert_eq!(*subprocess.stored.borrow(), vec!["мир".to_string()]);
        match response {
            DaemonResponse::SelectedTextConversion { text } => assert_eq!(text, "мир"),
            other => panic!("expected SelectedTextConversion, got {other:?}"),
        }
        assert!(dirty, "selection conversion must mark runtime state dirty");
        assert_eq!(app.lock().stats.selected_text_conversions, 1);
    }
}
