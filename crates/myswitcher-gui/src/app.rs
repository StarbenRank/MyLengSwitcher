use std::{
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    sync::Arc,
};

use anyhow::{anyhow, bail, Context, Result};
use crate::daemon_ctl;
use crate::design::{self, IconKind};
use crate::localize::{bi, bool_word, tr};
use crate::poller::{
    self, auto_switch_epoch_current, bump_auto_switch_epoch, new_auto_switch_epoch, request_status,
    AutoSwitchEpoch, GuiPoller, PollUpdate,
};
use crate::settings;
use crate::theme::{self, Palette};
use crate::tray::{self, TrayAction};
use crate::viewmodel::ScreenPage;
use eframe::egui::{self, Color32, RichText};
use myswitcher_config::{AppConfig, AppPaths, BackendMode, GuiTheme, UiLanguage};
use myswitcher_core::{UserRule, UserRuleTarget};
use myswitcher_ipc::{request, ClientRequest, DaemonResponse, DaemonStatus, StatsSnapshot};
use myswitcher_platform::{probe_platform, PlatformDiagnostics};
use tokio::runtime::Runtime;
use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIcon, TrayIconBuilder,
};

#[cfg(test)] mod layout_probe;
const SERVICE_NAME: &str = daemon_ctl::SERVICE_UNIT;

/// Default initial inner window size when `gui_state.toml` has no saved size.
const DEFAULT_WINDOW_WIDTH: f32 = 860.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 700.0;
/// Minimum inner window side (also used as the egui min_inner_size).
pub(crate) const MIN_WINDOW_SIDE: f32 = 520.0;
/// Upper clamp for restored window dimensions (sane fallback for corrupt or
/// absurd values from a hand-edited gui_state.toml).
const MAX_WINDOW_WIDTH: f32 = 3840.0;
const MAX_WINDOW_HEIGHT: f32 = 2160.0;
/// Throttle for persisting viewport size changes to gui_state.toml.
const GUI_STATE_SAVE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(750);
/// Bounded wait for Ping/status after master power actions.
const POWER_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);
/// Width of the redesigned left navigation sidebar.
const SIDEBAR_WIDTH: f32 = 190.0;
/// Comfortable maximum width of the centered page content column.
const SHELL_CONTENT_MAX_WIDTH: f32 = 820.0;
/// Height of the thin bottom message/status bar.
const STATUS_BAR_HEIGHT: f32 = 34.0;

/// Outer rectangles of the three shell panels after shell layout.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ShellPanels {
    pub(crate) sidebar: egui::Rect,
    pub(crate) status_bar: egui::Rect,
    pub(crate) central: egui::Rect,
}

/// Maps a navigation page to its painter-drawn sidebar icon.
fn page_icon(page: ScreenPage) -> IconKind {
    match page {
        ScreenPage::Home => IconKind::Home,
        ScreenPage::Features => IconKind::Features,
        ScreenPage::Advanced => IconKind::Advanced,
        ScreenPage::Diagnostics => IconKind::Diagnostics,
        ScreenPage::About => IconKind::About,
    }
}

/// Restores the visible page from persisted GUI-only state.
fn page_from_gui_state(state: &crate::state::GuiState) -> ScreenPage {
    ScreenPage::from_str(&state.last_screen)
}

/// Records the selected page as the persisted `last_screen` identifier.
fn set_page_in_gui_state(state: &mut crate::state::GuiState, page: ScreenPage) {
    state.last_screen = page.as_str().to_string();
}

/// Legacy pure predicate (tested); the live close routing uses [`CloseAction`]
/// with [`close_action`].
#[cfg(test)]
fn should_hide_on_close(close_to_tray: bool, quit_requested: bool) -> bool {
    close_to_tray && !quit_requested
}

/// Effective close action:
/// - `HideWindow` on X11 with a tray (ViewportCommand::Visible works there);
/// - `HandoffToTray` on Wayland when close-to-tray is enabled: winit's Wayland
///   `set_visible` is a no-op, so the window closes and main spawns a
///   tray-only background process (`--tray-only`) to keep the tray icon alive;
/// - `Quit` when Quit was requested / close-to-tray disabled / no tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseAction {
    HideWindow,
    HandoffToTray,
    Quit,
}

fn close_action(
    close_to_tray: bool,
    quit_requested: bool,
    tray_available: bool,
    wayland: bool,
) -> CloseAction {
    if quit_requested || !close_to_tray || !tray_available {
        CloseAction::Quit
    } else if wayland {
        CloseAction::HandoffToTray
    } else {
        CloseAction::HideWindow
    }
}

/// Set by the viewport close handler when the window should close but a
/// tray-only background process must take over the tray icon; consumed by
/// `main` after `eframe::run_native` returns.
static TRAY_HANDOFF: AtomicBool = AtomicBool::new(false);

/// Reads and clears the close-to-tray handoff request from `main`.
pub(crate) fn take_tray_handoff() -> bool {
    TRAY_HANDOFF.swap(false, Ordering::SeqCst)
}

/// Whether the GUI runs in a Wayland session (where winit cannot hide or
/// unminimize windows in tray-only mode).
pub(crate) fn is_wayland_session() -> bool {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return true;
    }
    std::env::var("XDG_SESSION_TYPE")
        .map(|value| value.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false)
}

/// Status-bar text color for the current message severity.
fn message_color(message_type: MessageType, palette: Palette) -> Color32 {
    match message_type {
        MessageType::Success => palette.green,
        MessageType::Error => palette.red,
        MessageType::Info => palette.muted,
    }
}

/// Computes `(content_width, left_margin)` for the centered page column:
/// capped at `SHELL_CONTENT_MAX_WIDTH` and centered in wider windows.
fn shell_content_column(available_width: f32) -> (f32, f32) {
    let width = available_width.clamp(0.0, SHELL_CONTENT_MAX_WIDTH);
    let margin = ((available_width - width) * 0.5).max(0.0);
    (width, margin)
}

/// Computes the initial inner window size from persisted GUI state:
/// defaults to ~860x700, clamps to sane bounds, min 520x520.
pub(crate) fn initial_window_size(width: Option<f32>, height: Option<f32>) -> [f32; 2] {
    [
        sanitize_window_dimension(width, DEFAULT_WINDOW_WIDTH, MAX_WINDOW_WIDTH),
        sanitize_window_dimension(height, DEFAULT_WINDOW_HEIGHT, MAX_WINDOW_HEIGHT),
    ]
}

fn sanitize_window_dimension(value: Option<f32>, default: f32, max: f32) -> f32 {
    match value {
        Some(value) if value.is_finite() => value.clamp(MIN_WINDOW_SIDE, max),
        _ => default,
    }
}

/// Path of the GUI-only state file inside the app state directory.
fn gui_state_path(paths: &AppPaths) -> PathBuf {
    crate::state::state_path_in(&paths.state_dir)
}

/// XDG autostart path from an explicit config home (testable pure helper).
#[cfg(test)]
fn gui_autostart_path_from_config_home(config_home: Option<PathBuf>) -> Option<PathBuf> {
    config_home.map(|base| crate::autostart::autostart_path_in(&base))
}

/// Backend/startup config changes that require a daemon restart. Kept as a
/// thin delegate to the single shared implementation in `config_bridge`.
#[cfg(test)]
fn backend_restart_required_fields(before: &AppConfig, after: &AppConfig) -> Vec<&'static str> {
    crate::config_bridge::restart_required_fields(before, after)
}

/// Pure power-path decision: use `systemctl --user` when a unit is
/// installed/available or the service is enabled/running; otherwise fall
/// back to the portable/socket + GUI child lifecycle.
fn power_prefers_systemd(
    unit_installed: bool,
    service_enabled: bool,
    service_running: bool,
) -> bool {
    unit_installed || service_enabled || service_running
}

/// T4.3: single-instance флаг GUI-процесса — процесс уже порождал демона.
/// Пока подпроцесс жив или флаг не сброшен его смертью, повторные попытки
/// не плодят второй копии демона из этого же процесса.
static GUI_SPAWNED_DAEMON: AtomicBool = AtomicBool::new(false);

/// T4.3: можно ли этому GUI-процессу породить подпроцесс демона. Живой
/// демон на сокете (`daemon_alive`) делает старт не нужным — GUI просто
/// подключается; поднятый single-instance флаг запрещает второй подпроцесс.
fn may_spawn_daemon(spawn_flag: bool, daemon_alive: bool) -> bool {
    !daemon_alive && !spawn_flag
}

/// правило «ошибка запроса статуса ⇒ демона нет»: Err превращается
/// в Ok(None), Ok(status) — в Ok(Some(status)). Чистая функция — путь
/// отказа тестируется без окна и без живого демона.
fn status_after_result(result: Result<DaemonStatus>) -> Result<Option<DaemonStatus>> {
    Ok(result.ok())
}

/// F19: правило опроса статистики — успех заменяет снимок, отказ сохраняет
/// ПОСЛЕДНИЙ ХОРОШИЙ снимок и возвращает ошибку текста для баннера
/// `message` (тот же паттерн, что у статуса: путь отказа виден, а не
/// глотается вызывающим `let _ =`). Чистая функция — тестируется без окна
/// и без живого демона. Возврат: (снимок после обработки, ошибка опроса).
fn stats_after_result(
    result: Result<DaemonResponse>,
    previous: &Option<StatsSnapshot>,
) -> (Option<StatsSnapshot>, Option<String>) {
    match result {
        Ok(DaemonResponse::Stats(stats)) => (Some(stats), None),
        Ok(DaemonResponse::Error { message }) => (
            previous.clone(),
            Some(format!("daemon error response to Stats: {message}")),
        ),
        Ok(other) => (
            previous.clone(),
            Some(format!("unexpected response to Stats: {other:?}")),
        ),
        Err(error) => (previous.clone(), Some(format!("{error:#}"))),
    }
}

/// Q2/H4: офлайн-запись тумблера auto_switch (демон мёртв). GUI — единственный
/// писатель и пишет ТОЛЬКО owned-путь; read-merge-write лок берёт сам
/// `save_owned_only` (единственный flock на путь конфига). Внешний
/// `lock_config_writes` здесь НЕ берётся: flock привязан к open-file-
/// description, и второй flock на том же sidecar-локе в том же процессе
/// несовместим — save_owned_only открыл бы лок заново и упёрся в
/// `CONFIG_LOCK_WAIT_TIMEOUT`.
fn save_auto_switch_offline(
    config: &mut AppConfig,
    config_snapshot: &mut AppConfig,
    config_path: &Path,
    enabled: bool,
    epoch: &AtomicU64,
) -> Result<()> {
    config.general.auto_switch = enabled;
    // локальная мутация сразу сдвигает эпоху, чтобы уже
    // летящий Status-запрос со старым снимком не перетёр свежее значение.
    bump_auto_switch_epoch(epoch);
    config.save_owned_only(config_path, &["general.auto_switch"])?;
    config_snapshot.general.auto_switch = enabled;
    Ok(())
}

/// применить `status.auto_switch` к зеркалу GUI только если
/// Status-запрос стартовал не раньше последнего локального переключения
/// (`status_epoch >= current_epoch`). Устаревший ответ (запрос начат до
/// локального переключения) оставляет свежее локальное значение в обоих
/// `config` и `config_snapshot` нетронутым — split-brain исключён. Свежий
/// ответ зеркалируется в оба поля, чтобы merge-save не считал опрошенное
/// значение локальной правкой GUI. Возвращает true, если значение применено.
fn apply_status_auto_switch(
    config: &mut AppConfig,
    config_snapshot: &mut AppConfig,
    status_auto_switch: bool,
    status_epoch: u64,
    epoch: &AtomicU64,
) -> bool {
    if status_epoch >= auto_switch_epoch_current(epoch) {
        config.general.auto_switch = status_auto_switch;
        config_snapshot.general.auto_switch = status_auto_switch;
        true
    } else {
        false
    }
}

/// событие диалога подтверждения «Remove All Traces» — результат
/// нажатий кнопки запуска и кнопок самого диалога за один кадр.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoveTracesDialogEvent {
    /// Кнопка «Remove All Traces» на странице настроек.
    ButtonClicked,
    /// Кнопка «Cancel» в диалоге.
    CancelClicked,
    /// Красная кнопка подтверждения в диалоге.
    ConfirmClicked,
    /// В этом кадре пользователь ничего не нажимал.
    None,
}

/// чистая машина состояний диалога подтверждения: вход — открыт ли
/// диалог сейчас и что произошло за кадр; выход — (диалог остаётся открыт,
/// запускать очистку). Cancel/Confirm всегда закрывают диалог; Confirm
/// запускает очистку только из открытого диалога.
pub(crate) fn remove_traces_dialog_next(
    dialog_open: bool,
    event: RemoveTracesDialogEvent,
) -> (bool, bool) {
    match event {
        RemoveTracesDialogEvent::ButtonClicked => (true, false),
        RemoveTracesDialogEvent::CancelClicked => (false, false),
        RemoveTracesDialogEvent::ConfirmClicked => (false, dialog_open),
        RemoveTracesDialogEvent::None => (dialog_open, false),
    }
}

/// остановить демонов перед удалением следов. Сначала graceful
/// Shutdown по сокету (ошибка игнорируется — демона может не быть) и ожидание
/// исчезновения сокет-файла до 3 с (тот же цикл, что в bootstrap при
/// устаревшем демоне); затем убить подпроцесс, поднятый этим GUI-процессом,
/// и сбросить single-instance флаг. Возвращает предупреждения для итогового
/// сообщения clean_uninstall_traces.
#[cfg(test)]
fn stop_daemons_before_uninstall(
    runtime: &Runtime,
    socket_path: &Path,
    child: &mut Option<std::process::Child>,
) -> Vec<String> {
    let warnings = daemon_ctl::stop_daemons(runtime, socket_path, child);
    *child = None;
    GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
    warnings
}

/// Linux: jiffies в секунду (USER_HZ), константа ядра.
const CLOCK_TICKS_PER_SECOND: u64 = 100;

/// starttime процесса (поле 22 /proc/<pid>/stat) в jiffies от загрузки:
/// парсим всё после закрывающей скобки comm (она может содержать пробелы),
/// starttime — 20-е поле от state.
fn parse_stat_starttime(stat: &str) -> Option<u64> {
    let tail = stat.rsplit_once(')')?.1.split_whitespace().collect::<Vec<_>>();
    tail.get(19)?.parse().ok()
}

/// btime (секунды эпохи загрузки) из /proc/stat.
fn parse_btime(proc_stat: &str) -> Option<u64> {
    proc_stat.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        (parts.next()? == "btime").then(|| parts.next()?.parse().ok())?
    })
}

/// Секунды эпохи: время старта процесса `pid` (None — процесс исчез или
/// procfs недоступен).
fn process_start_epoch(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let ticks = parse_stat_starttime(&stat)?;
    let proc_stat = std::fs::read_to_string("/proc/stat").ok()?;
    let btime = parse_btime(&proc_stat)?;
    Some(btime + ticks / CLOCK_TICKS_PER_SECOND)
}

/// Отрезает суффикс « (deleted)», который readlink добавляет к пути
/// перезаписанного или удалённого бинаря. Чистый хелпер для теста.
fn strip_deleted_suffix(exe: PathBuf) -> PathBuf {
    let stripped = exe
        .to_string_lossy()
        .strip_suffix(" (deleted)")
        .map(PathBuf::from);
    stripped.unwrap_or(exe)
}

/// Работающие процессы демона: (pid, очищенный путь exe). Суффикс
/// « (deleted)» снимается до сравнения имени и до metadata — metadata
/// берётся по пути (новый файл), что и даёт признак устаревания.
fn find_running_daemon_pids() -> Vec<(u32, PathBuf)> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(raw_exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
            continue;
        };
        let exe = strip_deleted_suffix(raw_exe);
        if exe.file_name().and_then(|n| n.to_str()) == Some("myswitcherd") {
            found.push((pid, exe));
        }
    }
    found
}

/// Запущенный демон устарел: mtime его бинаря новее времени старта процесса
/// (бинарь пересобран, а процесс живёт со старым кодом в памяти).
/// `None` — демона нет или procfs/метаданные недоступны.
/// Нечитаемый процесс пропускается: уже найденный признак устаревания не
/// теряется из-за одного исчезнувшего pid.
fn running_daemon_is_stale() -> Option<bool> {
    let pids = find_running_daemon_pids();
    if pids.is_empty() {
        return None;
    }
    let mut any_stale = false;
    for (pid, exe) in pids {
        let Some(start) = process_start_epoch(pid) else {
            continue;
        };
        let Some(mtime_secs) = std::fs::metadata(exe)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
        else {
            continue;
        };
        if daemon_binary_is_stale(mtime_secs, start) {
            any_stale = true;
        }
    }
    Some(any_stale)
}

/// Признак устаревания: бинарь пересобран позже старта процесса.
fn daemon_binary_is_stale(binary_mtime_epoch_secs: u64, process_start_epoch_secs: u64) -> bool {
    binary_mtime_epoch_secs > process_start_epoch_secs
}

/// минимальный интервал между локальными probe_platform.
/// Сам probe процессы не спавнит (скан PATH + открытие /dev-узлов), но
/// выполняет файловый I/O; при живом демоне свежая диагностика и так
/// приходит раз в секунду по IPC.
const LOCAL_PLATFORM_CACHE: std::time::Duration = std::time::Duration::from_secs(2);

/// считать ли кеш локальной диагностики платформы свежим.
/// `None` (ещё не считали) — не свежий; иначе свеж, пока не истёк
/// LOCAL_PLATFORM_CACHE с последнего проба.
fn local_probe_cache_fresh(
    last_refreshed: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    last_refreshed.is_some_and(|t| now.duration_since(t) < LOCAL_PLATFORM_CACHE)
}

/// Статус установки udev rules
#[derive(Debug, Clone, Default)]
pub(crate) struct UdevStatus {
    pub(crate) rules_installed: bool,
    pub(crate) user_in_group: bool,
    pub(crate) session_in_group: bool,
    pub(crate) relogin_required: bool,
    pub(crate) details: String,
}

/// Статус сервиса
#[derive(Debug, Clone, Default)]
pub(crate) struct ServiceStatus {
    pub(crate) installed: bool,
    pub(crate) enabled: bool,
    pub(crate) running: bool,
}

/// Флаг для асинхронной установки udev
struct InstallInProgress(Arc<AtomicBool>);

impl InstallInProgress {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
}

/// Хендлы чекбоксов минимального tray-меню (Power, Auto-switch) — нужны,
/// чтобы галочки отражали актуальное состояние (см. `sync_tray_checks`), и
/// переиспользуются tray-only фоновым процессом.
pub(crate) struct TrayHandles {
    pub(crate) power: CheckMenuItem,
    pub(crate) auto: CheckMenuItem,
}

