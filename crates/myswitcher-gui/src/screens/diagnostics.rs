//! Diagnostics screen for the redesigned GUI: daemon status, errors and
//! statistics, the `myswitcher doctor` CLI output, the daemon log tail,
//! Full Access setup status, the dangerous zone (disable / remove traces)
//! and a button to re-run the first-run onboarding wizard.
//!
//! The app shell wraps the central content in a vertical `ScrollArea`;
//! this screen only creates inner scroll areas for the bounded log,
//! doctor-output and report boxes.
//!
use std::{
    env,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::Duration,
};

use eframe::egui::{self, RichText};
use myswitcher_config::{BackendMode, CaptureMode, UiLanguage};
use myswitcher_platform::proc_command::{run_with_deadline, ProcError};
use myswitcher_platform::{SessionType, SupportLevel};

use crate::app::{MessageType, MySwitcherGui};
use crate::design::{self, IconKind};
use crate::localize::{bi, bool_word, tr};
use crate::theme::Palette;

/// Hard cap for the daemon log tail shown in the UI (bytes).
const LOG_TAIL_MAX_BYTES: usize = 64 * 1024;

/// Per-call deadline for the `myswitcher doctor` CLI run. The CLI is a
/// short-lived client; anything longer means it is wedged on IPC and must
/// be killed instead of freezing the UI thread.
const DOCTOR_TIMEOUT: Duration = Duration::from_secs(5);

/// Deadline for one external clipboard tool (wl-copy/xclip). The tools fork
/// a background server; `run_with_deadline` detaches its drain threads after
/// a short grace period, so the forked server is not a problem here.
const CLIPBOARD_TIMEOUT: Duration = Duration::from_millis(1500);

/// egui temp-storage keys (per-session, not persisted to disk).
const DOCTOR_OUTPUT_KEY: &str = "gui_diag_doctor_output";
const LOG_TAIL_KEY: &str = "gui_diag_log_tail";
const REPORT_KEY: &str = "gui_diag_report";
const CONFIRM_DISABLE_KEY: &str = "gui_diag_confirm_disable_open";

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested without a display)
// ---------------------------------------------------------------------------

/// Returns the last `max_bytes` bytes of `content`, snapped forward to a
/// UTF-8 char boundary so the result is always valid text.
fn tail_text(content: &str, max_bytes: usize) -> String {
    if content.len() <= max_bytes {
        return content.to_string();
    }
    let mut start = content.len() - max_bytes;
    while start < content.len() && !content.is_char_boundary(start) {
        start += 1;
    }
    content[start..].to_string()
}

/// Reads at most `max_bytes` from the end of `path` as lossy UTF-8 text.
fn read_log_tail(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(max_bytes as u64);
    file.seek(SeekFrom::Start(start))?;
    let take = (len - start).min(max_bytes as u64);
    let mut bytes = Vec::new();
    file.take(take).read_to_end(&mut bytes)?;
    Ok(tail_text(&String::from_utf8_lossy(&bytes), max_bytes))
}

/// snake_case name for a config backend mode (matches the strings the daemon
/// reports in `DaemonStatus.mode`), used when the daemon is offline.
fn backend_mode_name(mode: BackendMode) -> &'static str {
    match mode {
        BackendMode::StdinDemo => "stdin_demo",
        BackendMode::Evdev => "evdev",
        BackendMode::X11 => "x11",
        BackendMode::X11Capture => "x11_capture",
        BackendMode::Wayland => "wayland",
    }
}

/// snake_case name for a config capture mode (matches the strings the daemon
/// reports in `DaemonStatus.capture_mode`), used when the daemon is offline.
fn capture_mode_name(mode: CaptureMode) -> &'static str {
    match mode {
        CaptureMode::Passive => "passive",
        CaptureMode::Grab => "grab",
    }
}

/// Localized support level of the active backend.
fn support_level_label(level: SupportLevel, lang: UiLanguage) -> &'static str {
    match (level, lang) {
        (SupportLevel::Full, _) => "Full",
        (SupportLevel::Partial, UiLanguage::Russian) => "Частичная",
        (SupportLevel::Partial, _) => "Partial",
        (SupportLevel::ManualOnly, UiLanguage::Russian) => "Только вручную",
        (SupportLevel::ManualOnly, _) => "Manual only",
        (SupportLevel::Unsupported, UiLanguage::Russian) => "Не поддерживается",
        (SupportLevel::Unsupported, _) => "Unsupported",
    }
}

/// Localized session type (display server family).
fn session_type_label(session: SessionType, lang: UiLanguage) -> &'static str {
    match (session, lang) {
        (SessionType::Wayland, _) => "Wayland",
        (SessionType::X11, _) => "X11",
        (SessionType::Headless, UiLanguage::Russian) => "Без дисплея",
        (SessionType::Headless, _) => "Headless",
    }
}

