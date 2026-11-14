use std::{
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    sync::Arc,
};

use anyhow::{anyhow, bail, Context, Result};
use crate::settings;
use crate::theme::{self, Palette};
use crate::tray::{self, TrayAction};
use eframe::egui::{self, Color32, RichText, Stroke};
use myswitcher_config::{AppConfig, AppPaths, BackendMode, GuiTheme, UiLanguage};
use myswitcher_core::{UserRule, UserRuleTarget};
use myswitcher_ipc::{request, ClientRequest, DaemonResponse, DaemonStatus, StatsSnapshot};
use myswitcher_platform::{probe_platform, PlatformDiagnostics, SupportLevel};
use tokio::runtime::Runtime;
use tray_icon::{
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIcon, TrayIconBuilder,
};

const SERVICE_NAME: &str = "myswitcherd.service";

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

/// Работающие процессы демона: (pid, путь exe). Суффикс « (deleted)» после
/// перезаписи бинаря не мешает — metadata берём по пути (новый файл), что и
/// даёт признак устаревания.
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
        let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) else {
            continue;
        };
        if exe.file_name().and_then(|n| n.to_str()) == Some("myswitcherd") {
            found.push((pid, exe));
        }
    }
    found
}

/// Запущенный демон устарел: mtime его бинаря новее времени старта процесса
/// (бинарь пересобран, а процесс живёт со старым кодом в памяти).
/// `None` — демона нет или procfs/метаданные недоступны.
fn running_daemon_is_stale() -> Option<bool> {
    let pids = find_running_daemon_pids();
    if pids.is_empty() {
        return None;
    }
    let mut any_stale = false;
    for (pid, exe) in pids {
        let start = process_start_epoch(pid)?;
        let mtime = std::fs::metadata(exe).ok()?.modified().ok()?;
        let mtime_secs = mtime
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs();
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

/// W2 (audit): минимальный интервал между локальными probe_platform.
/// Сам probe процессы не спавнит (скан PATH + открытие /dev-узлов), но
/// выполняет файловый I/O; при живом демоне свежая диагностика и так
/// приходит раз в секунду по IPC.
const LOCAL_PLATFORM_CACHE: std::time::Duration = std::time::Duration::from_secs(2);

/// W2 (audit): считать ли кеш локальной диагностики платформы свежим.
/// `None` (ещё не считали) — не свежий; иначе свеж, пока не истёк
/// LOCAL_PLATFORM_CACHE с последнего проба.
fn local_probe_cache_fresh(
    last_refreshed: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    last_refreshed.is_some_and(|t| now.duration_since(t) < LOCAL_PLATFORM_CACHE)
}

/// Иконка круглой кнопки главного окна. Все иконки рисуются painter'ом:
/// unicode-глифы (✓ ⬆ 👾), отсутствующие в дефолтном шрифте egui,
/// рендерились «tofu»-квадратами (сеанс 2026-11-06).
enum CircleIcon {
    /// «Ā» — фирменный знак автопереключения (A + макрон-черта).
    Auto,
    /// «T» — автокоррект (K9); выключенное состояние дублируется
    /// зачёркивающей линией поверх буквы.
    TypoFix,
    /// Стрелка вверх — Single Shift.
    SingleShift,
    /// Двойной шеврон вверх («⏫» линиями) — Double Shift (K15): два
    /// шеврона друг над другом, в пару одиночной стрелке Single Shift.
    DoubleShift,
    /// «|A|» — выделение по Shift (K10): две скобки-линии вокруг «A».
    Selection,
    /// «i» — информация/настройки.
    Info,
}

/// Круглая кнопка в стиле Caramba Classic: обводка (зелёная при активном
/// состоянии, серая при выключенном), иконка painter'ом внутри.
fn circle_button(
    ui: &mut egui::Ui,
    radius: f32,
    icon: CircleIcon,
    active: bool,
    palette: Palette,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(radius * 2.0, radius * 2.0), egui::Sense::click());
    let stroke_color = if active { palette.icon_green } else { palette.muted };
    let stroke = Stroke::new(2.5_f32, stroke_color);
    let visuals = &ui.style().visuals;
    let fill = if response.hovered() {
        visuals.widgets.hovered.bg_fill
    } else {
        visuals.widgets.inactive.bg_fill
    };
    ui.painter().add(egui::epaint::CircleShape {
        center: rect.center(),
        radius,
        fill,
        stroke,
    });

    let c = rect.center();
    match icon {
        CircleIcon::Auto => {
            // «A» + макрон-линия сверху (глиф «Ā» может отсутствовать в шрифте).
            ui.painter().text(
                egui::pos2(c.x, c.y + radius * 0.18),
                egui::Align2::CENTER_CENTER,
                "A",
                egui::FontId::proportional(radius * 0.8),
                stroke_color,
            );
            // Короткий макрон строго над «A»: широкий бар читался как «T̄»
            // (сеанс 2026-11-14).
            let bar_w = radius * 0.3;
            let bar_y = c.y - radius * 0.38;
            ui.painter()
                .line_segment([egui::pos2(c.x - bar_w, bar_y), egui::pos2(c.x + bar_w, bar_y)], stroke);
        }
        CircleIcon::TypoFix => {
            // «T» painter-текстом (ASCII — без риска tofu); выключенное
            // состояние дополнительно подчёркнуто зачёркивающей линией.
            ui.painter().text(
                c,
                egui::Align2::CENTER_CENTER,
                "T",
                egui::FontId::proportional(radius * 0.95),
                stroke_color,
            );
            if !active {
                let half = radius * 0.34;
                ui.painter()
                    .line_segment([egui::pos2(c.x - half, c.y), egui::pos2(c.x + half, c.y)], stroke);
            }
        }
        CircleIcon::Selection => {
            // Две скобки-линии вокруг «A»: «|A|» — выделение.
            let x = radius * 0.45;
            let half = radius * 0.34;
            ui.painter().line_segment(
                [egui::pos2(c.x - x, c.y - half), egui::pos2(c.x - x, c.y + half)],
                stroke,
            );
            ui.painter().line_segment(
                [egui::pos2(c.x + x, c.y - half), egui::pos2(c.x + x, c.y + half)],
                stroke,
            );
            ui.painter().text(
                c,
                egui::Align2::CENTER_CENTER,
                "A",
                egui::FontId::proportional(radius * 0.62),
                stroke_color,
            );
        }
        CircleIcon::SingleShift => {
            let tip = egui::pos2(c.x, c.y - radius * 0.45);
            let tail = egui::pos2(c.x, c.y + radius * 0.5);
            ui.painter().line_segment([tip, tail], stroke);
            let half = radius * 0.32;
            ui.painter()
                .line_segment([egui::pos2(c.x - half, c.y - radius * 0.08), tip], stroke);
            ui.painter()
                .line_segment([egui::pos2(c.x + half, c.y - radius * 0.08), tip], stroke);
        }
        CircleIcon::DoubleShift => {
            // Два шеврона вверх («⏫» линиями, без unicode): тот же мотив,
            // что у одиночной стрелки Single Shift, но вдвое — «двойной».
            let half = radius * 0.28;
            for (tip_y, wing_y) in [
                (c.y - radius * 0.40, c.y - radius * 0.10),
                (c.y + radius * 0.08, c.y + radius * 0.38),
            ] {
                let tip = egui::pos2(c.x, tip_y);
                ui.painter()
                    .line_segment([egui::pos2(c.x - half, wing_y), tip], stroke);
                ui.painter()
                    .line_segment([egui::pos2(c.x + half, wing_y), tip], stroke);
            }
        }
        CircleIcon::Info => {
            ui.painter().text(
                c,
                egui::Align2::CENTER_CENTER,
                "i",
                egui::FontId::proportional(radius * 1.05),
                stroke_color,
            );
        }
    }
    response
}

/// Строка легенды хоткеев: жирный ключ + обычное описание.
fn legend_row(ui: &mut egui::Ui, palette: Palette, key: &str, rest: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(key).size(15.0).strong().color(palette.ink));
        ui.label(RichText::new(rest).size(15.0).color(palette.ink));
    });
}

/// Ширина ячейки сетки кругов главного окна.
fn slot_width() -> f32 {
    112.0
}

/// Ячейка сетки кругов: колонка фиксированной минимальной ширины с
/// центрированным содержимым (круг + подпись).
fn grid_circle(ui: &mut egui::Ui, width: f32, body: impl FnOnce(&mut egui::Ui)) {
    ui.vertical(|ui| {
        ui.set_min_width(width);
        ui.vertical_centered(|ui| body(ui));
    });
}

/// Режим отображения GUI
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GuiMode {
    #[default]
    About, // Окно "о программе" в стиле Caramba
    Settings, // Расширенный режим - настройки
}

/// Статус установки udev rules
#[derive(Debug, Clone, Default)]
struct UdevStatus {
    rules_installed: bool,
    user_in_group: bool,
    session_in_group: bool,
    relogin_required: bool,
    details: String,
}

/// Статус сервиса
#[derive(Debug, Clone, Default)]
struct ServiceStatus {
    installed: bool,
    enabled: bool,
    running: bool,
}

/// Флаг для асинхронной установки udev
struct InstallInProgress(Arc<AtomicBool>);

impl InstallInProgress {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }
}

/// T3.4: хендлы чекбоксов tray-меню — нужны, чтобы галочки отображали
/// актуальное состояние конфига (см. `sync_tray_checks`).
struct TrayHandles {
    auto: CheckMenuItem,
    sounds: CheckMenuItem,
    notifications: CheckMenuItem,
}

