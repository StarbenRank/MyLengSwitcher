use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use myswitcher_config::{load_learning, AppConfig, AppPaths};
use myswitcher_core::{
    keyboard, lexicon, DecisionContext, DecisionEngine, FieldKind, Layout, UserRuleTarget,
};
use myswitcher_ipc::{request, ClientRequest, DaemonResponse};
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
        #[arg(long, value_enum)]
        layout: Option<LayoutArg>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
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

    // F15: исход команды в код выхода. Печать — как раньше (включая JSON);
    // меняется только процессный код: DaemonResponse::Error и нездоровый
    // doctor завершаются ненулевым кодом, успешные пути — нулём. Пути с `?`
    // выше по-прежнему выходят с кодом 1 через anyhow.
    let mut exit_code = 0;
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
                let remote_request = remote_convert_request(token, manual, layout, field);
                let response = request(&socket_path, &remote_request).await?;
                println!("{}", serde_json::to_string_pretty(&response)?);
                exit_code = response_exit_code(&response);
            }
        }
        Command::Status => {
            let response = request(&socket_path, &ClientRequest::Status).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            exit_code = response_exit_code(&response);
        }
        Command::Stats => {
            let response = request(&socket_path, &ClientRequest::Stats).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            exit_code = response_exit_code(&response);
        }
        Command::Reload => {
            let response = request(&socket_path, &ClientRequest::ReloadConfig).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            exit_code = response_exit_code(&response);
        }
        Command::Shutdown => {
            let response = request(&socket_path, &ClientRequest::Shutdown).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            exit_code = response_exit_code(&response);
        }
        Command::Doctor => {
            let diagnostics = probe_platform(config.backend.mode, Some(&config.backend));
            let setup_recommendations = doctor_recommendations(&diagnostics);
            exit_code = doctor_exit_code(doctor_is_unhealthy(&diagnostics));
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
            exit_code = response_exit_code(&response);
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
            exit_code = response_exit_code(&response);
        }
        Command::UserRuleRemove { word } => {
            let response = request(&socket_path, &ClientRequest::UserRuleRemove { word }).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            exit_code = response_exit_code(&response);
        }
        Command::UserRuleList => {
            let response = request(&socket_path, &ClientRequest::UserRuleList).await?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            exit_code = response_exit_code(&response);
        }
    }

    if exit_code != 0 {
        std::process::exit(exit_code);
    }
    Ok(())
}

/// F15: маппинг ответа демона в код выхода CLI. `Error` — ненулевой код,
/// любой содержательный ответ — 0. Чистая функция: тестируется без демона.
fn response_exit_code(response: &DaemonResponse) -> i32 {
    match response {
        DaemonResponse::Error { .. } => 1,
        _ => 0,
    }
}

/// F15: маппинг вердикта doctor в код выхода CLI.
fn doctor_exit_code(unhealthy: bool) -> i32 {
    if unhealthy {
        1
    } else {
        0
    }
}

/// F15: doctor нездоров, когда бэкенд не поддерживается вовсе либо ему
/// нужны устройства ввода, а доступа к evdev/uinput нет (те же дефициты,
/// что `doctor_recommendations` превращает в setup-подсказки).
fn doctor_is_unhealthy(diagnostics: &PlatformDiagnostics) -> bool {
    diagnostics.backend.support_level == SupportLevel::Unsupported
        || (diagnostics.backend.requires_input_devices
            && (!diagnostics.evdev_access || !diagnostics.uinput_access))
}