/// Compact uptime: seconds → "45s" / "12m 05s" / "2h 07m" / "3d 4h".
fn format_uptime(seconds: u64) -> String {
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Candidate locations of the `myswitcher` CLI: next to the GUI executable,
/// in the bundle prefix, then the standard install prefixes. Duplicates are
/// removed so the first hit wins deterministically.
fn cli_binary_candidates(gui_exe: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(exe) = gui_exe {
        if let Some(bin_dir) = exe.parent() {
            let sibling = bin_dir.join("myswitcher");
            if !candidates.contains(&sibling) {
                candidates.push(sibling);
            }
            if let Some(prefix) = bin_dir.parent() {
                let prefix_bin = prefix.join("bin").join("myswitcher");
                if !candidates.contains(&prefix_bin) {
                    candidates.push(prefix_bin);
                }
            }
        }
    }
    for system_path in ["/usr/local/bin/myswitcher", "/usr/bin/myswitcher"] {
        let candidate = PathBuf::from(system_path);
        if !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    candidates
}

/// First existing `myswitcher` CLI binary from [`cli_binary_candidates`].
fn find_cli_binary(gui_exe: Option<&Path>) -> Option<PathBuf> {
    cli_binary_candidates(gui_exe)
        .into_iter()
        .find(|candidate| candidate.exists())
}

/// Snapshot of everything the diagnostics report needs, so
/// [`build_diagnostics_report`] stays a pure, testable function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticsReportData {
    daemon_running: bool,
    mode: String,
    backend_name: String,
    capture_mode: String,
    auto_switch: bool,
    active_layout: String,
    portable_mode: Option<bool>,
    support_level: String,
    session_type: String,
    desktop_environment: Option<String>,
    clipboard_available: bool,
    clipboard_backend: Option<String>,
    evdev_access: bool,
    uinput_access: bool,
    socket_path: String,
    config_path: String,
    last_error: Option<String>,
    stats_error: bool,
    stats: Option<(u64, u64, u64, u64, u64)>,
    udev_rules_installed: bool,
    user_in_group: bool,
    session_in_group: bool,
    relogin_required: bool,
    service_installed: bool,
    service_enabled: bool,
    service_running: bool,
    restart_required: Vec<String>,
}

impl Default for DiagnosticsReportData {
    fn default() -> Self {
        Self {
            daemon_running: false,
            mode: "unknown".to_string(),
            backend_name: "unknown".to_string(),
            capture_mode: "passive".to_string(),
            auto_switch: false,
            active_layout: "unknown".to_string(),
            portable_mode: None,
            support_level: "Unknown".to_string(),
            session_type: "Headless".to_string(),
            desktop_environment: None,
            clipboard_available: false,
            clipboard_backend: None,
            evdev_access: false,
            uinput_access: false,
            socket_path: String::new(),
            config_path: String::new(),
            last_error: None,
            stats_error: false,
            stats: None,
            udev_rules_installed: false,
            user_in_group: false,
            session_in_group: false,
            relogin_required: false,
            service_installed: false,
            service_enabled: false,
            service_running: false,
            restart_required: Vec::new(),
        }
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

/// Builds the plain-text diagnostics report. English-only labels keep the
/// output stable for issue reports; no secrets (tokens, passwords, env) are
/// ever included — only paths, booleans, counters and the last daemon error.
fn build_diagnostics_report(data: &DiagnosticsReportData) -> String {
    let mut out = String::new();
    out.push_str("MySwitcher diagnostics\n");
    out.push_str("daemon: ");
    out.push_str(if data.daemon_running {
        "running"
    } else {
        "stopped"
    });
    out.push('\n');
    out.push_str(&format!("mode: {}\n", data.mode));
    out.push_str(&format!("backend: {}\n", data.backend_name));
    out.push_str(&format!("capture_mode: {}\n", data.capture_mode));
    out.push_str(&format!("auto_switch: {}\n", yes_no(data.auto_switch)));
    out.push_str(&format!("active_layout: {}\n", data.active_layout));
    out.push_str(&format!(
        "portable_mode: {}\n",
        data.portable_mode.map(yes_no).unwrap_or("unknown")
    ));
    out.push_str(&format!("support: {}\n", data.support_level));
    let session = match &data.desktop_environment {
        Some(de) => format!("{} ({de})", data.session_type),
        None => data.session_type.clone(),
    };
    out.push_str(&format!("session: {session}\n"));
    out.push_str(&format!(
        "clipboard: {}\n",
        if data.clipboard_available {
            match &data.clipboard_backend {
                Some(backend) => format!("available ({backend})"),
                None => "available".to_string(),
            }
        } else {
            "not available".to_string()
        }
    ));
    out.push_str(&format!("evdev_access: {}\n", yes_no(data.evdev_access)));
    out.push_str(&format!("uinput_access: {}\n", yes_no(data.uinput_access)));
    out.push_str(&format!("socket: {}\n", data.socket_path));
    out.push_str(&format!("config: {}\n", data.config_path));
    out.push_str(&format!(
        "last_error: {}\n",
        data.last_error.as_deref().unwrap_or("none")
    ));
    out.push_str(&format!("stats_poll_failed: {}\n", yes_no(data.stats_error)));
    match data.stats {
        Some((corrected, manual, selection, keystrokes, uptime)) => {
            out.push_str(&format!(
                "stats: corrections={corrected} manual={manual} selection={selection} \
                 keystrokes={keystrokes} uptime={}\n",
                format_uptime(uptime)
            ));
        }
        None => out.push_str("stats: unavailable\n"),
    }
    out.push_str(&format!(
        "udev: rules={} user_in_group={} session_in_group={} relogin={}\n",
        yes_no(data.udev_rules_installed),
        yes_no(data.user_in_group),
        yes_no(data.session_in_group),
        yes_no(data.relogin_required),
    ));
    out.push_str(&format!(
        "service: installed={} enabled={} running={}\n",
        yes_no(data.service_installed),
        yes_no(data.service_enabled),
        yes_no(data.service_running),
    ));
    out.push_str(&format!(
        "restart_required: {}\n",
        if data.restart_required.is_empty() {
            "none".to_string()
        } else {
            data.restart_required.join(", ")
        }
    ));
    out.push_str(&format!("gui_version: {}\n", env!("CARGO_PKG_VERSION")));
    out
}

/// Collects the report data from live app state (daemon status first, config
/// fallbacks when the daemon is offline).
fn report_data(app: &MySwitcherGui) -> DiagnosticsReportData {
    let status = app.daemon_status.as_ref();
    let platform = &app.local_platform;
    DiagnosticsReportData {
        daemon_running: app.daemon_status.is_some(),
        mode: status
            .map(|item| item.mode.clone())
            .unwrap_or_else(|| backend_mode_name(app.config.backend.mode).to_string()),
        backend_name: status
            .map(|item| item.backend_name.clone())
            .unwrap_or_else(|| platform.backend.backend_name.clone()),
        capture_mode: status
            .map(|item| item.capture_mode.clone())
            .unwrap_or_else(|| capture_mode_name(app.config.backend.capture_mode).to_string()),
        auto_switch: status
            .map(|item| item.auto_switch)
            .unwrap_or(app.config.general.auto_switch),
        active_layout: status
            .map(|item| item.active_layout.as_code())
            .unwrap_or_else(|| "unknown".to_string()),
        portable_mode: status.map(|item| item.portable_mode),
        support_level: support_level_label(platform.backend.support_level, UiLanguage::English)
            .to_string(),
        session_type: session_type_label(platform.session_type, UiLanguage::English).to_string(),
        desktop_environment: platform.desktop_environment.clone(),
        clipboard_available: platform.clipboard.available,
        clipboard_backend: platform.clipboard.backend.clone(),
        evdev_access: platform.evdev_access,
        uinput_access: platform.uinput_access,
        socket_path: app.socket_path.display().to_string(),
        config_path: app.config_path.display().to_string(),
        last_error: status.and_then(|item| item.last_error.clone()),
        stats_error: app.stats_poll_failed,
        stats: app
            .stats_snapshot
            .as_ref()
            .map(|stats| (stats.corrected_words, stats.manual_conversions, stats.selected_text_conversions, stats.total_keystrokes, stats.uptime_seconds)),
        udev_rules_installed: app.udev_status.rules_installed,
        user_in_group: app.udev_status.user_in_group,
        session_in_group: app.udev_status.session_in_group,
        relogin_required: app.udev_status.relogin_required,
        service_installed: app.service_status.installed,
        service_enabled: app.service_status.enabled,
        service_running: app.service_status.running,
        restart_required: app.restart_required.clone(),
    }
}

/// Best-effort clipboard copy through the session tools (Wayland first, X11
/// second). `Ok` means the tool accepted the payload and piped stdin; a
/// `Spawn` error means the tool is not installed. Returns the tool used.
fn copy_with_tools(report: &str) -> Option<&'static str> {
    const TOOLS: [&[&str]; 2] = [
        &["wl-copy"],
        &["xclip", "-selection", "clipboard"],
    ];
    for tool in TOOLS {
        if run_with_deadline(tool, Some(report), CLIPBOARD_TIMEOUT).is_ok() {
            return Some(tool[0]);
        }
    }
    None
}

/// Runs `myswitcher doctor` with a hard deadline and returns the combined,
/// bounded output text for the UI box.
fn run_doctor_output(binary: &Path) -> String {
    let bin = binary.to_string_lossy().into_owned();
    let argv: Vec<&str> = vec![bin.as_str(), "doctor"];
    match run_with_deadline(&argv, None, DOCTOR_TIMEOUT) {
        Ok(output) => {
            let mut text = String::new();
            if !output.stdout.is_empty() {
                text.push_str(output.stdout.trim_end());
            }
            if !output.stderr.is_empty() {
                if !text.is_empty() {
                    text.push_str("\n--- stderr ---\n");
                }
                text.push_str(output.stderr.trim_end());
            }
            if text.is_empty() {
                text.push_str("(no output)");
            }
            if let Some(code) = output.exit {
                text.push_str(&format!("\nexit code: {code}"));
            }
            if output.truncated {
                text.push_str("\n(output truncated)");
            }
            text
        }
        Err(ProcError::Timeout { deadline }) => {
            format!("`myswitcher doctor` did not finish within {deadline:?} and was stopped.")
        }
        Err(ProcError::Spawn(error)) => format!("failed to launch {bin}: {error}"),
    }
}

// ---------------------------------------------------------------------------
// Screen
// ---------------------------------------------------------------------------

/// Diagnostics screen entry point (called by the app shell).
pub(crate) fn show(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    let ctx = ui.ctx().clone();

    ui.add(
        egui::Label::new(
            RichText::new(bi(lang, "Diagnostics", "Диагностика"))
                .size(24.0)
                .strong()
                .color(palette.ink),
        ),
    );
    let _ = design::hint_text(
        ui,
        palette,
        bi(
            lang,
            "Daemon status, statistics, logs and full-access setup.",
            "Статус демона, статистика, журналы и настройка доступа к устройствам.",
        ),
    );
    ui.add_space(design::SPACING_MD);

    status_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    errors_stats_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    doctor_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    logs_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    full_access_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    danger_zone_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    onboarding_card(app, ui, palette, lang);

    // In-screen confirmation modal for the Disable action (owned ctx clone,
    // so app stays freely mutable around it).
    render_disable_confirmation(app, &ctx, palette, lang);
}

/// Aligned key-value row inside a two-column grid.
fn kv_row(ui: &mut egui::Ui, palette: Palette, label: &str, value: &str) {
    ui.label(RichText::new(label).size(13.0).color(palette.muted));
    ui.label(RichText::new(value).size(13.0).strong().color(palette.ink));
    ui.end_row();
}

/// Full-width path row: muted label above a wrapping, selectable monospace
/// value. Long socket/config/log paths must not sit in an egui `Grid` cell:
/// grids measure cells unbounded, so an unwrapped path expands the card and
/// the enclosing scroll area past the window edge.
fn path_row(ui: &mut egui::Ui, palette: Palette, label: &str, value: &str) {
    ui.label(RichText::new(label).size(13.0).color(palette.muted));
    ui.add(
        egui::Label::new(
            RichText::new(value)
                .size(12.0)
                .monospace()
                .color(palette.ink),
        )
        .wrap()
        .selectable(true),
    );
    ui.add_space(design::SPACING_XS);
}

/// Muted explanatory text that wraps to the available column width.
pub(crate) fn wrapped_hint(ui: &mut egui::Ui, palette: Palette, text: &str) -> egui::Response {
    ui.add(egui::Label::new(RichText::new(text).size(12.0).color(palette.muted)).wrap())
}

/// Status row with a painter-drawn check/warning icon (no emoji). Label and
/// value stay inline when they fit; on narrow columns they stack and wrap
/// instead of widening the card past the window edge.
pub(crate) fn status_row(
    ui: &mut egui::Ui,
    palette: Palette,
    ok: bool,
    label: &str,
    value: &str,
) {
    let font = egui::FontId::proportional(13.0);
    let label_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), palette.muted)
        .size()
        .x;
    let value_width = ui
        .painter()
        .layout_no_wrap(value.to_owned(), font, palette.ink)
        .size()
        .x;
    let gap = ui.spacing().item_spacing.x;
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
        let icon = if ok {
            IconKind::Check
        } else {
            IconKind::Warning
        };
        let color = if ok { palette.green } else { palette.orange };
        design::paint_icon(ui, icon, rect.center(), 14.0, color);
        if label_width + gap + value_width <= ui.available_width() {
            ui.add(egui::Label::new(
                RichText::new(label).size(13.0).color(palette.muted),
            ));
            ui.add(egui::Label::new(
                RichText::new(value).size(13.0).color(palette.ink),
            ));
        } else {
            ui.vertical(|ui| {
                ui.set_max_width(ui.available_width());
                ui.add(
                    egui::Label::new(RichText::new(label).size(13.0).color(palette.muted)).wrap(),
                );
                ui.add(egui::Label::new(RichText::new(value).size(13.0).color(palette.ink)).wrap());
            });
        }
    });
}