pub struct MySwitcherGui {
    runtime: Runtime,
    paths: AppPaths,
    config_path: PathBuf,
    socket_path: PathBuf,
    config: AppConfig,
    /// Гонка конфига C2: снимок после последней загрузки/сохранения GUI —
    /// база для merge при записи (`save_config_merged`): на диск переносятся
    /// только поля, изменённые GUI относительно этого снимка, чужие правки
    /// (демон/хоткей/ручные) не затираются.
    config_snapshot: AppConfig,
    gui_mode: GuiMode,
    daemon_status: Option<DaemonStatus>,
    local_platform: PlatformDiagnostics,
    /// W2 (audit): когда последний раз считался локальный probe_platform.
    /// При простое GUI платформу не пересчитывает — при живом демоне
    /// PlatformDiagnostics приходит раз в секунду по IPC
    /// (DaemonStatus.platform, ipc/lib.rs) и зеркалируется в local_platform;
    /// локальный probe — только по явному действию на Setup и не чаще
    /// LOCAL_PLATFORM_CACHE.
    local_platform_refreshed: Option<std::time::Instant>,
    stats_snapshot: Option<StatsSnapshot>,
    message: String,
    message_type: MessageType,
    udev_status: UdevStatus,
    service_status: ServiceStatus,
    install_in_progress: InstallInProgress,
    // T3.2: буферы редакторов настроек и кеш списка правил пользователя.
    new_exception_app: String,
    new_rule_word: String,
    new_rule_target: UserRuleTarget,
    user_rules: Option<Vec<UserRule>>,
    _tray: Option<TrayIcon>,
    tray_menu: Option<TrayHandles>,
    daemon_process: Option<std::process::Child>,
    last_status_refresh: Option<std::time::Instant>,
    /// T3.4: кеш системной тёмной темы — `gsettings` опрашивается раз в 5 с,
    /// а не на каждый кадр (актуально только при `gui.theme = system`).
    system_dark: bool,
    system_dark_refreshed: Option<std::time::Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum MessageType {
    #[default]
    Info,
    Success,
    Error,
}

impl MySwitcherGui {
    pub fn bootstrap() -> Result<Self> {
        let runtime = Runtime::new().context("failed to create tokio runtime for GUI")?;
        let paths = AppPaths::resolve()?;
        paths.ensure()?;

        let config_path = paths.config_path.clone();
        let config = AppConfig::load_or_default(&config_path)?;
        let socket_path = config
            .backend
            .socket_path
            .clone()
            .unwrap_or_else(|| paths.socket_path.clone());
        // W2 (audit): единственный локальный probe_platform за bootstrap.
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
            config_snapshot: config,
            gui_mode: GuiMode::About,
            daemon_status: None,
            local_platform,
            local_platform_refreshed: Some(std::time::Instant::now()),
            stats_snapshot: None,
            message: String::new(),
            message_type: MessageType::Info,
            udev_status: UdevStatus::default(),
            service_status: ServiceStatus::default(),
            install_in_progress: InstallInProgress::new(),
            new_exception_app: String::new(),
            new_rule_word: String::new(),
            new_rule_target: UserRuleTarget::Ru,
            user_rules: None,
            _tray: None,
            tray_menu: None,
            daemon_process: None,
            last_status_refresh: None,
            system_dark: theme::detect_system_dark(),
            system_dark_refreshed: Some(std::time::Instant::now()),
        };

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
        }
        if may_spawn_daemon(
            GUI_SPAWNED_DAEMON.load(Ordering::SeqCst),
            gui.daemon_status.is_some(),
        ) {
            gui.start_daemon_process();
            // Дать демону время на старт и повторить попытку подключения
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let _ = gui.refresh_status();
            let _ = gui.refresh_stats();
        }

        // Проверка первого запуска
        gui.check_first_run();

