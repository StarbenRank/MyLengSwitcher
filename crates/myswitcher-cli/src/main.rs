use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use myswitcher_config::{load_learning, AppConfig, AppPaths};
use myswitcher_core::{
    keyboard, lexicon, DecisionContext, DecisionEngine, FieldKind, Layout, UserRuleTarget,
};
use myswitcher_ipc::{request, ClientRequest};
use myswitcher_platform::{probe_platform, PlatformDiagnostics, SessionType, SupportLevel};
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
    Shutdown,
    Doctor,
    ToggleAuto {
        enabled: bool,
    },
    /// Добавить правило пользователя (T2.3): слово принудительно
    /// перекладывается в целевую раскладку.
    UserRuleAdd {
        word: String,
        #[arg(long, value_enum, default_value_t = LayoutArg::Ru)]
        target: LayoutArg,
    },
    /// Удалить правило пользователя по слову.
    UserRuleRemove {
        word: String,
    },
    /// Показать правила пользователя.
    UserRuleList,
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

impl From<LayoutArg> for UserRuleTarget {
    fn from(value: LayoutArg) -> Self {
        match value {
            LayoutArg::EnUs => UserRuleTarget::En,
            LayoutArg::Ru => UserRuleTarget::Ru,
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
    // Local commands (convert --local) score tokens with the engine, so the
    // dictionary settings must be applied before the first lookup.
    lexicon::configure(config.dictionaries.lexicon_settings(&paths.data_dir));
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
        Command::Shutdown => {
            let response = request(&socket_path, &ClientRequest::Shutdown).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        Command::Doctor => {
            let diagnostics = probe_platform(config.backend.mode, Some(&config.backend));
            let setup_recommendations = doctor_recommendations(&paths, &diagnostics);
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "portable_mode": paths.portable_mode,
                    "portable_root": paths.portable_root,
                    "config_path": config_path,
                    "socket_path": socket_path,
                    "platform": diagnostics,
                    "setup_recommendations": setup_recommendations,
                }))?
            );
        }
        Command::ToggleAuto { enabled } => {
            let response = request(&socket_path, &ClientRequest::SetAutoSwitch { enabled }).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        // T2.3: CRUD словаря пользователя — только через демона, локального
        // пути нет (хранилище принадлежит демону).
        Command::UserRuleAdd { word, target } => {
            let response = request(
                &socket_path,
                &ClientRequest::UserRuleAdd {
                    word,
                    target: target.into(),
                },
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        Command::UserRuleRemove { word } => {
            let response = request(&socket_path, &ClientRequest::UserRuleRemove { word }).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
        Command::UserRuleList => {
            let response = request(&socket_path, &ClientRequest::UserRuleList).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
        }
    }

    Ok(())
}

fn doctor_recommendations(paths: &AppPaths, diagnostics: &PlatformDiagnostics) -> Vec<String> {
    let mut items = Vec::new();
    let missing_device_access = !diagnostics.evdev_access || !diagnostics.uinput_access;
    let missing_clipboard = !diagnostics.clipboard.available;

    if missing_device_access && missing_clipboard {
        items.push(match install_script_hint(paths, "--full-access") {
            Some(script) => format!(
                "Run `{script}`, then log out and back in so device access and selected-text clipboard support both become available."
            ),
            None => "Install the MySwitcher udev rules, add your account to the `myswitcher` group, install `wl-clipboard` or `xclip`/`xsel`, then log out and back in so device access becomes active for your session.".to_string(),
        });
    } else if missing_device_access {
        items.push(match install_script_hint(paths, "--udev-only") {
            Some(script) => format!(
                "Run `{script}`, then log out and back in so /dev/input and /dev/uinput access becomes active for your session."
            ),
            None => "Install the MySwitcher udev rules, add your account to the `myswitcher` group, then log out and back in so /dev/input and /dev/uinput access becomes active for your session.".to_string(),
        });
    } else if missing_clipboard {
        items.push(match install_script_hint(paths, "--clipboard-only") {
            Some(script) => format!(
                "Run `{script}` or install `wl-clipboard` / `xclip` / `xsel` manually to enable selected-text conversion."
            ),
            None => {
                "Install `wl-clipboard` or `xclip`/`xsel` to enable selected-text conversion."
                    .to_string()
            }
        });
    }

    if diagnostics.session_type == SessionType::Wayland
        && diagnostics.backend.support_level != SupportLevel::Full
        && diagnostics.backend.requires_input_devices
    {
        items.push(
            "Wayland full automation still requires the evdev/uinput path even when compositor or KDE DBus layout switching is already available."
                .to_string(),
        );
    }

    if diagnostics.evdev_access && diagnostics.uinput_access {
        items.push(
            "Enable the user service from the GUI Settings page, or run `systemctl --user enable --now myswitcherd.service` if you want login-time autostart."
                .to_string(),
        );
    }

    if items.is_empty() {
        items
            .push("No missing runtime prerequisites detected for the current backend.".to_string());
    }

    items
}

fn install_script_hint(paths: &AppPaths, mode: &str) -> Option<String> {
    if let Some(root) = &paths.portable_root {
        let portable = root.join("scripts/install-udev-polkit.sh");
        if portable.exists() {
            return Some(format!("pkexec {} {mode}", portable.display()));
        }
    }

    let packaged = PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh");
    if packaged.exists() {
        return Some(format!("pkexec {} {mode}", packaged.display()));
    }

    let cwd_script = PathBuf::from("scripts/install-udev-polkit.sh");
    cwd_script
        .exists()
        .then(|| format!("pkexec {} {mode}", cwd_script.display()))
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
            // K7: --manual — тот же запрос ручной конвертации, что
            // DoubleShift у демона: форсирует переложение в противоположную
            // раскладку, даже если слово валидно в текущей.
            force_relayout: manual,
            ..DecisionContext::default()
        },
    ))
}