/// Read-only monospace text box (selectable label) with its own bounded
/// scroll area. egui 0.31 has no `TextEdit::read_only`; a selectable label
/// gives the same copy-friendly result without an edit cursor.
fn monospace_box(ui: &mut egui::Ui, palette: Palette, id_salt: &str, text: &str) {
    egui::ScrollArea::vertical()
        .max_height(220.0)
        .id_salt(id_salt)
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(text)
                        .size(12.0)
                        .monospace()
                        .color(palette.ink),
                )
                .selectable(true),
            );
        });
}

/// Card 1: daemon status, backend, layouts, paths.
fn status_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(ui, palette, Some(bi(lang, "Status", "Статус")), |ui| {
        let running = app.daemon_status.is_some();
        ui.horizontal(|ui| {
            let _ = design::status_pill(
                ui,
                palette,
                if running {
                    tr(lang, "daemon_running")
                } else {
                    tr(lang, "daemon_stopped")
                },
                if running { palette.green } else { palette.red },
            );
            if !running {
                let _ = design::hint_text(
                    ui,
                    palette,
                    bi(
                        lang,
                        "Daemon is offline — values below fall back to the local config.",
                        "Демон не запущен — значения ниже берутся из локального конфига.",
                    ),
                );
            }
        });
        ui.add_space(design::SPACING_SM);

        let status = app.daemon_status.clone();
        let mode = status
            .as_ref()
            .map(|item| item.mode.clone())
            .unwrap_or_else(|| backend_mode_name(app.config.backend.mode).to_string());
        let backend_name = status
            .as_ref()
            .map(|item| item.backend_name.clone())
            .unwrap_or_else(|| app.local_platform.backend.backend_name.clone());
        let capture_mode = status
            .as_ref()
            .map(|item| item.capture_mode.clone())
            .unwrap_or_else(|| capture_mode_name(app.config.backend.capture_mode).to_string());
        let auto_switch = status
            .as_ref()
            .map(|item| item.auto_switch)
            .unwrap_or(app.config.general.auto_switch);
        let active_layout = status
            .as_ref()
            .map(|item| item.active_layout.as_code())
            .unwrap_or_else(|| "unknown".to_string());
        let support = support_level_label(app.local_platform.backend.support_level, lang);
        let session = session_type_label(app.local_platform.session_type, lang);
        let desktop = app
            .local_platform
            .desktop_environment
            .clone()
            .unwrap_or_else(|| "-".to_string());

        egui::Grid::new("gui_diag_status_grid")
            .num_columns(2)
            .spacing([design::SPACING_LG, design::SPACING_XS])
            .show(ui, |ui| {
                kv_row(ui, palette, tr(lang, "backend"), &format!("{mode} ({backend_name})"));
                kv_row(
                    ui,
                    palette,
                    bi(lang, "Active layout", "Активная раскладка"),
                    &active_layout,
                );
                kv_row(
                    ui,
                    palette,
                    bi(lang, "Auto-switch", "Автопереключение"),
                    bool_word(lang, auto_switch),
                );
                kv_row(
                    ui,
                    palette,
                    bi(lang, "Capture mode", "Режим захвата"),
                    &capture_mode,
                );
                kv_row(ui, palette, tr(lang, "support"), support);
                kv_row(
                    ui,
                    palette,
                    tr(lang, "session"),
                    &format!("{session} ({desktop})"),
                );
                if let Some(status) = &status {
                    kv_row(
                        ui,
                        palette,
                        tr(lang, "portable_mode"),
                        bool_word(lang, status.portable_mode),
                    );
                }
            });
        ui.add_space(design::SPACING_SM);
        path_row(
            ui,
            palette,
            bi(lang, "Socket", "Сокет"),
            &app.socket_path.display().to_string(),
        );
        path_row(
            ui,
            palette,
            bi(lang, "Config", "Конфигурация"),
            &app.config_path.display().to_string(),
        );
    });
}