        Ok(gui)
    }

    /// Проверка первого запуска - показать диалог если нужно
    fn check_first_run(&mut self) {
        if !self.udev_status.rules_installed
            || !self.udev_status.user_in_group
            || !self.local_platform.clipboard.available
        {
            self.message = loc(
                self.config.gui.language,
                "Portable mode is ready. Use Settings to install full-access device support, user service, and clipboard tools.",
                "Portable mode готов. Используйте Настройки, чтобы установить full-access доступ к устройствам, user service и clipboard tools.",
            )
            .to_string();
            self.message_type = MessageType::Info;
        }
    }

    fn refresh_setup_state(&mut self) {
        self.probe_local_platform(false);
        self.refresh_udev_status();
        self.refresh_service_status();
    }

    /// W2 (audit): локальный probe_platform — только по явному действию на
    /// Setup-странице (обновить диагностику, завершение установки) и не чаще
    /// LOCAL_PLATFORM_CACHE: проверка читает /dev/input, /dev/uinput и сканирует
    /// PATH. `force=true` — после установки, меняющей доступ (udev/clipboard):
    /// нужен пост-установочный снимок, минуя интервал кеша.
    fn probe_local_platform(&mut self, force: bool) {
        if !force
            && local_probe_cache_fresh(self.local_platform_refreshed, std::time::Instant::now())
        {
            return;
        }
        self.local_platform = probe_platform(self.config.backend.mode, Some(&self.config.backend));
        self.local_platform_refreshed = Some(std::time::Instant::now());
    }

    /// Обновление статуса udev rules
    fn refresh_udev_status(&mut self) {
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
            loc(lang, "udev rules", "udev правила"),
            bool_word(lang, rules_installed)
        ));
        if let Some(path) = rules_path {
            details.push(format!(
                "{}: {}",
                loc(lang, "Rules path", "Путь правил"),
                path.display()
            ));
        }
        details.push(format!(
            "{}: {}",
            loc(
                lang,
                "User account in myswitcher group",
                "Учётная запись в группе myswitcher"
            ),
            bool_word(lang, user_in_group)
        ));
        details.push(format!(
            "{}: {}",
            loc(
                lang,
                "Current session in myswitcher group",
                "Текущая сессия в группе myswitcher"
            ),
            bool_word(lang, session_in_group)
        ));

        if !rules_installed {
            details.push(loc_owned(
                lang,
                "udev rules not installed".to_string(),
                "udev правила не установлены".to_string(),
            ));
        }
        if !user_in_group {
            details.push(loc_owned(
                lang,
                "User account is not yet in myswitcher group".to_string(),
                "Учётная запись ещё не добавлена в группу myswitcher".to_string(),
            ));
        }
        if relogin_required {
            details.push(loc_owned(
                lang,
                "Group membership is configured, but re-login is required for the current session."
                    .to_string(),
                "Членство в группе уже настроено, но для текущей сессии требуется повторный вход."
                    .to_string(),
            ));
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
    fn refresh_service_status(&mut self) {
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

    fn run_privileged_setup(
        &mut self,
        script_args: &[&str],
        success_en: &str,
        success_ru: &str,
    ) -> Result<()> {
        if self.install_in_progress.0.load(Ordering::SeqCst) {
            bail!("another setup action is already in progress");
        }

        self.install_in_progress.0.store(true, Ordering::SeqCst);
        let lang = self.config.gui.language;
        let result = (|| -> Result<()> {
            let script_path = find_install_script().ok_or_else(|| {
                anyhow!(
                    "{}",
                    loc(
                        lang,
                        "Install script not found. Please run from project directory.",
                        "Скрипт установки не найден. Запустите из директории проекта."
                    )
                )
            })?;

            let output = Command::new("pkexec")
                .arg(&script_path)
                .args(script_args)
                .output()
                .with_context(|| {
                    format!("failed to execute pkexec for {}", script_path.display())
                })?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                self.message = if stdout.is_empty() {
                    loc(lang, success_en, success_ru).to_string()
                } else {
                    stdout
                };
                self.message_type = MessageType::Success;
                return Ok(());
            }

            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let failure = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                loc(
                    lang,
                    "privileged setup failed",
                    "не удалось выполнить привилегированную настройку",
                )
                .to_string()
            };
            bail!("{failure}");
        })();

        self.install_in_progress.0.store(false, Ordering::SeqCst);
        // W2 (audit): установка меняет доступ (udev/clipboard) — нужен
        // пост-установочный снимок диагностики, минуя интервал кеша.
        self.probe_local_platform(true);
        self.refresh_setup_state();

        result
    }

    fn install_udev_rules(&mut self) {
        if let Err(error) = self.run_privileged_setup(
            &["--udev-only"],
            "Device access setup completed.",
            "Настройка доступа к устройствам завершена.",
        ) {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
        }
    }

    fn install_clipboard_tools(&mut self) {
        if let Err(error) = self.run_privileged_setup(
            &["--clipboard-only"],
            "Clipboard tools installed.",
            "Clipboard tools установлены.",
        ) {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
        }
    }

    fn enable_full_access_path(&mut self) {
        let lang = self.config.gui.language;
        if let Err(error) = self.run_privileged_setup(
            &["--full-access"],
            "Full-access prerequisites installed.",
            "Необходимые зависимости для full-access установлены.",
        ) {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
            return;
        }

        if let Err(error) = self.ensure_full_access_backend_config() {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
            return;
        }

        match self.enable_autostart() {
            Ok(()) => {
                self.refresh_setup_state();
                self.message = if self.udev_status.relogin_required {
                    loc(
                        lang,
                        "Device access and clipboard tools are installed. The service is enabled, but you need to log out and back in before full-access mode can start.",
                        "Доступ к устройствам и clipboard tools установлены. Сервис включён, но для запуска full-access режима нужно выйти из сеанса и войти снова.",
                    )
                    .to_string()
                } else {
                    loc(
                        lang,
                        "Full-access path is installed and the user service is enabled.",
                        "Full-access path установлен, user service включён.",
                    )
                    .to_string()
                };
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
            // чужие правки других секций не затираются (гонка C2).
            self.save_config_merged()?;
            let _ = self
                .runtime
                .block_on(request(&self.socket_path, &ClientRequest::ReloadConfig));
        }

        Ok(())
    }

    fn disable_myswitcher(&mut self) {
        let lang = self.config.gui.language;
        let mut warnings = Vec::new();

        if self.config.general.auto_switch {
            self.config.general.auto_switch = false;
            // Merge-save: переносим только изменённое GUI (гонка C2).
            if let Err(error) = self.save_config_merged() {
                self.message = loc_owned(
                    lang,
                    format!("Failed to save disabled state: {error:#}"),
                    format!("Не удалось сохранить состояние отключения: {error:#}"),
                );
                self.message_type = MessageType::Error;
                return;
            }
            let _ = self
                .runtime
                .block_on(request(&self.socket_path, &ClientRequest::ReloadConfig));
        }

        if let Err(error) = stop_and_disable_service() {
            warnings.push(error.to_string());
        }
        let _ = systemctl_user(&["reset-failed", SERVICE_NAME]);

        self.refresh_setup_state();
        self.daemon_status = None;

        if warnings.is_empty() {
            self.message = loc(
                lang,
                "MySwitcher is disabled: auto mode is off and the user service is stopped.",
                "MySwitcher отключен: авто-режим выключен, user service остановлен.",
            )
            .to_string();
            self.message_type = MessageType::Success;
        } else {
            self.message = loc_owned(
                lang,
                format!(
                    "MySwitcher was partially disabled. Warnings: {}",
                    warnings.join(" | ")
                ),
                format!(
                    "MySwitcher отключён частично. Предупреждения: {}",
                    warnings.join(" | ")
                ),
            );
            self.message_type = MessageType::Info;
        }
    }

    fn clean_uninstall_traces(&mut self) {
        let lang = self.config.gui.language;
        let mut warnings = Vec::new();

        if let Err(error) = stop_and_disable_service() {
            warnings.push(error.to_string());
        }
        let _ = systemctl_user(&["reset-failed", SERVICE_NAME]);

        if let Err(error) = self.run_privileged_setup(
            &["--uninstall"],
            "System-wide MySwitcher traces were removed.",
            "Системные следы MySwitcher удалены.",
        ) {
            warnings.push(error.to_string());
        }

        if let Err(error) = remove_local_traces(&self.paths, &self.socket_path) {
            self.message = loc_owned(
                lang,
                format!("Failed to remove local traces: {error:#}"),
                format!("Не удалось удалить локальные следы: {error:#}"),
            );
            self.message_type = MessageType::Error;
            return;
        }

        self.service_status = ServiceStatus::default();
        self.udev_status = UdevStatus::default();
        self.daemon_status = None;
        self.stats_snapshot = None;
        self.config = AppConfig::default();
        self.config_snapshot = self.config.clone();
        // W2 (audit): конфиг сброшен — диагностика нужна свежая (force).
        self.probe_local_platform(true);

        if warnings.is_empty() {
            self.message = loc(
                lang,
                "MySwitcher traces were removed. You can close the app now.",
                "Следы MySwitcher удалены. Приложение можно закрыть.",
            )
            .to_string();
            self.message_type = MessageType::Success;
        } else {
            self.message = loc_owned(
                lang,
                format!(
                    "Local traces were removed, but some system cleanup steps failed: {}",
                    warnings.join(" | ")
                ),
                format!(
                    "Локальные следы удалены, но часть системной очистки завершилась с ошибкой: {}",
                    warnings.join(" | ")
                ),
            );
            self.message_type = MessageType::Info;
        }
    }

    /// Переключение режима GUI. Размер окна не навязывается (K13): пользователь
    /// сам ресайзит окно; контент режимов адаптируется (ScrollArea в Settings).
    fn toggle_mode(&mut self, _ctx: &egui::Context) {
        self.gui_mode = match self.gui_mode {
            GuiMode::About => {
                // T3.2: список правил пользователя тянем при входе в настройки.
                self.user_rules = None;
                let _ = self.refresh_user_rules();
                GuiMode::Settings
            }
            GuiMode::Settings => GuiMode::About,
        };
    }

    /// Запустить демон в фоне (если он ещё не запущен)
    fn start_daemon_process(&mut self) {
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
                        self.message = loc(
                            self.config.gui.language,
                            "Daemon started",
                            "Демон запущен",
                        )
                        .to_string();
                        self.message_type = MessageType::Success;
                    }
                    Err(error) => {
                        GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
                        self.message = format!(
                            "{}: {error}",
                            loc(self.config.gui.language, "Failed to start daemon", "Не удалось запустить демон")
                        );
                        self.message_type = MessageType::Error;
                    }
                }
            }
            Err(error) => {
                GUI_SPAWNED_DAEMON.store(false, Ordering::SeqCst);
                self.message = format!(
                    "{}: {error}",
                    loc(self.config.gui.language, "Daemon not found", "Демон не найден")
                );
                self.message_type = MessageType::Error;
            }
        }
    }

    /// Переключение языка
    fn set_language(&mut self, language: UiLanguage) {
        if self.config.gui.language == language {
            return;
        }

        self.config.gui.language = language;
        // Merge-save: переносим только изменённое GUI (гонка C2).
        match self.save_config_merged() {
            Ok(()) => {
                self.message = loc_owned(
                    language,
                    "Interface language saved.".to_string(),
                    "Язык интерфейса сохранён.".to_string(),
                );
                self.message_type = MessageType::Success;
            }
            Err(error) => {
                self.message = loc_owned(
                    language,
                    format!("Failed to save interface language: {error:#}"),
                    format!("Не удалось сохранить язык интерфейса: {error:#}"),
                );
                self.message_type = MessageType::Error;
            }
        }
    }

    /// Локальное сохранение без затирания чужих правок (гонка конфига C2,
    /// аудит 2026-11-13): перед записью config.toml перечитывается с диска,
    /// и на него накладываются только поля, изменённые GUI относительно
    /// снимка (`config_snapshot`) — см. `settings::merge_saved_config`.
    /// При ошибке перечитывания (повреждённый TOML) файл не перезаписывается.
    fn save_config_merged(&mut self) -> Result<()> {
        let disk = AppConfig::load_or_default(&self.config_path).with_context(|| {
            format!(
                "failed to re-read config {} before saving",
                self.config_path.display()
            )
        })?;
        let merged = settings::merge_saved_config(&self.config_snapshot, &self.config, &disk);
        merged.save(&self.config_path)?;
        // После записи снимок = содержимое файла; зеркало конфига тоже
        // обновляется — GUI видит чужие правки нетрекаемых полей.
        self.config = merged.clone();
        self.config_snapshot = merged;
        Ok(())
    }

    fn save_config_and_reload(&mut self, success_en: &str, success_ru: &str) {
        let saved = self.save_config_merged();
        // Язык берём после записи: merge может принять свежее дисковое
        // значение gui.language, если GUI его сам не менял.
        let lang = self.config.gui.language;
        match saved {
            Ok(()) => {
                // Ответ ReloadConfig матчим: «Настройки сохранены» при
                // отвергнутом демоном конфиге — ложь (аудит C2/сообщение).
                match self.runtime.block_on(request(
                    &self.socket_path,
                    &ClientRequest::ReloadConfig,
                )) {
                    Ok(DaemonResponse::Ack { .. }) => {
                        self.message = loc(lang, success_en, success_ru).to_string();
                        self.message_type = MessageType::Success;
                    }
                    Ok(DaemonResponse::Error { message }) => {
                        self.message = loc_owned(
                            lang,
                            format!(
                                "Settings saved, but the daemon rejected the reload: {message}"
                            ),
                            format!(
                                "Настройки сохранены, но демон отклонил перезагрузку: {message}"
                            ),
                        );
                        self.message_type = MessageType::Error;
                    }
                    Ok(_) => {
                        self.message = loc_owned(
                            lang,
                            "Settings saved, but the daemon returned an unexpected response to reload."
                                .to_string(),
                            "Настройки сохранены, но демон вернул неожиданный ответ на перезагрузку."
                                .to_string(),
                        );
                        self.message_type = MessageType::Error;
                    }
                    Err(error) => {
                        self.message = loc_owned(
                            lang,
                            format!(
                                "Settings saved, but the daemon is not running to apply them: {error:#}"
                            ),
                            format!(
                                "Настройки сохранены, но демон не запущен и не применил их: {error:#}"
                            ),
                        );
                        self.message_type = MessageType::Error;
                    }
                }
            }
            Err(error) => {
                self.message = loc_owned(
                    lang,
                    format!("Failed to save settings: {error:#}"),
                    format!("Не удалось сохранить настройки: {error:#}"),
                );
                self.message_type = MessageType::Error;
            }
        }
        // Тумблеры tray-меню должны отражать новое состояние конфига.
        self.sync_tray_checks();
    }

    /// T3.4: выбор темы GUI (настройка только GUI, ReloadConfig не нужен).
    fn set_theme(&mut self, selected: GuiTheme) {
        if self.config.gui.theme == selected {
            return;
        }

        self.config.gui.theme = selected;
        // Merge-save: переносим только изменённое GUI (гонка C2).
        match self.save_config_merged() {
            Ok(()) => {
                self.message = loc_owned(
                    self.config.gui.language,
                    "Theme saved.".to_string(),
                    "Тема сохранена.".to_string(),
                );
                self.message_type = MessageType::Success;
            }
            Err(error) => {
                self.message = loc_owned(
                    self.config.gui.language,
                    format!("Failed to save theme: {error:#}"),
                    format!("Не удалось сохранить тему: {error:#}"),
                );
                self.message_type = MessageType::Error;
            }
        }
    }

    /// Обновление статуса демона. W2 (audit): локальный probe_platform отсюда
    /// убран — раньше он выполнялся на каждый секундный тик. При живом демоне
    /// PlatformDiagnostics уже приходит в ответе (DaemonStatus.platform,
    /// ipc/lib.rs:80; демон пробит платформу в status() — daemon/app.rs) и
    /// зеркалируется в local_platform. Пока демона нет, остаётся последний
    /// кеш (probe_local_platform по явному действию на Setup).
    fn refresh_status(&mut self) -> Result<()> {
        let response = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::Status))?;

        if let DaemonResponse::Status(status) = &response {
            // Демон — источник истины для auto_switch (гонка C2): хоткей,
            // CLI или tray другого процесса меняют флаг в работающем демоне;
            // GUI-зеркало синхронизируется при каждом опросе, чтобы
            // IPC-запросы (SetAutoSwitch из tray/About) строились от
            // актуального состояния. Снимок не трогаем: дисковое значение
            // демона merge-save возьмёт сам, пока GUI поле не менял.
            self.config.general.auto_switch = status.auto_switch;
            self.daemon_status = Some(status.clone());
            // W2 (audit): диагностика демона (тот же хост и пользователь,
            // пробится им при ответе) заменяет локальный снимок — GUI в
            // простое не трогает /dev и PATH вовсе. Кеш помечаем свежим,
            // чтобы явный локальный проб в ближайшие секунды не дублировал
            // только что полученные данные.
            self.local_platform = status.platform.clone();
            self.local_platform_refreshed = Some(std::time::Instant::now());
        }
        Ok(())
    }

    /// Обновление статистики
    fn refresh_stats(&mut self) -> Result<()> {
        let response = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::Stats))?;

        if let DaemonResponse::Stats(stats) = &response {
            self.stats_snapshot = Some(stats.clone());
        }
        Ok(())
    }

    /// T3.2: обновить кеш списка правил пользователя (IPC UserRuleList).
    fn refresh_user_rules(&mut self) -> Result<()> {
        let response = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::UserRuleList))?;

        if let DaemonResponse::UserRules(rules) = response {
            self.user_rules = Some(rules);
        }
        Ok(())
    }

    /// T3.2: добавить правило пользователя через IPC (демон сам пишет
    /// user_rules.json и применяет правило к движку — см. app.rs T2.3).
    fn add_user_rule(&mut self) {
        let lang = self.config.gui.language;
        let Some(word) = settings::normalize_rule_word(&self.new_rule_word) else {
            self.message = loc(
                lang,
                "Rule word must not be empty.",
                "Слово правила не может быть пустым.",
            )
            .to_string();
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
                self.message = loc(lang, "Rule added.", "Правило добавлено.").to_string();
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
    fn remove_user_rule(&mut self, word: &str) {
        let lang = self.config.gui.language;
        let response = self.runtime.block_on(request(
            &self.socket_path,
            &ClientRequest::UserRuleRemove {
                word: word.to_string(),
            },
        ));
        match response {
            Ok(DaemonResponse::UserRuleRemoved { .. }) => {
                self.message = loc(lang, "Rule removed.", "Правило удалено.").to_string();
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

    /// Рендеринг верхнего бара настроек: заголовок и текстовая кнопка «Назад»
    /// (unicode-стрелки «✕ ← ⚙» рендерились tofu — заменены текстом и
    /// системными декорациями: закрытие делает титлбар композитора).
    fn render_top_bar(&mut self, ctx: &egui::Context, palette: Palette) {
        let lang = self.config.gui.language;
        egui::TopBottomPanel::top("top_bar")
            .exact_height(64.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("MySwitcher")
                                .size(24.0)
                                .strong()
                                .color(palette.ink),
                        );
                        ui.label(
                            RichText::new(loc(
                                lang,
                                "Smart keyboard layout switching",
                                "Умное переключение раскладки",
                            ))
                            .size(12.0)
                            .color(palette.muted),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(loc(lang, "Back", "Назад")).size(15.0),
                                )
                                .min_size(egui::vec2(90.0, 32.0)),
                            )
                            .clicked()
                        {
                            self.toggle_mode(ctx);
                        }
                        ui.add_space(12.0);
                    });
                });
            });
    }

    /// Зелёный брендовый баннер в стиле Caramba Classic: имя программы
    /// жирным чёрным по центру. Перетаскивание окна делает системный титлбар
    /// (декорации включены в main.rs) — кастомный drag удалён: он захватывал
    /// окно композитором по простому клику (KDE Wayland, сеанс 2026-11-06).
    fn render_brand_banner(&self, ctx: &egui::Context, palette: Palette) {
        egui::TopBottomPanel::top("brand_banner")
            .exact_height(110.0)
            .frame(egui::Frame::new().fill(palette.brand_header))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(32.0);
                    ui.label(
                        RichText::new("MYSWITCHER")
                            .size(34.0)
                            .strong()
                            .color(palette.header_text),
                    );
                });
            });
    }

    /// Footer: версия слева, «Настройки» справа (вход в расширенный режим).
    fn render_about_footer(&mut self, ctx: &egui::Context, palette: Palette) {
        let lang = self.config.gui.language;
        egui::TopBottomPanel::bottom("about_footer")
            .exact_height(40.0)
            .frame(egui::Frame::new().fill(palette.about_bg))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    ui.label(
                        RichText::new(format!("v. {}", env!("CARGO_PKG_VERSION")))
                            .size(13.0)
                            .color(palette.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(16.0);
                        if ui
                            .button(
                                RichText::new(loc(lang, "SETTINGS", "НАСТРОЙКИ"))
                                    .size(13.0)
                                    .color(palette.blue)
                                    .strong(),
                            )
                            .clicked()
                        {
                            self.toggle_mode(ctx);
                        }
                    });
                });
            });
    }

    /// Рендеринг about-окна в стиле Caramba Classic: шесть круглых кнопок
    /// (автопереключение, Single Shift, Double Shift, автокоррект,
    /// выделение, настройки) двумя рядами 3+3, легенда хоткеев с
    /// чекбоксом автопереключения, статус демона.
    /// Все иконки рисуются painter'ом — unicode-глифы (✓ ⬆ 👾 🟢), которых
    /// нет в дефолтном шрифте egui, рендерились «tofu»-квадратами.
    fn render_about_mode(&mut self, ui: &mut egui::Ui, palette: Palette) {
        let lang = self.config.gui.language;
        ui.vertical_centered(|ui| {
            ui.add_space(30.0);

            // Шесть круглых кнопок (K9+K10+K15) сеткой 3+3 через egui::Grid:
            // стабильная сетка при любом ресайзе окна (хеш горизонтальных
            // рядов с расчётными отступами разъезжался при ручном ресайзе,
            // сеанс 2026-11-14 — круги «терялись» за пределами видимости).
            egui::Grid::new("about_circles")
                .num_columns(3)
                .spacing([24.0, 14.0])
                .show(ui, |ui| {
                    // Ряд 1: Автопереключение, Single Shift, Double Shift.
                    grid_circle(ui, slot_width(), |ui| {
                        let auto_on = self.config.general.auto_switch;
                        if circle_button(ui, 34.0, CircleIcon::Auto, auto_on, palette).clicked() {
                            self.handle_tray_event(ui.ctx(), Some(TrayAction::ToggleAutoSwitch));
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(loc(lang, "Auto switching", "Автопереключение"))
                                .size(13.0)
                                .color(if auto_on { palette.ink } else { palette.muted }),
                        );
                    });
                    grid_circle(ui, slot_width(), |ui| {
                        let single_on = self.config.features.singleshift;
                        if circle_button(ui, 34.0, CircleIcon::SingleShift, single_on, palette)
                            .clicked()
                        {
                            self.config.features.singleshift = !single_on;
                            self.save_config_and_reload(
                                "Single Shift setting saved.",
                                "Настройка Single Shift сохранена.",
                            );
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Single Shift")
                                .size(13.0)
                                .color(if single_on { palette.ink } else { palette.muted }),
                        );
                    });
                    grid_circle(ui, slot_width(), |ui| {
                        let double_on = settings::AboutToggle::DoubleShift.get(&self.config);
                        if circle_button(ui, 34.0, CircleIcon::DoubleShift, double_on, palette)
                            .clicked()
                        {
                            settings::AboutToggle::DoubleShift.set(&mut self.config, !double_on);
                            self.save_config_and_reload(
                                "Double Shift setting saved.",
                                "Настройка Double Shift сохранена.",
                            );
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Double Shift")
                                .size(13.0)
                                .color(if double_on { palette.ink } else { palette.muted }),
                        );
                    });
                    ui.end_row();

                    // Ряд 2: Автокоррект (T9), Выделение по Shift, Настройки.
                    grid_circle(ui, slot_width(), |ui| {
                        let typo_on = settings::AboutToggle::Autocorrect.get(&self.config);
                        if circle_button(ui, 34.0, CircleIcon::TypoFix, typo_on, palette).clicked() {
                            settings::AboutToggle::Autocorrect.set(&mut self.config, !typo_on);
                            self.save_config_and_reload(
                                "Autocorrect setting saved.",
                                "Настройка автокоррекции сохранена.",
                            );
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(loc(lang, "Autocorrect", "Автокоррект"))
                                .size(13.0)
                                .color(if typo_on { palette.ink } else { palette.muted }),
                        );
                    });
                    grid_circle(ui, slot_width(), |ui| {
                        let selection_on =
                            settings::AboutToggle::DoubleshiftSelection.get(&self.config);
                        if circle_button(ui, 34.0, CircleIcon::Selection, selection_on, palette)
                            .clicked()
                        {
                            settings::AboutToggle::DoubleshiftSelection
                                .set(&mut self.config, !selection_on);
                            self.save_config_and_reload(
                                "Shift selection setting saved.",
                                "Настройка выделения сохранена.",
                            );
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(loc(lang, "Selection", "Выделение"))
                                .size(13.0)
                                .color(if selection_on { palette.ink } else { palette.muted }),
                        );
                    });
                    grid_circle(ui, slot_width(), |ui| {
                        if circle_button(ui, 34.0, CircleIcon::Info, true, palette).clicked() {
                            self.toggle_mode(ui.ctx());
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(loc(lang, "Settings", "Настройки"))
                                .size(13.0)
                                .color(palette.ink),
                        );
                    });
                    ui.end_row();
                });

            ui.add_space(30.0);

            // Легенда хоткеев в стиле Caramba: жирный ключ + описание.
            ui.vertical(|ui| {
                ui.set_max_width(460.0);
                legend_row(
                    ui,
                    palette,
                    "Double Shift",
                    loc(
                        lang,
                        " — switch word or selection",
                        " — переключить слово или выделение",
                    ),
                );
                let layout_key = if self.config.features.singleshift {
                    "Single Shift".to_string()
                } else {
                    format!("Single Shift ({})", self.config.hotkeys.switch_layout)
                };
                legend_row(
                    ui,
                    palette,
                    &layout_key,
                    loc(lang, " — change keyboard layout", " — поменять раскладку клавиатуры"),
                );
                ui.add_space(6.0);
                // Переключатель автопереключения (клик — тот же IPC-путь
                // tray). egui::Checkbox на тёмной теме читался как «tofu»-
                // квадрат (сеанс 2026-11-14) — рисуем painter-круг со статусом.
                ui.horizontal(|ui| {
                    let checked = self.config.general.auto_switch;
                    let (rect, response) = ui.allocate_exact_size(
                        egui::vec2(18.0, 18.0),
                        egui::Sense::click(),
                    );
                    ui.painter().add(egui::epaint::CircleShape {
                        center: rect.center(),
                        radius: 8.0,
                        fill: if checked { palette.green } else { palette.card },
                        stroke: Stroke::new(
                            2.0_f32,
                            if checked { palette.green } else { palette.border },
                        ),
                    });
                    if checked {
                        ui.painter()
                            .circle_filled(rect.center(), 3.0, palette.header_text);
                    }
                    if response.clicked() {
                        self.handle_tray_event(ui.ctx(), Some(TrayAction::ToggleAutoSwitch));
                    }
                    ui.label(
                        RichText::new(format!(
                            "{}{}",
                            self.config.hotkeys.toggle_auto,
                            loc(
                                lang,
                                " — switch auto switching on/off",
                                " — вкл/выключить автопереключение"
                            )
                        ))
                        .size(15.0)
                        .color(palette.ink),
                    );
                });
            });

            ui.add_space(26.0);

            // Статус демона: точка-кружок (painter) + текст + кнопка запуска.
            let daemon_running = self.daemon_status.is_some();
            ui.horizontal(|ui| {
                let (dot_rect, _) =
                    ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                ui.painter().add(egui::epaint::CircleShape {
                    center: dot_rect.center(),
                    radius: 6.0,
                    fill: if daemon_running { palette.green } else { palette.red },
                    stroke: Stroke::NONE,
                });
                ui.label(
                    RichText::new(if daemon_running {
                        loc(lang, "Daemon running", "Демон запущен")
                    } else {
                        loc(lang, "Daemon stopped", "Демон остановлен")
                    })
                    .size(13.0)
                    .color(palette.muted),
                );
                if !daemon_running {
                    ui.add_space(8.0);
                    if ui
                        .button(
                            RichText::new(loc(lang, "Start", "Запустить"))
                                .size(13.0)
                                .color(palette.blue),
                        )
                        .clicked()
                    {
                        self.start_daemon_process();
                        std::thread::sleep(std::time::Duration::from_millis(800));
                        let _ = self.refresh_status();
                    }
                }
            });
        });
    }

    /// Рендеринг страницы настроек
    fn render_settings_mode(&mut self, ui: &mut egui::Ui, palette: Palette) {
        let lang = self.config.gui.language;

        ui.add_space(16.0);

        // Язык интерфейса
        card(
            ui,
            palette,
            loc(lang, "Interface Language", "Язык интерфейса"),
            "",
            |ui| {
                ui.horizontal(|ui| {
                    // Русский
                    let btn_ru =
                        egui::Button::new(RichText::new("Русский").size(15.0).strong().color(
                            if self.config.gui.language == UiLanguage::Russian {
                                Color32::WHITE
                            } else {
                                palette.ink
                            },
                        ))
                        .fill(if self.config.gui.language == UiLanguage::Russian {
                            palette.blue
                        } else {
                            palette.card
                        })
                        .stroke(Stroke::new(
                            2.0_f32,
                            if self.config.gui.language == UiLanguage::Russian {
                                palette.blue
                            } else {
                                palette.border
                            },
                        ))
                        .min_size(egui::vec2(120.0, 40.0));

                    if ui.add(btn_ru).clicked() {
                        self.set_language(UiLanguage::Russian);
                    }

                    // English
                    let btn_en =
                        egui::Button::new(RichText::new("English").size(15.0).strong().color(
                            if self.config.gui.language == UiLanguage::English {
                                Color32::WHITE
                            } else {
                                palette.ink
                            },
                        ))
                        .fill(if self.config.gui.language == UiLanguage::English {
                            palette.blue
                        } else {
                            palette.card
                        })
                        .stroke(Stroke::new(
                            2.0_f32,
                            if self.config.gui.language == UiLanguage::English {
                                palette.blue
                            } else {
                                palette.border
                            },
                        ))
                        .min_size(egui::vec2(120.0, 40.0));

                    if ui.add(btn_en).clicked() {
                        self.set_language(UiLanguage::English);
                    }
                });
            },
        );

        ui.add_space(12.0);

        // T3.4: тема (system | dark | light)
        card(
            ui,
            palette,
            loc(lang, "Theme", "Тема"),
            loc(
                lang,
                "\"System\" follows the desktop color scheme (gsettings).",
                "\"Системная\" следует цветовой схеме окружения (gsettings).",
            ),
            |ui| {
                ui.horizontal(|ui| {
                    for (theme, label) in [
                        (
                            GuiTheme::System,
                            loc(lang, "System", "Системная"),
                        ),
                        (GuiTheme::Dark, loc(lang, "Dark", "Тёмная")),
                        (GuiTheme::Light, loc(lang, "Light", "Светлая")),
                    ] {
                        let selected = self.config.gui.theme == theme;
                        let button = egui::Button::new(
                            RichText::new(label)
                                .size(15.0)
                                .strong()
                                .color(if selected { Color32::WHITE } else { palette.ink }),
                        )
                        .fill(if selected {
                            palette.blue
                        } else {
                            palette.card
                        })
                        .stroke(Stroke::new(
                            2.0_f32,
                            if selected {
                                palette.blue
                            } else {
                                palette.border
                            },
                        ))
                        .min_size(egui::vec2(110.0, 40.0));

                        if ui.add(button).clicked() {
                            self.set_theme(theme);
                        }
                    }
                });
            },
        );

        ui.add_space(12.0);

        // T3.2: тумблеры фич
        self.render_features_card(ui, palette);

        ui.add_space(12.0);

        // T3.2: редактор исключений приложений
        self.render_exceptions_card(ui, palette);

        ui.add_space(12.0);

        // T3.2: редактор правил пользователя (IPC T2.3)
        self.render_user_rules_card(ui, palette);

        ui.add_space(12.0);

        // Автозапуск
        card(
            ui,
            palette,
            loc(lang, "Autostart", "Автозапуск"),
            "",
            |ui| {
                let mut enabled = self.service_status.enabled;
                let checkbox = egui::Checkbox::new(
                    &mut enabled,
                    loc(
                        lang,
                        "Start MySwitcher when logging in",
                        "Запускать при входе в систему",
                    ),
                );

                if ui.add(checkbox).changed() {
                    let result = if enabled {
                        self.enable_autostart()
                    } else {
                        self.disable_autostart()
                    };

                    if let Err(error) = result {
                        self.message = error.to_string();
                        self.message_type = MessageType::Error;
                        self.refresh_setup_state();
                    }
                }

                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Installed", "Установлен"),
                        bool_word(lang, self.service_status.installed)
                    ))
                    .size(13.0)
                    .color(palette.muted),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Enabled", "Включён"),
                        bool_word(lang, self.service_status.enabled)
                    ))
                    .size(13.0)
                    .color(palette.muted),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Running", "Запущен"),
                        bool_word(lang, self.service_status.running)
                    ))
                    .size(13.0)
                    .color(palette.muted),
                );

                if self.service_status.enabled && self.udev_status.relogin_required {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "The service is enabled, but the current session still needs a re-login before full-access mode can start.",
                            "Сервис включён, но текущей сессии всё ещё нужен повторный вход, прежде чем full-access режим сможет стартовать.",
                        ))
                        .size(12.0)
                        .color(palette.orange),
                    );
                }
            },
        );

        ui.add_space(12.0);

        // Установка udev rules
        card(
            ui,
            palette,
            loc(lang, "Full Access Setup", "Настройка full access"),
            loc(
                lang,
                "Install device access, user service prerequisites, and selected-text clipboard tools",
                "Установите доступ к устройствам, prerequisites для user service и clipboard tools для работы с выделением",
            ),
            |ui| {
                ui.vertical(|ui| {
                    let full_access_ready = self.local_platform.evdev_access
                        && self.local_platform.uinput_access
                        && self.udev_status.rules_installed
                        && self.udev_status.user_in_group;
                    let clipboard_ready = self.local_platform.clipboard.available;
                    let install_busy = self.install_in_progress.0.load(Ordering::SeqCst);
                    ui.horizontal(|ui| {
                        let (icon, icon_color, status_text) = if full_access_ready && clipboard_ready
                        {
                            ("✅", palette.green, loc(lang, "Ready", "Готово"))
                        } else if self.udev_status.relogin_required {
                            (
                                "⏳",
                                palette.orange,
                                loc(lang, "Re-login required", "Нужен повторный вход"),
                            )
                        } else {
                            (
                                "⚠️",
                                palette.orange,
                                loc(lang, "Setup required", "Требуется настройка"),
                            )
                        };

                        ui.label(RichText::new(icon).size(20.0));
                        ui.label(
                            RichText::new(status_text)
                                .size(14.0)
                                .strong()
                                .color(icon_color),
                        );
                    });

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            loc(lang, "Readable /dev/input", "Читается /dev/input"),
                            bool_word(lang, self.local_platform.evdev_access)
                        ))
                        .size(13.0)
                        .color(palette.muted),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            loc(lang, "Writable /dev/uinput", "Доступна запись в /dev/uinput"),
                            bool_word(lang, self.local_platform.uinput_access)
                        ))
                        .size(13.0)
                        .color(palette.muted),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            loc(
                                lang,
                                "Selected-text conversion",
                                "Конвертация выделенного текста"
                            ),
                            bool_word(lang, clipboard_ready)
                        ))
                        .size(13.0)
                        .color(palette.muted),
                    );

                    if !self.local_platform.clipboard.missing_tools.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "{}: {}",
                                loc(
                                    lang,
                                    "Missing clipboard tools",
                                    "Отсутствуют clipboard tools"
                                ),
                                self.local_platform.clipboard.missing_tools.join(", ")
                            ))
                            .size(12.0)
                            .color(palette.muted),
                        );
                    }

                    if self.udev_status.relogin_required {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(loc(
                                lang,
                                "The myswitcher group is already configured for your account. Log out and back in so this session gets the new device permissions.",
                                "Группа myswitcher уже настроена для вашей учётной записи. Выйдите из сеанса и войдите снова, чтобы эта сессия получила новые права на устройства.",
                            ))
                            .size(12.0)
                            .color(palette.orange),
                        );
                    }

                    ui.add_space(10.0);

                    let full_access_btn = egui::Button::new(
                        RichText::new(loc(
                            lang,
                            "One-click full access setup",
                            "One-click настройка full access",
                        ))
                        .size(15.0)
                        .strong()
                        .color(Color32::WHITE),
                    )
                    .fill(palette.orange)
                    .min_size(egui::vec2(220.0, 44.0));

                    if ui.add_enabled(!install_busy, full_access_btn).clicked() {
                        self.enable_full_access_path();
                    }

                    ui.add_space(10.0);

                    ui.horizontal_wrapped(|ui| {
                        let device_btn = egui::Button::new(loc(
                            lang,
                            "Install device access only",
                            "Только доступ к устройствам",
                        ))
                        .min_size(egui::vec2(210.0, 38.0));
                        if ui.add_enabled(!install_busy, device_btn).clicked() {
                            self.install_udev_rules();
                        }

                        let clipboard_btn = egui::Button::new(loc(
                            lang,
                            "Install clipboard tools",
                            "Установить clipboard tools",
                        ))
                        .min_size(egui::vec2(210.0, 38.0));
                        if ui.add_enabled(!install_busy, clipboard_btn).clicked() {
                            self.install_clipboard_tools();
                        }

                        let refresh_btn = egui::Button::new(loc(
                            lang,
                            "Refresh diagnostics",
                            "Обновить диагностику",
                        ))
                        .min_size(egui::vec2(190.0, 38.0));
                        if ui.add(refresh_btn).clicked() {
                            // W2 (audit): явное действие пользователя —
                            // локальный проб принудительно, минуя интервал
                            // кеша; далее обновляются udev/service статусы.
                            self.probe_local_platform(true);
                            self.refresh_setup_state();
                            let _ = self.refresh_status();
                        }
                    });

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "One-click full-access installs udev rules, ensures uinput support, adds your account to the myswitcher group, installs clipboard tools, switches backend mode to evdev, and then enables the user service when possible.",
                            "One-click full-access устанавливает udev rules, включает поддержку uinput, добавляет вашу учётную запись в группу myswitcher, ставит clipboard tools, переключает backend в evdev и затем включает user service, когда это возможно.",
                        ))
                        .size(12.0)
                        .color(palette.muted),
                    );
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "(requires administrator password for privileged setup)",
                            "(для привилегированной настройки требуется пароль администратора)",
                        ))
                        .size(12.0)
                        .color(palette.muted),
                    );

                    if !self.udev_status.details.is_empty() {
                        let mut details = self.udev_status.details.clone();
                        ui.add(
                            egui::TextEdit::multiline(&mut details)
                                .desired_rows(3)
                                .font(egui::TextStyle::Monospace)
                                .text_color(palette.muted)
                                .interactive(false),
                        );
                    }
                });
            },
        );

        ui.add_space(12.0);

        card(
            ui,
            palette,
            loc(lang, "Disable And Cleanup", "Отключение и очистка"),
            loc(
                lang,
                "Disable MySwitcher instantly or remove local/system traces",
                "Мгновенно отключить MySwitcher или удалить локальные/системные следы",
            ),
            |ui| {
                let busy = self.install_in_progress.0.load(Ordering::SeqCst);

                ui.horizontal_wrapped(|ui| {
                    let disable_btn = egui::Button::new(
                        RichText::new(loc(lang, "Disable MySwitcher", "Отключить MySwitcher"))
                            .size(15.0)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(palette.orange)
                    .min_size(egui::vec2(220.0, 42.0));

                    if ui.add_enabled(!busy, disable_btn).clicked() {
                        self.disable_myswitcher();
                    }

                    let uninstall_btn = egui::Button::new(
                        RichText::new(loc(lang, "Remove All Traces", "Удалить все следы"))
                            .size(15.0)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(palette.red)
                    .min_size(egui::vec2(220.0, 42.0));

                    if ui.add_enabled(!busy, uninstall_btn).clicked() {
                        self.clean_uninstall_traces();
                    }
                });

                ui.add_space(8.0);
                ui.label(
                    RichText::new(loc(
                        lang,
                        "Disable: turns off auto mode and stops/disables user service.",
                        "Отключить: выключает авто-режим и останавливает/выключает user service.",
                    ))
                    .size(12.0)
                    .color(palette.muted),
                );
                ui.label(
                    RichText::new(loc(
                        lang,
                        "Remove All Traces: removes user data/state/service files and runs privileged cleanup for udev/uinput/group settings.",
                        "Удалить все следы: удаляет пользовательские данные/состояние/service-файлы и запускает привилегированную очистку udev/uinput/группы.",
                    ))
                    .size(12.0)
                    .color(palette.muted),
                );
            },
        );

        ui.add_space(12.0);

        // Горячие клавиши
        card(
            ui,
            palette,
            loc(lang, "Hotkeys", "Горячие клавиши"),
            "",
            |ui| {
                let mut changed = false;

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "Convert Last Word:",
                            "Исправить последнее слово:",
                        ))
                        .size(14.0)
                        .color(palette.ink),
                    );

                    let hotkey = &mut self.config.hotkeys.convert_last_word;
                    egui::ComboBox::from_id_salt("convert_last_word_combo")
                        .selected_text(hotkey.as_str())
                        .show_ui(ui, |ui| {
                            for option in [
                                "Pause",
                                "Ctrl+Pause",
                                "Alt+Pause",
                                "Shift+Pause",
                                "DoubleShift",
                            ] {
                                if ui.selectable_label(hotkey == option, option).clicked() {
                                    *hotkey = option.to_string();
                                    changed = true;
                                }
                            }
                        });
                });

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(loc(lang, "Convert Selection:", "Исправить выделение:"))
                            .size(14.0)
                            .color(palette.ink),
                    );

                    let hotkey = &mut self.config.hotkeys.convert_selection;
                    egui::ComboBox::from_id_salt("convert_selection_combo")
                        .selected_text(hotkey.as_str())
                        .show_ui(ui, |ui| {
                            for option in ["Ctrl+Pause", "Alt+Pause", "Shift+Pause", "Pause"] {
                                if ui.selectable_label(hotkey == option, option).clicked() {
                                    *hotkey = option.to_string();
                                    changed = true;
                                }
                            }
                        });
                });

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(loc(lang, "Toggle Auto:", "Переключить автоисправление:"))
                            .size(14.0)
                            .color(palette.ink),
                    );

                    let hotkey = &mut self.config.hotkeys.toggle_auto;
                    egui::ComboBox::from_id_salt("toggle_auto_combo")
                        .selected_text(hotkey.as_str())
                        .show_ui(ui, |ui| {
                            for option in ["Ctrl+Shift+Space", "Ctrl+Space", "Shift", "Caps Lock"] {
                                if ui.selectable_label(hotkey == option, option).clicked() {
                                    *hotkey = option.to_string();
                                    changed = true;
                                }
                            }
                        });
                });

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(loc(lang, "Switch Layout:", "Сменить раскладку:"))
                            .size(14.0)
                            .color(palette.ink),
                    );

                    let hotkey = &mut self.config.hotkeys.switch_layout;
                    egui::ComboBox::from_id_salt("switch_layout_combo")
                        .selected_text(hotkey.as_str())
                        .show_ui(ui, |ui| {
                            for option in ["Alt+Shift", "Ctrl+Shift", "Shift", "Caps Lock"] {
                                if ui.selectable_label(hotkey == option, option).clicked() {
                                    *hotkey = option.to_string();
                                    changed = true;
                                }
                            }
                        });
                });

                if changed {
                    self.save_config_and_reload("Hotkeys saved.", "Горячие клавиши сохранены.");
                }
            },
        );

        ui.add_space(12.0);

        // Статус демона
        card(
            ui,
            palette,
            loc(lang, "Daemon Status", "Статус демона"),
            "",
            |ui| {
                let runtime = self
                    .daemon_status
                    .as_ref()
                    .map(|status| &status.platform)
                    .unwrap_or(&self.local_platform);
                ui.horizontal(|ui| {
                    let (icon, color, text) = if self.service_status.running {
                        ("🟢", palette.green, loc(lang, "Running", "Запущен"))
                    } else {
                        ("🔴", palette.red, loc(lang, "Stopped", "Остановлен"))
                    };

                    ui.label(RichText::new(icon).size(20.0));
                    ui.label(RichText::new(text).size(14.0).strong().color(color));
                });

                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Backend", "Backend"),
                        runtime.backend.backend_name
                    ))
                    .size(13.0)
                    .color(palette.ink),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Support", "Поддержка"),
                        support_level_label(lang, runtime.backend.support_level)
                    ))
                    .size(13.0)
                    .color(palette.ink),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {:?}",
                        loc(lang, "Session", "Сессия"),
                        runtime.session_type
                    ))
                    .size(13.0)
                    .color(palette.muted),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Clipboard", "Буфер обмена"),
                        runtime.clipboard.details
                    ))
                    .size(12.0)
                    .color(palette.muted),
                );
                if !runtime.backend.notes.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(runtime.backend.notes.join(" • "))
                            .size(12.0)
                            .color(palette.muted),
                    );
                }
                if let Some(status) = &self.daemon_status {
                    if let Some(error) = &status.last_error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(error).size(12.0).color(palette.red));
                    }
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            loc(lang, "Portable Mode", "Portable mode"),
                            bool_word(lang, status.portable_mode)
                        ))
                        .size(12.0)
                        .color(palette.muted),
                    );
                } else {
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "Daemon is offline; diagnostics shown from local GUI context.",
                            "Демон не запущен; показана локальная диагностика GUI.",
                        ))
                        .size(12.0)
                        .color(palette.muted),
                    );
                }
            },
        );
    }

    /// T3.2: карточка «Фичи» — чекбоксы поверх модели `settings::FeatureToggle`.
    fn render_features_card(&mut self, ui: &mut egui::Ui, palette: Palette) {
        let lang = self.config.gui.language;
        card(
            ui,
            palette,
            loc(lang, "Features", "Фичи"),
            "",
            |ui| {
                let mut changed = false;
                for toggle in settings::FEATURE_TOGGLES {
                    let mut value = toggle.get(&self.config);
                    if ui
                        .add(egui::Checkbox::new(&mut value, toggle.label(lang)))
                        .changed()
                    {
                        toggle.set(&mut self.config, value);
                        changed = true;
                    }
                }

                if changed {
                    self.save_config_and_reload("Settings saved.", "Настройки сохранены.");
                }
            },
        );
    }

    /// T3.2: карточка «Исключения приложений» — список exceptions.apps
    /// с добавлением и удалением.
    fn render_exceptions_card(&mut self, ui: &mut egui::Ui, palette: Palette) {
        let lang = self.config.gui.language;
        card(
            ui,
            palette,
            loc(lang, "App Exceptions", "Исключения приложений"),
            loc(
                lang,
                "Apps where automatic corrections are disabled (window class)",
                "Приложения, где автозамены отключены (класс окна)",
            ),
            |ui| {
                let apps = self.config.exceptions.apps.clone();
                if apps.is_empty() {
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "No exceptions configured.",
                            "Исключения не заданы.",
                        ))
                        .size(13.0)
                        .color(palette.muted),
                    );
                }
                for app in &apps {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(app).size(14.0).color(palette.ink));
                        if ui.small_button("✕").clicked()
                            && settings::remove_exception_app(&mut self.config, app)
                        {
                            self.save_config_and_reload(
                                "Exception removed.",
                                "Исключение удалено.",
                            );
                        }
                    });
                }

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let input = ui.add(
                        egui::TextEdit::singleline(&mut self.new_exception_app)
                            .hint_text(loc(
                                lang,
                                "window class, e.g. code",
                                "класс окна, например code",
                            ))
                            .desired_width(220.0),
                    );
                    let add_clicked = ui.button(loc(lang, "Add", "Добавить")).clicked()
                        || input.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    if add_clicked {
                        match settings::add_exception_app(&mut self.config, &self.new_exception_app)
                        {
                            settings::AddResult::Added => {
                                self.new_exception_app.clear();
                                self.save_config_and_reload(
                                    "Exception added.",
                                    "Исключение добавлено.",
                                );
                            }
                            settings::AddResult::Duplicate => {
                                self.message = loc(
                                    lang,
                                    "This app is already in the exceptions list.",
                                    "Это приложение уже есть в списке исключений.",
                                )
                                .to_string();
                                self.message_type = MessageType::Info;
                            }
                            settings::AddResult::Empty => {
                                self.message = loc(
                                    lang,
                                    "App name must not be empty.",
                                    "Имя приложения не может быть пустым.",
                                )
                                .to_string();
                                self.message_type = MessageType::Error;
                            }
                        }
                    }
                });
            },
        );
    }

    /// T3.2: карточка «Правила пользователя» — CRUD через IPC T2.3
    /// (UserRuleList/UserRuleAdd/UserRuleRemove). Правила хранит демон в
    /// user_rules.json и применяет к движку сразу, отдельный ReloadConfig
    /// для правил не нужен.
    fn render_user_rules_card(&mut self, ui: &mut egui::Ui, palette: Palette) {
        let lang = self.config.gui.language;
        card(
            ui,
            palette,
            loc(lang, "User Rules", "Правила пользователя"),
            loc(
                lang,
                "Forced replacement for specific words, e.g. vbh -> привет",
                "Принудительная замена конкретных слов, например vbh -> привет",
            ),
            |ui| {
                let cached_rules = self.user_rules.clone();
                match cached_rules {
                    None => {
                        ui.label(
                            RichText::new(loc(
                                lang,
                                "Daemon is offline; the rules list is unavailable.",
                                "Демон не запущен; список правил недоступен.",
                            ))
                            .size(13.0)
                            .color(palette.muted),
                        );
                        if ui.button(loc(lang, "Retry", "Повторить")).clicked() {
                            if let Err(error) = self.refresh_user_rules() {
                                self.message = error.to_string();
                                self.message_type = MessageType::Error;
                            }
                        }
                    }
                    Some(mut rules) => {
                        settings::sort_rules_for_display(&mut rules);
                        if rules.is_empty() {
                            ui.label(
                                RichText::new(loc(
                                    lang,
                                    "No rules yet.",
                                    "Правил пока нет.",
                                ))
                                .size(13.0)
                                .color(palette.muted),
                            );
                        }
                        for rule in &rules {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&rule.word).size(14.0).color(palette.ink));
                                ui.label(
                                    RichText::new(format!(
                                        "→ {}",
                                        rule.target.as_str().to_uppercase()
                                    ))
                                    .size(13.0)
                                    .color(palette.blue),
                                );
                                if ui.small_button("✕").clicked() {
                                    self.remove_user_rule(&rule.word);
                                }
                            });
                        }

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.new_rule_word)
                                    .hint_text(loc(lang, "word, e.g. vbh", "слово, например vbh"))
                                    .desired_width(140.0),
                            );
                            egui::ComboBox::from_id_salt("user_rule_target_combo")
                                .selected_text(self.new_rule_target.as_str())
                                .show_ui(ui, |ui| {
                                    for target in [UserRuleTarget::Ru, UserRuleTarget::En] {
                                        ui.selectable_value(
                                            &mut self.new_rule_target,
                                            target,
                                            target.as_str(),
                                        );
                                    }
                                });
                            if ui.button(loc(lang, "Add", "Добавить")).clicked() {
                                self.add_user_rule();
                            }
                        });
                    }
                }
            },
        );
    }



    /// Включение автозапуска
    fn enable_autostart(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        // Always (re)sync the unit file so stale ExecStart paths are repaired automatically.
        self.install_service()?;
        if self.can_start_service_now() {
            systemctl_user(&["enable", "--now", SERVICE_NAME])?;
            self.message = loc(
                lang,
                "User service enabled and started.",
                "User service включён и запущен.",
            )
            .to_string();
        } else {
            systemctl_user(&["enable", SERVICE_NAME])?;
            self.message = if self.udev_status.relogin_required {
                loc(
                    lang,
                    "User service enabled. It will start with full-access permissions after you log out and back in.",
                    "User service включён. Он стартует с full-access правами после выхода из сеанса и повторного входа.",
                )
                .to_string()
            } else {
                loc(
                    lang,
                    "User service enabled. Start it after device access becomes available.",
                    "User service включён. Запустите его после того, как доступ к устройствам станет доступен.",
                )
                .to_string()
            };
        }
        self.message_type = MessageType::Success;
        self.refresh_setup_state();
        Ok(())
    }

    /// Выключение автозапуска
    fn disable_autostart(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        systemctl_user(&["disable", "--now", SERVICE_NAME])?;
        self.message = loc(lang, "User service disabled.", "User service выключён.").to_string();
        self.message_type = MessageType::Success;
        self.refresh_setup_state();
        Ok(())
    }

    fn can_start_service_now(&self) -> bool {
        self.udev_status.session_in_group
            && self.local_platform.evdev_access
            && self.local_platform.uinput_access
    }

    /// Установка сервиса
    fn install_service(&mut self) -> Result<()> {
        let service_dir = home_dir()
            .ok_or_else(|| anyhow!("HOME is not set"))?
            .join(".config/systemd/user");
        fs::create_dir_all(&service_dir)?;

        let daemon_path = detect_daemon_executable()?;
        let unit_path = service_dir.join(SERVICE_NAME);
        let unit_content = build_user_service(&daemon_path, self.paths.portable_root.as_deref());
        fs::write(&unit_path, unit_content)?;

        systemctl_user(&["daemon-reload"])?;
        self.service_status.installed = true;
        Ok(())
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

        // Handle tray menu events (T3.4: маппинг id → действие — в tray.rs)
        if let Ok(event) = MenuEvent::receiver().try_recv() {
            self.handle_tray_event(ctx, tray::tray_action_for(&event.id.0));
        }

        // Периодическое обновление статуса демона (раз в секунду)
        if self.last_status_refresh.map_or(true, |t| t.elapsed().as_secs() >= 1) {
            let _ = self.refresh_status();
            self.last_status_refresh = Some(std::time::Instant::now());
        }

        // T3.4: системная тема опрашивается раз в 5 с, палитра — каждый кадр.
        if self
            .system_dark_refreshed
            .map_or(true, |t| t.elapsed().as_secs() >= 5)
        {
            self.system_dark = theme::detect_system_dark();
            self.system_dark_refreshed = Some(std::time::Instant::now());
        }
        let palette = theme::palette_for(self.config.gui.theme, self.system_dark);
        theme::apply_theme(ctx, palette);

        match self.gui_mode {
            GuiMode::About => {
                self.render_brand_banner(ctx, palette);
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().fill(palette.about_bg))
                    .show(ctx, |ui| {
                        self.render_about_mode(ui, palette);
                    });
                self.render_about_footer(ctx, palette);
            }
            GuiMode::Settings => {
                self.render_top_bar(ctx, palette);
                egui::TopBottomPanel::bottom("status_bar")
                    .exact_height(28.0)
                    .show(ctx, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let msg = if !self.message.is_empty() {
                                &self.message
                            } else {
                                loc(self.config.gui.language, "Ready", "Готово")
                            };
                            let color = match self.message_type {
                                MessageType::Success => palette.green,
                                MessageType::Error => palette.red,
                                MessageType::Info => palette.muted,
                            };
                            ui.label(RichText::new(msg).size(12.0).color(color));
                        });
                    });
                egui::CentralPanel::default().show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        self.render_settings_mode(ui, palette);
                    });
                });
            }
        }
    }
}

