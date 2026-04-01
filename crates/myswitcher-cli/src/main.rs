use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use myswitcher_config::{load_learning, AppConfig, AppPaths};
use myswitcher_core::{keyboard, DecisionContext, DecisionEngine, FieldKind, Layout};
use myswitcher_ipc::{request, ClientRequest};
use myswitcher_platform::probe_platform;
use serde_json::json;

#[derive(Debug, Parser)]
#[command(name = "myswitcher")]
struct Args {
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    ConvertToken {
        token: String,
        #[arg(long)]
        manual: bool,
        #[arg(long)]
        local: bool,
        #[arg(long, value_enum, default_value_t = LayoutArg::EnUs)]
        layout: LayoutArg,
        #[arg(long, value_enum, default_value_t = FieldArg::Normal)]
        field: FieldArg,
    },
    Status,
    Stats,
    Reload,
    Doctor,
    ToggleAuto {
        enabled: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum LayoutArg {
    EnUs,
    Ru,
}

impl From<LayoutArg> for Layout {
    fn from(value: LayoutArg) -> Self {
        match value {
            LayoutArg::EnUs => Layout::EnUs,
            LayoutArg::Ru => Layout::Ru,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FieldArg {
    Normal,
    Terminal,
    CodeEditor,
    Search,
    Password,
    Unknown,
}

impl From<FieldArg> for FieldKind {
    fn from(value: FieldArg) -> Self {
        match value {
            FieldArg::Normal => FieldKind::Normal,
            FieldArg::Terminal => FieldKind::Terminal,
            FieldArg::CodeEditor => FieldKind::CodeEditor,
            FieldArg::Search => FieldKind::Search,
            FieldArg::Password => FieldKind::Password,
            FieldArg::Unknown => FieldKind::Unknown,
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let paths = AppPaths::resolve()?;
    let config_path = args
        .config
        .clone()
        .unwrap_or_else(|| paths.config_path.clone());
    let config = AppConfig::load_or_default(&config_path)?;
    let socket_path = args.socket.clone().unwrap_or_else(|| {
        config
            .backend
            .socket_path
            .clone()
            .unwrap_or_else(|| paths.socket_path.clone())
    });

    match args.command {
        Command::ConvertToken {
            token,
            manual,
            local,
            layout,
            field,
        } => {
            if local || !socket_path.exists() {
                let decision = convert_local(&config, &paths, &token, manual, layout, field)?;
                println!("{}", serde_json::to_string_pretty(&decision)?);
            } else {
                let response = request(
                    &socket_path,
                    &ClientRequest::ConvertToken {
                        token,
                        context: DecisionContext {
                            active_layout: layout.into(),
                            field_kind: field.into(),
                            manual,
                            ..DecisionContext::default()
                        },
                    },
                )
                .await?;
                println!("{}", serde_json::to_string_pretty(&response)?);
            }
        }
        Command::Status => {
            let response = request(&socket_path, &ClientRequest::Status).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        Command::Stats => {
            let response = request(&socket_path, &ClientRequest::Stats).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        Command::Reload => {
            let response = request(&socket_path, &ClientRequest::ReloadConfig).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        Command::Doctor => {
            let diagnostics = probe_platform(config.backend.mode, Some(&config.backend));
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "portable_mode": paths.portable_mode,
                    "portable_root": paths.portable_root,
                    "config_path": config_path,
                    "socket_path": socket_path,
                    "platform": diagnostics,
                }))?
            );
        }
        Command::ToggleAuto { enabled } => {
            let response = request(&socket_path, &ClientRequest::SetAutoSwitch { enabled }).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
    }

    Ok(())
}

fn convert_local(
    config: &AppConfig,
    paths: &AppPaths,
    token: &str,
    manual: bool,
    layout: LayoutArg,
    field: FieldArg,
) -> Result<myswitcher_core::Decision> {
    let learning = load_learning(&paths.learning_path)?;
    let engine = DecisionEngine::new(config.engine_config(), config.exception_set(), learning);

    // P2 FIX: Определяем active_layout автоматически на основе токена если не указано явно
    // Это предотвращает ложную конвертацию когда токен в одной раскладке а layout в другой
    let active_layout = if keyboard::has_cyrillic(token) && !keyboard::has_latin(token) {
        Layout::Ru // Чистая кириллица → Russian layout
    } else if keyboard::has_latin(token) && !keyboard::has_cyrillic(token) {
        Layout::EnUs // Чистая латиница → English layout
    } else {
        layout.into() // Смешанный или явный → используем аргумент
    };

    Ok(engine.decide(
        token,
        &DecisionContext {
            active_layout,
            field_kind: field.into(),
            manual,
            ..DecisionContext::default()
        },
    ))
}