/// Card 2: last daemon error, stats-poll failure, statistics values and the
/// refresh / restart / copy-diagnostics actions.
fn errors_stats_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    let ctx = ui.ctx().clone();
    design::card(
        ui,
        palette,
        Some(bi(lang, "Errors and statistics", "Ошибки и статистика")),
        |ui| {
            match app.daemon_status.as_ref().and_then(|s| s.last_error.clone()) {
                Some(error) => {
                    ui.label(
                        RichText::new(bi(lang, "Last daemon error:", "Последняя ошибка демона:"))
                            .size(13.0)
                            .color(palette.ink),
                    );
                    ui.label(RichText::new(error).size(12.0).color(palette.red));
                }
                None => {
                    let _ = design::hint_text(
                        ui,
                        palette,
                        bi(lang, "No daemon errors reported.", "Демон ошибок не сообщает."),
                    );
                }
            }
            if app.stats_poll_failed {
                ui.add_space(design::SPACING_XS);
                let _ = design::status_pill(
                    ui,
                    palette,
                    bi(lang, "Statistics poll failed", "Опрос статистики не удался"),
                    palette.orange,
                );
                if !app.message.is_empty() {
                    ui.label(RichText::new(&app.message).size(12.0).color(palette.orange));
                }
            }
            ui.add_space(design::SPACING_SM);

            if let Some(stats) = app.stats_snapshot.as_ref() {
                let uptime = format_uptime(stats.uptime_seconds);
                egui::Grid::new("gui_diag_stats_grid")
                    .num_columns(2)
                    .spacing([design::SPACING_LG, design::SPACING_XS])
                    .show(ui, |ui| {
                        kv_row(
                            ui,
                            palette,
                            bi(lang, "Corrections", "Исправлений"),
                            &stats.corrected_words.to_string(),
                        );
                        kv_row(
                            ui,
                            palette,
                            bi(lang, "Manual conversions", "Ручные конвертации"),
                            &stats.manual_conversions.to_string(),
                        );
                        kv_row(
                            ui,
                            palette,
                            bi(lang, "Selected-text conversions", "Конвертации выделенного"),
                            &stats.selected_text_conversions.to_string(),
                        );
                        kv_row(
                            ui,
                            palette,
                            bi(lang, "Keystrokes processed", "Обработано нажатий"),
                            &stats.total_keystrokes.to_string(),
                        );
                        kv_row(
                            ui,
                            palette,
                            bi(lang, "Backend failures", "Ошибки бэкенда"),
                            &stats.backend_failures.to_string(),
                        );
                        kv_row(
                            ui,
                            palette,
                            bi(lang, "Uptime", "Время работы"),
                            &uptime,
                        );
                    });
            } else {
                let _ = design::hint_text(
                    ui,
                    palette,
                    bi(
                        lang,
                        "Statistics are unavailable while the daemon is offline.",
                        "Статистика недоступна, пока демон не запущен.",
                    ),
                );
            }

            ui.add_space(design::SPACING_MD);
            ui.horizontal_wrapped(|ui| {
                if design::secondary_button(
                    ui,
                    palette,
                    bi(lang, "Refresh status", "Обновить статус"),
                )
                .clicked()
                {
                    let _ = app.refresh_status();
                }
                if design::secondary_button(
                    ui,
                    palette,
                    bi(lang, "Refresh stats", "Обновить статистику"),
                )
                .clicked()
                {
                    let _ = app.refresh_stats();
                }
                if design::secondary_button(
                    ui,
                    palette,
                    bi(lang, "Restart daemon", "Перезапустить демона"),
                )
                .clicked()
                {
                    app.restart_daemon();
                }
                if design::primary_button(
                    ui,
                    palette,
                    bi(lang, "Copy diagnostics", "Скопировать диагностику"),
                )
                .clicked()
                {
                    let report = build_diagnostics_report(&report_data(app));
                    ctx.data_mut(|data| data.insert_temp(egui::Id::new(REPORT_KEY), Some(report.clone())));
                    let tool = copy_with_tools(&report);
                    // egui's own clipboard (arboard via the windowing
                    // integration) as an additional fallback channel.
                    ctx.copy_text(report);
                    match tool {
                        Some(tool_name) => {
                            app.message = bi(
                                lang,
                                "Diagnostics copied to clipboard ({tool}).",
                                "Диагностика скопирована в буфер обмена ({tool}).",
                            )
                            .replace("{tool}", tool_name);
                            app.message_type = MessageType::Success;
                        }
                        None => {
                            app.message = bi(
                                lang,
                                "Clipboard tools (wl-copy/xclip) not found — copied through the \
                                 GUI clipboard; the report is also shown below.",
                                "Инструменты буфера (wl-copy/xclip) не найдены — скопировано \
                                 через буфер GUI; отчёт также показан ниже.",
                            )
                            .to_string();
                            app.message_type = MessageType::Info;
                        }
                    }
                }
            });

            // Read-only report box so the text is copyable even without any
            // system clipboard tool.
            let report = ctx
                .data(|data| data.get_temp::<Option<String>>(egui::Id::new(REPORT_KEY)))
                .flatten();
            if let Some(report) = report {
                ui.add_space(design::SPACING_SM);
                egui::CollapsingHeader::new(
                    RichText::new(bi(lang, "Diagnostics report", "Отчёт диагностики"))
                        .size(13.0)
                        .color(palette.muted),
                )
                .default_open(false)
                .show(ui, |ui| {
                    monospace_box(ui, palette, "gui_diag_report_box", &report);
                });
            }
        },
    );
}