impl MySwitcherGui {
    /// T3.4: обработка действия из tray-меню. Транспорты: авто — IPC
    /// SetAutoSwitch (демон сам сохраняет config.toml; локальная запись —
    /// только при неудачном IPC, см. `tray_toggle_auto_switch`),
    /// звук/уведомления — правка конфига + ReloadConfig; Convert Selection —
    /// IPC.
    fn handle_tray_event(&mut self, ctx: &egui::Context, action: Option<TrayAction>) {
        if let Some(action) = action {
            match action {
                TrayAction::ToggleAutoSwitch => self.tray_toggle_auto_switch(),
                TrayAction::ToggleSounds | TrayAction::ToggleNotifications => {
                    // Конфиг + ReloadConfig (демон применит новые флаги);
                    // ответ ReloadConfig матчится в save_config_and_reload.
                    tray::flip_tray_toggle(&mut self.config, action);
                    self.save_config_and_reload("Settings saved.", "Настройки сохранены.");
                }
                TrayAction::ConvertSelection => {
                    if let Some(ipc) = action.ipc_request(&self.config) {
                        let _ = self.runtime.block_on(request(&self.socket_path, &ipc));
                    }
                }
                TrayAction::OpenSettings => self.gui_mode = GuiMode::Settings,
                TrayAction::OpenAbout => self.gui_mode = GuiMode::About,
                TrayAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            }
        }
        self.sync_tray_checks();
    }