fn doctor_recommendations(diagnostics: &PlatformDiagnostics) -> Vec<String> {
    let mut items = Vec::new();
    let missing_device_access = !diagnostics.evdev_access || !diagnostics.uinput_access;
    let missing_clipboard = !diagnostics.clipboard.available;

    if missing_device_access && missing_clipboard {
        items.push(match install_script_hint("--full-access") {
            Some(script) => format!(
                "Run `{script}`, then log out and back in so device access and selected-text clipboard support both become available."
            ),
            None => "Install the MySwitcher udev rules, add your account to the `myswitcher` group, install `wl-clipboard` or `xclip`/`xsel`, then log out and back in so device access becomes active for your session.".to_string(),
        });
    } else if missing_device_access {
        items.push(match install_script_hint("--udev-only") {
            Some(script) => format!(
                "Run `{script}`, then log out and back in so /dev/input and /dev/uinput access becomes active for your session."
            ),
            None => "Install the MySwitcher udev rules, add your account to the `myswitcher` group, then log out and back in so /dev/input and /dev/uinput access becomes active for your session.".to_string(),
        });
    } else if missing_clipboard {
        items.push(match install_script_hint("--clipboard-only") {
            Some(script) => format!(
                "Run `{script}` or install `wl-clipboard` / `xclip` / `xsel` manually to enable selected-text conversion."
            ),
            None => {
                "Install `wl-clipboard` or `xclip`/`xsel` to enable selected-text conversion."
                    .to_string()
            }
        });
    }

    // X1: guard'ы полей работают только при доступной identity активного окна.
    let window_identity_missing =
        diagnostics.session_type == SessionType::Wayland && !diagnostics.backend.active_window_info;

    // Условие ниже — про недоступный захват/переключение; когда «неполная»
    // поддержка объясняется только отсутствием identity окна, подсказка про
    // evdev/uinput вводила бы в заблуждение (захват уже есть).
    if diagnostics.session_type == SessionType::Wayland
        && diagnostics.backend.support_level != SupportLevel::Full
        && diagnostics.backend.requires_input_devices
        && !(window_identity_missing && diagnostics.backend.raw_input_capture)
    {
        items.push(
            "Wayland full automation still requires the evdev/uinput path even when compositor or KDE DBus layout switching is already available."
                .to_string(),
        );
    }

    if window_identity_missing && diagnostics.backend.requires_input_devices {
        items.push(
            "This compositor does not expose the active window (neither zwlr_foreign_toplevel_manager_v1 nor org_kde_plasma_window_management): terminal/editor field guards and per-app exceptions are OFF, auto-replacement will also run in terminals, editors and password fields."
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

/// Filesystem kind relevant to helper trust validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptFileKind {
    Regular,
    Symlink,
    Directory,
    Other,
}

/// Metadata consumed by the pure helper-trust validator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScriptMetadata {
    uid: u32,
    mode: u32,
    kind: ScriptFileKind,
}

/// Installed absolute helper candidates for `doctor` hints: exe-prefix share
/// dir first, then the standard packaged/installer share dirs. Never emits
/// cwd-relative, env (`MYSWITCHER_PORTABLE_ROOT`) or user-owned checkout paths,
/// matching the GUI pkexec trust boundary (security hardening 2026-12-19).
fn install_script_candidates_for(exe_path: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(prefix) = exe_path
        .and_then(|path| path.parent())
        .and_then(|bin_dir| bin_dir.parent())
    {
        candidates.push(prefix.join("share/myswitcher/install-udev-polkit.sh"));
    }
    for share_dir in ["/usr/local/share/myswitcher", "/usr/share/myswitcher"] {
        let candidate = PathBuf::from(share_dir).join("install-udev-polkit.sh");
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

fn install_script_candidates() -> Vec<PathBuf> {
    install_script_candidates_for(std::env::current_exe().ok().as_deref())
}

fn script_metadata(path: &Path) -> Option<ScriptMetadata> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::symlink_metadata(path).ok()?;
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        ScriptFileKind::Symlink
    } else if file_type.is_file() {
        ScriptFileKind::Regular
    } else if file_type.is_dir() {
        ScriptFileKind::Directory
    } else {
        ScriptFileKind::Other
    };
    Some(ScriptMetadata {
        uid: metadata.uid(),
        mode: metadata.mode() & 0o7777,
        kind,
    })
}

/// Pure trust validator: absolute path, regular non-symlink file, root-owned,
/// not group/world writable, and every ancestor directory root-owned and not
/// group/world writable. Metadata is injected for hermetic tests.
fn validate_trusted_script_metadata<F>(path: &Path, metadata: F) -> bool
where
    F: Fn(&Path) -> Option<ScriptMetadata>,
{
    if !path.is_absolute() {
        return false;
    }
    let Some(candidate) = metadata(path) else {
        return false;
    };
    if candidate.kind != ScriptFileKind::Regular
        || candidate.uid != 0
        || candidate.mode & 0o022 != 0
    {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    for ancestor in parent.ancestors() {
        let Some(dir) = metadata(ancestor) else {
            return false;
        };
        if dir.kind != ScriptFileKind::Directory || dir.uid != 0 || dir.mode & 0o022 != 0 {
            return false;
        }
    }
    true
}

fn install_script_hint(mode: &str) -> Option<String> {
    install_script_candidates()
        .into_iter()
        .find(|candidate| validate_trusted_script_metadata(candidate, script_metadata))
        .map(|script| format!("pkexec {} {mode}", script.display()))
}

/// F16: прогресс прогрева лексикона в процессе CLI. Локальная конвертация
/// раньше платила за холодную загрузку словарей и построение
/// Levenshtein-индекса на первой команде; теперь `convert_local` прогревает
/// словарь один раз до первой конвертации. `OnceLock` гарантирует
/// единственный вызов `lexicon::warmup()` (сам warmup в core тоже
/// идемпотентен через Lazy/OnceCell).
static LEXICON_WARMED: OnceLock<()> = OnceLock::new();

/// Тестовый счётчик реальных вызовов `lexicon::warmup()` (F16).
#[cfg(test)]
static WARMUP_RUNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// F16: однократный прогрев словарей и индекса автокоррекции для локального
/// пути CLI; повторные вызовы — no-op без повторной сборки.
fn warmup_lexicon_once() {
    LEXICON_WARMED.get_or_init(|| {
        #[cfg(test)]
        WARMUP_RUNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        lexicon::warmup();
    });
}

/// Effective active layout for the local `convert --local` path.
///
/// An explicit `--layout` always wins, including for pure-script tokens. When
/// no layout was supplied, preserve the historical auto-detection: pure
/// Cyrillic without Latin -> Ru, pure Latin without Cyrillic -> EnUs, and
/// mixed or letterless tokens -> EnUs.
fn local_active_layout(token: &str, explicit: Option<LayoutArg>) -> Layout {
    if let Some(layout) = explicit {
        return layout.into();
    }
    if keyboard::has_cyrillic(token) && !keyboard::has_latin(token) {
        Layout::Ru
    } else {
        Layout::EnUs
    }
}

/// Builds the IPC request for the remote `convert-token` path.
///
/// The remote daemon must see the same auto-detected active layout as the
/// local path when `--layout` is omitted (pure Cyrillic -> Ru, pure Latin or
/// mixed/letterless -> EnUs); an explicit `--layout` always wins. `manual`
/// and `field` are forwarded unchanged.
fn remote_convert_request(
    token: String,
    manual: bool,
    layout: Option<LayoutArg>,
    field: FieldArg,
) -> ClientRequest {
    let active_layout = local_active_layout(&token, layout);
    ClientRequest::ConvertToken {
        token,
        context: DecisionContext {
            active_layout,
            field_kind: field.into(),
            manual,
            ..DecisionContext::default()
        },
    }
}

fn convert_local(
    config: &AppConfig,
    paths: &AppPaths,
    token: &str,
    manual: bool,
    layout: Option<LayoutArg>,
    field: FieldArg,
) -> Result<myswitcher_core::Decision> {
    // F16: прогрев до первой конвертации — первая команда не платит за
    // загрузку словарей и построение Levenshtein-индекса.
    warmup_lexicon_once();
    let learning = load_learning(&paths.learning_path)?;
    let engine = DecisionEngine::new(config.engine_config(), config.exception_set(), learning);

    // P2 FIX: без явного --layout active_layout определяется по токену, чтобы
    // не конвертировать слово не из той раскладки; явный флаг всегда главнее.
    let active_layout = local_active_layout(token, layout);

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

#[cfg(test)]
mod tests {
    use super::*;

    // F15: ответ демона с ошибкой — ненулевой код выхода, содержательные
    // ответы — ноль.
    #[test]
    fn response_exit_code_maps_error_to_nonzero_and_ok_to_zero() {
        assert_eq!(
            response_exit_code(&DaemonResponse::Error {
                message: "boom".to_string()
            }),
            1
        );
        assert_eq!(response_exit_code(&DaemonResponse::Pong), 0);
        assert_eq!(
            response_exit_code(&DaemonResponse::Ack {
                message: "ok".to_string()
            }),
            0
        );
    }

    // F15: нездоровый doctor — ненулевой код, здоровый — ноль.
    #[test]
    fn doctor_exit_code_maps_unhealthy_to_nonzero() {
        assert_eq!(doctor_exit_code(true), 1);
        assert_eq!(doctor_exit_code(false), 0);
    }

    // F16: прогрев CLI идемпотентен — повторный вызов не запускает
    // повторную сборку словарей/Levenshtein-индекса.
    #[test]
    fn f16_cli_warmup_idempotent() {
        warmup_lexicon_once();
        let after_first = WARMUP_RUNS.load(std::sync::atomic::Ordering::SeqCst);
        warmup_lexicon_once();
        let after_second = WARMUP_RUNS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(after_first, 1, "first warmup must build once");
        assert_eq!(
            after_second, after_first,
            "second warmup must not trigger a rebuild"
        );
        assert_eq!(after_second, 1, "exactly one lexicon warmup per process");
    }

    #[test]
    fn local_active_layout_explicit_flag_always_wins() {
        // Pure Latin token.
        assert_eq!(local_active_layout("ghbdtn", None), Layout::EnUs);
        assert_eq!(
            local_active_layout("ghbdtn", Some(LayoutArg::Ru)),
            Layout::Ru
        );
        assert_eq!(
            local_active_layout("ghbdtn", Some(LayoutArg::EnUs)),
            Layout::EnUs
        );

        // Pure Cyrillic token.
        assert_eq!(local_active_layout("привет", None), Layout::Ru);
        assert_eq!(
            local_active_layout("привет", Some(LayoutArg::EnUs)),
            Layout::EnUs
        );
        assert_eq!(
            local_active_layout("привет", Some(LayoutArg::Ru)),
            Layout::Ru
        );

        // Mixed scripts.
        assert_eq!(local_active_layout("ghbdtnпривет", None), Layout::EnUs);
        assert_eq!(
            local_active_layout("ghbdtnпривет", Some(LayoutArg::Ru)),
            Layout::Ru
        );

        // No letters at all (digits/punctuation).
        assert_eq!(local_active_layout("12345!?", None), Layout::EnUs);
        assert_eq!(
            local_active_layout("12345!?", Some(LayoutArg::Ru)),
            Layout::Ru
        );
    }

    #[test]
    fn remote_convert_token_request_uses_local_active_layout_auto_rule() {
        fn request_token_and_context(
            token: &str,
            manual: bool,
            layout: Option<LayoutArg>,
            field: FieldArg,
        ) -> (String, DecisionContext) {
            match remote_convert_request(token.to_string(), manual, layout, field) {
                ClientRequest::ConvertToken { token, context } => (token, context),
                other => panic!("unexpected remote request: {other:?}"),
            }
        }

        // Pure Cyrillic without --layout must follow auto-detection (Ru),
        // matching the local path instead of hard-defaulting to EnUs.
        let (token, cyrillic) =
            request_token_and_context("привет", false, None, FieldArg::Normal);
        assert_eq!(token, "привет");
        assert_eq!(cyrillic.active_layout, Layout::Ru);
        assert!(!cyrillic.manual);
        assert_eq!(cyrillic.field_kind, FieldKind::Normal);

        // Pure Latin follows auto-detection.
        let (_, latin) = request_token_and_context("ghbdtn", false, None, FieldArg::Normal);
        assert_eq!(latin.active_layout, Layout::EnUs);

        // Mixed scripts and letterless tokens keep the local rule default.
        for token in ["ghbdtnпривет", "12345!?"] {
            let (_, mixed) = request_token_and_context(
                token,
                true,
                None,
                FieldArg::CodeEditor,
            );
            assert_eq!(
                mixed.active_layout,
                local_active_layout(token, None),
                "remote auto layout must equal local rule for {token:?}"
            );
            assert!(mixed.manual, "manual flag must be preserved");
            assert_eq!(mixed.field_kind, FieldKind::CodeEditor);
        }

        // Explicit --layout always wins, even over pure-script auto-detection.
        let (_, forced_en) =
            request_token_and_context("привет", false, Some(LayoutArg::EnUs), FieldArg::Normal);
        assert_eq!(forced_en.active_layout, Layout::EnUs);
        let (_, forced_ru) =
            request_token_and_context("ghbdtn", false, Some(LayoutArg::Ru), FieldArg::Terminal);
        assert_eq!(forced_ru.active_layout, Layout::Ru);
        assert_eq!(forced_ru.field_kind, FieldKind::Terminal);
    }

    #[test]
    fn trusted_script_metadata_validates_root_owned_file_and_ancestors() {
        let candidate = Path::new("/usr/share/myswitcher/install-udev-polkit.sh");
        let root_file = ScriptMetadata {
            uid: 0,
            mode: 0o755,
            kind: ScriptFileKind::Regular,
        };
        let root_dir = ScriptMetadata {
            uid: 0,
            mode: 0o755,
            kind: ScriptFileKind::Directory,
        };
        let valid = |path: &Path| {
            Some(if path == candidate {
                root_file
            } else {
                root_dir
            })
        };
        assert!(validate_trusted_script_metadata(candidate, valid));
        assert!(!validate_trusted_script_metadata(
            Path::new("scripts/install-udev-polkit.sh"),
            valid
        ));
        assert!(!validate_trusted_script_metadata(
            candidate,
            |path: &Path| {
                let mut meta = valid(path)?;
                if path == candidate {
                    meta.uid = 1000;
                }
                Some(meta)
            }
        ));
        assert!(!validate_trusted_script_metadata(candidate, |path: &Path| {
            let mut meta = valid(path)?;
            if path == candidate {
                meta.mode = 0o777;
            }
            Some(meta)
        }));
        assert!(!validate_trusted_script_metadata(candidate, |path: &Path| {
            let mut meta = valid(path)?;
            if path == candidate {
                meta.kind = ScriptFileKind::Symlink;
            }
            Some(meta)
        }));
        assert!(!validate_trusted_script_metadata(candidate, |path: &Path| {
            let mut meta = valid(path)?;
            if path == Path::new("/usr/share") {
                meta.mode = 0o777;
            }
            Some(meta)
        }));
        assert!(!validate_trusted_script_metadata(candidate, |_path: &Path| None));
    }

    #[test]
    fn doctor_install_hints_use_only_installed_absolute_candidates() {
        let local = install_script_candidates_for(Some(Path::new("/usr/local/bin/myswitcher")));
        assert_eq!(
            local,
            vec![
                PathBuf::from("/usr/local/share/myswitcher/install-udev-polkit.sh"),
                PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh"),
            ]
        );
        let custom = install_script_candidates_for(Some(Path::new("/opt/ms/bin/myswitcher")));
        assert_eq!(
            custom,
            vec![
                PathBuf::from("/opt/ms/share/myswitcher/install-udev-polkit.sh"),
                PathBuf::from("/usr/local/share/myswitcher/install-udev-polkit.sh"),
                PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh"),
            ]
        );
        for candidate in custom.iter().chain(local.iter()) {
            assert!(
                candidate.is_absolute(),
                "doctor hint candidate must be absolute: {candidate:?}"
            );
            assert!(
                !candidate.to_string_lossy().contains("scripts/install-udev-polkit.sh"),
                "checkout/cwd/portable scripts must not be suggested: {candidate:?}"
            );
        }
        let none = install_script_candidates_for(None);
        assert_eq!(
            none,
            vec![
                PathBuf::from("/usr/local/share/myswitcher/install-udev-polkit.sh"),
                PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh"),
            ]
        );
    }
}