/// Card 3: `myswitcher doctor` CLI run with a bounded timeout.
fn doctor_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    let ctx = ui.ctx().clone();
    design::card(
        ui,
        palette,
        Some(bi(lang, "Doctor", "Диагностика doctor")),
        |ui| {
            let _ = design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Runs the installed `myswitcher doctor` CLI (5 s timeout) and shows its \
                     output. It reports local platform capabilities and setup hints.",
                    "Запускает установленный CLI `myswitcher doctor` (таймаут 5 с) и \
                     показывает вывод. Он проверяет возможности платформы и даёт подсказки.",
                ),
            );
            ui.add_space(design::SPACING_SM);
            if design::primary_button(ui, palette, bi(lang, "Run doctor", "Запустить doctor"))
                .clicked()
            {
                match find_cli_binary(env::current_exe().ok().as_deref()) {
                    Some(binary) => {
                        let output = run_doctor_output(&binary);
                        ctx.data_mut(|data| {
                            data.insert_temp(egui::Id::new(DOCTOR_OUTPUT_KEY), Some(output))
                        });
                        app.message = bi(
                            lang,
                            "Doctor finished — output shown below.",
                            "Doctor завершён — вывод ниже.",
                        )
                        .to_string();
                        app.message_type = MessageType::Info;
                    }
                    None => {
                        app.message = bi(
                            lang,
                            "myswitcher CLI not found. Install MySwitcher via ./install.sh or \
                             run the GUI from the build tree.",
                            "CLI myswitcher не найден. Установите MySwitcher через \
                             ./install.sh или запускайте GUI из дерева сборки.",
                        )
                        .to_string();
                        app.message_type = MessageType::Error;
                    }
                }
            }

            let doctor_output = ctx
                .data(|data| data.get_temp::<Option<String>>(egui::Id::new(DOCTOR_OUTPUT_KEY)))
                .flatten();
            if let Some(output) = doctor_output {
                if !output.is_empty() {
                    ui.add_space(design::SPACING_SM);
                    monospace_box(ui, palette, "gui_diag_doctor_box", &output);
                }
            }
        },
    );
}

