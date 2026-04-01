use std::{
    path::PathBuf,
    sync::{atomic::AtomicBool, Arc},
    time::Duration,
};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use myswitcher_config::{load_json_or_default, AppConfig, AppPaths, BackendMode};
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
const CRASH_SAVE_INTERVAL: Duration = Duration::from_secs(5);

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let args = Args::parse();
    let paths = AppPaths::resolve()?;
    paths.ensure()?;

    // Initialize crash recovery manager
    let crash_manager = CrashRecoveryManager::new(paths.state_dir.clone());

    // Check for previous crash
    if crash_manager.has_crash_state()? {
        if let Some(crash_state) = crash_manager.load_crash_state()? {
            warn!(
                "crash detected: previous session ended at {}, layout={:?}, backend={}",
                crash_state.timestamp, crash_state.active_layout, crash_state.backend_name
            );
            info!(
                "crash stats: corrections={}, keystrokes={}, false_positives={}, uptime={}s",
                crash_state.stats.total_corrections,
                crash_state.stats.total_keystrokes,
                crash_state.stats.false_positives,
                crash_state.stats.uptime_seconds
            );
        }
    }

    let config_path = args
        .config
        .clone()
        .unwrap_or_else(|| paths.config_path.clone());
    if !config_path.exists() {
        AppConfig::default().save(&config_path)?;
    }

    let stats = load_json_or_default::<DaemonStats>(&paths.stats_path)?;
    let app = Arc::new(Mutex::new(DaemonApp::load(
        config_path.clone(),
        paths.clone(),
        stats,
    )?));
    let backend_stop = Arc::new(AtomicBool::new(false));

    let socket_path = {
        let app = app.lock();
        app.config
            .backend
            .socket_path
            .clone()
            .unwrap_or_else(|| app.paths.socket_path.clone())
    };

    {
        let mut app = app.lock();
        app.set_backend_name(args.mode.as_str());
    }

    let server = tokio::spawn(run_ipc_server(
        socket_path.clone(),
        app.clone(),
        args.mode.as_str().to_string(),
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
            server.abort();
            let _ = std::fs::remove_file(&socket_path);
            return Ok(());
        }
    } else if let Some(preferred_mode) = effective_backend_mode {
        if let Err(error) = spawn_backend_thread(app.clone(), preferred_mode, backend_stop.clone())
        {
            error!("failed to start interactive backend: {error:#}");
            let mut guard = app.lock();
            guard.last_error = Some(error.to_string());
            guard.set_backend_name("backend-error");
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

async fn run_ipc_server(
    socket_path: PathBuf,
    app: Arc<Mutex<DaemonApp>>,
    mode: String,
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

        tokio::spawn(async move {
            let response = match read_message::<ClientRequest>(&mut stream).await {
                Ok(request) => {
                    let response = {
                        let mut app = app.lock();
                        app.handle_request(request, &mode)
                    };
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
        });
    }
}
