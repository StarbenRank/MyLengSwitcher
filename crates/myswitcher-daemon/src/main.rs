use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use myswitcher_config::{load_json_or_default, AppConfig, AppPaths, BackendMode, DebugConfig};
use myswitcher_core::lexicon;
use myswitcher_daemon::{
    app::DaemonApp, crash_recovery::CrashRecoveryManager, interactive::spawn_backend_thread,
    stats::DaemonStats,
};
use myswitcher_ipc::{read_message, write_message, ClientRequest, DaemonResponse};
use myswitcher_platform::StdinDemoBackend;
use parking_lot::Mutex;
use tokio::{
    net::UnixListener,
    signal,
    signal::unix::{signal as unix_signal, SignalKind},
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

/// T4.3: сколько ждать ответа на Ping от демона, уже слушающего сокет.
const SINGLE_INSTANCE_PING_TIMEOUT: Duration = Duration::from_secs(2);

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
    if !config_path.exists() {
        AppConfig::default().save(&config_path)?;
    }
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

    // T4.3: single instance — если сокет занят живым демоном, логируем
    // «уже запущен» и выходим с кодом 0, не создавая вторую копию.
    // Мёртвый сокет удаляется, и старт продолжается.
    if !ensure_single_instance(&socket_path, SINGLE_INSTANCE_PING_TIMEOUT).await? {
        return Ok(());
    }

    // T3 (e): прогрев словарей до старта бэкенда (аудит C18): холодная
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
    let crash_manager = CrashRecoveryManager::new(paths.state_dir.clone());

    // Check for previous crash. T4.3: состояние запоминается до создания
    // DaemonApp, чтобы восстановить auto_switch_enabled из crash-state.
    let previous_crash_state = if crash_manager.has_crash_state()? {
        let crash_state = crash_manager.load_crash_state()?;
        if let Some(state) = &crash_state {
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
        crash_state
    } else {
        None
    };

    let stats = load_json_or_default::<DaemonStats>(&paths.stats_path)?;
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
        if let Some(state) = &previous_crash_state {
            if app.restore_from_crash_state(state) {
                info!("restored auto_switch={} from crash state", app.auto_switch);
            }
        }
    }

    // Set to true by the IPC server after a ClientRequest::Shutdown has been
    // acknowledged, so main can run the same graceful path as SIGTERM.
    let (ipc_shutdown_tx, mut ipc_shutdown_rx) = tokio::sync::watch::channel(false);

    let server = tokio::spawn(run_ipc_server(
        socket_path.clone(),
        app.clone(),
        args.mode.as_str().to_string(),
        ipc_shutdown_tx,
    ));

    let configured_backend_mode = { app.lock().config.backend.mode };
    let effective_backend_mode = match args.mode {
        RunMode::Configured => Some(configured_backend_mode),
        RunMode::Idle => None,
        RunMode::StdinDemo => Some(BackendMode::StdinDemo),
    };

    if matches!(effective_backend_mode, Some(BackendMode::StdinDemo)) {
        let mut backend = StdinDemoBackend;
        let input = backend.read_text()?;
        if !input.is_empty() {
            let corrected = {
                let mut app = app.lock();
                app.process_text_stream(&input)
            };
            print!("{corrected}");
            {
                let mut app = app.lock();
                app.flush_dirty()?;
            }
        }
        // T4 (b): пустой ввод (EOF без символов) — корректное завершение
        // демона в stdin-demo режиме, а не простой с пустым бэкендом.
        server.abort();
        let _ = std::fs::remove_file(&socket_path);
        return Ok(());
    } else if let Some(preferred_mode) = effective_backend_mode {
        if let Err(error) = spawn_backend_thread(app.clone(), preferred_mode, backend_stop.clone())
        {
            error!("failed to start interactive backend: {error:#}");
            let mut guard = app.lock();
            guard.last_error = Some(error.to_string());
            guard.set_backend("backend-error", preferred_mode);
        }
    }

    info!("myswitcherd is running; socket={}", socket_path.display());

    // Start periodic crash state saving with proper shutdown handling
    let crash_save_app = app.clone();
    let crash_save_manager = Arc::new(crash_manager);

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
                        let mut app = crash_save_app.lock();
                        if let Err(error) = app.save_crash_state(&crash_save_manager) {
                            error!("failed to save crash state: {error:#}");
                        }
                        if let Err(error) = app.flush_dirty() {
                            error!("failed to flush daemon state: {error:#}");
                            app.last_error = Some(error.to_string());
                        }
                    }
                    _ = training.tick() => {
                        let mut app = crash_save_app.lock();
                        let trained = app.engine.train_pending_feedback();
                        if trained > 0 {
                            app.mark_runtime_dirty();
                            if let Err(error) = app.flush_dirty() {
                                error!("failed to persist tiny model after training: {error:#}");
                                app.last_error = Some(error.to_string());
                            } else {
                                info!("applied {trained} pending tiny-model feedback samples");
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
        _ = ipc_shutdown_rx.changed() => {
            info!("received shutdown request over IPC");
        }
    }

    // Graceful shutdown
    backend_stop.store(true, std::sync::atomic::Ordering::Relaxed);

    // Save final state before clearing crash state
    {
        let mut app = app.lock();
        if let Err(error) = app.flush_dirty() {
            error!("failed to persist state on shutdown: {error:#}");
        }
        // Clear crash state on graceful shutdown
        if let Err(error) = crash_save_manager.clear_crash_state() {
            warn!("failed to clear crash state on shutdown: {error:#}");
        }
    }

    // Stop periodic save task gracefully
    let _ = stop_tx.send(()); // Send stop signal
    save_handle.await.ok();

    server.abort();
    let _ = std::fs::remove_file(&socket_path);
    info!("myswitcherd shutdown complete");
    Ok(())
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
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(FileLogWriter::new(file))
        .init();
    Ok(())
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

/// T4.3: результат проверки существующего файла Unix-сокета при старте.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExistingSocket {
    /// Файла нет — сокет свободен, старт продолжается.
    Absent,
    /// Файл есть, но никто не ответил на Ping — мёртвый сокет удалён,
    /// старт продолжается.
    StaleRemoved,
    /// На Ping ответил живой демон — вторую копию не запускаем.
    AliveDaemon,
}

/// T4.3: проверка занятого Unix-сокета. Если файл сокета существует — шлём
/// Ping с таймаутом `ping_timeout`: ответ означает, что демон уже работает;
/// тишина или ошибка соединения означают мёртвый сокет, который удаляется,
/// чтобы `UnixListener::bind` смог занять путь.
async fn check_existing_socket(
    socket_path: &Path,
    ping_timeout: Duration,
) -> Result<ExistingSocket> {
    if !socket_path.exists() {
        return Ok(ExistingSocket::Absent);
    }

    match tokio::time::timeout(
        ping_timeout,
        myswitcher_ipc::request(socket_path, &ClientRequest::Ping),
    )
    .await
    {
        // Любой осмысленный ответ — за сокетом кто-то живой: не отбираем его.
        Ok(Ok(_)) => Ok(ExistingSocket::AliveDaemon),
        // Таймаут, отказ в соединении или ошибка чтения — сокет мёртв.
        Ok(Err(_)) | Err(_) => {
            remove_stale_socket(socket_path)?;
            Ok(ExistingSocket::StaleRemoved)
        }
    }
}

/// Удаление мёртвого файла сокета; исчезновение между `exists()` и
/// `remove_file` ошибкой не считается.
fn remove_stale_socket(socket_path: &Path) -> Result<()> {
    match std::fs::remove_file(socket_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to remove stale socket {}", socket_path.display())),
    }
}

/// T4.3: single instance демона. `Ok(false)` — на сокете уже живой демон,
/// вторая копия не запускается (выход с кодом 0); `Ok(true)` — старт
/// продолжается (сокет свободен или мёртвый файл удалён).
async fn ensure_single_instance(socket_path: &Path, ping_timeout: Duration) -> Result<bool> {
    match check_existing_socket(socket_path, ping_timeout).await? {
        ExistingSocket::Absent => Ok(true),
        ExistingSocket::StaleRemoved => {
            warn!(
                "removed stale socket {} (no daemon answered ping)",
                socket_path.display()
            );
            Ok(true)
        }
        ExistingSocket::AliveDaemon => {
            info!(
                "myswitcherd is already running on {}; not starting a second copy",
                socket_path.display()
            );
            Ok(false)
        }
    }
}

async fn run_ipc_server(
    socket_path: PathBuf,
    app: Arc<Mutex<DaemonApp>>,
    mode: String,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
) -> Result<()> {
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("failed to bind {}", socket_path.display()))?;

    loop {
        let (mut stream, _) = listener.accept().await?;
        let app = app.clone();
        let mode = mode.clone();
        let shutdown_tx = shutdown_tx.clone();

        tokio::spawn(async move {
            let mut wants_shutdown = false;
            let response = match read_message::<ClientRequest>(&mut stream).await {
                Ok(request) => {
                    wants_shutdown = matches!(request, ClientRequest::Shutdown);
                    // T3 (c): под мьютексом — только быстрые шаги запроса.
                    // flush_dirty (5 синхронных JSON-записей) выполняется после
                    // drop(guard) по возвращённому dirty-флагу — как предписывает
                    // комментарий app.rs («persist() after releasing any locks»);
                    // мьютекс демона больше не держится на дисковом I/O в
                    // обработчике запроса.
                    let (response, needs_flush) = {
                        let mut app = app.lock();
                        app.handle_request(request, &mode)
                    };
                    if needs_flush {
                        let mut app = app.lock();
                        if let Err(error) = app.flush_dirty() {
                            error!("failed to flush daemon state after ipc request: {error:#}");
                            app.last_error = Some(error.to_string());
                        }
                    }
                    response
                }
                Err(error) => {
                    error!("ipc decode error: {error:#}");
                    DaemonResponse::Error {
                        message: error.to_string(),
                    }
                }
            };

            if let Err(error) = write_message(&mut stream, &response).await {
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
}

#[cfg(test)]
mod tests {
    use super::*;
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

    async fn wait_for_socket(socket_path: &std::path::Path) {
        for _ in 0..200 {
            if socket_path.exists() {
                return;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
        panic!("ipc server did not bind the socket in time");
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

    /// Приёмка T4.3: занятый живой сокет → «уже запущен», выход без старта
    /// (ensure_single_instance = false), файл сокета не удаляется.
    #[tokio::test]
    async fn busy_live_socket_blocks_second_daemon_start() {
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

        let socket_path = temp.path().join("live.sock");
        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(run_ipc_server(
            socket_path.clone(),
            app.clone(),
            "idle".to_string(),
            shutdown_tx,
        ));
        wait_for_socket(&socket_path).await;

        let may_start = ensure_single_instance(&socket_path, Duration::from_secs(2))
            .await
            .expect("single instance check failed");
        assert!(!may_start, "live socket must block a second daemon");
        assert!(socket_path.exists(), "live socket must not be removed");

        server.abort();
        let _ = std::fs::remove_file(&socket_path);
    }

    /// T4.3: мёртвый сокет (файл есть, слушателя нет) удаляется — старт
    /// продолжается.
    #[tokio::test]
    async fn dead_socket_is_removed_and_start_proceeds() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let socket_path = temp.path().join("dead.sock");

        // Биндим и сразу бросаем слушатель: файл остаётся, ответа нет.
        let listener = std::os::unix::net::UnixListener::bind(&socket_path)
            .expect("failed to bind placeholder socket");
        drop(listener);
        assert!(socket_path.exists());

        let may_start = ensure_single_instance(&socket_path, Duration::from_millis(500))
            .await
            .expect("single instance check failed");
        assert!(may_start, "dead socket must not block startup");
        assert!(!socket_path.exists(), "stale socket file must be removed");
    }

    /// T4.3: свободный путь — старт продолжается без изменений.
    #[tokio::test]
    async fn absent_socket_proceeds_without_changes() {
        let temp = TempDir::new().expect("failed to create temp dir");
        let socket_path = temp.path().join("absent.sock");

        let may_start = ensure_single_instance(&socket_path, Duration::from_millis(100))
            .await
            .expect("single instance check failed");
        assert!(may_start);
        assert!(!socket_path.exists());
    }
}