/// Card 4: daemon log path and the bounded tail (last 64 KiB).
fn logs_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    let ctx = ui.ctx().clone();
    let log_path = app.paths.log_dir.join("myswitcherd.log");
    design::card(ui, palette, Some(bi(lang, "Logs", "Журнал")), |ui| {
        path_row(
            ui,
            palette,
            bi(lang, "Log file", "Файл журнала"),
            &log_path.display().to_string(),
        );

        // Lazy bounded read on first show; Refresh re-reads from disk.
        let cached = ctx
            .data(|data| data.get_temp::<Option<String>>(egui::Id::new(LOG_TAIL_KEY)));
        let tail = match cached {
            Some(Some(text)) => Some(text),
            _ => {
                let fresh = read_log_tail(&log_path, LOG_TAIL_MAX_BYTES).unwrap_or_else(|_| {
                    bi(
                        lang,
                        "(the log file does not exist yet — it appears once the daemon \
                         writes it)",
                        "(файл журнала пока не создан — появится, когда демон запишет его)",
                    )
                    .to_string()
                });
                ctx.data_mut(|data| {
                    data.insert_temp(egui::Id::new(LOG_TAIL_KEY), Some(fresh.clone()))
                });
                Some(fresh)
            }
        };

        ui.add_space(design::SPACING_SM);
        if design::secondary_button(ui, palette, bi(lang, "Refresh log", "Обновить журнал"))
            .clicked()
        {
            let fresh = read_log_tail(&log_path, LOG_TAIL_MAX_BYTES).unwrap_or_else(|_| {
                bi(
                    lang,
                    "(the log file does not exist yet)",
                    "(файл журнала пока не создан)",
                )
                .to_string()
            });
            ctx.data_mut(|data| data.insert_temp(egui::Id::new(LOG_TAIL_KEY), Some(fresh)));
        }
        if let Some(tail) = tail {
            if !tail.is_empty() {
                ui.add_space(design::SPACING_XS);
                let _ = design::hint_text(
                    ui,
                    palette,
                    bi(lang, "Last 64 KiB:", "Последние 64 КиБ:"),
                );
                monospace_box(ui, palette, "gui_diag_log_box", &tail);
            }
        }
    });
}

/// Card 5: Full Access Setup — udev rules, group membership, clipboard tools
/// and the privileged setup buttons (pkexec helper from app.rs).
fn full_access_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(
        ui,
        palette,
        Some(tr(lang, "full_access_setup")),
        |ui| {
            full_access_body(app, ui, palette, lang);
        },
    );
}

/// Bilingual warning shown with Full Access setup: the `myswitcher` group
/// grants raw input device access and there is no working password-field
/// guard. Mentions the existing `backend.excluded_window_classes` setting.
fn full_access_security_warning(lang: UiLanguage) -> &'static str {
    bi(
        lang,
        "Security warning: membership in the myswitcher group grants read/write access to \
         /dev/input and /dev/uinput. Run only trusted applications — any process of the same user \
         or group can read keystrokes or inject input. Password fields have no working automatic \
         guard: add your password manager's window classes/app_ids to \
         backend.excluded_window_classes in Advanced and/or disable auto-switch while entering \
         passwords.",
        "Предупреждение о безопасности: членство в группе myswitcher даёт доступ на чтение и запись \
         к /dev/input и /dev/uinput. Запускайте только доверенные приложения — любой процесс того \
         же пользователя или группы может читать нажатия клавиш или внедрять ввод. Автоматической \
         защиты полей паролей нет: добавьте классы/application_id окон менеджера паролей в \
         backend.excluded_window_classes в разделе «Дополнительно» и/или отключите \
         автопереключение при вводе паролей.",
    )
}

/// Full-access status rows, privileged setup buttons and hints, without the
/// card frame — shared by the diagnostics screen and onboarding step 3.
pub(crate) fn full_access_body(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    lang: UiLanguage,
) {
    status_row(
        ui,
        palette,
        app.udev_status.rules_installed,
        tr(lang, "udev_rules"),
        bool_word(lang, app.udev_status.rules_installed),
    );
    status_row(
        ui,
        palette,
        app.udev_status.user_in_group,
        tr(lang, "user_account_in_group"),
        bool_word(lang, app.udev_status.user_in_group),
    );
    status_row(
        ui,
        palette,
        app.udev_status.session_in_group,
        tr(lang, "current_session_in_group"),
        bool_word(lang, app.udev_status.session_in_group),
    );
    status_row(
        ui,
        palette,
        app.local_platform.evdev_access,
        tr(lang, "readable_dev_input"),
        bool_word(lang, app.local_platform.evdev_access),
    );
    status_row(
        ui,
        palette,
        app.local_platform.uinput_access,
        tr(lang, "writable_dev_uinput"),
        bool_word(lang, app.local_platform.uinput_access),
    );
    let clipboard_value = match (
        app.local_platform.clipboard.available,
        &app.local_platform.clipboard.backend,
    ) {
        (true, Some(backend)) => format!("{} ({backend})", bool_word(lang, true)),
        (true, None) => bool_word(lang, true).to_string(),
        (false, _) => bool_word(lang, false).to_string(),
    };
    status_row(
        ui,
        palette,
        app.local_platform.clipboard.available,
        tr(lang, "clipboard"),
        &clipboard_value,
    );
    if !app.local_platform.clipboard.missing_tools.is_empty() {
        let _ = wrapped_hint(
            ui,
            palette,
            &format!(
                "{}: {}",
                tr(lang, "missing_clipboard_tools"),
                app.local_platform.clipboard.missing_tools.join(", ")
            ),
        );
    }
    if app.udev_status.relogin_required {
        ui.add_space(design::SPACING_XS);
        ui.add(
            egui::Label::new(
                RichText::new(tr(lang, "group_configured_relogin"))
                    .size(12.0)
                    .color(palette.orange),
            )
            .wrap(),
        );
    }

    ui.add_space(design::SPACING_MD);
    ui.horizontal_wrapped(|ui| {
        if design::primary_button(ui, palette, tr(lang, "one_click_full_access")).clicked() {
            app.enable_full_access_path();
        }
        if design::secondary_button(ui, palette, tr(lang, "install_device_access_only"))
            .clicked()
        {
            app.install_udev_rules();
        }
        if design::secondary_button(ui, palette, tr(lang, "install_clipboard_tools"))
            .clicked()
        {
            app.install_clipboard_tools();
        }
        if design::secondary_button(ui, palette, tr(lang, "refresh_diagnostics")).clicked() {
            // Explicit user action: force the local platform probe past its
            // cache interval, then refresh udev/service.
            app.probe_local_platform(true);
            app.refresh_setup_state();
            let _ = app.refresh_status();
        }
    });
    ui.add_space(design::SPACING_SM);
    let _ = wrapped_hint(ui, palette, tr(lang, "one_click_full_access_details"));
    let _ = wrapped_hint(ui, palette, tr(lang, "admin_password_required"));
    ui.add_space(design::SPACING_XS);
    ui.add(
        egui::Label::new(
            RichText::new(full_access_security_warning(lang))
                .size(12.0)
                .color(palette.orange),
        )
        .wrap(),
    );

    if !app.udev_status.details.is_empty() {
        ui.add_space(design::SPACING_SM);
        let mut details = app.udev_status.details.clone();
        ui.add(
            egui::TextEdit::multiline(&mut details)
                .id_salt("gui_diag_udev_details")
                .desired_rows(3)
                .desired_width(ui.available_width())
                .font(egui::TextStyle::Monospace)
                .interactive(false),
        );
    }
}