    /// Тумблер «Автопереключение» из tray/About (гонка конфига C2): демон —
    /// источник истины и единственный писец config.toml, поэтому при живом
    /// демоне переключение уходит ТОЛЬКО через IPC SetAutoSwitch — файл
    /// локально не пишется. Локальный merge-save — только при неудачном IPC
    /// (демон недоступен), чтобы намерение не потерялось.
    fn tray_toggle_auto_switch(&mut self) {
        let enabled = !self.config.general.auto_switch;
        let response = self.runtime.block_on(request(
            &self.socket_path,
            &ClientRequest::SetAutoSwitch { enabled },
        ));
        match response {
            // Демон применил флаг и сам сохранит config.toml: обновляем
            // зеркало и снимок, локальной записи нет.
            Ok(DaemonResponse::Ack { .. }) => {
                self.config.general.auto_switch = enabled;
                self.config_snapshot.general.auto_switch = enabled;
            }
            other => {
                // IPC не удался: сохраняем намерение поверх свежепрочитанного
                // файла; если демон жив, но ответил ошибкой — просим его
                // перечитать файл, иначе показываем ошибку записи.
                self.config.general.auto_switch = enabled;
                match self.save_config_merged() {
                    Ok(()) => {
                        let _ = self.runtime.block_on(request(
                            &self.socket_path,
                            &ClientRequest::ReloadConfig,
                        ));
                        if let Ok(DaemonResponse::Error { message }) = other {
                            self.message = message;
                            self.message_type = MessageType::Error;
                        }
                    }
                    Err(error) => {
                        let lang = self.config.gui.language;
                        self.message = loc_owned(
                            lang,
                            format!("Failed to save auto-switch state: {error:#}"),
                            format!("Не удалось сохранить состояние автопереключения: {error:#}"),
                        );
                        self.message_type = MessageType::Error;
                    }
                }
            }
        }
    }