pub struct MySwitcherGui {
    pub(crate) runtime: Runtime,
    pub(crate) paths: AppPaths,
    pub(crate) config_path: PathBuf,
    pub(crate) socket_path: PathBuf,
    pub(crate) config: AppConfig,
    /// Гонка конфига C2: снимок после последней загрузки/сохранения GUI —
    /// база для merge при записи (`save_config_merged`): на диск переносятся
    /// только поля, изменённые GUI относительно этого снимка, чужие правки
    /// (демон/хоткей/ручные) не затираются.
    pub(crate) config_snapshot: AppConfig,
    pub(crate) page: ScreenPage,
    pub(crate) daemon_status: Option<DaemonStatus>,
    pub(crate) local_platform: PlatformDiagnostics,
    /// когда последний раз считался локальный probe_platform.
    /// При простое GUI платформу не пересчитывает — при живом демоне
    /// PlatformDiagnostics приходит раз в секунду по IPC
    /// (DaemonStatus.platform, ipc/lib.rs) и зеркалируется в local_platform;
    /// локальный probe — только по явному действию на Setup и не чаще
    /// LOCAL_PLATFORM_CACHE.
    local_platform_refreshed: Option<std::time::Instant>,
    pub(crate) stats_snapshot: Option<StatsSnapshot>,
    /// F19: последний опрос статистики упал — баннер `message` показывает
    /// эту ошибку; флаг нужен, чтобы следующий успешный опрос снял именно
    /// её, а не чужое сообщение об ошибке.
    pub(crate) stats_poll_failed: bool,
    pub(crate) message: String,
    pub(crate) message_type: MessageType,
    pub(crate) udev_status: UdevStatus,
    pub(crate) service_status: ServiceStatus,
    install_in_progress: InstallInProgress,
    // T3.2: буферы редакторов настроек и кеш списка правил пользователя.
    pub(crate) new_exception_app: String,
    pub(crate) new_rule_word: String,
    pub(crate) new_rule_target: UserRuleTarget,
    pub(crate) user_rules: Option<Vec<UserRule>>,
    /// Черновик редактора «Профили приложений» (app_profiles): текстовые
    /// буферы строк; числа парсятся только на Apply — ошибка уходит в баннер
    /// `message`, паники исключены. Reset и успешный Apply пересинхронизируют
    /// черновик с `self.config.app_profiles`.
    pub(crate) app_profiles_draft: Vec<settings::ProfileDraft>,
    _tray: Option<TrayIcon>,
    tray_menu: Option<TrayHandles>,
    pub(crate) daemon_process: Option<std::process::Child>,
    /// открыт ли модальный диалог подтверждения «Remove All Traces».
    /// Кнопка на странице настроек только поднимает флаг; саму очистку
    /// запускает красная кнопка диалога (см. show_remove_traces_confirmation).
    pub(crate) confirm_remove_traces: bool,
    /// M25: фоновый single-flight опрос Status/Stats — `update()` больше не
    /// блокирует UI на IPC-запросах (см. poller.rs).
    pub(crate) poller: Option<GuiPoller>,
    /// монотонная эпоха локальных изменений `auto_switch`,
    /// общая с поллером (он снимает её на старте Status-запроса).
    pub(crate) auto_switch_epoch: AutoSwitchEpoch,
    /// T3.4 + M21: кеш системной тёмной темы; фоновый опрос с интервалом
    /// 5 с и single-flight, только при `gui.theme = system`.
    pub(crate) system_dark: bool,
    pub(crate) theme_probe: theme::SystemThemeProbe,
    /// GUI-only persisted state (`<state_dir>/gui_state.toml`), separate from
    /// `AppConfig` and the protected default config template.
    pub(crate) gui_state: crate::state::GuiState,
    /// `--minimized` (autostart at login): hide to tray after the first frame.
    pub(crate) start_minimized: bool,
    /// Held single-instance lock + show-window socket guard for the primary GUI.
    pub(crate) single_instance: Option<crate::single_instance::SingleInstance>,
    /// Config fields changed since the running daemon started that require
    /// a daemon restart (computed by `config_bridge::restart_required_fields`).
    pub(crate) restart_required: Vec<String>,
    /// Configuration the currently running daemon started with (baseline for
    /// `restart_required`; updated on daemon start/restart and after saves).
    daemon_running_config: AppConfig,
    /// Set after Remove All Traces so the still-open GUI never recreates
    /// `<state_dir>/gui_state.toml` on window resize or exit.
    trace_cleanup_done: bool,
    /// A second launch (or tray action) asked to bring the window to front.
    pub(crate) show_window_pending: bool,
    /// Set only when Quit is chosen from the tray; normal window close hides
    /// to the tray when `gui_state.close_to_tray` is enabled. Public so the
    /// tray/main lane can request an actual quit.
    pub(crate) quit_requested: bool,
    /// Throttle for persisting window size changes from the viewport.
    last_gui_state_save: Option<std::time::Instant>,
    /// Window size changed since the last throttled save.
    gui_state_dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum MessageType {
    #[default]
    Info,
    Success,
    Error,
}

/// Builds the shared status-banner message for a `ConvertSelection` response.
/// Used by both the Home quick action and the tray action so the banner is
/// consistent and never echoes sensitive converted text.
pub(crate) fn selection_conversion_banner(
    lang: UiLanguage,
    text: &str,
) -> (String, MessageType) {
    if text.is_empty() {
        (
            bi(
                lang,
                "Nothing selected to convert.",
                "Нет выделения для исправления.",
            )
            .to_string(),
            MessageType::Info,
        )
    } else {
        (
            bi(lang, "Selection converted.", "Выделение исправлено.").to_string(),
            MessageType::Success,
        )
    }
}

impl MySwitcherGui {
    pub fn bootstrap(start_minimized: bool) -> Result<Self> {
        let runtime = Runtime::new().context("failed to create tokio runtime for GUI")?;
        let paths = AppPaths::resolve()?;
        paths.ensure()?;

        let config_path = paths.config_path.clone();
        let config = AppConfig::load_or_default(&config_path)?;
        let socket_path = socket_path_for_config(&config, &paths);
        let gui_state = crate::state::load(&gui_state_path(&paths));
        let page = page_from_gui_state(&gui_state);
        // единственный локальный probe_platform за bootstrap.
        // Раньше он дублировался ещё дважды (повторно после init tray и внутри
        // refresh_setup_state); теперь кеш помечается свежим, и
        // refresh_setup_state переиспользует этот снимок.
        let local_platform = probe_platform(config.backend.mode, Some(&config.backend));

        let mut gui = Self {
            runtime,
            paths: paths.clone(),
            config_path,
            socket_path,
            config: config.clone(),
            config_snapshot: config.clone(),
            daemon_running_config: config,
            page,
            daemon_status: None,
            local_platform,
            local_platform_refreshed: Some(std::time::Instant::now()),
            stats_snapshot: None,
            stats_poll_failed: false,
            message: String::new(),
            message_type: MessageType::Info,
            udev_status: UdevStatus::default(),
            service_status: ServiceStatus::default(),
            install_in_progress: InstallInProgress::new(),
            new_exception_app: String::new(),
            new_rule_word: String::new(),
            new_rule_target: UserRuleTarget::Ru,
            user_rules: None,
            app_profiles_draft: Vec::new(),
            _tray: None,
            tray_menu: None,
            daemon_process: None,
            confirm_remove_traces: false,
            poller: None,
            auto_switch_epoch: new_auto_switch_epoch(),
            system_dark: false,
            theme_probe: theme::SystemThemeProbe::new(),
            gui_state,
            start_minimized,
            single_instance: None,
            restart_required: Vec::new(),
            trace_cleanup_done: false,
            show_window_pending: false,
            quit_requested: false,
            last_gui_state_save: None,
            gui_state_dirty: false,
        };

        // Черновик app_profiles стартует из загруженного конфига (редактор
        // виден сразу; Apply/Reset — пути пересинхронизации).
        gui.app_profiles_draft = settings::profiles_to_drafts(&gui.config.app_profiles);

        // T3.4: tray-меню с тумблерами; недоступность tray (headless-сессия)
        // не мешает работе окна настроек.
        if let Ok((icon, handles)) = init_tray(gui.config.gui.language, &gui.config) {
            gui._tray = Some(icon);
            gui.tray_menu = Some(handles);
        }

        // Проверка статуса при запуске (probe переиспользуется из кеша выше)
        gui.refresh_setup_state();
        let _ = gui.refresh_status();
        let _ = gui.refresh_stats();

        // Если демон не отвечает — запустить его автоматически. T4.3:
        // при живом демоне GUI просто подключается (выше), а single-instance
        // флаг не даёт процессу плодить подпроцессы демона.
        // Сеанс 2026-11-14: живой демон мог быть запущен из устаревшего бинаря
        // (пересборка не перезапускает процесс) — тест шёл со старой логикой.
        // Бинарь новее процесса ⇒ graceful-перезапуск (Shutdown → старт заново).
        if gui.daemon_status.is_some() && running_daemon_is_stale() == Some(true) {
            gui.message = "Daemon binary was rebuilt — restarting daemon.".to_string();
            gui.message_type = MessageType::Info;
            if let Err(error) = gui
                .runtime
                .block_on(request(&gui.socket_path, &ClientRequest::Shutdown))
            {
                eprintln!("stale-daemon shutdown request failed: {error:#}");
            }
            // Ждём завершения (сокет удаляется при graceful-shutdown) до 3 с.
            for _ in 0..30 {
                if !gui.socket_path.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
            // перечитать статус после shutdown-цикла — иначе старый
            // Some(...) блокировал повторный старт демона ниже. Ошибка
            // опроса игнорируется: именно она означает «демона больше нет»
            // (None), а ответил другой экземпляр — Some(..) и старт не нужен.
            let _ = gui.refresh_status();
        }
        if may_spawn_daemon(
            GUI_SPAWNED_DAEMON.load(Ordering::SeqCst),
            gui.daemon_status.is_some(),
        ) {
            gui.start_daemon_preferred();
            let _ = gui.refresh_stats();
        }

        // Проверка первого запуска
        gui.check_first_run();
        if gui._tray.is_none() {
            let lang = gui.config.gui.language;
            gui.message = bi(
                lang,
                "System tray is unavailable; the window stays visible and closing it exits.",
                "Системный трей недоступен; окно остаётся видимым, а закрытие завершает программу.",
            )
            .to_string();
            gui.message_type = MessageType::Info;
        }

        // M21: первый фоновый опрос системной темы (только для `system`).
        let _ = gui.theme_probe.poll(
            theme::system_theme_probe_needed(gui.config.gui.theme),
            std::time::Instant::now(),
        );
        // M25: периодический опрос Status/Stats уходит в фоновый воркер.
        gui.restart_poller();

        Ok(gui)
    }

    /// Проверка первого запуска - показать диалог если нужно
    fn check_first_run(&mut self) {
        if !self.udev_status.rules_installed
            || !self.udev_status.user_in_group
            || !self.local_platform.clipboard.available
        {
            self.message = tr(self.config.gui.language, "portable_mode_ready").to_string();
            self.message_type = MessageType::Info;
        }
    }

    pub(crate) fn refresh_setup_state(&mut self) {
        self.probe_local_platform(false);
        self.refresh_udev_status();
        self.refresh_service_status();
    }

    /// локальный probe_platform — только по явному действию на
    /// Setup-странице (обновить диагностику, завершение установки) и не чаще
    /// LOCAL_PLATFORM_CACHE: проверка читает /dev/input, /dev/uinput и сканирует
    /// PATH. `force=true` — после установки, меняющей доступ (udev/clipboard):
    /// нужен пост-установочный снимок, минуя интервал кеша.
    pub(crate) fn probe_local_platform(&mut self, force: bool) {
        if !force
            && local_probe_cache_fresh(self.local_platform_refreshed, std::time::Instant::now())
        {
            return;
        }
        self.local_platform = probe_platform(self.config.backend.mode, Some(&self.config.backend));
        self.local_platform_refreshed = Some(std::time::Instant::now());
    }

    /// Обновление статуса udev rules
    pub(crate) fn refresh_udev_status(&mut self) {
        let lang = self.config.gui.language;
        let rules_path = [
            Path::new("/etc/udev/rules.d/99-myswitcher.rules"),
            Path::new("/usr/lib/udev/rules.d/99-myswitcher.rules"),
            Path::new("/lib/udev/rules.d/99-myswitcher.rules"),
        ]
        .into_iter()
        .find(|path| path.exists());
        let rules_installed = rules_path.is_some();

        let user_name = current_user_name();
        let user_in_group = user_name
            .as_deref()
            .map(|user| check_account_group_membership(user, "myswitcher"))
            .unwrap_or(false);
        let session_in_group = check_session_group_membership("myswitcher");
        let relogin_required = user_in_group && !session_in_group;

        let mut details = vec![];
        details.push(format!(
            "{}: {}",
            tr(lang, "udev_rules"),
            bool_word(lang, rules_installed)
        ));
        if let Some(path) = rules_path {
            details.push(format!(
                "{}: {}",
                tr(lang, "rules_path"),
                path.display()
            ));
        }
        details.push(format!(
            "{}: {}",
            tr(lang, "user_account_in_group"),
            bool_word(lang, user_in_group)
        ));
        details.push(format!(
            "{}: {}",
            tr(lang, "current_session_in_group"),
            bool_word(lang, session_in_group)
        ));

        if !rules_installed {
            details.push(tr(lang, "udev_rules_not_installed").to_string());
        }
        if !user_in_group {
            details.push(tr(lang, "user_not_in_group").to_string());
        }
        if relogin_required {
            details.push(tr(lang, "relogin_required_details").to_string());
        }

        self.udev_status = UdevStatus {
            rules_installed,
            user_in_group,
            session_in_group,
            relogin_required,
            details: details.join("\n"),
        };
    }

    /// Обновление статуса сервиса
    pub(crate) fn refresh_service_status(&mut self) {
        let unit_path = existing_service_unit_path();
        let active_result = systemctl_user(&["is-active", SERVICE_NAME]);
        let enabled_result = systemctl_user(&["is-enabled", SERVICE_NAME]);

        let running = matches!(
            active_result.as_ref().map(|item| item.0.trim()),
            Ok("active")
        );
        let enabled = matches!(
            enabled_result.as_ref().map(|item| item.0.trim()),
            Ok("enabled")
        );
        let installed = unit_path.is_some();

        self.service_status = ServiceStatus {
            installed,
            enabled,
            running,
        };
    }

    pub(crate) fn run_privileged_setup(&mut self, script_args: &[&str], success_key: &str) -> Result<()> {
        if self.install_in_progress.0.load(Ordering::SeqCst) {
            bail!("another setup action is already in progress");
        }

        self.install_in_progress.0.store(true, Ordering::SeqCst);
        let lang = self.config.gui.language;
        let result = (|| -> Result<()> {
            let output = run_privileged_setup_with(
                lang,
                find_install_script,
                script_args,
                |script_path, args| {
                    let output = Command::new("pkexec")
                        .arg(script_path)
                        .args(args)
                        .output()?;
                    Ok(PrivilegedCommandOutput {
                        success: output.status.success(),
                        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
                        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
                    })
                },
            )?;
            let stdout = output.stdout.trim().to_string();
            self.message = if stdout.is_empty() {
                tr(lang, success_key).to_string()
            } else {
                stdout
            };
            self.message_type = MessageType::Success;
            Ok(())
        })();

        self.install_in_progress.0.store(false, Ordering::SeqCst);
        // установка меняет доступ (udev/clipboard) — нужен
        // пост-установочный снимок диагностики, минуя интервал кеша.
        self.probe_local_platform(true);
        self.refresh_setup_state();

        result
    }

    pub(crate) fn install_udev_rules(&mut self) {
        if let Err(error) = self.run_privileged_setup(&["--udev-only"], "device_access_setup_completed") {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
        }
    }

    pub(crate) fn install_clipboard_tools(&mut self) {
        if let Err(error) = self.run_privileged_setup(&["--clipboard-only"], "clipboard_tools_installed") {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
        }
    }

    pub(crate) fn enable_full_access_path(&mut self) {
        let lang = self.config.gui.language;
        if let Err(error) = self.run_privileged_setup(&["--full-access"], "full_access_prerequisites_installed") {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
            return;
        }

        if let Err(error) = self.ensure_full_access_backend_config() {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
            return;
        }

        // Backend.* changes (mode/enables/capture_mode) are startup-only:
        // stop any running daemon (systemd service and/or GUI-spawned child)
        // before enabling, so `enable --now` starts it with the saved config
        // instead of reporting success while the old process keeps running.
        if self.power_uses_systemd() && self.daemon_status.is_some() {
            let _ = daemon_ctl::stop_service();
        }
        let stop_warnings =
            daemon_ctl::stop_daemons(&self.runtime, &self.socket_path, &mut self.daemon_process);
        self.daemon_process = None;
        GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
        let _ = self.refresh_status();

        match self.enable_autostart() {
            Ok(()) => {
                self.daemon_running_config = self.config.clone();
                self.restart_required.clear();
                let _ = self.refresh_status();
                self.refresh_setup_state();
                self.message = if self.udev_status.relogin_required {
                    tr(lang, "full_access_relogin_message").to_string()
                } else {
                    tr(lang, "full_access_installed_message").to_string()
                };
                if !stop_warnings.is_empty() {
                    self.message = format!(
                        "{} ({})",
                        self.message,
                        stop_warnings.join(" | ")
                    );
                }
                self.message_type = MessageType::Success;
            }
            Err(error) => {
                self.message = error.to_string();
                self.message_type = MessageType::Error;
            }
        }
    }

    fn ensure_full_access_backend_config(&mut self) -> Result<()> {
        if normalize_full_access_backend(&mut self.config) {
            // Merge-save: backend-поля GUI переносятся поверх свежего диска,
            // чужие правки других секций не затираются (гонка C2). Reload
            // не применяет backend.* — перезапуск выполняет вызывающий.
            self.save_config_merged()?;
        }

        Ok(())
    }

    pub(crate) fn disable_myswitcher(&mut self) {
        let lang = self.config.gui.language;
        let mut warnings = Vec::new();

        if self.config.general.auto_switch {
            // H4: auto_switch — daemon-owned; намерение уходит через
            // set_auto_switch_intent (IPC живому демону, офлайн-запись
            // owned-пути только при доказанной смерти). Merge-save здесь
            // молча терял выключение — диск оставался true.
            if let Err(message) = self.set_auto_switch_intent(false) {
                self.message = tr(lang, "disable_state_save_failed").replace("{message}", &message);
                self.message_type = MessageType::Error;
                return;
            }
        }

        // остановить и GUI-поднятый демон, и systemd-сервис —
        // иначе disable оставлял дочерний процесс GUI работать неуправляемым.
        let stop_warnings =
            daemon_ctl::stop_daemons(&self.runtime, &self.socket_path, &mut self.daemon_process);
        self.daemon_process = None;
        GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
        warnings.extend(stop_warnings);

        if let Err(error) = stop_and_disable_service() {
            warnings.push(error.to_string());
        }
        let _ = daemon_ctl::reset_failed();

        self.refresh_setup_state();
        self.daemon_status = None;
        self.restart_required.clear();
        self.daemon_running_config = self.config.clone();

        if warnings.is_empty() {
            self.message = tr(lang, "myswitcher_disabled").to_string();
            self.message_type = MessageType::Success;
        } else {
            self.message = tr(lang, "myswitcher_partially_disabled").replace("{warnings}", &warnings.join(" | "));
            self.message_type = MessageType::Info;
        }
    }

    /// модальное подтверждение перед clean_uninstall_traces.
    /// Пока confirm_remove_traces поднят, окно по центру экрана (не
    /// сворачивается, не ресайзится) описывает последствия; Cancel просто
    /// закрывает диалог, красная кнопка закрывает его и запускает очистку.
    /// Сама очистка зовётся после show() — внутри замыкания диалога borrow
    /// checker не даст дёрнуть &mut self-метод.
    fn show_remove_traces_confirmation(&mut self, ctx: &egui::Context, palette: Palette) {
        if !self.confirm_remove_traces {
            return;
        }
        let lang = self.config.gui.language;
        let mut event = RemoveTracesDialogEvent::None;

        // модальный egui::Modal — страница настроек позади
        // не принимает ввод, пока диалог открыт; клик мимо диалога или Esc
        // закрывают его как Cancel.
        let modal = egui::Modal::new(egui::Id::new("remove-traces-confirmation")).show(ctx, |ui| {
            ui.set_min_width(380.0);
            ui.add(
                egui::Label::new(
                    RichText::new(tr(lang, "confirm_remove_traces_title"))
                    .strong()
                    .size(16.0),
                )
                .wrap(),
            );
            ui.add_space(6.0);
            ui.add(egui::Label::new(tr(lang, "confirm_remove_traces_body")).wrap());
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui
                    .button(tr(lang, "cancel"))
                    .clicked()
                {
                    event = RemoveTracesDialogEvent::CancelClicked;
                }
                let confirm_btn = egui::Button::new(
                    RichText::new(tr(lang, "remove_everything"))
                        .color(Color32::WHITE),
                )
                .fill(palette.red);
                if ui.add(confirm_btn).clicked() {
                    event = RemoveTracesDialogEvent::ConfirmClicked;
                }
            });
        });
        if modal.should_close() && event == RemoveTracesDialogEvent::None {
            event = RemoveTracesDialogEvent::CancelClicked;
        }

        let (still_open, run_uninstall) =
            remove_traces_dialog_next(self.confirm_remove_traces, event);
        self.confirm_remove_traces = still_open;
        if run_uninstall {
            self.clean_uninstall_traces();
        }
    }