/// Card 6: dangerous zone — guarded destructive actions.
fn danger_zone_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    let ctx = ui.ctx().clone();
    design::card(
        ui,
        palette,
        Some(bi(lang, "Dangerous zone", "Опасная зона")),
        |ui| {
            ui.horizontal_wrapped(|ui| {
                if design::danger_button(
                    ui,
                    palette,
                    bi(lang, "Disable MySwitcher", "Отключить MySwitcher"),
                )
                .clicked()
                {
                    ctx.data_mut(|data| {
                        data.insert_temp(egui::Id::new(CONFIRM_DISABLE_KEY), true)
                    });
                }
                if design::danger_button(
                    ui,
                    palette,
                    bi(lang, "Remove All Traces", "Удалить все следы"),
                )
                .clicked()
                {
                    // Only raises the flag through the shared state machine:
                    // the confirmation modal and the actual cleanup are owned
                    // by the app shell (`show_remove_traces_confirmation` +
                    // `clean_uninstall_traces`).
                    app.confirm_remove_traces = crate::app::remove_traces_dialog_next(
                        app.confirm_remove_traces,
                        crate::app::RemoveTracesDialogEvent::ButtonClicked,
                    )
                    .0;
                }
            });
            ui.add_space(design::SPACING_SM);
            let _ = design::hint_text(ui, palette, tr(lang, "disable_description"));
            let _ = design::hint_text(ui, palette, tr(lang, "remove_all_traces_description"));
        },
    );
}

/// In-screen confirmation modal for the Disable action. The flag lives in
/// egui temp storage so it survives navigation within the session.
fn render_disable_confirmation(
    app: &mut MySwitcherGui,
    ctx: &egui::Context,
    palette: Palette,
    lang: UiLanguage,
) {
    let open = ctx
        .data(|data| data.get_temp::<bool>(egui::Id::new(CONFIRM_DISABLE_KEY)))
        .unwrap_or(false);
    if !open {
        return;
    }

    let mut confirmed = false;
    let mut cancelled = false;
    let modal = egui::Modal::new(egui::Id::new("gui_diag_disable_modal")).show(ctx, |ui| {
        ui.set_min_width(380.0);
        ui.add(
            egui::Label::new(
                RichText::new(bi(lang, "Disable MySwitcher?", "Отключить MySwitcher?"))
                    .strong()
                    .size(16.0),
            )
            .wrap(),
        );
        ui.add_space(6.0);
        ui.add(
            egui::Label::new(bi(
                lang,
                "Auto-switch turns off and the user service is stopped. Your configuration \
                 and data are kept — you can turn MySwitcher back on from Home.",
                "Автопереключение выключится, user service будет остановлен. Конфигурация и \
                 данные сохранятся — включить MySwitcher снова можно на главной странице.",
            ))
            .wrap(),
        );
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui.button(tr(lang, "cancel")).clicked() {
                cancelled = true;
            }
            if design::danger_button(ui, palette, tr(lang, "disable_myswitcher")).clicked() {
                confirmed = true;
            }
        });
    });

    let close = confirmed || cancelled || modal.should_close();
    if close {
        ctx.data_mut(|data| data.insert_temp(egui::Id::new(CONFIRM_DISABLE_KEY), false));
    }
    if confirmed {
        app.disable_myswitcher();
    }
}

