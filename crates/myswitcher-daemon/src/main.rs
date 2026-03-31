mod app;
mod interactive;
mod stats;

use std::{
    path::PathBuf,
    sync::{atomic::AtomicBool, Arc},
};

use anyhow::{Context, Result};
use app::DaemonApp;
use clap::{Parser, ValueEnum};
use interactive::spawn_backend_thread;
use myswitcher_config::{load_json_or_default, AppConfig, AppPaths, BackendMode};
use myswitcher_ipc::{read_message, write_message, ClientRequest, DaemonResponse};
use myswitcher_platform::StdinDemoBackend;
use parking_lot::Mutex;
use tokio::{net::UnixListener, signal};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

use crate::stats::DaemonStats;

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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let args = Args::parse();
    let paths = AppPaths::resolve()?;
    paths.ensure()?;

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
                let app = app.lock();
                app.persist()?;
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
    signal::ctrl_c()
        .await
        .context("failed to wait for ctrl-c")?;
    backend_stop.store(true, std::sync::atomic::Ordering::Relaxed);

    {
        let app = app.lock();
        app.persist()?;
    }

    server.abort();
    let _ = std::fs::remove_file(&socket_path);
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