    pub(crate) fn clean_uninstall_traces(&mut self) {
        let lang = self.config.gui.language;
        let mut warnings = Vec::new();

        // сначала остановить демона (Shutdown по сокету +
        // убить поднятого этим GUI подпроцесса), иначе живой myswitcherd
        // продолжит работать поверх удаляемых файлов/конфига.
        let stop_warnings =
            daemon_ctl::stop_daemons(&self.runtime, &self.socket_path, &mut self.daemon_process);
        self.daemon_process = None;
        GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
        warnings.extend(stop_warnings);

        if let Err(error) = stop_and_disable_service() {
            warnings.push(error.to_string());
        }
        let _ = daemon_ctl::reset_failed();

        if let Err(error) = self.run_privileged_setup(&["--uninstall"], "system_traces_removed") {
            warnings.push(error.to_string());
        }

        // «Удалить все следы» обязано снять и XDG-запись
        // автозапуска GUI — иначе MySwitcher воскресает при следующем входе в
        // систему. Запись живёт в соседнем autostart/ каталоге XDG config
        // home, поэтому remove_local_traces (paths.config_dir) её не задевает.
        // Ошибка не прерывает очистку — уходит в предупреждения итогового
        // сообщения.
        if let Some(base_config_dir) = crate::autostart::config_home_dir() {
            if let Err(error) = remove_gui_autostart_traces_at(&base_config_dir) {
                warnings.push(error.to_string());
            }
        }

        if let Err(error) = remove_local_traces(&self.paths, &self.socket_path) {
            self.message = tr(lang, "remove_local_traces_failed").replace("{error}", &format!("{error:#}"));
            self.message_type = MessageType::Error;
            return;
        }

        self.service_status = ServiceStatus::default();
        self.udev_status = UdevStatus::default();
        self.daemon_status = None;
        self.stats_snapshot = None;
        self.stats_poll_failed = false;
        self.config = AppConfig::default();
        self.config_snapshot = self.config.clone();
        self.daemon_running_config = self.config.clone();
        self.restart_required.clear();
        self.gui_state = crate::state::GuiState::default();
        self.page = ScreenPage::Home;
        self.trace_cleanup_done = true;
        // после сброса конфига вернуть дефолтный socket path и
        // пересоздать поллер — иначе GUI продолжал опрашивать старый
        // кастомный сокет.
        self.socket_path = socket_path_for_config(&self.config, &self.paths);
        self.restart_poller();
        // конфиг сброшен — диагностика нужна свежая (force).
        self.probe_local_platform(true);

        if warnings.is_empty() {
            self.message = tr(lang, "myswitcher_traces_removed").to_string();
            self.message_type = MessageType::Success;
        } else {
            self.message = tr(lang, "local_traces_removed_cleanup_failed").replace("{warnings}", &warnings.join(" | "));
            self.message_type = MessageType::Info;
        }
    }