    /// T3.4: галочки tray-меню отражают актуальное состояние конфига.
    fn sync_tray_checks(&self) {
        let Some(handles) = &self.tray_menu else {
            return;
        };
        handles.auto.set_checked(self.config.general.auto_switch);
        handles.sounds.set_checked(self.config.sounds.enabled);
        handles
            .notifications
            .set_checked(self.config.notifications.enabled);
    }
}

/// Карточка с заголовком и подзаголовком
fn card(
    ui: &mut egui::Ui,
    palette: Palette,
    title: &str,
    subtitle: &str,
    add: impl FnOnce(&mut egui::Ui),
) {
    egui::Frame::group(ui.style())
        .fill(palette.card)
        .stroke(Stroke::new(1.0_f32, palette.border))
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            if !title.is_empty() {
                ui.label(RichText::new(title).size(18.0).strong().color(palette.ink));
            }
            if !subtitle.is_empty() {
                ui.label(RichText::new(subtitle).size(13.0).color(palette.muted));
                ui.add_space(8.0);
            }
            add(ui);
        });
}

/// Переключатель языка
/// Инициализация tray icon с меню быстрых тумблеров (T3.4). Возвращает
/// иконку и хендлы чекбоксов для синхронизации состояния (`sync_tray_checks`).
fn init_tray(language: UiLanguage, config: &AppConfig) -> Result<(TrayIcon, TrayHandles)> {
    let icon = Icon::from_rgba(build_icon_rgba(), 16, 16).context("failed to build tray icon")?;
    let menu = Menu::new();
    let toggle_auto = CheckMenuItem::with_id(
        tray::TRAY_ID_TOGGLE_AUTO,
        loc(language, "Auto switch", "Автопереключение"),
        config.general.auto_switch,
        true,
        None,
    );
    let toggle_sounds = CheckMenuItem::with_id(
        tray::TRAY_ID_TOGGLE_SOUNDS,
        loc(language, "Switch sound", "Звук замены"),
        config.sounds.enabled,
        true,
        None,
    );
    let toggle_notifications = CheckMenuItem::with_id(
        tray::TRAY_ID_TOGGLE_NOTIFICATIONS,
        loc(language, "Switch notification", "Уведомление о замене"),
        config.notifications.enabled,
        true,
        None,
    );
    let convert_sel = MenuItem::with_id(
        tray::TRAY_ID_CONVERT,
        loc(language, "Convert Selection", "Исправить выделение"),
        true,
        None,
    );
    let settings = MenuItem::with_id(
        tray::TRAY_ID_SETTINGS,
        loc(language, "Settings", "Настройки"),
        true,
        None,
    );
    let about = MenuItem::with_id(
        tray::TRAY_ID_ABOUT,
        loc(language, "About", "О программе"),
        true,
        None,
    );
    let quit = MenuItem::with_id(
        tray::TRAY_ID_QUIT,
        loc(language, "Quit", "Выход"),
        true,
        None,
    );
    menu.append(&toggle_auto)?;
    menu.append(&toggle_sounds)?;
    menu.append(&toggle_notifications)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&convert_sel)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&settings)?;
    menu.append(&about)?;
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
            auto: toggle_auto,
            sounds: toggle_sounds,
            notifications: toggle_notifications,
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