/// Small card with the "re-run onboarding" entry point.
fn onboarding_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(
        ui,
        palette,
        Some(bi(lang, "Setup wizard", "Мастер настройки")),
        |ui| {
            let _ = design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Re-run the first-run wizard: language, Full Access Setup, autostart and \
                     the final diagnostics summary.",
                    "Запустить мастер первого запуска: язык, настройку полного доступа, \
                     автозапуск и итоговую сводку диагностики.",
                ),
            );
            ui.add_space(design::SPACING_SM);
            if design::secondary_button(
                ui,
                palette,
                bi(lang, "Re-run onboarding", "Запустить мастер заново"),
            )
            .clicked()
            {
                app.gui_state.onboarding_done = false;
                crate::screens::onboarding::reset_onboarding_step(ui.ctx());
                let _ = app.save_gui_state();
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_file(tag: &str, payload: &[u8]) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = env::temp_dir().join(format!(
            "myswitcher-gui-diag-{tag}-{}-{nonce}",
            std::process::id()
        ));
        fs::write(&path, payload).expect("write temp file");
        path
    }

    #[test]
    fn tail_text_returns_whole_content_when_small() {
        assert_eq!(tail_text("hello", 64), "hello");
        assert_eq!(tail_text("", 10), "");
        assert_eq!(tail_text("hello", 5), "hello");
    }

    #[test]
    fn tail_text_cuts_at_char_boundary() {
        let content = "abcdefghпривет"; // 8 ASCII bytes + 6 Cyrillic chars of 2 bytes
        assert_eq!(content.len(), 20);
        // Byte 10 is exactly the boundary where 'р' starts.
        assert_eq!(tail_text(content, 10), "ривет");
        // Byte 11 sits inside 'р' (bytes 10..12): snapped forward to 12.
        assert_eq!(tail_text(content, 9), "ивет");
        // Byte 8 is the boundary where the Cyrillic run starts.
        assert_eq!(tail_text(content, 12), "привет");
        // "пппп" is 8 bytes; cutting to 4 keeps two full characters.
        let tail = tail_text("пппп", 4);
        assert_eq!(tail, "пп");
    }

    #[test]
    fn read_log_tail_reads_tail_only() {
        let payload = "line01\nline02\nline03\n".repeat(100);
        let path = temp_file("tail", payload.as_bytes());
        let tail = read_log_tail(&path, 20).expect("read tail");
        assert!(tail.len() <= 20);
        assert!(tail.ends_with("line03\n"));
        fs::remove_file(&path).ok();
    }

    #[test]
    fn read_log_tail_small_file_returns_everything() {
        let path = temp_file("small", b"hello world");
        let tail = read_log_tail(&path, 1024).expect("read tail");
        assert_eq!(tail, "hello world");
        fs::remove_file(&path).ok();
    }

    #[test]
    fn read_log_tail_missing_file_is_an_error() {
        assert!(read_log_tail(Path::new("/nonexistent/myswitcherd.log"), 10).is_err());
    }

    #[test]
    fn backend_and_capture_mode_names_match_daemon_strings() {
        assert_eq!(backend_mode_name(BackendMode::Evdev), "evdev");
        assert_eq!(backend_mode_name(BackendMode::StdinDemo), "stdin_demo");
        assert_eq!(backend_mode_name(BackendMode::X11Capture), "x11_capture");
        assert_eq!(backend_mode_name(BackendMode::Wayland), "wayland");
        assert_eq!(capture_mode_name(CaptureMode::Passive), "passive");
        assert_eq!(capture_mode_name(CaptureMode::Grab), "grab");
    }

    #[test]
    fn support_and_session_labels_are_localized() {
        let en = UiLanguage::English;
        let ru = UiLanguage::Russian;
        assert_eq!(support_level_label(SupportLevel::Full, en), "Full");
        assert_eq!(support_level_label(SupportLevel::Partial, ru), "Частичная");
        assert_eq!(
            support_level_label(SupportLevel::Unsupported, en),
            "Unsupported"
        );
        assert_eq!(session_type_label(SessionType::Wayland, ru), "Wayland");
        assert_eq!(session_type_label(SessionType::X11, en), "X11");
        assert_eq!(session_type_label(SessionType::Headless, ru), "Без дисплея");
    }

    #[test]
    fn format_uptime_scales_units() {
        assert_eq!(format_uptime(0), "0s");
        assert_eq!(format_uptime(59), "59s");
        assert_eq!(format_uptime(60), "1m 00s");
        assert_eq!(format_uptime(3_661), "1h 01m");
        assert_eq!(format_uptime(93_700), "1d 2h");
    }

    #[test]
    fn cli_binary_candidates_search_sibling_then_prefixes() {
        let candidates = cli_binary_candidates(Some(Path::new("/opt/myswitcher/bin/myswitcher-gui")));
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/opt/myswitcher/bin/myswitcher"),
                PathBuf::from("/usr/local/bin/myswitcher"),
                PathBuf::from("/usr/bin/myswitcher"),
            ]
        );
        // Duplicates are removed when the sibling already is the prefix bin.
        let candidates = cli_binary_candidates(Some(Path::new("/usr/bin/myswitcher-gui")));
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/usr/bin/myswitcher"),
                PathBuf::from("/usr/local/bin/myswitcher"),
            ]
        );
        // No exe: still falls back to the system prefixes.
        let candidates = cli_binary_candidates(None);
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/usr/local/bin/myswitcher"),
                PathBuf::from("/usr/bin/myswitcher"),
            ]
        );
    }

    #[test]
    fn diagnostics_report_contains_states_and_no_secrets() {
        let data = DiagnosticsReportData {
            daemon_running: true,
            mode: "evdev".to_string(),
            backend_name: "evdev".to_string(),
            capture_mode: "passive".to_string(),
            auto_switch: true,
            active_layout: "en_US".to_string(),
            portable_mode: Some(false),
            support_level: "Full".to_string(),
            session_type: "Wayland".to_string(),
            desktop_environment: Some("KDE".to_string()),
            clipboard_available: true,
            clipboard_backend: Some("wl-clipboard".to_string()),
            evdev_access: true,
            uinput_access: true,
            socket_path: "/run/user/1000/myswitcherd.sock".to_string(),
            config_path: "/home/user/.config/myswitcher/config.toml".to_string(),
            last_error: Some("switch timeout".to_string()),
            stats_error: false,
            stats: Some((42, 3, 1, 10_000, 120)),
            udev_rules_installed: true,
            user_in_group: true,
            session_in_group: false,
            relogin_required: true,
            service_installed: true,
            service_enabled: true,
            service_running: true,
            restart_required: vec!["backend.capture_mode".to_string()],
        };
        let report = build_diagnostics_report(&data);
        assert!(report.starts_with("MySwitcher diagnostics\n"));
        assert!(report.contains("daemon: running\n"));
        assert!(report.contains("mode: evdev\n"));
        assert!(report.contains("capture_mode: passive\n"));
        assert!(report.contains("auto_switch: yes\n"));
        assert!(report.contains("session: Wayland (KDE)\n"));
        assert!(report.contains("last_error: switch timeout\n"));
        assert!(report.contains("stats: corrections=42 manual=3 selection=1"));
        assert!(report.contains("uptime=2m 00s"));
        assert!(report.contains("relogin=yes"));
        assert!(report.contains("restart_required: backend.capture_mode\n"));
        assert!(report.contains("gui_version: "));
        // No secrets class ever appears in the report.
        assert!(!report.contains("password"));
        assert!(!report.contains("token"));
        assert!(!report.contains("api_key"));

        let empty = DiagnosticsReportData::default();
        let report = build_diagnostics_report(&empty);
        assert!(report.contains("daemon: stopped\n"));
        assert!(report.contains("last_error: none\n"));
        assert!(report.contains("stats: unavailable\n"));
        assert!(report.contains("portable_mode: unknown\n"));
        assert!(report.contains("restart_required: none\n"));
    }

    #[test]
    fn full_access_security_warning_is_bilingual_and_accurate() {
        let en = full_access_security_warning(UiLanguage::English);
        assert!(en.contains("/dev/input"));
        assert!(en.contains("/dev/uinput"));
        assert!(en.contains("trusted applications"));
        assert!(en.contains("read keystrokes or inject input"));
        assert!(en.contains("no working automatic guard"));
        assert!(en.contains("backend.excluded_window_classes"));
        assert!(en.contains("Advanced"));
        assert!(en.contains("disable auto-switch"));
        assert!(!en.to_lowercase().contains("at-spi"));
        assert!(!en.to_lowercase().contains("detected"));

        let ru = full_access_security_warning(UiLanguage::Russian);
        assert!(ru.contains("/dev/input"));
        assert!(ru.contains("/dev/uinput"));
        assert!(ru.contains("доверенные приложения"));
        assert!(ru.contains("читать нажатия клавиш или внедрять ввод"));
        assert!(ru.contains("защиты полей паролей нет"));
        assert!(ru.contains("backend.excluded_window_classes"));
        assert!(ru.contains("«Дополнительно»"));
        assert!(ru.contains("отключите"));
        assert!(!ru.to_lowercase().contains("at-spi"));
    }
}