    /// Запустить демон в фоне (если он ещё не запущен)
    pub(crate) fn start_daemon_process(&mut self) {
        // Подпроцесс мог завершиться — try_wait забирает статус и освобождает
        // слот вместе с single-instance флагом (иначе процесс навсегда считал
        // бы демона порождённым и не смог бы его перезапустить).
        if let Some(child) = self.daemon_process.as_mut() {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    self.daemon_process = None;
                    GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
                }
                // Подпроцесс ещё жив — второй не плодим.
                Ok(None) => return,
            }
        }
        // T4.3: single-instance флаг процесса + проверка живого демона
        // (при живом демоне GUI просто подключается).
        if !may_spawn_daemon(
            GUI_SPAWNED_DAEMON.load(Ordering::SeqCst),
            self.daemon_status.is_some(),
        ) {
            return;
        }
        GUI_SPAWNED_DAEMON.store(true, Ordering::SeqCst);
        match detect_daemon_executable() {
            Ok(daemon_path) => {
                match std::process::Command::new(&daemon_path)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                {
                    Ok(child) => {
                        self.daemon_process = Some(child);
                        self.message = tr(self.config.gui.language, "daemon_started").to_string();
                        self.message_type = MessageType::Success;
                    }
                    Err(error) => {
                        GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
                        self.message = format!(
                            "{}: {error}",
                            tr(self.config.gui.language, "failed_to_start_daemon")
                        );
                        self.message_type = MessageType::Error;
                    }
                }
            }
            Err(error) => {
                GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
                self.message = format!(
                    "{}: {error}",
                    tr(self.config.gui.language, "daemon_not_found")
                );
                self.message_type = MessageType::Error;
            }
        }
    }

    /// Переключение языка
    pub(crate) fn set_language(&mut self, language: UiLanguage) {
        if self.config.gui.language == language {
            return;
        }

        self.config.gui.language = language;
        // Merge-save: переносим только изменённое GUI (гонка C2).
        match self.save_config_merged() {
            Ok(()) => {
                self.message = tr(language, "interface_language_saved").to_string();
                self.message_type = MessageType::Success;
            }
            Err(error) => {
                self.message = tr(language, "interface_language_save_failed").replace("{error}", &format!("{error:#}"));
                self.message_type = MessageType::Error;
            }
        }
        // Tray labels are built at menu creation time: recreate the menu in
        // the new language so tray and window switch together.
        self.rebuild_tray();
    }

    /// Rebuilds the tray icon/menu with the current UI language/config.
    /// Best-effort: if the tray is unavailable the window keeps working and
    /// close-to-tray/`--minimized` stay disabled by the callers.
    fn rebuild_tray(&mut self) {
        self._tray = None;
        self.tray_menu = None;
        let lang = self.config.gui.language;
        if let Ok((icon, handles)) = init_tray(lang, &self.config) {
            self._tray = Some(icon);
            self.tray_menu = Some(handles);
        }
    }

    /// Локальное сохранение без затирания чужих правок (гонка конфига):
    /// перед записью config.toml перечитывается с диска,
    /// и на него накладываются только поля, изменённые GUI относительно
    /// снимка (`config_snapshot`) — см. `settings::merge_saved_config`.
    /// При ошибке перечитывания (повреждённый TOML) файл не перезаписывается.
    pub(crate) fn save_config_merged(&mut self) -> Result<()> {
        // Тот же sidecar-лок, что держит демон в save_owned_only: окно
        // перечтение диска → merge → запись атомарно относительно демона.
        let _lock = myswitcher_config::lock_config_writes(&self.config_path)?;
        let disk = AppConfig::load_or_default(&self.config_path).with_context(|| {
            format!(
                "failed to re-read config {} before saving",
                self.config_path.display()
            )
        })?;
        let merged = settings::merge_saved_config(&self.config_snapshot, &self.config, &disk)?;
        merged.save(&self.config_path)?;
        // После записи снимок = содержимое файла; зеркало конфига тоже
        // обновляется — GUI видит чужие правки нетрекаемых полей.
        self.config = merged.clone();
        self.config_snapshot = merged;
        // Pending restart is always recomputed against the config the running
        // daemon started with: reverting a changed field before restarting
        // clears its badge instead of keeping stale entries forever. While
        // the daemon is off the next power-on reads the saved config, so no
        // restart badge is shown.
        self.restart_required = if self.daemon_status.is_some() {
            crate::config_bridge::restart_required_fields(&self.daemon_running_config, &self.config_snapshot)
                .into_iter()
                .map(str::to_string)
                .collect()
        } else {
            Vec::new()
        };
        // сохранённый кастомный backend.socket_path должен
        // перенацелить IPC-сокет GUI и фоновый поллер, иначе после
        // перезапуска/включения демона GUI общается со старым/мёртвым сокетом
        // до перезапуска процесса. При ошибке сохранения путь не меняется;
        // при неизменном пути поллер не пересоздаётся.
        let new_socket_path = socket_path_for_config(&self.config, &self.paths);
        if new_socket_path != self.socket_path {
            self.socket_path = new_socket_path;
            self.restart_poller();
        }
        self.sync_tray_checks();
        Ok(())
    }

    /// Persists GUI-only state (`<state_dir>/gui_state.toml`): last screen
    /// and window size. On failure the error is surfaced in the UI message
    /// banner and also returned to the caller.
    pub(crate) fn save_gui_state(&mut self) -> Result<()> {
        if self.trace_cleanup_done {
            return Ok(());
        }
        let path = gui_state_path(&self.paths);
        match self.gui_state.save(&path) {
            Ok(()) => Ok(()),
            Err(error) => {
                let lang = self.config.gui.language;
                let prefix = crate::localize::bi(
                    lang,
                    "Failed to save GUI state",
                    "Не удалось сохранить состояние GUI",
                );
                self.message = format!("{prefix}: {error:#}");
                self.message_type = MessageType::Error;
                Err(error)
            }
        }
    }

    pub(crate) fn save_config_and_reload(&mut self, success_key: &str) {
        let saved = self.save_config_merged();
        // Язык берём после записи: merge может принять свежее дисковое
        // значение gui.language, если GUI его сам не менял.
        let lang = self.config.gui.language;
        match saved {
            Ok(()) => {
                // Ответ ReloadConfig матчим: «Настройки сохранены» при
                // отвергнутом демоном конфиге — ложь.
                match self.runtime.block_on(request(
                    &self.socket_path,
                    &ClientRequest::ReloadConfig,
                )) {
                    Ok(DaemonResponse::Ack { .. }) => {
                        self.message = tr(lang, success_key).to_string();
                        self.message_type = MessageType::Success;
                    }
                    Ok(DaemonResponse::Error { message }) => {
                        self.message = tr(lang, "reload_rejected").replace("{message}", &message);
                        self.message_type = MessageType::Error;
                    }
                    Ok(_) => {
                        self.message = tr(lang, "reload_unexpected_response").to_string();
                        self.message_type = MessageType::Error;
                    }
                    Err(error) => {
                        // Power off is a normal state (tray + GUI stay
                        // available): a failed ReloadConfig because the
                        // daemon is not running must not look like a save
                        // failure. Positive Ping proves the daemon is alive
                        // and genuinely rejected the request.
                        let alive = matches!(
                            self.runtime.block_on(request(
                                &self.socket_path,
                                &ClientRequest::Ping,
                            )),
                            Ok(DaemonResponse::Pong)
                        );
                        if alive {
                            self.message = tr(lang, "reload_daemon_not_running")
                                .replace("{error}", &format!("{error:#}"));
                            self.message_type = MessageType::Error;
                        } else {
                            self.daemon_status = None;
                            self.restart_required.clear();
                            self.message = bi(
                                lang,
                                "Saved; MySwitcher is off and will apply it on the next start.",
                                "Сохранено; MySwitcher выключен — применится при следующем включении.",
                            )
                            .to_string();
                            self.message_type = MessageType::Info;
                        }
                    }
                }
            }
            Err(error) => {
                self.message = tr(lang, "settings_save_failed").replace("{error}", &format!("{error:#}"));
                self.message_type = MessageType::Error;
            }
        }
        // Тумблеры tray-меню должны отражать новое состояние конфига.
        self.sync_tray_checks();
    }

    /// T3.4: выбор темы GUI (настройка только GUI, ReloadConfig не нужен).
    pub(crate) fn set_theme(&mut self, selected: GuiTheme) {
        if self.config.gui.theme == selected {
            return;
        }

        self.config.gui.theme = selected;
        // Merge-save: переносим только изменённое GUI (гонка C2).
        match self.save_config_merged() {
            Ok(()) => {
                self.message = tr(self.config.gui.language, "theme_saved").to_string();
                self.message_type = MessageType::Success;
            }
            Err(error) => {
                self.message = tr(self.config.gui.language, "theme_save_failed")
                    .replace("{error}", &format!("{error:#}"));
                self.message_type = MessageType::Error;
            }
        }
    }

    /// Обновление статуса демона. Локальный probe_platform отсюда
    /// убран (раньше — на каждый секундный тик): при живом демоне диагностика
    /// приходит в ответе (DaemonStatus.platform, ipc/lib.rs:98; демон пробит
    /// платформу в status() — daemon/app.rs) и зеркалируется в local_platform;
    /// без демона остаётся последний кеш (probe_local_platform по явному
    /// действию на Setup).
    pub(crate) fn refresh_status(&mut self) -> Result<()> {
        // упавший запрос статуса сбрасывает daemon_status в None
        // (status_after_result) — раньше `?` оставлял прошлый снимок и GUI
        // продолжал показывать мёртвого демона запущенным.
        // снимок эпохи берётся до старта запроса.
        let status_epoch = auto_switch_epoch_current(&self.auto_switch_epoch);
        let result = self.runtime.block_on(request_status(&self.socket_path));
        self.apply_status_result(status_epoch, result);
        Ok(())
    }

    /// Применить результат запроса статуса (общий путь синхронного
    /// bootstrap/действий и фонового поллера). `status_epoch` — эпоха
    /// auto_switch на момент старта запроса.
    fn apply_status_result(&mut self, status_epoch: u64, result: Result<DaemonStatus>) {
        let status = status_after_result(result).ok().flatten();
        self.daemon_status = status.clone();

        if let Some(status) = status {
            // Демон — источник истины для auto_switch (гонка C2): хоткей,
            // CLI или tray другого процесса меняют флаг в работающем демоне;
            // GUI-зеркало синхронизируется при каждом опросе, чтобы
            // IPC-запросы (SetAutoSwitch из tray/About) строились от
            // актуального состояния. Только если запрос
            // стартовал не раньше последнего локального переключения —
            // иначе устаревший ответ перетёр бы свежее намерение GUI.
            apply_status_auto_switch(
                &mut self.config,
                &mut self.config_snapshot,
                status.auto_switch,
                status_epoch,
                &self.auto_switch_epoch,
            );
            // диагностика демона (тот же хост и пользователь,
            // пробится им при ответе) заменяет локальный снимок — GUI в
            // простое не трогает /dev и PATH вовсе. Кеш помечаем свежим,
            // чтобы явный локальный проб в ближайшие секунды не дублировал
            // только что полученные данные.
            self.local_platform = status.platform.clone();
            self.local_platform_refreshed = Some(std::time::Instant::now());
        }
        // Power/Auto checkmarks in the tray follow polled status changes.
        self.sync_tray_checks();
    }

    /// пересоздать фоновый поллер для текущего `socket_path`
    /// (старый воркер останавливается через Drop — флаг stop).
    fn restart_poller(&mut self) {
        self.poller = Some(GuiPoller::spawn(
            self.socket_path.clone(),
            poller::GUI_POLL_INTERVAL,
            poller::GUI_POLL_TIMEOUT,
            Arc::clone(&self.auto_switch_epoch),
        ));
    }

    /// M25: забрать готовые результаты фонового опроса без ожидания.
    fn drain_poll_updates(&mut self) {
        let Some(poller) = self.poller.as_ref() else {
            return;
        };
        let mut updates = Vec::new();
        while let Some(update) = poller.try_recv() {
            updates.push(update);
        }
        for update in updates {
            match update {
                PollUpdate::Status { epoch, result } => self.apply_status_result(epoch, result),
                // Статистика имеет смысл только при живом демоне: иначе
                // секундный Err перетирал бы баннер сообщения (баннер
                // «нет демона» не нужен, как и раньше при refresh_status).
                PollUpdate::Stats(result) => {
                    if self.daemon_status.is_some() {
                        self.apply_stats_result(result);
                    }
                }
            }
        }
    }

    /// Обновление статистики. F19: ошибка опроса больше не глотается
    /// вызывающим `let _ =` — последний хороший снимок сохраняется, а
    /// ошибка уходит в баннер `message`/`message_type` (как refresh_status
    /// показывает отсутствие демона). Следующий успешный опрос
    /// снимает именно этот баннер (флаг stats_poll_failed).
    pub(crate) fn refresh_stats(&mut self) -> Result<()> {
        let result = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::Stats));
        self.apply_stats_result(result);
        Ok(())
    }

    /// Применить результат запроса статистики (bootstrap/действия и
    /// фоновый поллер M25 используют один и тот же разбор).
    fn apply_stats_result(&mut self, result: Result<DaemonResponse>) {
        let lang = self.config.gui.language;
        let (snapshot, error) = stats_after_result(result, &self.stats_snapshot);
        self.stats_snapshot = snapshot;
        if let Some(error) = error {
            self.stats_poll_failed = true;
            self.message = tr(lang, "refresh_stats_failed").replace("{error}", &error);
            self.message_type = MessageType::Error;
        } else if self.stats_poll_failed {
            self.stats_poll_failed = false;
            self.message.clear();
            self.message_type = MessageType::Info;
        }
    }

    /// T3.2: обновить кеш списка правил пользователя (IPC UserRuleList).
    pub(crate) fn refresh_user_rules(&mut self) -> Result<()> {
        let response = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::UserRuleList))?;

        if let DaemonResponse::UserRules(rules) = response {
            self.user_rules = Some(rules);
        }
        Ok(())
    }

    /// T3.2: добавить правило пользователя через IPC (демон сам пишет
    /// user_rules.json и применяет правило к движку — см. T2.3 в
    /// myswitcher-daemon/src/app.rs).
    pub(crate) fn add_user_rule(&mut self) {
        let lang = self.config.gui.language;
        let Some(word) = settings::normalize_rule_word(&self.new_rule_word) else {
            self.message = tr(lang, "rule_word_empty").to_string();
            self.message_type = MessageType::Error;
            return;
        };

        let response = self.runtime.block_on(request(
            &self.socket_path,
            &ClientRequest::UserRuleAdd {
                word,
                target: self.new_rule_target,
            },
        ));
        match response {
            Ok(DaemonResponse::UserRuleAdded { .. }) => {
                self.new_rule_word.clear();
                self.message = tr(lang, "rule_added").to_string();
                self.message_type = MessageType::Success;
            }
            Ok(DaemonResponse::Error { message }) => {
                self.message = message;
                self.message_type = MessageType::Error;
            }
            Err(error) => {
                self.message = error.to_string();
                self.message_type = MessageType::Error;
            }
            _ => {}
        }
        if let Err(error) = self.refresh_user_rules() {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
        }
    }

    /// T3.2: удалить правило пользователя через IPC.
    pub(crate) fn remove_user_rule(&mut self, word: &str) {
        let lang = self.config.gui.language;
        let response = self.runtime.block_on(request(
            &self.socket_path,
            &ClientRequest::UserRuleRemove {
                word: word.to_string(),
            },
        ));
        match response {
            Ok(DaemonResponse::UserRuleRemoved { .. }) => {
                self.message = tr(lang, "rule_removed").to_string();
                self.message_type = MessageType::Success;
            }
            Ok(DaemonResponse::Error { message }) => {
                self.message = message;
                self.message_type = MessageType::Error;
            }
            Err(error) => {
                self.message = error.to_string();
                self.message_type = MessageType::Error;
            }
            _ => {}
        }
        if let Err(error) = self.refresh_user_rules() {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
        }
    }

    /// Apply черновика app_profiles: парсинг → [`crate::config_bridge::
    /// validate_draft`] → merge-save + ReloadConfig
    /// ([`MySwitcherGui::save_config_and_reload`]). Любая ошибка — текст в
    /// баннере `message` (MessageType::Error) без паники; конфиг не пишется.
    /// После успешного Apply черновик пересинхронизируется с сохранённым
    /// конфигом. Если среди изменившихся полей есть reload-unsafe
    /// ([`crate::config_bridge::restart_required_fields`]), к успеху
    /// добавляется заметка о необходимости перезапуска демона (для
    /// app_profiles список пуст — тайминги перечитываются на каждую замену).
    pub(crate) fn apply_app_profiles_draft(&mut self) {
        let lang = self.config.gui.language;
        let profiles = match settings::profiles_from_drafts(&self.app_profiles_draft) {
            Ok(profiles) => profiles,
            Err(error) => {
                let prefix = crate::localize::bi(lang, "Invalid app profile", "Ошибка профиля");
                self.message = format!("{prefix}: {error}");
                self.message_type = MessageType::Error;
                return;
            }
        };

        let mut draft_config = self.config.clone();
        draft_config.app_profiles = profiles;
        if let Err(error) = crate::config_bridge::validate_draft(&draft_config) {
            let prefix = crate::localize::bi(lang, "Invalid settings", "Некорректные настройки");
            self.message = format!("{prefix}: {error:#}");
            self.message_type = MessageType::Error;
            return;
        }

        let restart_fields = crate::config_bridge::restart_required_fields(&self.config, &draft_config);
        self.config.app_profiles = draft_config.app_profiles;
        self.save_config_and_reload("app_profiles_saved");
        self.app_profiles_draft = settings::profiles_to_drafts(&self.config.app_profiles);

        if !restart_fields.is_empty() && self.message_type == MessageType::Success {
            let note = crate::config_bridge::build_restart_notes(&restart_fields);
            self.message = format!("{}\n{note}", self.message);
        }
    }

    /// Reset черновика app_profiles: буферы пересобираются из текущего
    /// конфига (несохранённые правки отбрасываются), баннер информирует.
    pub(crate) fn reset_app_profiles_draft(&mut self) {
        self.app_profiles_draft = settings::profiles_to_drafts(&self.config.app_profiles);
        let lang = self.config.gui.language;
        self.message = tr(lang, "app_profiles_draft_reset").to_string();
        self.message_type = MessageType::Info;
    }

    /// Включение автозапуска
    pub(crate) fn enable_autostart(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        // Always (re)sync the unit file so stale ExecStart paths are repaired
        // automatically; a valid shared unit is preserved, and daemon-reload
        // runs only when the user unit actually changed.
        self.install_service()?;
        let start_now = self.can_start_service_now();
        daemon_ctl::enable_service(start_now)?;
        if start_now {
            self.message = tr(lang, "user_service_enabled_started").to_string();
        } else {
            self.message = if self.udev_status.relogin_required {
                tr(lang, "user_service_enabled_relogin").to_string()
            } else {
                tr(lang, "user_service_enabled_after_devices").to_string()
            };
        }
        self.message_type = MessageType::Success;
        self.refresh_setup_state();
        Ok(())
    }

    /// Выключение автозапуска
    pub(crate) fn disable_autostart(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        daemon_ctl::disable_service()?;
        self.message = tr(lang, "user_service_disabled").to_string();
        self.message_type = MessageType::Success;
        self.refresh_setup_state();
        Ok(())
    }

    pub(crate) fn can_start_service_now(&self) -> bool {
        self.udev_status.session_in_group
            && self.local_platform.evdev_access
            && self.local_platform.uinput_access
    }

    /// Whether the current user's GUI XDG autostart entry is enabled
    /// (`$XDG_CONFIG_HOME/autostart/myswitcher-gui.desktop`). Separate from
    /// the daemon systemd user-service autostart above.
    pub(crate) fn gui_autostart_enabled(&self) -> bool {
        crate::autostart::is_enabled()
    }

    /// Enables/disables the GUI XDG autostart entry (`Exec=<exe> --minimized`).
    /// Updates the visible message banner on success and failure.
    pub(crate) fn set_gui_autostart(&mut self, enabled: bool) -> Result<()> {
        let lang = self.config.gui.language;
        let result = if enabled {
            crate::autostart::enable()
        } else {
            crate::autostart::disable()
        };

        match result {
            Ok(()) => {
                self.message = if enabled {
                    crate::localize::bi(
                        lang,
                        "GUI autostart enabled (starts minimized to tray).",
                        "Автозапуск GUI включён (стартует свёрнутым в трей).",
                    )
                } else {
                    crate::localize::bi(
                        lang,
                        "GUI autostart disabled.",
                        "Автозапуск GUI выключен.",
                    )
                }
                .to_string();
                self.message_type = MessageType::Success;
                Ok(())
            }
            Err(error) => {
                let prefix = if enabled {
                    crate::localize::bi(
                        lang,
                        "Failed to enable GUI autostart",
                        "Не удалось включить автозапуск GUI",
                    )
                } else {
                    crate::localize::bi(
                        lang,
                        "Failed to disable GUI autostart",
                        "Не удалось выключить автозапуск GUI",
                    )
                };
                self.message = format!("{prefix}: {error:#}");
                self.message_type = MessageType::Error;
                Err(error)
            }
        }
    }

    /// Master power off: stop the systemd user service when a unit is
    /// installed/available, otherwise stop the portable/socket daemon and/or
    /// the GUI-spawned child. Waits briefly (~1 s) for the socket to stop
    /// answering Ping, then refreshes status and service status.
    pub(crate) fn power_off(&mut self) {
        let lang = self.config.gui.language;
        let use_systemd = self.power_uses_systemd();
        let mut errors: Vec<String> = Vec::new();

        if use_systemd {
            match daemon_ctl::stop_service() {
                Ok(()) => errors.extend(self.stop_gui_spawned_child()),
                Err(error) if daemon_ctl::is_missing_unit_error(&error.to_string()) => {
                    self.stop_portable_daemon(&mut errors);
                }
                Err(error) => {
                    errors.push(format!("{error:#}"));
                    errors.extend(self.stop_gui_spawned_child());
                }
            }
        } else {
            self.stop_portable_daemon(&mut errors);
        }

        let stopped = self.wait_for_daemon_state(false, POWER_WAIT_TIMEOUT);
        let _ = self.refresh_status();
        self.refresh_service_status();

        if stopped && errors.is_empty() {
            self.restart_required.clear();
            self.daemon_running_config = self.config.clone();
            self.message = crate::localize::bi(
                lang,
                "MySwitcher is off.",
                "MySwitcher выключен.",
            )
            .to_string();
            self.message_type = MessageType::Success;
        } else {
            if !stopped {
                errors.push(
                    crate::localize::bi(
                        lang,
                        "daemon is still responding",
                        "демон всё ещё отвечает",
                    )
                    .to_string(),
                );
            }
            self.message = format!(
                "{}: {}",
                crate::localize::bi(
                    lang,
                    "Failed to turn MySwitcher off",
                    "Не удалось выключить MySwitcher",
                ),
                errors.join(" | ")
            );
            self.message_type = MessageType::Error;
        }
    }

    /// Master power on: start the systemd user service when available,
    /// otherwise spawn the daemon process directly. Waits briefly (~1 s) for
    /// Ping, then refreshes status and service status.
    pub(crate) fn power_on(&mut self) {
        let lang = self.config.gui.language;
        let use_systemd = self.power_uses_systemd();
        let mut errors: Vec<String> = Vec::new();
        let mut spawn_error: Option<String> = None;

        if use_systemd {
            match daemon_ctl::start_service() {
                Ok(()) => {}
                Err(error) if daemon_ctl::is_missing_unit_error(&error.to_string()) => {
                    self.start_portable_daemon(&mut spawn_error);
                }
                Err(error) => errors.push(format!("{error:#}")),
            }
        } else {
            self.start_portable_daemon(&mut spawn_error);
        }

        let alive = errors.is_empty() && self.wait_for_daemon_state(true, POWER_WAIT_TIMEOUT);
        let _ = self.refresh_status();
        self.refresh_service_status();

        if alive && errors.is_empty() {
            // Freshly started daemon read the saved config: no restart pending.
            self.restart_required.clear();
            self.daemon_running_config = self.config.clone();
            self.message = crate::localize::bi(
                lang,
                "MySwitcher is on.",
                "MySwitcher включён.",
            )
            .to_string();
            self.message_type = MessageType::Success;
        } else {
            if let Some(spawn_error) = spawn_error {
                if !spawn_error.is_empty() {
                    errors.push(spawn_error);
                }
            }
            if !alive && errors.is_empty() {
                errors.push(
                    crate::localize::bi(
                        lang,
                        "daemon did not respond in time",
                        "демон не ответил вовремя",
                    )
                    .to_string(),
                );
            }
            self.message = format!(
                "{}: {}",
                crate::localize::bi(
                    lang,
                    "Failed to turn MySwitcher on",
                    "Не удалось включить MySwitcher",
                ),
                errors.join(" | ")
            );
            self.message_type = MessageType::Error;
        }
    }

    /// Restart the daemon (after `backend.*` config changes or from the
    /// "restart required" badge). ReloadConfig is tried separately by
    /// `save_config_and_reload`; it never restarts the daemon automatically.
    pub(crate) fn restart_daemon(&mut self) {
        let lang = self.config.gui.language;
        let use_systemd = self.power_uses_systemd();
        let mut errors: Vec<String> = Vec::new();
        let mut spawn_error: Option<String> = None;

        if use_systemd {
            // A GUI-spawned child could hold the daemon instance lock and
            // make the systemd unit exit immediately; stop it first.
            errors.extend(self.stop_gui_spawned_child());
            match daemon_ctl::restart_service() {
                Ok(()) => {}
                Err(error) if daemon_ctl::is_missing_unit_error(&error.to_string()) => {
                    self.stop_portable_daemon(&mut errors);
                    let _ = self.refresh_status();
                    self.start_portable_daemon(&mut spawn_error);
                }
                Err(error) => errors.push(format!("{error:#}")),
            }
        } else {
            self.stop_portable_daemon(&mut errors);
            let _ = self.refresh_status();
            self.start_portable_daemon(&mut spawn_error);
        }

        let alive = errors.is_empty() && self.wait_for_daemon_state(true, POWER_WAIT_TIMEOUT);
        let _ = self.refresh_status();
        self.refresh_service_status();

        if alive && errors.is_empty() {
            self.restart_required.clear();
            self.daemon_running_config = self.config.clone();
            self.message = crate::localize::bi(
                lang,
                "Daemon restarted with the saved configuration.",
                "Демон перезапущен с сохранённой конфигурацией.",
            )
            .to_string();
            self.message_type = MessageType::Success;
        } else {
            if let Some(spawn_error) = spawn_error {
                if !spawn_error.is_empty() {
                    errors.push(spawn_error);
                }
            }
            if !alive && errors.is_empty() {
                errors.push(
                    crate::localize::bi(
                        lang,
                        "daemon did not respond in time",
                        "демон не ответил вовремя",
                    )
                    .to_string(),
                );
            }
            self.message = format!(
                "{}: {}",
                crate::localize::bi(
                    lang,
                    "Failed to restart daemon",
                    "Не удалось перезапустить демон",
                ),
                errors.join(" | ")
            );
            self.message_type = MessageType::Error;
        }
    }

    /// Whether power actions should go through `systemctl --user`: a unit is
    /// installed/available or the service is known to be enabled/running.
    fn power_uses_systemd(&self) -> bool {
        power_prefers_systemd(
            self.service_status.installed || existing_service_unit_path().is_some(),
            self.service_status.enabled,
            self.service_status.running,
        )
    }

    /// Starts the daemon through the systemd user service when a unit is
    /// available, falling back to a direct spawn only for portable/no-unit
    /// installs. Used by bootstrap/stale-restart so a GUI child never races
    /// the unit's ExecStart for the daemon single-instance lock.
    fn start_daemon_preferred(&mut self) -> bool {
        if self.power_uses_systemd() {
            match daemon_ctl::start_service() {
                Ok(()) => {}
                Err(error) if daemon_ctl::is_missing_unit_error(&error.to_string()) => {
                    self.start_daemon_process();
                }
                Err(error) => {
                    self.message = format!(
                        "{}: {error:#}",
                        tr(self.config.gui.language, "failed_to_start_daemon")
                    );
                    self.message_type = MessageType::Error;
                }
            }
        } else {
            self.start_daemon_process();
        }
        let alive = self.wait_for_daemon_state(true, POWER_WAIT_TIMEOUT);
        let _ = self.refresh_status();
        if alive {
            self.daemon_running_config = self.config.clone();
            self.restart_required.clear();
        }
        alive
    }

    /// Portable/no-service stop path: Shutdown IPC + GUI-spawned child kill.
    fn stop_portable_daemon(&mut self, errors: &mut Vec<String>) {
        let warnings =
            daemon_ctl::stop_daemons(&self.runtime, &self.socket_path, &mut self.daemon_process);
        self.daemon_process = None;
        GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
        errors.extend(warnings);
    }

    /// Kills only the child process spawned by this GUI (systemd path cleanup).
    fn stop_gui_spawned_child(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(mut child) = self.daemon_process.take() {
            if let Err(error) = child.kill() {
                warnings.push(format!("failed to kill spawned daemon: {error}"));
            }
            if let Err(error) = child.wait() {
                warnings.push(format!("failed to wait for spawned daemon: {error}"));
            }
            GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
        }
        warnings
    }

    /// Portable/no-service start path: refresh status to avoid a stale
    /// `daemon_status` blocking the spawn, then call `start_daemon_process`.
    fn start_portable_daemon(&mut self, spawn_error: &mut Option<String>) {
        let _ = self.refresh_status();
        let had_error = self.message_type == MessageType::Error;
        let previous_message = self.message.clone();
        self.start_daemon_process();
        if self.message_type == MessageType::Error
            && (!had_error || self.message != previous_message)
        {
            *spawn_error = Some(self.message.clone());
        }
    }

    /// Bounded (~1 s) polling of Ping until the daemon is alive or dead.
    fn wait_for_daemon_state(&self, want_running: bool, timeout: std::time::Duration) -> bool {
        let started = std::time::Instant::now();
        loop {
            let alive = matches!(
                self.runtime
                    .block_on(request(&self.socket_path, &ClientRequest::Ping)),
                Ok(DaemonResponse::Pong)
            );
            if alive == want_running || started.elapsed() >= timeout {
                return alive == want_running;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Установка сервиса
    fn install_service(&mut self) -> Result<()> {
        let daemon_path = detect_daemon_executable()?;
        daemon_ctl::ensure_service_unit_and_reload(
            &daemon_path,
            self.paths.portable_root.as_deref(),
        )?;
        self.service_status.installed = true;
        Ok(())
    }

    /// Switches the visible navigation page, cancels a pending remove-traces
    /// confirmation, lazily refreshes the user-rules cache for the Features
    /// screen and persists `gui_state.last_screen`.
    pub(crate) fn set_page(&mut self, page: ScreenPage) {
        if self.page == page {
            return;
        }
        self.page = page;
        self.confirm_remove_traces = false;
        if page == ScreenPage::Features && self.user_rules.is_none() {
            let _ = self.refresh_user_rules();
        }
        set_page_in_gui_state(&mut self.gui_state, page);
        let _ = self.save_gui_state();
    }

    /// Left navigation sidebar: app identity + daemon status dot, page items
    /// with painter icons, and a compact status pill + version at the bottom.
    fn render_sidebar(&mut self, ctx: &egui::Context, palette: Palette) -> egui::Rect {
        let lang = self.config.gui.language;
        let daemon_running = self.daemon_status.is_some();
        let status_color = if daemon_running {
            palette.green
        } else {
            palette.muted
        };
        let status_text = if daemon_running {
            tr(lang, "daemon_running")
        } else {
            tr(lang, "daemon_stopped")
        };
        let panel = egui::SidePanel::left("app_sidebar")
            .exact_width(SIDEBAR_WIDTH)
            .resizable(false)
            .frame(
                egui::Frame::new()
                    .fill(palette.card)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let (dot_rect, _) = ui
                        .allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        dot_rect.center(),
                        4.0,
                        if daemon_running {
                            palette.green
                        } else {
                            palette.red
                        },
                    );
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new("MySwitcher")
                            .size(16.0)
                            .strong()
                            .color(palette.ink),
                    );
                });
                ui.add_space(design::SPACING_SM);
                ui.separator();
                ui.add_space(design::SPACING_XS);
                for page in ScreenPage::all() {
                    let selected = self.page == page;
                    if design::sidebar_item(
                        ui,
                        palette,
                        page_icon(page),
                        page.label(lang),
                        selected,
                    )
                    .clicked()
                        && !selected
                    {
                        self.set_page(page);
                    }
                    ui.add_space(design::SPACING_XS);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.label(
                        RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .size(11.0)
                            .color(palette.muted),
                    );
                    ui.add_space(design::SPACING_SM);
                    design::status_pill(ui, palette, status_text, status_color);
                });
            });
        panel.response.rect
    }

    /// Thin bottom message/status bar: current message with severity color,
    /// or the localized "ready" text when there is no message.
    fn render_status_bar(&self, ctx: &egui::Context, palette: Palette) -> egui::Rect {
        let lang = self.config.gui.language;
        let text: &str = if self.message.is_empty() {
            tr(lang, "ready")
        } else {
            self.message.as_str()
        };
        let color = message_color(self.message_type, palette);
        let panel = egui::TopBottomPanel::bottom("status_bar")
            .exact_height(STATUS_BAR_HEIGHT)
            .frame(
                egui::Frame::new()
                    .fill(palette.card)
                    .inner_margin(egui::Margin::symmetric(16, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.label(RichText::new(text).size(12.0).color(color));
                });
            });
        panel.response.rect
    }

    /// Central scrollable page area, capped at a comfortable reading width.
    /// Shows the first-run onboarding wizard until `gui_state.onboarding_done`
    /// is set, then the selected navigation page.
    fn render_central_page(&mut self, ctx: &egui::Context, palette: Palette) -> egui::Rect {
        let panel = egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(palette.bg)
                    .inner_margin(egui::Margin::symmetric(24, 20)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let (width, margin) = shell_content_column(ui.available_width());
                        // Wrapping-строка вместо non-wrap horizontal: колонка не
                        // расширяет область прокрутки, если её содержимое шире
                        // доступного места. Нулевой горизонтальный item_spacing:
                        // add_space уже учитывает отступ, а стандартный зазор 8px
                        // после него сдвигал колонку вправо, и set_width
                        // выталкивал контент за край окна на те же 8px.
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            ui.add_space(margin);
                            ui.vertical(|ui| {
                                ui.set_width(width);
                                ui.set_max_width(width);
                                // First-run wizard lives on Home: the sidebar
                                // stays usable, and returning to Home shows
                                // the wizard again until it is finished or
                                // skipped (onboarding_done).
                                let show_onboarding = self.page == ScreenPage::Home
                                    && crate::viewmodel::onboarding_required(&self.gui_state);
                                if show_onboarding {
                                    crate::screens::onboarding::show(self, ui, palette);
                                } else {
                                    match self.page {
                                        ScreenPage::Home => {
                                            crate::screens::home::show(self, ui, palette)
                                        }
                                        ScreenPage::Features => {
                                            crate::screens::features::show(self, ui, palette)
                                        }
                                        ScreenPage::Advanced => {
                                            crate::screens::advanced::show(self, ui, palette)
                                        }
                                        ScreenPage::Diagnostics => {
                                            crate::screens::diagnostics::show(self, ui, palette)
                                        }
                                        ScreenPage::About => {
                                            crate::screens::about::show(self, ui, palette)
                                        }
                                    }
                                }
                                ui.add_space(design::SPACING_LG);
                            });
                        });
                    });
            });
        panel.response.rect
    }

    /// Renders the shell panels in panel order and reports their outer rects.
    ///
    /// The bottom status bar is declared before the left sidebar so it claims
    /// a full-width bottom strip; the sidebar and central page stop above it.
    pub(crate) fn render_shell(
        &mut self,
        ctx: &egui::Context,
        palette: Palette,
    ) -> ShellPanels {
        let status_bar = self.render_status_bar(ctx, palette);
        let sidebar = self.render_sidebar(ctx, palette);
        let central = self.render_central_page(ctx, palette);
        ShellPanels {
            sidebar,
            status_bar,
            central,
        }
    }
}