/// Поиск скрипта установки
fn find_install_script() -> Option<PathBuf> {
    if let Some(root) = current_bundle_root() {
        for portable_script in [
            root.join("scripts/install-udev-polkit.sh"),
            root.join("systemd/install-udev.sh"),
        ] {
            if portable_script.exists() {
                return Some(portable_script);
            }
        }
    }

    let cwd_script = PathBuf::from("scripts/install-udev-polkit.sh");
    if cwd_script.exists() {
        return Some(cwd_script);
    }

    [
        PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh"),
        PathBuf::from("/usr/share/myswitcher/install-udev.sh"),
    ]
    .into_iter()
    .find(|packaged_script| packaged_script.exists())
}

/// Вспомогательные функции
fn systemctl_user(args: &[&str]) -> Result<(String, String)> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .with_context(|| format!("failed to run systemctl --user {}", args.join(" ")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

    if output.status.success() {
        Ok((stdout, stderr))
    } else {
        bail!(
            "systemctl --user {} failed: {} {}",
            args.join(" "),
            stdout,
            stderr
        )
    }
}

fn systemctl_user_ignore_missing(args: &[&str]) -> Result<()> {
    match systemctl_user(args) {
        Ok(_) => Ok(()),
        Err(error) => {
            if is_missing_unit_error(&error.to_string()) {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

fn is_missing_unit_error(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    normalized.contains("could not be found")
        || normalized.contains("unit not found")
        || normalized.contains("not loaded")
        || normalized.contains("no such file")
        || normalized.contains("not-found")
}

fn stop_and_disable_service() -> Result<()> {
    let mut failures = Vec::new();

    if let Err(error) = systemctl_user_ignore_missing(&["disable", "--now", SERVICE_NAME]) {
        failures.push(error.to_string());
    }

    if let Err(error) = systemctl_user_ignore_missing(&["stop", SERVICE_NAME]) {
        failures.push(error.to_string());
    }

    if let Err(error) = systemctl_user_ignore_missing(&["disable", SERVICE_NAME]) {
        failures.push(error.to_string());
    }

    if failures.is_empty() {
        Ok(())
    } else {
        bail!("{}", failures.join(" | "))
    }
}

fn remove_local_traces(paths: &AppPaths, socket_path: &Path) -> Result<()> {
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

    for file in remove_file_targets {
        remove_file_if_exists(file)?;
    }

    if let Some(home) = home_dir() {
        for unit_path in [
            home.join(".config/systemd/user").join(SERVICE_NAME),
            home.join(".config/systemd/user/default.target.wants")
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

    let _ = systemctl_user_ignore_missing(&["daemon-reload"]);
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
    let local = home_dir()?.join(".config/systemd/user").join(SERVICE_NAME);
    if local.exists() {
        return Some(local);
    }

    let system = PathBuf::from("/usr/lib/systemd/user").join(SERVICE_NAME);
    system.exists().then_some(system)
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

fn detect_daemon_executable() -> Result<PathBuf> {
    let gui_executable = env::current_exe().context("failed to resolve current GUI executable")?;
    if let Some(parent) = gui_executable.parent() {
        let sibling = parent.join("myswitcherd");
        if sibling.exists() {
            return Ok(sibling);
        }
    }

    if let Some(root) = current_bundle_root() {
        if let Some(candidate) = first_existing_daemon_candidate(&root) {
            return Ok(candidate);
        }

        // Source checkout fallback: if daemon binary is missing but Cargo.toml exists,
        // try building myswitcherd once so one-click setup can recover automatically.
        // Release profile: the daemon runs long-lived on the user session, and the
        // GUI itself is a release binary — a debug daemon would be a version mismatch.
        if root.join("Cargo.toml").exists() {
            let build_status = Command::new("cargo")
                .current_dir(&root)
                .args(["build", "--release", "-p", "myswitcher-daemon"])
                .status()
                .context("failed to invoke cargo build for myswitcher-daemon")?;

            if build_status.success() {
                if let Some(candidate) = first_existing_daemon_candidate(&root) {
                    return Ok(candidate);
                }
            }
        }
    }

    let packaged = PathBuf::from("/usr/bin/myswitcherd");
    if packaged.exists() {
        return Ok(packaged);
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

fn build_user_service(daemon_path: &Path, portable_root: Option<&Path>) -> String {
    let mut unit = vec![
        "[Unit]".to_string(),
        "Description=MySwitcher keyboard layout daemon".to_string(),
        "After=graphical-session.target".to_string(),
        "PartOf=graphical-session.target".to_string(),
        String::new(),
        "[Service]".to_string(),
        "Type=simple".to_string(),
        format!(
            "ExecStart={} --mode configured",
            systemd_quote(&daemon_path.to_string_lossy())
        ),
        "Restart=on-failure".to_string(),
        "RestartSec=2".to_string(),
        format!("Environment={}", systemd_quote("RUST_LOG=info")),
    ];

    if let Some(root) = portable_root {
        let root_str = root.to_string_lossy();
        unit.push(format!("WorkingDirectory={root_str}"));
        unit.push(format!(
            "Environment={}",
            systemd_quote(&format!("MYSWITCHER_PORTABLE_ROOT={root_str}"))
        ));
    }

    unit.extend([
        String::new(),
        "[Install]".to_string(),
        "WantedBy=default.target".to_string(),
    ]);

    format!("{}\n", unit.join("\n"))
}

fn systemd_quote(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn current_bundle_root() -> Option<PathBuf> {
    if let Some(root) = env::var_os("MYSWITCHER_PORTABLE_ROOT").map(PathBuf::from) {
        return Some(root);
    }

    let exe = env::current_exe().ok()?;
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

fn support_level_label(language: UiLanguage, level: SupportLevel) -> &'static str {
    match (language, level) {
        (UiLanguage::English, SupportLevel::Full) => "full",
        (UiLanguage::English, SupportLevel::Partial) => "partial",
        (UiLanguage::English, SupportLevel::ManualOnly) => "manual only",
        (UiLanguage::English, SupportLevel::Unsupported) => "unsupported",
        (UiLanguage::Russian, SupportLevel::Full) => "полная",
        (UiLanguage::Russian, SupportLevel::Partial) => "частичная",
        (UiLanguage::Russian, SupportLevel::ManualOnly) => "только вручную",
        (UiLanguage::Russian, SupportLevel::Unsupported) => "не поддерживается",
    }
}

/// Локализация
fn loc<'a>(language: UiLanguage, en: &'a str, ru: &'a str) -> &'a str {
    match language {
        UiLanguage::English => en,
        UiLanguage::Russian => ru,
    }
}

fn loc_owned(language: UiLanguage, en: String, ru: String) -> String {
    match language {
        UiLanguage::English => en,
        UiLanguage::Russian => ru,
    }
}

fn bool_word(language: UiLanguage, value: bool) -> &'static str {
    match (language, value) {
        (UiLanguage::English, true) => "yes",
        (UiLanguage::English, false) => "no",
        (UiLanguage::Russian, true) => "да",
        (UiLanguage::Russian, false) => "нет",
    }
}

#[cfg(test)]
mod tests {
    use super::{build_user_service, normalize_full_access_backend, systemd_quote};
    use myswitcher_config::{AppConfig, BackendMode};
    use std::path::Path;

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
    }

    #[test]
    fn normalize_full_access_backend_is_idempotent() {
        let mut config = AppConfig::default();
        let changed = normalize_full_access_backend(&mut config);
        assert!(!changed);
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

    /// Stale-guard (сеанс 2026-11-14): starttime парсится из /proc/stat
    /// даже при comm с пробелами/скобками; btime — из строки /proc/stat;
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

    /// W2 (audit): кеш локальной диагностики платформы. Свежий снимок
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
}