impl eframe::App for MySwitcherGui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // GTK-цикл libappindicator: без прокачки сигналы пунктов tray-меню
        // не превращаются в MenuEvent. Не блокируем: false = только готовые события.
        #[cfg(target_os = "linux")]
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }

        // Держим кадры живыми и в простое: иначе tray-события и секундный опрос
        // статуса демона срабатывали бы только при взаимодействии с окном.
        ctx.request_repaint_after(std::time::Duration::from_millis(250));

        // Design decision: closing the window hides it to the tray where the
        // viewport supports it (X11). Wayland's winit set_visible is a no-op,
        // so there closing exits the GUI; the systemd daemon keeps running.
        let tray_available = self._tray.is_some();
        let wayland = is_wayland_session();
        if ctx.input(|input| input.viewport().close_requested()) {
            match close_action(
                self.gui_state.close_to_tray,
                self.quit_requested,
                tray_available,
                wayland,
            ) {
                CloseAction::HideWindow => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
                CloseAction::HandoffToTray => {
                    // Let eframe close the window (taskbar entry disappears)
                    // and hand the tray icon over to the tray-only process;
                    // drop our tray first so there is no duplicate icon.
                    self._tray = None;
                    self.tray_menu = None;
                    TRAY_HANDOFF.store(true, Ordering::SeqCst);
                    self.quit_requested = true;
                    self.sync_window_size_state(ctx);
                    let _ = self.save_gui_state();
                }
                CloseAction::Quit => {
                    self.quit_requested = true;
                    self.sync_window_size_state(ctx);
                    let _ = self.save_gui_state();
                }
            }
        }

        // A second launch sends `show\n` over the single-instance datagram
        // socket: bring the window back and focus it.
        let show_requested = self
            .single_instance
            .as_ref()
            .is_some_and(|instance| instance.take_show_request());
        if show_requested {
            self.show_window_pending = true;
        }
        if self.show_window_pending {
            self.show_main_window(ctx);
        }

        // Handle tray menu events (T3.4: маппинг id → действие — в tray.rs)
        if let Ok(event) = MenuEvent::receiver().try_recv() {
            self.handle_tray_event(ctx, tray::tray_action_for(&event.id.0));
        }

        // M25: периодические Status/Stats приходят из фонового воркера —
        // никакого block_on в update(), окно не замирает на IPC-таймаутах.
        self.drain_poll_updates();

        // T3.4 + M21: системная тема опрашивается в фоне (gsettings с
        // таймаутом, single-flight, кеш 5 с) и только при `theme = system`;
        // явные темы процесс не порождают вовсе.
        if let Some(dark) = self.theme_probe.poll(
            theme::system_theme_probe_needed(self.config.gui.theme),
            std::time::Instant::now(),
        ) {
            self.system_dark = dark;
        }
        let palette = theme::palette_for(self.config.gui.theme, self.system_dark);
        theme::apply_theme(ctx, palette);

        self.render_shell(ctx, palette);
        // модальное подтверждение удаления следов — поверх страницы,
        // пока флаг поднят (метод сам выходит при confirm_remove_traces = false).
        self.show_remove_traces_confirmation(ctx, palette);

        self.sync_window_size_state(ctx);

        // `--minimized` (GUI autostart at login): on Wayland winit cannot hide
        // a window (`set_visible` is a no-op), so ask the compositor to
        // minimize it instead (restorable from the taskbar). On X11 keep the
        // tray-only hide when a tray exists; without a tray the window stays
        // visible so it cannot become unreachable.
        if self.start_minimized {
            if wayland {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            } else if self._tray.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
            self.start_minimized = false;
        }
    }
}

impl MySwitcherGui {
    /// T3.4 + redesign: обработка действия из минимального tray-меню.
    /// Power — `power_off/power_on`, Auto — IPC `SetAutoSwitch`, Convert —
    /// IPC `ConvertSelection`; Open/Settings показывают окно (Settings — на
    /// Features); Quit выставляет `quit_requested` и закрывает окно.
    fn handle_tray_event(&mut self, ctx: &egui::Context, action: Option<TrayAction>) {
        if let Some(action) = action {
            match action {
                TrayAction::TogglePower => match action.power_off_intent(self.daemon_status.is_some()) {
                    Some(true) => self.power_off(),
                    Some(false) => self.power_on(),
                    None => {}
                },
                TrayAction::ToggleAutoSwitch => self.tray_toggle_auto_switch(),
                TrayAction::OpenWindow | TrayAction::OpenSettings => {
                    if action.reveals_window() {
                        if let Some(page) = action.target_page() {
                            self.set_page(page);
                        }
                        self.show_main_window(ctx);
                    }
                }
                TrayAction::ConvertSelection => {
                    if let Some(ipc) = action.ipc_request(&self.config) {
                        let lang = self.config.gui.language;
                        let response = self.runtime.block_on(request(&self.socket_path, &ipc));
                        match response {
                            Ok(DaemonResponse::SelectedTextConversion { text }) => {
                                let (message, message_type) =
                                    selection_conversion_banner(lang, &text);
                                self.message = message;
                                self.message_type = message_type;
                            }
                            Ok(DaemonResponse::Error { message }) => {
                                self.message = message;
                                self.message_type = MessageType::Error;
                            }
                            Ok(other) => {
                                self.message = format!("{}: {other:?}", bi(
                                    lang,
                                    "Unexpected daemon response to ConvertSelection",
                                    "Неожиданный ответ демона на ConvertSelection",
                                ));
                                self.message_type = MessageType::Error;
                            }
                            Err(error) => {
                                self.message = format!("{}: {error:#}", bi(
                                    lang,
                                    "Failed to convert selection",
                                    "Не удалось исправить выделение",
                                ));
                                self.message_type = MessageType::Error;
                            }
                        }
                    }
                }
                TrayAction::Quit => {
                    self.quit_requested = true;
                    self.sync_window_size_state(ctx);
                    let _ = self.save_gui_state();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        self.sync_tray_checks();
    }

    /// Brings the main window back from the tray and focuses it (used by
    /// single-instance show requests and tray Open/Settings actions).
    pub(crate) fn show_main_window(&mut self, ctx: &egui::Context) {
        self.show_window_pending = false;
        self.start_minimized = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        // Wayland ignores Focus: also request attention so the compositor can
        // raise/flash the window.
        ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
            egui::UserAttentionType::Informational,
        ));
    }

    /// Mirrors the current viewport inner size into `gui_state` and persists
    /// it (throttled) when it changed. Minimized/hidden windows are ignored.
    fn sync_window_size_state(&mut self, ctx: &egui::Context) {
        let size = ctx.input(|input| {
            let viewport = input.viewport();
            if viewport.minimized == Some(true) {
                None
            } else {
                viewport.inner_rect.map(|rect| rect.size())
            }
        });
        let Some(size) = size else {
            return;
        };
        if !size.x.is_finite() || !size.y.is_finite() || size.x < 1.0 || size.y < 1.0 {
            return;
        }
        let changed = match (self.gui_state.window_width, self.gui_state.window_height) {
            (Some(width), Some(height)) => {
                (width - size.x).abs() > 0.5 || (height - size.y).abs() > 0.5
            }
            _ => true,
        };
        if changed {
            self.gui_state.window_width = Some(size.x);
            self.gui_state.window_height = Some(size.y);
            self.gui_state_dirty = true;
        }
        if !self.gui_state_dirty {
            return;
        }
        let now = std::time::Instant::now();
        let due = self.last_gui_state_save.is_none_or(|last| {
            now.duration_since(last) >= GUI_STATE_SAVE_INTERVAL
        });
        if due {
            if self.save_gui_state().is_ok() {
                self.gui_state_dirty = false;
            }
            self.last_gui_state_save = Some(now);
        }
    }

    /// Тумблер «Автопереключение» из tray/About (гонка конфига C2): при
    /// живом демоне переключение уходит ТОЛЬКО через IPC SetAutoSwitch —
    /// демон сам пишет config.toml. Локальная запись owned-пути — только
    /// при доказанной смерти демона (`set_auto_switch_intent`), чтобы
    /// намерение не потерялось.
    fn tray_toggle_auto_switch(&mut self) {
        let enabled = !self.config.general.auto_switch;
        if let Err(message) = self.set_auto_switch_intent(enabled) {
            self.message = message;
            self.message_type = MessageType::Error;
        }
    }

    /// H4: намерение переключить auto_switch (daemon-owned путь). Живой
    /// демон — ТОЛЬКО IPC SetAutoSwitch (он сам пишет owned-путь под
    /// конфиг-локом; merge-save GUI этот путь отбрасывает — старый
    /// «фолбэк» молча терял намерение). Положительно доказанная смерть
    /// демона (три ping-пробы не ответили) — GUI единственный писатель и
    /// пишет ТОЛЬКО owned-путь поверх живого диска под конфиг-локом.
    /// Демон жив, но запрос сорвался (ping отвечает) — локальной записи
    /// НЕТ: «подвисший демон» не «остановленный», split-brain исключён.
    pub(crate) fn set_auto_switch_intent(&mut self, enabled: bool) -> Result<(), String> {
        let lang = self.config.gui.language;
        let response = self.runtime.block_on(request(
            &self.socket_path,
            &ClientRequest::SetAutoSwitch { enabled },
        ));
        match response {
            // Демон применил флаг и сам сохранит config.toml: зеркало и
            // снимок обновляются, локальной записи нет.
            Ok(DaemonResponse::Ack { .. }) => {
                self.config.general.auto_switch = enabled;
                self.config_snapshot.general.auto_switch = enabled;
                // локальное переключение сдвигает эпоху —
                // Status, начатый до Ack, не перетрёт новое значение.
                bump_auto_switch_epoch(&self.auto_switch_epoch);
                self.sync_tray_checks();
                return Ok(());
            }
            Ok(DaemonResponse::Error { message }) => {
                // Демон жив и отверг запрос: локально не пишем, показываем
                // его ошибку (запись «поверх головы» живого демона —
                // то, что было здесь раньше, и есть split-brain).
                return Err(message);
            }
            // Прочие ответы живого демона (неожиданные) — как Error:
            // локально не пишем, показываем отказ.
            Ok(other) => {
                return Err(format!("unexpected daemon response: {other:?}"));
            }
            Err(_) => {}
        }

        // Положительная проверка смерти демона.
        for _ in 0..3 {
            if matches!(
                self.runtime
                    .block_on(request(&self.socket_path, &ClientRequest::Ping)),
                Ok(DaemonResponse::Pong)
            ) {
                return Err(tr(lang, "daemon_did_not_apply_switch").to_string());
            }
        }

        // Демон не отвечает: GUI — единственный писатель. Пишем ТОЛЬКО
        // owned-путь; лок на всё read-merge-write окно берёт сам
        // save_owned_only (внешний flock запрещён — см. save_auto_switch_offline).
        let offline = save_auto_switch_offline(
            &mut self.config,
            &mut self.config_snapshot,
            &self.config_path,
            enabled,
            &self.auto_switch_epoch,
        );
        if offline.is_ok() {
            self.sync_tray_checks();
        }
        offline.map_err(|error| tr(lang, "offline_auto_switch_save_failed").replace("{error}", &format!("{error:#}")))
    }

    /// Минимальное tray-меню: галочки Power (демон запущен) и Auto-switch
    /// отражают актуальное состояние.
    fn sync_tray_checks(&self) {
        let Some(handles) = &self.tray_menu else {
            return;
        };
        handles.power.set_checked(self.daemon_status.is_some());
        handles.auto.set_checked(self.config.general.auto_switch);
    }
}

/// Инициализация tray icon с минимальным меню:
/// Power, Auto-switch (галочка), разделитель, Open MySwitcher,
/// Convert Selection, Settings, разделитель, Quit. Лейблы локализованы по
/// `config.gui.language`. Ошибку вызывающая сторона игнорирует (tray
/// best-effort: в headless-сессии окно всё равно должно работать).
pub(crate) fn init_tray(language: UiLanguage, config: &AppConfig) -> Result<(TrayIcon, TrayHandles)> {
    let icon = Icon::from_rgba(build_icon_rgba(), 16, 16).context("failed to build tray icon")?;
    let menu = Menu::new();
    let toggle_power = CheckMenuItem::with_id(
        tray::TRAY_ID_TOGGLE_POWER,
        bi(language, "Power", "Питание"),
        false,
        true,
        None,
    );
    let toggle_auto = CheckMenuItem::with_id(
        tray::TRAY_ID_TOGGLE_AUTO,
        tr(language, "tray_auto_switch"),
        config.general.auto_switch,
        true,
        None,
    );
    let open = MenuItem::with_id(
        tray::TRAY_ID_OPEN,
        bi(language, "Open MySwitcher", "Открыть MySwitcher"),
        true,
        None,
    );
    let convert_sel = MenuItem::with_id(
        tray::TRAY_ID_CONVERT,
        tr(language, "tray_convert_selection"),
        true,
        None,
    );
    let settings = MenuItem::with_id(
        tray::TRAY_ID_SETTINGS,
        tr(language, "settings"),
        true,
        None,
    );
    let quit = MenuItem::with_id(
        tray::TRAY_ID_QUIT,
        tr(language, "quit"),
        true,
        None,
    );
    menu.append(&toggle_power)?;
    menu.append(&toggle_auto)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&open)?;
    menu.append(&convert_sel)?;
    menu.append(&settings)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&quit)?;

    let tray = TrayIconBuilder::new()
        .with_tooltip("MySwitcher")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .build()
        .context("failed to create tray icon")?;

    Ok((
        tray,
        TrayHandles {
            power: toggle_power,
            auto: toggle_auto,
        },
    ))
}

/// Построение RGBA иконки
fn build_icon_rgba() -> Vec<u8> {
    let mut rgba = vec![0u8; 16 * 16 * 4];

    for y in 0..16 {
        for x in 0..16 {
            let idx = (y * 16 + x) * 4;
            let (r, g, b) = if x < 8 { (32, 96, 196) } else { (196, 64, 32) };
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = 255;
        }
    }

    rgba
}

/// Проверка членства пользователя в группе
fn current_user_name() -> Option<String> {
    if let Ok(user) = env::var("USER") {
        let trimmed = user.trim();
        if !trimmed.is_empty() && trimmed != "root" {
            return Some(trimmed.to_string());
        }
    }

    let output = Command::new("id").arg("-un").output().ok()?;
    if !output.status.success() {
        return None;
    }

    let user = String::from_utf8(output.stdout).ok()?;
    let trimmed = user.trim();
    if trimmed.is_empty() || trimmed == "root" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn check_account_group_membership(user_name: &str, group_name: &str) -> bool {
    group_listing(&["-nG", user_name])
        .map(|groups| groups.iter().any(|group| group == group_name))
        .unwrap_or(false)
}

fn check_session_group_membership(group_name: &str) -> bool {
    group_listing(&["-nG"])
        .map(|groups| groups.iter().any(|group| group == group_name))
        .unwrap_or(false)
}

fn group_listing(args: &[&str]) -> Option<Vec<String>> {
    let output = Command::new("id").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }

    let groups = String::from_utf8(output.stdout).ok()?;
    Some(groups.split_whitespace().map(str::to_string).collect())
}

/// Kind of a filesystem entry used by helper trust validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CandidateFileKind {
    RegularFile,
    Symlink,
    Directory,
    Other,
}

/// Synthetic filesystem metadata consumed by the pure trust validator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CandidateMetadata {
    uid: u32,
    mode: u32,
    kind: CandidateFileKind,
}

/// Why an install helper candidate was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InstallScriptRejection {
    RelativePath,
    Missing,
    Symlink,
    NotRegularFile,
    UnprivilegedOwner,
    GroupOrWorldWritable,
    UntrustedParent,
}

impl InstallScriptRejection {
    fn code(self) -> &'static str {
        match self {
            Self::RelativePath => "relative-path",
            Self::Missing => "missing",
            Self::Symlink => "symlink",
            Self::NotRegularFile => "not-regular-file",
            Self::UnprivilegedOwner => "unprivileged-owner",
            Self::GroupOrWorldWritable => "group-or-world-writable",
            Self::UntrustedParent => "untrusted-parent",
        }
    }
}

/// Result of running the privileged helper command through the injectable seam.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrivilegedCommandOutput {
    success: bool,
    stdout: String,
    stderr: String,
}

/// Localized, actionable error for missing/untrusted install helpers.
fn install_script_rejection_message(
    lang: UiLanguage,
    rejection: InstallScriptRejection,
) -> String {
    let base = bi(
        lang,
        "Install helper was not found or is not trusted. Run ./install.sh to install MySwitcher system-wide, then try again.",
        "Хелпер установки не найден или не является доверенным. Запустите ./install.sh для системной установки MySwitcher и повторите попытку.",
    );
    format!("{base} [{}]", rejection.code())
}

/// Pure helper trust validator: rejects relative paths, non-regular files,
/// symlinks, non-root-owned files, group/world-writable files, and any parent
/// directory (up to `/`) that is not a root-owned non-writable directory.
///
/// Metadata is injected so tests can exercise synthetic ownership/mode/file
/// type combinations without touching the real filesystem or requiring root.
fn validate_install_script_candidate_with<F>(
    path: &Path,
    metadata: F,
) -> std::result::Result<(), InstallScriptRejection>
where
    F: Fn(&Path) -> Option<CandidateMetadata>,
{
    if !path.is_absolute() {
        return Err(InstallScriptRejection::RelativePath);
    }
    let candidate = metadata(path).ok_or(InstallScriptRejection::Missing)?;
    match candidate.kind {
        CandidateFileKind::Symlink => return Err(InstallScriptRejection::Symlink),
        CandidateFileKind::RegularFile => {}
        CandidateFileKind::Directory | CandidateFileKind::Other => {
            return Err(InstallScriptRejection::NotRegularFile)
        }
    }
    if candidate.uid != 0 {
        return Err(InstallScriptRejection::UnprivilegedOwner);
    }
    if candidate.mode & 0o022 != 0 {
        return Err(InstallScriptRejection::GroupOrWorldWritable);
    }

    let parent = path.parent().ok_or(InstallScriptRejection::Missing)?;
    for ancestor in parent.ancestors() {
        let dir = metadata(ancestor).ok_or(InstallScriptRejection::UntrustedParent)?;
        if dir.kind != CandidateFileKind::Directory
            || dir.uid != 0
            || dir.mode & 0o022 != 0
        {
            return Err(InstallScriptRejection::UntrustedParent);
        }
    }
    Ok(())
}

fn candidate_metadata(path: &Path) -> Option<CandidateMetadata> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::symlink_metadata(path).ok()?;
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() {
        CandidateFileKind::Symlink
    } else if file_type.is_file() {
        CandidateFileKind::RegularFile
    } else if file_type.is_dir() {
        CandidateFileKind::Directory
    } else {
        CandidateFileKind::Other
    };
    Some(CandidateMetadata {
        uid: metadata.uid(),
        mode: metadata.mode() & 0o7777,
        kind,
    })
}

/// Validate a real candidate and return its canonical parent + file name so
/// pkexec never follows an attacker-controlled parent symlink after checking.
fn validate_install_script_candidate(
    path: &Path,
) -> std::result::Result<PathBuf, InstallScriptRejection> {
    if !path.is_absolute() {
        return Err(InstallScriptRejection::RelativePath);
    }
    let parent = path.parent().ok_or(InstallScriptRejection::Missing)?;
    let file_name = path.file_name().ok_or(InstallScriptRejection::Missing)?;
    let canonical_parent = fs::canonicalize(parent).map_err(|_| InstallScriptRejection::Missing)?;
    let canonical_path = canonical_parent.join(file_name);
    validate_install_script_candidate_with(&canonical_path, candidate_metadata)?;
    Ok(canonical_path)
}

/// кандидаты на скрипт привилегированной установки, по порядку
/// поиска. Доверенные установленные абсолютные хелперы идут первыми:
/// `<префикс>/share/myswitcher` относительно каталога GUI-бинаря
/// (install.sh ставит хелпер именно туда), затем `/usr/local/share/myswitcher`
/// и `/usr/share/myswitcher`. В конце — bundle/portable-корень
/// (MYSWITCHER_PORTABLE_ROOT выигрывает, см. current_bundle_root) и текущий
/// каталог: они допускаются только если пройдут root-валидацию (в release
/// пользовательские кандидаты отклоняются с подсказкой запустить install.sh).
/// `exe_path = None` (путь бинаря недоступен) убирает только кандидатов
/// относительно бинаря — остальные проверяются.
fn install_script_candidates_with_root(
    exe_path: Option<&Path>,
    portable_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();

    // GUI-бинарь лежит в <prefix>/bin (как myswitcherd рядом с ним ищет
    // detect_daemon_executable), хелпер — в <prefix>/share/myswitcher.
    if let Some(prefix) = exe_path
        .and_then(|path| path.parent())
        .and_then(|exe_dir| exe_dir.parent())
    {
        let share_dir = prefix.join("share/myswitcher");
        candidates.push(share_dir.join("install-udev-polkit.sh"));
        candidates.push(share_dir.join("install-udev.sh"));
    }

    for share_dir in ["/usr/local/share/myswitcher", "/usr/share/myswitcher"] {
        candidates.push(PathBuf::from(share_dir).join("install-udev-polkit.sh"));
        candidates.push(PathBuf::from(share_dir).join("install-udev.sh"));
    }

    let bundle_root = portable_root
        .map(Path::to_path_buf)
        .or_else(|| exe_path.and_then(bundle_root_for_exe_path));
    if let Some(root) = bundle_root {
        candidates.push(root.join("scripts/install-udev-polkit.sh"));
        candidates.push(root.join("systemd/install-udev.sh"));
    }

    candidates.push(PathBuf::from("scripts/install-udev-polkit.sh"));

    candidates
}

fn install_script_candidates(exe_path: Option<&Path>) -> Vec<PathBuf> {
    let portable_root = env::var_os("MYSWITCHER_PORTABLE_ROOT").map(PathBuf::from);
    install_script_candidates_with_root(exe_path, portable_root.as_deref())
}

/// Поиск доверенного скрипта установки: первый кандидат, прошедший
/// root-валидацию (абсолютный путь, regular file не symlink, uid 0,
/// без group/world write, все родительские каталоги до `/` — root-owned
/// и не group/world-writable).
fn find_install_script() -> std::result::Result<PathBuf, InstallScriptRejection> {
    let candidates = install_script_candidates(env::current_exe().ok().as_deref());
    let mut last_rejection = InstallScriptRejection::Missing;
    for candidate in candidates {
        match validate_install_script_candidate(&candidate) {
            Ok(path) => return Ok(path),
            Err(rejection) => last_rejection = rejection,
        }
    }
    Err(last_rejection)
}

/// Executable seam around helper discovery, validation and privileged command
/// invocation. Production passes `find_install_script` and the real `pkexec`
/// runner; tests inject both so rejection is verified without spawning pkexec.
fn run_privileged_setup_with<FindScript, RunCommand>(
    lang: UiLanguage,
    find_script: FindScript,
    script_args: &[&str],
    run_command: RunCommand,
) -> Result<PrivilegedCommandOutput>
where
    FindScript: FnOnce() -> std::result::Result<PathBuf, InstallScriptRejection>,
    RunCommand: FnOnce(&Path, &[&str]) -> Result<PrivilegedCommandOutput>,
{
    let script_path = find_script().map_err(|rejection| {
        anyhow!("{}", install_script_rejection_message(lang, rejection))
    })?;
    let output = run_command(&script_path, script_args).with_context(|| {
        format!("failed to execute pkexec for {}", script_path.display())
    })?;
    if !output.success {
        let stderr = output.stderr.trim().to_string();
        let stdout = output.stdout.trim().to_string();
        let failure = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            tr(lang, "privileged_setup_failed").to_string()
        };
        bail!("{failure}");
    }
    Ok(output)
}

/// Вспомогательные функции (делегируют в `daemon_ctl`).
fn systemctl_user(args: &[&str]) -> Result<(String, String)> {
    daemon_ctl::systemctl_user(args)
}

fn stop_and_disable_service() -> Result<()> {
    let mut failures = Vec::new();

    if let Err(error) = daemon_ctl::disable_service() {
        failures.push(error.to_string());
    }

    if let Err(error) =
        daemon_ctl::systemctl_user_ignore_missing(&["stop", daemon_ctl::SERVICE_UNIT])
    {
        failures.push(error.to_string());
    }

    if let Err(error) =
        daemon_ctl::systemctl_user_ignore_missing(&["disable", daemon_ctl::SERVICE_UNIT])
    {
        failures.push(error.to_string());
    }

    if failures.is_empty() {
        Ok(())
    } else {
        bail!("{}", failures.join(" | "))
    }
}

/// lock-файл single-instance демона рядом с сокетом —
/// `<socket>.lock` (та же схема, что `instance_lock_path` в демоне).
fn socket_lock_path(socket_path: &Path) -> PathBuf {
    let mut lock = socket_path.as_os_str().to_os_string();
    lock.push(".lock");
    PathBuf::from(lock)
}

/// эффективный socket path из конфига (кастомный override или
/// дефолтный путь из `AppPaths`).
fn socket_path_for_config(config: &AppConfig, paths: &AppPaths) -> PathBuf {
    config
        .backend
        .socket_path
        .clone()
        .unwrap_or_else(|| paths.socket_path.clone())
}

fn remove_local_traces(paths: &AppPaths, socket_path: &Path) -> Result<()> {
    remove_local_traces_with(paths, socket_path, home_dir().as_deref(), true)
}

/// снимает XDG-запись автозапуска GUI в явном базовом
/// каталоге XDG config (`$XDG_CONFIG_HOME`/`$HOME/.config`). Отдельная от
/// env-функции форма — герметичный тест на temp-dir.
fn remove_gui_autostart_traces_at(base_config_dir: &Path) -> Result<()> {
    crate::autostart::disable_at(&crate::autostart::autostart_path_in(base_config_dir))
}

/// Тестируемая часть `remove_local_traces`: home и перезагрузка systemd
/// инъектируются, чтобы герметичный temp-dir тест не трогал реальный
/// `$HOME/.config/systemd/user` и не запускал systemctl.
fn remove_local_traces_with(
    paths: &AppPaths,
    socket_path: &Path,
    home: Option<&Path>,
    reload_systemd: bool,
) -> Result<()> {
    let mut remove_file_targets = vec![
        paths.config_path.as_path(),
        paths.learning_path.as_path(),
        paths.stats_path.as_path(),
        paths.ml_model_path.as_path(),
        paths.ml_feedback_path.as_path(),
        paths.crash_state_path.as_path(),
        paths.socket_path.as_path(),
    ];
    if socket_path != paths.socket_path.as_path() {
        remove_file_targets.push(socket_path);
    }

    // удалить и lock-файлы сокетов (`<socket>.lock`) для
    // текущего (возможно кастомного) и дефолтного socket path.
    let default_lock = socket_lock_path(&paths.socket_path);
    let current_lock = socket_lock_path(socket_path);
    remove_file_targets.push(default_lock.as_path());
    if current_lock != default_lock {
        remove_file_targets.push(current_lock.as_path());
    }

    for file in remove_file_targets {
        remove_file_if_exists(file)?;
    }

    if let Some(home) = home {
        for unit_path in [
            home.join(".config/systemd/user").join(SERVICE_NAME),
            home.join(".config/systemd/user/default.target.wants")
                .join(SERVICE_NAME),
            home.join(".config/systemd/user/graphical-session.target.wants")
                .join(SERVICE_NAME),
            home.join(".config/systemd/user/plasma-workspace.target.wants")
                .join(SERVICE_NAME),
            home.join(".local/share/systemd/user").join(SERVICE_NAME),
        ] {
            remove_file_if_exists(&unit_path)?;
        }
    }

    for dir in [
        &paths.log_dir,
        &paths.state_dir,
        &paths.data_dir,
        &paths.config_dir,
    ] {
        remove_dir_all_if_exists(dir)?;
    }

    if paths.portable_mode {
        if let Some(root) = &paths.portable_root {
            let portable_root = root.join(".myswitcher-portable");
            remove_dir_if_empty(&portable_root)?;
        }
    }

    if reload_systemd {
        let _ = daemon_ctl::systemctl_user_ignore_missing(&["daemon-reload"]);
    }
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

fn remove_dir_all_if_exists(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }

    fs::remove_dir_all(path).with_context(|| format!("failed to remove {}", path.display()))
}

fn remove_dir_if_empty(path: &Path) -> Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

fn existing_service_unit_path() -> Option<PathBuf> {
    daemon_ctl::existing_service_unit_path()
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

/// F18: подсказка release-сборке, если демон не найден. Release GUI никогда
/// не запускает cargo сам — только объясняет пользователю, как поставить демон.
const DAEMON_MISSING_RELEASE_HINT: &str = "Демон myswitcherd не найден. Установите MySwitcher через ./install.sh или соберите myswitcher-daemon (cargo build --release -p myswitcher-daemon).";

/// F18: авто-сборка демона из исходников разрешена ТОЛЬКО debug-сборке GUI.
/// Единственная точка решения: release-бинарь никогда не порождает cargo
/// синхронно во время запуска (это могло подвесить GUI и смешать профили).
fn auto_build_daemon_allowed() -> bool {
    cfg!(debug_assertions)
}

fn run_cargo_daemon_build(root: &Path) -> Result<bool> {
    let build_status = Command::new("cargo")
        .current_dir(root)
        .args(["build", "--release", "-p", "myswitcher-daemon"])
        .status()
        .context("failed to invoke cargo build for myswitcher-daemon")?;
    Ok(build_status.success())
}

pub(crate) fn detect_daemon_executable() -> Result<PathBuf> {
    let gui_executable = env::current_exe().context("failed to resolve current GUI executable")?;
    let root = current_bundle_root();
    detect_daemon_executable_in(
        &gui_executable,
        root.as_deref(),
        Path::new("/usr/bin/myswitcherd"),
        auto_build_daemon_allowed(),
        &mut run_cargo_daemon_build,
    )
}

/// F18: поиск бинаря демона с инъекцией авто-сборки и путей — тестируется
/// без env и без реального запуска cargo. `allow_auto_build` приходит из
/// единственной точки решения `auto_build_daemon_allowed`.
fn detect_daemon_executable_in(
    gui_executable: &Path,
    root: Option<&Path>,
    packaged: &Path,
    allow_auto_build: bool,
    run_cargo_build: &mut dyn FnMut(&Path) -> Result<bool>,
) -> Result<PathBuf> {
    if let Some(parent) = gui_executable.parent() {
        let sibling = parent.join("myswitcherd");
        if sibling.exists() {
            return Ok(sibling);
        }
    }

    if let Some(root) = root {
        if let Some(candidate) = first_existing_daemon_candidate(root) {
            return Ok(candidate);
        }

        // Source checkout fallback: if daemon binary is missing but Cargo.toml exists,
        // try building myswitcherd once so one-click setup can recover automatically.
        // Release profile: the daemon runs long-lived on the user session, and the
        // GUI itself is a release binary — a debug daemon would be a version mismatch.
        // F18: только debug GUI — release никогда не запускает cargo.
        if allow_auto_build && root.join("Cargo.toml").exists() && run_cargo_build(root)? {
            if let Some(candidate) = first_existing_daemon_candidate(root) {
                return Ok(candidate);
            }
        }
    }

    if packaged.exists() {
        return Ok(packaged.to_path_buf());
    }

    if !allow_auto_build {
        bail!("{DAEMON_MISSING_RELEASE_HINT}");
    }
    bail!("could not locate myswitcherd next to the GUI executable or in /usr/bin")
}

fn first_existing_daemon_candidate(root: &Path) -> Option<PathBuf> {
    // Release first: a stale debug binary from an old build would silently
    // run pre-release code against the current GUI (observed 2026-11-06).
    [
        root.join("target/release/myswitcherd"),
        root.join("bin/myswitcherd"),
        root.join("target/debug/myswitcherd"),
    ]
    .into_iter()
    .find(|candidate| candidate.exists())
}

#[cfg(test)]
fn build_user_service(daemon_path: &Path, portable_root: Option<&Path>) -> String {
    daemon_ctl::build_user_service(daemon_path, portable_root)
}

#[cfg(test)]
fn systemd_quote(value: &str) -> String {
    daemon_ctl::systemd_quote(value)
}

fn current_bundle_root() -> Option<PathBuf> {
    if let Some(root) = env::var_os("MYSWITCHER_PORTABLE_ROOT").map(PathBuf::from) {
        return Some(root);
    }

    bundle_root_for_exe_path(&env::current_exe().ok()?)
}

/// bundle root по пути бинаря — каталог exe, а для cargo-сборки
/// (target/{release,debug}/) — корень репозитория на два уровня выше.
/// Выделено из current_bundle_root, чтобы install_script_candidates мог
/// строить список кандидатов от произвольного exe_path (тестируемо).
fn bundle_root_for_exe_path(exe: &Path) -> Option<PathBuf> {
    let parent = exe.parent()?.to_path_buf();
    if (parent.file_name().and_then(|name| name.to_str()) == Some("release")
        || parent.file_name().and_then(|name| name.to_str()) == Some("debug"))
        && parent.parent()?.file_name().and_then(|name| name.to_str()) == Some("target")
    {
        return parent.parent()?.parent().map(|path| path.to_path_buf());
    }

    Some(parent)
}

fn normalize_full_access_backend(config: &mut AppConfig) -> bool {
    let mut changed = false;

    if config.backend.mode != BackendMode::Evdev {
        config.backend.mode = BackendMode::Evdev;
        changed = true;
    }

    if !config.backend.enable_evdev {
        config.backend.enable_evdev = true;
        changed = true;
    }

    if !config.backend.enable_wayland {
        config.backend.enable_wayland = true;
        changed = true;
    }

    if !config.backend.enable_x11 {
        config.backend.enable_x11 = true;
        changed = true;
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::{
        build_user_service, normalize_full_access_backend, selection_conversion_banner,
        systemd_quote, MessageType,
    };
    use myswitcher_config::{AppConfig, BackendMode, UiLanguage};
    use std::path::{Path, PathBuf};

    #[test]
    fn selection_conversion_banner_does_not_echo_selected_text() {
        let marked = "secret-password-😀";
        for lang in [UiLanguage::English, UiLanguage::Russian] {
            let (banner, kind) = selection_conversion_banner(lang, marked);
            assert_eq!(kind, MessageType::Success);
            assert!(!banner.is_empty());
            assert!(
                !banner.contains(marked) && !banner.contains("secret") && !banner.contains('😀'),
                "banner must not echo selected text: {banner:?}"
            );
        }

        for lang in [UiLanguage::English, UiLanguage::Russian] {
            let (banner, kind) = selection_conversion_banner(lang, "");
            assert_eq!(kind, MessageType::Info);
            assert!(banner.contains("Nothing selected") || banner.contains("Нет выделения"));
        }
    }

    #[test]
    fn systemd_quote_escapes_special_characters() {
        assert_eq!(
            systemd_quote("/tmp/MySwitcher \"portable\"\\bundle"),
            "\"/tmp/MySwitcher \\\"portable\\\"\\\\bundle\""
        );
    }

    #[test]
    fn build_user_service_preserves_portable_root() {
        let unit = build_user_service(
            Path::new("/tmp/MySwitcher/bin/myswitcherd"),
            Some(Path::new("/tmp/MySwitcher bundle")),
        );

        assert!(unit.contains("ExecStart=\"/tmp/MySwitcher/bin/myswitcherd\" --mode configured"));
        assert!(unit.contains("WorkingDirectory=/tmp/MySwitcher bundle"));
        assert!(unit.contains("Environment=\"MYSWITCHER_PORTABLE_ROOT=/tmp/MySwitcher bundle\""));
    }

    /// HUNT: app.rs `build_user_service` маршрутизирован через daemon_ctl —
    /// шаблон обязан нести WatchdogSec/NotifyAccess и не содержать RUST_LOG
    /// или WantedBy=default.target (старый legacy-шаблон это ломал).
    #[test]
    fn build_user_service_routes_to_capable_daemon_ctl_template() {
        let unit = build_user_service(Path::new("/usr/bin/myswitcherd"), None);
        assert!(unit.contains("WatchdogSec=2"), "unit:\n{unit}");
        assert!(unit.contains("NotifyAccess=main"), "unit:\n{unit}");
        assert!(!unit.contains("RUST_LOG"), "unit:\n{unit}");
        assert!(
            !unit.contains("WantedBy=default.target"),
            "unit:\n{unit}"
        );
        assert!(unit.contains("WantedBy=graphical-session.target"));
    }

    #[test]
    fn normalize_full_access_backend_switches_mode_and_capabilities() {
        let mut config = AppConfig::default();
        config.backend.mode = BackendMode::X11;
        config.backend.enable_evdev = false;
        config.backend.enable_wayland = false;
        config.backend.enable_x11 = false;

        let changed = normalize_full_access_backend(&mut config);

        assert!(changed);
        assert_eq!(config.backend.mode, BackendMode::Evdev);
        assert!(config.backend.enable_evdev);
        assert!(config.backend.enable_wayland);
        assert!(config.backend.enable_x11);

        // Дефолтный (уже нормализованный) конфиг повторно не меняется.
        let mut default_config = AppConfig::default();
        assert!(!normalize_full_access_backend(&mut default_config));
    }

    /// Приёмка T4.3: single-instance в GUI-процессе — при живом демоне старт
    /// не нужен, а поднятый флаг запрещает второй подпроцесс демона.
    #[test]
    fn may_spawn_daemon_gates_on_alive_daemon_and_flag() {
        use super::may_spawn_daemon;

        // Живой демон на сокете — GUI просто подключается, старт не нужен.
        assert!(!may_spawn_daemon(false, true));
        // Флаг single-instance поднят — второй подпроцесс не плодим.
        assert!(!may_spawn_daemon(true, false));
        assert!(!may_spawn_daemon(true, true));
        // Демон мёртв, процесс ещё не порождал демона — можно стартовать.
        assert!(may_spawn_daemon(false, false));
    }

    /// запрос статуса по сокету, которого нет (пустой temp-каталог),
    /// обязан вернуть Err — именно этот Err refresh_status превращает в
    /// daemon_status = None (мёртвый демон больше не выглядит запущенным).
    #[test]
    fn request_status_errors_on_missing_socket() {
        use super::request_status;
        use std::time::SystemTime;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-gf07-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir for missing-socket test");
        let socket_path = dir.join("daemon.sock");

        let runtime = tokio::runtime::Runtime::new().expect("create tokio runtime for test");
        let result = runtime.block_on(request_status(&socket_path));

        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_err(), "missing socket must make request_status fail");
    }

    /// чистый путь отказа — Err на входе означает «демона нет»
    /// (Ok(None)); успешный статус проходит как Ok(Some(..)).
    #[test]
    fn status_after_result_maps_error_to_none_and_ok_to_some() {
        use super::status_after_result;
        use myswitcher_config::BackendMode;
        use myswitcher_ipc::DaemonStatus;

        let failed: anyhow::Result<DaemonStatus> =
            Err(anyhow::anyhow!("daemon is gone (test fixture)"));
        assert!(status_after_result(failed)
            .expect("error input maps to Ok(None)")
            .is_none());

        let status = DaemonStatus {
            mode: "configured".to_string(),
            auto_switch: true,
            active_layout: myswitcher_core::Layout::EnUs,
            backend_name: "test-backend".to_string(),
            last_error: None,
            portable_mode: false,
            platform: myswitcher_platform::probe_platform(BackendMode::Evdev, None),
            capture_mode: "passive".to_string(),
        };
        let mapped = status_after_result(Ok(status)).expect("Ok input maps to Ok(Some(..))");
        let mapped = mapped.expect("Ok input must stay Some");
        assert!(mapped.auto_switch);
        assert_eq!(mapped.mode, "configured");
    }

    /// F19: чистый путь опроса статистики — успех заменяет снимок без
    /// ошибки; отказ (Err, Error-ответ, чужой вариант) сохраняет последний
    /// хороший снимок и возвращает текст ошибки для баннера.
    #[test]
    fn stats_after_result_keeps_last_good_snapshot_on_error() {
        use super::stats_after_result;
        use myswitcher_ipc::{DaemonResponse, StatsSnapshot};

        let good = StatsSnapshot {
            corrected_words: 7,
            ..StatsSnapshot::default()
        };
        let previous = Some(good.clone());

        let (snapshot, error) =
            stats_after_result(Ok(DaemonResponse::Stats(good.clone())), &None);
        assert_eq!(
            snapshot.expect("success must produce a snapshot").corrected_words,
            7
        );
        assert!(error.is_none());

        let (snapshot, error) = stats_after_result(
            Err(anyhow::anyhow!("daemon is gone (test fixture)")),
            &previous,
        );
        assert_eq!(
            snapshot.expect("last good snapshot must survive").corrected_words,
            7
        );
        assert!(error.is_some());

        let (snapshot, error) = stats_after_result(
            Ok(DaemonResponse::Error {
                message: "no stats".to_string(),
            }),
            &previous,
        );
        assert_eq!(
            snapshot.expect("last good snapshot must survive").corrected_words,
            7
        );
        assert!(error.expect("Error response must surface").contains("no stats"));

        let (snapshot, error) = stats_after_result(Ok(DaemonResponse::Pong), &previous);
        assert_eq!(
            snapshot.expect("last good snapshot must survive").corrected_words,
            7
        );
        assert!(error.is_some());
    }

    /// Stale-guard (сеанс 2026-11-14): starttime парсится из `/proc/<pid>/stat`
    /// даже при comm с пробелами/скобками; btime — из строки `/proc/stat`;
    /// «бинарь новее процесса» — признак устаревания.
    #[test]
    fn proc_stat_parsers_extract_starttime_and_btime() {
        use super::{daemon_binary_is_stale, parse_btime, parse_stat_starttime};

        // От state до starttime: поля 4..21 (18 штук), поле 22 = starttime.
        // tail[0]=state, tail[19]=starttime.
        let tail: Vec<String> = std::iter::once("S".to_string())
            .chain((4..=21).map(|i| format!("f{i}")))
            .collect();
        let stat = format!("42 (myswitcherd) {} 7777777 999 42 rest", tail.join(" "));
        assert_eq!(parse_stat_starttime(&stat), Some(7777777));
        assert_eq!(parse_stat_starttime("garbage without tail"), None);

        assert_eq!(parse_btime("btime 1731500000\nother 1\n"), Some(1731500000));
        assert_eq!(parse_btime("cpu0 1 2\n"), None);

        // mtime бинаря позже старта процесса → демон устарел.
        let old_start = 1_731_500_000u64;
        let rebuilt = old_start + 3600;
        assert!(daemon_binary_is_stale(rebuilt, old_start));
        assert!(!daemon_binary_is_stale(old_start, old_start));
        assert!(!daemon_binary_is_stale(old_start - 100, old_start));
    }

    /// кеш локальной диагностики платформы. Свежий снимок
    /// (или диагностика, только что пришедшая по IPC) отменяет локальный
    /// probe; истёкший/отсутствующий — проб выполняется.
    #[test]
    fn local_probe_cache_fresh_gates_by_interval() {
        use super::{local_probe_cache_fresh, LOCAL_PLATFORM_CACHE};
        use std::time::Duration;

        let now = std::time::Instant::now();

        // Кеша нет (первый запуск до bootstrap-проба) — нужно пробить.
        assert!(!local_probe_cache_fresh(None, now));
        // Только что пробили (или получили platform по IPC) — свежо.
        assert!(local_probe_cache_fresh(Some(now), now));
        // Чуть младше интервала — свежо, проб не нужен.
        let almost = now
            .checked_sub(LOCAL_PLATFORM_CACHE - Duration::from_millis(100))
            .unwrap();
        assert!(local_probe_cache_fresh(Some(almost), now));
        // Интервал истёк — проб снова нужен.
        let stale = now
            .checked_sub(LOCAL_PLATFORM_CACHE + Duration::from_secs(1))
            .unwrap();
        assert!(!local_probe_cache_fresh(Some(stale), now));
        // Ровно на границе интервала — уже не свежо (строгое <).
        let boundary = now.checked_sub(LOCAL_PLATFORM_CACHE).unwrap();
        assert!(!local_probe_cache_fresh(Some(boundary), now));
    }

    /// остановка демонов перед очисткой при отсутствующем сокете и
    /// без поднятого GUI подпроцесса обязана завершиться без паники
    /// (Shutdown-ошибка игнорируется — демона может не быть).
    #[test]
    fn stop_daemons_before_uninstall_tolerates_missing_socket_and_no_child() {
        use super::stop_daemons_before_uninstall;
        use std::time::SystemTime;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-gf08-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir for missing-socket stop test");
        let socket_path = dir.join("daemon.sock");

        let runtime = tokio::runtime::Runtime::new().expect("create tokio runtime for test");
        let mut child: Option<std::process::Child> = None;
        let warnings = stop_daemons_before_uninstall(&runtime, &socket_path, &mut child);

        let _ = std::fs::remove_dir_all(&dir);
        assert!(child.is_none());
        assert!(
            warnings.is_empty(),
            "no daemon and no socket to wait for: no warnings expected, got {warnings:?}"
        );
    }

    /// общий stop_daemons-путь обязан убить GUI-поднятый
    /// дочерний процесс и сбросить GUI_SPAWNED_DAEMON, даже без сокета и
    /// systemd. Герметично: настоящий child `sleep`, временный сокет.
    #[test]
    fn stop_daemons_before_uninstall_kills_gui_child_and_clears_flag() {
        use super::{stop_daemons_before_uninstall, GUI_SPAWNED_DAEMON};
        use std::sync::atomic::Ordering;
        use std::time::SystemTime;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-hunt-core-1-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let socket_path = dir.join("daemon.sock");

        let runtime = tokio::runtime::Runtime::new().expect("create tokio runtime");
        let mut child = Some(
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep child"),
        );
        GUI_SPAWNED_DAEMON.store(true, Ordering::SeqCst);

        let warnings = stop_daemons_before_uninstall(&runtime, &socket_path, &mut child);
        GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);

        let _ = std::fs::remove_dir_all(&dir);
        assert!(child.is_none(), "child slot must be cleared");
        assert!(
            !GUI_SPAWNED_DAEMON.load(Ordering::SeqCst),
            "GUI_SPAWNED_DAEMON flag must be cleared"
        );
        assert!(
            warnings.is_empty(),
            "existing socket-less kill path should not warn, got {warnings:?}"
        );
    }

    fn hermetic_app_paths(root: &Path) -> myswitcher_config::AppPaths {
        use myswitcher_config::AppPaths;

        AppPaths {
            portable_mode: false,
            portable_root: None,
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            state_dir: root.join("state"),
            log_dir: root.join("logs"),
            socket_path: root.join("sockets/myswitcherd.sock"),
            config_path: root.join("config/config.toml"),
            learning_path: root.join("data/learning.json"),
            stats_path: root.join("state/stats.json"),
            ml_model_path: root.join("data/tiny_model.json"),
            ml_feedback_path: root.join("data/ml_feedback.json"),
            crash_state_path: root.join("state/crash_state.json"),
        }
    }

    /// remove_local_traces обязан удалять `<socket>.lock` для
    /// текущего (кастомного) и дефолтного socket path вместе с остальными
    /// следами; unit-файлы и каталоги — тоже. Temp-dir, без реального HOME
    /// и без запуска systemctl.
    #[test]
    fn remove_local_traces_removes_socket_locks_for_default_and_custom_socket() {
        use super::{remove_local_traces_with, socket_lock_path};
        use std::time::SystemTime;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "myswitcher-gui-hunt-core-3-{}-{stamp}",
            std::process::id()
        ));
        let paths = hermetic_app_paths(&root);
        let custom_socket = root.join("custom-sock/custom.sock");
        let home = root.join("home");

        let seed = |path: &Path| {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
            std::fs::write(path, b"x").expect("seed file");
        };

        let seeded_files = vec![
            paths.config_path.clone(),
            paths.learning_path.clone(),
            paths.stats_path.clone(),
            paths.ml_model_path.clone(),
            paths.ml_feedback_path.clone(),
            paths.crash_state_path.clone(),
            paths.socket_path.clone(),
            socket_lock_path(&paths.socket_path),
            custom_socket.clone(),
            socket_lock_path(&custom_socket),
            home.join(".config/systemd/user/myswitcherd.service"),
            home.join(".config/systemd/user/default.target.wants/myswitcherd.service"),
            home.join(".local/share/systemd/user/myswitcherd.service"),
            paths.log_dir.join("daemon.log"),
            paths.state_dir.join("state.bin"),
            paths.data_dir.join("data.bin"),
            paths.config_dir.join("config.toml.bak"),
        ];
        for file in &seeded_files {
            seed(file);
        }
        assert!(seeded_files.iter().all(|file| file.exists()));

        remove_local_traces_with(&paths, &custom_socket, Some(&home), false)
            .expect("remove local traces");

        for file in &seeded_files {
            assert!(
                !file.exists(),
                "trace/lock file must be removed: {}",
                file.display()
            );
        }
        for dir in [&paths.log_dir, &paths.state_dir, &paths.data_dir, &paths.config_dir] {
            assert!(
                !dir.exists(),
                "trace directory must be removed: {}",
                dir.display()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// «Удалить все следы» снимает и XDG-запись автозапуска
    /// GUI (`$XDG_CONFIG_HOME/autostart/myswitcher-gui.desktop`): запись живёт
    /// в соседнем с config_dir каталоге и иначе воскресает GUI при входе.
    /// Temp-dir, без реального HOME.
    #[test]
    fn remove_gui_autostart_traces_removes_xdg_autostart_entry() {
        use super::remove_gui_autostart_traces_at;
        use crate::autostart::{autostart_path_in, AUTOSTART_FILE_NAME};
        use std::time::SystemTime;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let base = std::env::temp_dir().join(format!(
            "myswitcher-gui-hunt-gui-logic-2-{}-{stamp}",
            std::process::id()
        ));
        let entry = autostart_path_in(&base);
        std::fs::create_dir_all(entry.parent().expect("autostart parent"))
            .expect("create autostart dir");
        std::fs::write(&entry, b"[Desktop Entry]\n").expect("seed autostart entry");
        assert!(entry.file_name().and_then(|name| name.to_str()) == Some(AUTOSTART_FILE_NAME));

        remove_gui_autostart_traces_at(&base).expect("remove GUI autostart traces");
        assert!(
            !entry.exists(),
            "the XDG autostart entry must be removed: {}",
            entry.display()
        );

        // Отсутствующая запись — не ошибка (идемпотентная очистка).
        remove_gui_autostart_traces_at(&base).expect("missing entry must be a no-op");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// без кастомного socket path (socket_path == дефолт) удаляются
    /// дефолтные сокет и `<socket>.lock` ровно один раз — цель не дублируется
    /// в списке удаления, config и unit-файлы тоже убираются.
    #[test]
    fn remove_local_traces_removes_default_socket_and_lock_without_custom_override() {
        use super::{remove_local_traces_with, socket_lock_path};

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "myswitcher-gui-hunt-core-3-default-{}-{stamp}",
            std::process::id()
        ));
        let paths = hermetic_app_paths(&root);
        let home = root.join("home");

        let default_lock = socket_lock_path(&paths.socket_path);
        let seeded = [
            paths.socket_path.clone(),
            default_lock.clone(),
            paths.config_path.clone(),
            home.join(".config/systemd/user/myswitcherd.service"),
        ];
        for file in &seeded {
            std::fs::create_dir_all(file.parent().expect("seed parent")).expect("create parent");
            std::fs::write(file, b"x").expect("seed file");
        }
        assert!(seeded.iter().all(|file| file.exists()));

        // socket_path == paths.socket_path: ветка «без кастомного override».
        remove_local_traces_with(&paths, &paths.socket_path, Some(&home), false)
            .expect("remove local traces without custom socket");

        for file in &seeded {
            assert!(
                !file.exists(),
                "trace must be removed: {}",
                file.display()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// после сброса конфига socket path пересчитывается из
    /// дефолтного конфига/путей — кастомный override исчезает.
    #[test]
    fn socket_path_for_config_uses_custom_then_resets_to_default() {
        use super::socket_path_for_config;
        use myswitcher_config::AppConfig;
        use std::time::SystemTime;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "myswitcher-gui-socket-reset-{}-{stamp}",
            std::process::id()
        ));
        let paths = hermetic_app_paths(&root);
        let custom = root.join("custom/custom.sock");

        let mut config = AppConfig::default();
        assert!(config.backend.socket_path.is_none());
        assert_eq!(
            socket_path_for_config(&config, &paths),
            paths.socket_path,
            "default config must resolve to paths.socket_path"
        );

        config.backend.socket_path = Some(custom.clone());
        assert_eq!(
            socket_path_for_config(&config, &paths),
            custom,
            "custom override must be honored before reset"
        );

        // clean_uninstall_traces: config = AppConfig::default(); then recompute.
        config = AppConfig::default();
        assert_eq!(
            socket_path_for_config(&config, &paths),
            paths.socket_path,
            "after config reset the socket path must return to the default"
        );
    }

    /// сохранение кастомного backend.socket_path через
    /// merge-save обязано перенацелить socket_path GUI и пересоздать
    /// фоновый поллер на новый сокет (а не оставлять его на старом/мёртвом).
    #[test]
    fn save_config_merged_retargets_custom_socket_and_poller() {
        use super::layout_probe::{probe_app, ProbeAppOptions};
        use myswitcher_config::UiLanguage;
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};

        let mut env = probe_app(ProbeAppOptions {
            language: UiLanguage::English,
            onboarding_done: true,
            daemon_running: false,
            auto_switch: false,
        });
        let default_socket = env.app.paths.socket_path.clone();
        let custom_socket = env.app.paths.state_dir.join("custom/custom.sock");
        std::fs::create_dir_all(custom_socket.parent().expect("custom socket parent"))
            .expect("create custom socket parent");
        let listener = UnixListener::bind(&custom_socket).expect("bind custom test socket");
        listener
            .set_nonblocking(true)
            .expect("set nonblocking listener");

        env.app.config.backend.socket_path = Some(custom_socket.clone());
        assert_eq!(env.app.socket_path, default_socket);
        assert!(env.app.poller.is_none());
        env.app
            .save_config_merged()
            .expect("save custom socket path config");

        assert_eq!(
            env.app.socket_path, custom_socket,
            "saving a custom backend.socket_path must retarget the GUI IPC socket"
        );
        let disk = AppConfig::load_or_default(&env.app.config_path).expect("reload saved config");
        assert_eq!(disk.backend.socket_path, Some(custom_socket.clone()));
        assert!(
            env.app.poller.is_some(),
            "the background poller must be recreated for the new socket"
        );

        // Behavioral proof that the recreated poller targets the custom socket:
        // its worker sleeps one poll interval, then connects to the socket path.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut connected = false;
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((_stream, _addr)) => {
                    connected = true;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(error) => panic!("accept on custom test socket failed: {error}"),
            }
        }
        assert!(
            connected,
            "recreated poller must connect to the custom socket {custom_socket:?}"
        );
    }

    /// машина состояний диалога подтверждения — кнопка открывает
    /// диалог без запуска очистки, Cancel закрывает без запуска, Confirm из
    /// открытого диалога закрывает и запускает; без событий состояние
    /// сохраняется.
    #[test]
    fn remove_traces_dialog_next_maps_button_cancel_and_confirm() {
        use super::{remove_traces_dialog_next, RemoveTracesDialogEvent};

        // Нажата кнопка «Remove All Traces» — диалог открывается, очистки нет.
        assert_eq!(
            remove_traces_dialog_next(false, RemoveTracesDialogEvent::ButtonClicked),
            (true, false)
        );
        // Cancel в открытом диалоге — закрыт, очистки нет.
        assert_eq!(
            remove_traces_dialog_next(true, RemoveTracesDialogEvent::CancelClicked),
            (false, false)
        );
        // Confirm в открытом диалоге — закрыт, очистка запускается.
        assert_eq!(
            remove_traces_dialog_next(true, RemoveTracesDialogEvent::ConfirmClicked),
            (false, true)
        );
        // Без событий кадр сохраняет состояние как есть.
        assert_eq!(
            remove_traces_dialog_next(true, RemoveTracesDialogEvent::None),
            (true, false)
        );
        assert_eq!(
            remove_traces_dialog_next(false, RemoveTracesDialogEvent::None),
            (false, false)
        );
    }

    /// Security: helper trust validator accepts only root-owned regular 0755
    /// files in root-owned non-writable directories, rejects relative/cwd,
    /// user-owned, symlink, group/world-writable and writable-parent
    /// candidates; installed absolute helpers rank ahead of env/bundle/cwd.
    #[test]
    fn install_script_prefers_root_owned_installed_helper_and_rejects_untrusted_candidates() {
        use super::install_script_candidates_with_root;
        use super::validate_install_script_candidate_with;
        use super::{
            CandidateFileKind, CandidateMetadata, InstallScriptRejection,
        };
        use std::path::{Path, PathBuf};

        let helper = PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh");
        let root_dir = |_: &Path| {
            Some(CandidateMetadata {
                uid: 0,
                mode: 0o755,
                kind: CandidateFileKind::Directory,
            })
        };
        let trusted = |path: &Path| {
            if path == helper {
                Some(CandidateMetadata {
                    uid: 0,
                    mode: 0o755,
                    kind: CandidateFileKind::RegularFile,
                })
            } else {
                root_dir(path)
            }
        };
        assert_eq!(
            validate_install_script_candidate_with(&helper, trusted),
            Ok(())
        );

        // Relative / cwd-relative candidates are rejected.
        let relative = Path::new("scripts/install-udev-polkit.sh");
        assert_eq!(
            validate_install_script_candidate_with(relative, |_| {
                Some(CandidateMetadata {
                    uid: 0,
                    mode: 0o755,
                    kind: CandidateFileKind::RegularFile,
                })
            }),
            Err(InstallScriptRejection::RelativePath)
        );

        // User-owned regular file.
        assert_eq!(
            validate_install_script_candidate_with(&helper, |path| {
                if path == helper {
                    Some(CandidateMetadata {
                        uid: 1000,
                        mode: 0o755,
                        kind: CandidateFileKind::RegularFile,
                    })
                } else {
                    root_dir(path)
                }
            }),
            Err(InstallScriptRejection::UnprivilegedOwner)
        );

        // Symlink helper.
        assert_eq!(
            validate_install_script_candidate_with(&helper, |path| {
                if path == helper {
                    Some(CandidateMetadata {
                        uid: 0,
                        mode: 0o777,
                        kind: CandidateFileKind::Symlink,
                    })
                } else {
                    root_dir(path)
                }
            }),
            Err(InstallScriptRejection::Symlink)
        );

        // Group/world-writable file (mode & 0o022 != 0).
        for mode in [0o775, 0o757, 0o777, 0o664] {
            assert_eq!(
                validate_install_script_candidate_with(&helper, |path| {
                    if path == helper {
                        Some(CandidateMetadata {
                            uid: 0,
                            mode,
                            kind: CandidateFileKind::RegularFile,
                        })
                    } else {
                        root_dir(path)
                    }
                }),
                Err(InstallScriptRejection::GroupOrWorldWritable),
                "mode {mode:o} must be rejected"
            );
        }

        // Writable parent directory (user-owned or group/world-writable).
        for parent_meta in [
            CandidateMetadata {
                uid: 1000,
                mode: 0o755,
                kind: CandidateFileKind::Directory,
            },
            CandidateMetadata {
                uid: 0,
                mode: 0o775,
                kind: CandidateFileKind::Directory,
            },
            CandidateMetadata {
                uid: 0,
                mode: 0o777,
                kind: CandidateFileKind::Directory,
            },
        ] {
            assert_eq!(
                validate_install_script_candidate_with(&helper, |path| {
                    if path == helper {
                        Some(CandidateMetadata {
                            uid: 0,
                            mode: 0o755,
                            kind: CandidateFileKind::RegularFile,
                        })
                    } else if path == Path::new("/usr/share/myswitcher") {
                        Some(parent_meta)
                    } else {
                        root_dir(path)
                    }
                }),
                Err(InstallScriptRejection::UntrustedParent)
            );
        }

        // Installed absolute helpers rank ahead of env/bundle/cwd candidates.
        let candidates = install_script_candidates_with_root(
            Some(Path::new("/opt/ms/bin/myswitcher-gui")),
            Some(Path::new("/home/alice/MySwitcher")),
        );
        let installed = [
            PathBuf::from("/opt/ms/share/myswitcher/install-udev-polkit.sh"),
            PathBuf::from("/usr/local/share/myswitcher/install-udev-polkit.sh"),
            PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh"),
        ];
        let untrusted = [
            PathBuf::from("/home/alice/MySwitcher/scripts/install-udev-polkit.sh"),
            PathBuf::from("scripts/install-udev-polkit.sh"),
        ];
        for trusted_candidate in &installed {
            let trusted_pos = candidates
                .iter()
                .position(|c| c == trusted_candidate)
                .unwrap_or_else(|| panic!("missing installed candidate {trusted_candidate:?}"));
            for untrusted_candidate in &untrusted {
                let untrusted_pos = candidates
                    .iter()
                    .position(|c| c == untrusted_candidate)
                    .unwrap_or_else(|| panic!("missing fallback candidate {untrusted_candidate:?}"));
                assert!(
                    trusted_pos < untrusted_pos,
                    "{trusted_candidate:?} must rank ahead of {untrusted_candidate:?}"
                );
            }
        }
    }

    /// Security: run_privileged_setup seam must reject an untrusted helper
    /// before invoking the command runner (never spawn pkexec).
    #[test]
    fn run_privileged_setup_rejects_untrusted_helper_without_spawning() {
        use super::run_privileged_setup_with;
        use super::validate_install_script_candidate_with;
        use super::{CandidateFileKind, CandidateMetadata};
        use myswitcher_config::UiLanguage;
        use std::cell::Cell;
        use std::path::PathBuf;

        let spawned = Cell::new(false);
        let user_helper =
            PathBuf::from("/home/alice/MySwitcher/scripts/install-udev-polkit.sh");
        let result = run_privileged_setup_with(
            UiLanguage::Russian,
            || {
                validate_install_script_candidate_with(&user_helper, |path| {
                    if path == user_helper {
                        Some(CandidateMetadata {
                            uid: 1000,
                            mode: 0o755,
                            kind: CandidateFileKind::RegularFile,
                        })
                    } else {
                        Some(CandidateMetadata {
                            uid: 0,
                            mode: 0o755,
                            kind: CandidateFileKind::Directory,
                        })
                    }
                })
                .map(|()| user_helper.clone())
            },
            &["--full-access"],
            |_, _| {
                spawned.set(true);
                panic!("pkexec command runner must not be invoked on rejection");
            },
        );

        assert!(result.is_err(), "untrusted helper must be rejected");
        assert!(!spawned.get(), "pkexec must not be spawned on rejection");
        let message = result.unwrap_err().to_string();
        assert!(
            message.contains("install.sh"),
            "localized rejection must tell the user to run install.sh: {message}"
        );
    }

    /// при PREFIX=/opt/ms GUI в <prefix>/bin обязан найти хелпер
    /// в <prefix>/share/myswitcher раньше любых пакетированных /usr/...
    /// (default PREFIX=/usr/local — тот же механизм: /usr/local/share/...).
    /// Пакетированная установка в /usr находит /usr/share/myswitcher, а
    /// недоступный путь бинаря (current_exe ошибся) не лишает пакетированных
    /// кандидатов.
    #[test]
    fn install_script_candidates_matrix() {
        use super::install_script_candidates;
        use std::path::{Path, PathBuf};

        {
            let candidates = install_script_candidates(Some(Path::new("/opt/ms/bin/myswitcher-gui")));
            let prefix_helper = PathBuf::from("/opt/ms/share/myswitcher/install-udev-polkit.sh");
            let prefix_pos = candidates
                .iter()
                .position(|c| c == &prefix_helper)
                .expect("exe-prefix share candidate must be present");
            for candidate in &candidates {
                let text = candidate.to_string_lossy();
                if text.starts_with("/usr/") {
                    let usr_pos = candidates
                        .iter()
                        .position(|c| c == candidate)
                        .expect("candidate listed");
                    assert!(
                        prefix_pos < usr_pos,
                        "{prefix_helper:?} must come before /usr candidate {candidate:?}"
                    );
                }
            }
        }

        {
            let candidates = install_script_candidates(Some(Path::new("/usr/bin/myswitcher-gui")));
            assert!(candidates
                .iter()
                .any(|c| c == &PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh")));
        }

        {
            let candidates = install_script_candidates(None);
            assert!(candidates
                .iter()
                .any(|c| c == &PathBuf::from("scripts/install-udev-polkit.sh")));
            assert!(candidates
                .iter()
                .any(|c| c == &PathBuf::from("/usr/local/share/myswitcher/install-udev-polkit.sh")));
            assert!(candidates
                .iter()
                .any(|c| c == &PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh")));
        }
    }

    /// D29/D30: readlink для перезаписанного бинаря отдаёт путь с суффиксом
    /// « (deleted)»; его снятие до сравнения имени и metadata позволяет
    /// найти живой демон и посчитать его устаревшим по новому файлу.
    #[test]
    fn stale_daemon_detected_via_deleted_exe() {
        use super::{daemon_binary_is_stale, strip_deleted_suffix};
        use std::path::PathBuf;

        let suffixed = PathBuf::from("/usr/bin/myswitcherd (deleted)");
        let clean = strip_deleted_suffix(suffixed);
        assert_eq!(clean, PathBuf::from("/usr/bin/myswitcherd"));
        assert_eq!(
            clean.file_name().and_then(|n| n.to_str()),
            Some("myswitcherd")
        );
        // Путь без суффикса не меняется.
        let plain = PathBuf::from("/usr/bin/myswitcherd");
        assert_eq!(strip_deleted_suffix(plain.clone()), plain);
        // Признак устаревания: mtime нового бинаря новее старта процесса.
        assert!(daemon_binary_is_stale(200, 100));
        assert!(!daemon_binary_is_stale(100, 100));
    }

    /// Q2/H4: офлайн-тумблер auto_switch пишет owned-путь одним flock'ом
    /// (его берёт save_owned_only) и не уходит в 10-секундный спин
    /// CONFIG_LOCK_WAIT_TIMEOUT из-за повторного flock в том же процессе.
    #[test]
    fn gui_offline_toggle_saves_without_lock_timeout() {
        use super::save_auto_switch_offline;
        use myswitcher_config::{lock_config_writes, AppConfig};

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-offline-toggle-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("config.toml");

        let mut config = AppConfig::default();
        assert!(config.general.auto_switch, "default auto_switch must be on");
        config.hotkeys.toggle_auto = "F9".to_string();
        config.save(&path).expect("seed config on disk");
        let mut snapshot = config.clone();

        let epoch = crate::poller::new_auto_switch_epoch();
        let started = std::time::Instant::now();
        save_auto_switch_offline(&mut config, &mut snapshot, &path, false, &epoch)
            .expect("offline toggle must save without hitting the lock timeout");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "offline toggle must not take the CONFIG_LOCK_WAIT_TIMEOUT path, took {elapsed:?}"
        );
        assert!(!config.general.auto_switch);
        assert!(!snapshot.general.auto_switch);

        let disk = AppConfig::load_or_default(&path).expect("reload saved config");
        assert!(!disk.general.auto_switch, "owned path must reach disk");
        assert_eq!(disk.hotkeys.toggle_auto, "F9", "unrelated field survives");
        // Внутренний лок освобождён: существующая утилита лока тотчас
        // захватывает sidecar-лок заново.
        let relock = lock_config_writes(&path)
            .expect("inner save-path lock must be released after offline toggle");
        drop(relock);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// офлайн-переключение auto_switch — локальная мутация,
    /// эпоха обязана монотонно увеличиться на каждое сохранение.
    #[test]
    fn hunt_core_2_offline_toggle_increments_auto_switch_epoch() {
        use super::save_auto_switch_offline;
        use crate::poller::{
            auto_switch_epoch_current, bump_auto_switch_epoch, new_auto_switch_epoch,
        };

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-hunt-core-2-epoch-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("config.toml");

        let mut config = AppConfig::default();
        config.save(&path).expect("seed config on disk");
        let mut snapshot = config.clone();
        let epoch = new_auto_switch_epoch();
        assert_eq!(auto_switch_epoch_current(&epoch), 0);

        save_auto_switch_offline(&mut config, &mut snapshot, &path, false, &epoch)
            .expect("offline toggle to false");
        assert_eq!(
            auto_switch_epoch_current(&epoch),
            1,
            "offline auto_switch save must bump the shared epoch"
        );
        save_auto_switch_offline(&mut config, &mut snapshot, &path, true, &epoch)
            .expect("offline toggle to true");
        assert_eq!(
            auto_switch_epoch_current(&epoch),
            2,
            "each offline mutation must bump the epoch monotonically"
        );
        // Прямой bump (IPC Ack path helper) тоже монотонен и не сбрасывается.
        assert_eq!(bump_auto_switch_epoch(&epoch), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Status, стартовавший ДО локального переключения
    /// (старая эпоха), не перетирает свежее локальное значение auto_switch
    /// ни в config, ни в config_snapshot.
    #[test]
    fn hunt_core_2_stale_status_does_not_overwrite_local_auto_switch() {
        use super::apply_status_auto_switch;
        use crate::poller::{bump_auto_switch_epoch, new_auto_switch_epoch};

        let epoch = new_auto_switch_epoch();
        let mut config = AppConfig::default();
        let mut snapshot = AppConfig::default();
        // Локальный тумблер выключил auto_switch.
        config.general.auto_switch = false;
        snapshot.general.auto_switch = false;
        let local_epoch = bump_auto_switch_epoch(&epoch);

        // Status-запрос стартовал до переключения (эпоха 0) и принёс старое
        // значение демона true.
        let status_epoch = local_epoch - 1;
        let applied = apply_status_auto_switch(
            &mut config,
            &mut snapshot,
            true,
            status_epoch,
            &epoch,
        );

        assert!(!applied, "stale Status must not be applied");
        assert!(
            !config.general.auto_switch,
            "stale Status must not overwrite the fresh local config mirror"
        );
        assert!(
            !snapshot.general.auto_switch,
            "config_snapshot must keep the fresh local value (no split-brain)"
        );
        assert_eq!(
            config.general.auto_switch, snapshot.general.auto_switch,
            "config and snapshot must not diverge after a stale Status"
        );
    }

    /// Status, стартовавший ПОСЛЕ локального переключения
    /// (эпоха не меньше текущей), применяется и зеркалируется в оба поля.
    #[test]
    fn hunt_core_2_newer_status_applies_auto_switch() {
        use super::apply_status_auto_switch;
        use crate::poller::{auto_switch_epoch_current, bump_auto_switch_epoch, new_auto_switch_epoch};

        let epoch = new_auto_switch_epoch();
        let mut config = AppConfig::default();
        let mut snapshot = AppConfig::default();
        // Локально выключили, затем Status стартовал уже на новой эпохе.
        config.general.auto_switch = false;
        snapshot.general.auto_switch = false;
        bump_auto_switch_epoch(&epoch);
        let status_epoch = auto_switch_epoch_current(&epoch);

        let applied = apply_status_auto_switch(
            &mut config,
            &mut snapshot,
            true,
            status_epoch,
            &epoch,
        );

        assert!(applied, "Status started at/after local epoch must apply");
        assert!(config.general.auto_switch);
        assert!(
            snapshot.general.auto_switch,
            "fresh status value must be mirrored into config_snapshot too"
        );
    }

    /// F18: release-путь (flag off) никогда не зовёт cargo; при отсутствии
    /// бинаря демона возвращается ошибка с русской подсказкой установки.
    #[test]
    fn f18_release_path_never_spawns_cargo() {
        use super::detect_daemon_executable_in;
        use std::path::PathBuf;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-f18-release-{}-{stamp}",
            std::process::id()
        ));
        let root = dir.join("repo");
        std::fs::create_dir_all(&root).expect("create fake source checkout");
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").expect("seed Cargo.toml");
        let gui_exe = dir.join("bin").join("myswitcher-gui");
        let packaged = PathBuf::from("/nonexistent-f18/myswitcherd");

        let mut invocations: Vec<PathBuf> = Vec::new();
        let result = detect_daemon_executable_in(
            &gui_exe,
            Some(&root),
            &packaged,
            false,
            &mut |root: &Path| {
                invocations.push(root.to_path_buf());
                Ok(true)
            },
        );

        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            invocations.is_empty(),
            "release path must never spawn cargo, got {invocations:?}"
        );
        let error = result.expect_err("missing daemon must be an error in release path");
        let message = error.to_string();
        assert!(
            message.contains("./install.sh") && message.contains("myswitcher-daemon"),
            "release error must carry setup hint, got: {message}"
        );
    }

    /// F18: debug-путь (flag on) по-прежнему запускает авто-сборку при
    /// наличии Cargo.toml и подхватывает собранный бинарь.
    #[test]
    fn f18_debug_path_still_builds() {
        use super::detect_daemon_executable_in;
        use std::path::PathBuf;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-f18-debug-{}-{stamp}",
            std::process::id()
        ));
        let root = dir.join("repo");
        std::fs::create_dir_all(&root).expect("create fake source checkout");
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").expect("seed Cargo.toml");
        let gui_exe = dir.join("bin").join("myswitcher-gui");
        let packaged = PathBuf::from("/nonexistent-f18/myswitcherd");

        let mut invocations: Vec<PathBuf> = Vec::new();
        let result = detect_daemon_executable_in(
            &gui_exe,
            Some(&root),
            &packaged,
            true,
            &mut |root: &Path| {
                invocations.push(root.to_path_buf());
                let built = root.join("target/release");
                std::fs::create_dir_all(&built).expect("create target/release");
                std::fs::write(built.join("myswitcherd"), b"#!/bin/sh\n")
                    .expect("seed fake daemon binary");
                Ok(true)
            },
        );

        let expected = root.join("target/release/myswitcherd");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(invocations, vec![root.clone()]);
        assert_eq!(result.expect("debug path must find built daemon"), expected);
    }

    #[test]
    fn initial_window_size_defaults_clamps_and_rejects_invalid() {
        use super::{initial_window_size, MIN_WINDOW_SIDE};

        assert_eq!(initial_window_size(None, None), [860.0, 700.0]);
        assert_eq!(MIN_WINDOW_SIDE, 520.0);
        assert_eq!(
            initial_window_size(Some(100.0), Some(200.0)),
            [520.0, 520.0],
            "tiny restored sizes clamp to the 520x520 minimum"
        );
        assert_eq!(
            initial_window_size(Some(1280.0), Some(800.0)),
            [1280.0, 800.0]
        );
        assert_eq!(
            initial_window_size(Some(f32::NAN), Some(f32::INFINITY)),
            [860.0, 700.0],
            "non-finite values fall back to the defaults"
        );
        assert_eq!(
            initial_window_size(Some(99_999.0), Some(99_999.0)),
            [3840.0, 2160.0],
            "absurd saved sizes clamp to sane bounds"
        );
    }

    #[test]
    fn gui_state_path_uses_state_dir_and_roundtrips() {
        use super::gui_state_path;
        use crate::state::GuiState;
        use std::time::SystemTime;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "myswitcher-gui-state-path-{}-{stamp}",
            std::process::id()
        ));
        let paths = hermetic_app_paths(&root);
        let path = gui_state_path(&paths);
        assert_eq!(path, root.join("state").join("gui_state.toml"));
        assert_eq!(path, crate::state::state_path_in(&paths.state_dir));

        let state = GuiState {
            onboarding_done: true,
            last_screen: "diagnostics".to_string(),
            window_width: Some(900.0),
            window_height: Some(650.0),
            ..GuiState::default()
        };
        state.save(&path).expect("save gui state through state_path_in");
        assert_eq!(crate::state::load(&path), state);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gui_autostart_path_uses_xdg_autostart_entry() {
        use super::gui_autostart_path_from_config_home;
        use std::time::SystemTime;

        let base = Path::new("/tmp/xdg-config-example");
        assert_eq!(
            gui_autostart_path_from_config_home(Some(base.to_path_buf())),
            Some(PathBuf::from(
                "/tmp/xdg-config-example/autostart/myswitcher-gui.desktop"
            ))
        );
        assert_eq!(gui_autostart_path_from_config_home(None), None);

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "myswitcher-gui-autostart-path-{}-{stamp}",
            std::process::id()
        ));
        let path = gui_autostart_path_from_config_home(Some(root.clone()))
            .expect("path from config home");
        assert!(!crate::autostart::is_enabled_at(&path));
        crate::autostart::enable_at(&path, Path::new("/opt/myswitcher-gui")).expect("enable");
        assert!(crate::autostart::is_enabled_at(&path));
        crate::autostart::disable_at(&path).expect("disable");
        assert!(!crate::autostart::is_enabled_at(&path));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn power_prefers_systemd_only_when_unit_or_service_present() {
        use super::power_prefers_systemd;

        assert!(
            !power_prefers_systemd(false, false, false),
            "portable/no-service uses fallback path"
        );
        assert!(power_prefers_systemd(true, false, false));
        assert!(power_prefers_systemd(false, true, false));
        assert!(power_prefers_systemd(false, false, true));
        assert!(power_prefers_systemd(true, true, true));
    }

    #[test]
    fn backend_restart_required_fields_tracks_only_reload_rejected_fields() {
        use super::backend_restart_required_fields;
        use myswitcher_config::CaptureMode;

        let before = AppConfig::default();
        let mut after = before.clone();
        assert!(backend_restart_required_fields(&before, &after).is_empty());

        after.general.auto_switch = !before.general.auto_switch;
        assert!(
            backend_restart_required_fields(&before, &after).is_empty(),
            "non-backend changes are handled by ReloadConfig"
        );

        after.backend.mode = BackendMode::Wayland;
        after.backend.capture_mode = CaptureMode::Grab;
        after.backend.socket_path = Some(PathBuf::from("/tmp/custom.sock"));
        assert_eq!(
            backend_restart_required_fields(&before, &after),
            vec!["backend.mode", "backend.socket_path", "backend.capture_mode"]
        );

        after.backend.capture_mode = before.backend.capture_mode;
        assert_eq!(
            backend_restart_required_fields(&before, &after),
            vec!["backend.mode", "backend.socket_path"]
        );
    }

    #[test]
    fn screen_page_persists_as_gui_state_last_screen() {
        use super::{page_from_gui_state, set_page_in_gui_state};
        use crate::state::GuiState;
        use crate::viewmodel::ScreenPage;
        use std::time::SystemTime;

        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "myswitcher-gui-page-persist-{}-{stamp}",
            std::process::id()
        ));
        let path = crate::state::state_path_in(&root);

        for page in ScreenPage::all() {
            let mut state = GuiState::default();
            set_page_in_gui_state(&mut state, page);
            assert_eq!(state.last_screen, page.as_str());
            state.save(&path).expect("save gui state");
            let loaded = crate::state::load(&path);
            assert_eq!(
                page_from_gui_state(&loaded),
                page,
                "last_screen must round-trip page {}",
                page.as_str()
            );
            assert_eq!(loaded.last_screen, page.as_str());
        }

        let legacy = GuiState {
            last_screen: "legacy-settings".to_string(),
            ..GuiState::default()
        };
        assert_eq!(
            page_from_gui_state(&legacy),
            ScreenPage::Home,
            "unknown persisted ids fall back to Home"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn should_hide_on_close_respects_close_to_tray_and_quit_flag() {
        use super::should_hide_on_close;

        assert!(should_hide_on_close(true, false));
        assert!(
            !should_hide_on_close(true, true),
            "tray Quit must let the close proceed"
        );
        assert!(
            !should_hide_on_close(false, false),
            "with close_to_tray disabled the close proceeds"
        );
        assert!(!should_hide_on_close(false, true));
    }

    #[test]
    fn close_action_handles_wayland_x11_tray_and_quit() {
        use super::{close_action, CloseAction};

        // X11 with tray and close-to-tray enabled hides the window in-process.
        assert_eq!(
            close_action(true, false, true, false),
            CloseAction::HideWindow
        );
        // Wayland: winit cannot hide -> close window, hand tray to background.
        assert_eq!(
            close_action(true, false, true, true),
            CloseAction::HandoffToTray
        );
        // No tray: never hide an unreachable window.
        assert_eq!(close_action(true, false, false, false), CloseAction::Quit);
        assert_eq!(close_action(true, false, false, true), CloseAction::Quit);
        // Tray Quit / close-to-tray disabled always exit.
        assert_eq!(close_action(true, true, true, false), CloseAction::Quit);
        assert_eq!(close_action(false, false, true, false), CloseAction::Quit);
        assert_eq!(close_action(false, false, true, true), CloseAction::Quit);
    }

    #[test]
    fn page_icons_cover_every_screen_page_distinctly() {
        use super::page_icon;
        use crate::design::IconKind;
        use crate::viewmodel::ScreenPage;

        let expected = [
            (ScreenPage::Home, IconKind::Home),
            (ScreenPage::Features, IconKind::Features),
            (ScreenPage::Advanced, IconKind::Advanced),
            (ScreenPage::Diagnostics, IconKind::Diagnostics),
            (ScreenPage::About, IconKind::About),
        ];
        for (index, (page, icon)) in expected.iter().enumerate() {
            assert_eq!(page_icon(*page), *icon);
            for (other_page, other_icon) in expected.iter().skip(index + 1) {
                assert_ne!(page, other_page);
                assert_ne!(icon, other_icon);
            }
        }
    }

    #[test]
    fn shell_content_column_caps_and_centers_width() {
        use super::{shell_content_column, SHELL_CONTENT_MAX_WIDTH};

        assert_eq!(shell_content_column(600.0), (600.0, 0.0));
        let (width, margin) = shell_content_column(1200.0);
        assert_eq!(width, SHELL_CONTENT_MAX_WIDTH);
        assert_eq!(width + margin * 2.0, 1200.0);
        assert_eq!(shell_content_column(0.0), (0.0, 0.0));
    }

    #[test]
    fn message_color_maps_severity_to_palette() {
        use super::{message_color, MessageType};
        use crate::theme::LIGHT;

        assert_eq!(message_color(MessageType::Success, LIGHT), LIGHT.green);
        assert_eq!(message_color(MessageType::Error, LIGHT), LIGHT.red);
        assert_eq!(message_color(MessageType::Info, LIGHT), LIGHT.muted);
    }
}
