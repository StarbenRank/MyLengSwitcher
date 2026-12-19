//! Тема GUI (T3.4): выбор `gui.theme: system|dark|light` и палитра egui.
//!
//! Решение о теме — чистая логика (тестируется без дисплея): для `system`
//! системная настройка читается через `gsettings get
//! org.gnome.desktop.interface color-scheme` (тот же инструмент, что и в
//! gnome.rs платформенного крейта) с фолбэком на переменные окружения
//! `GTK_THEME`/`COLORFGBG`. Никаких новых зависимостей (`dark-light` не
//! подключается).
//!
//! сам опрос `gsettings` идёт в фоновом потоке с ограниченным
//! процессным таймаутом, single-flight и интервалом кеша; явные темы
//! (`Dark`/`Light`) опрос не запускают вовсе, а `default` у gsettings
//! означает «не задано» и уходит в фолбэк по окружению.
//!
//! Палитра — единственный источник цветов UI: нейтральная тема Apple-2023
//! soft-touch. Светлая основа `#F5F5F7` с белыми карточками и синим
//! акцентом `#007AFF`, тёмная — `#1C1C1E` / `#2C2C2E`. Поля `Palette`
//! сохранены для совместимости со старым рендером app.rs.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Stroke};
use myswitcher_config::GuiTheme;
use myswitcher_platform::proc_command::run_with_deadline;

/// Ключ gsettings с системной цветовой схемой (GNOME/KDE-совместимые DE).
const COLOR_SCHEME_SCHEMA: &str = "org.gnome.desktop.interface";
const COLOR_SCHEME_KEY: &str = "color-scheme";

/// M21: как часто разрешено запускать фоновый опрос системной темы.
pub const SYSTEM_THEME_PROBE_INTERVAL: Duration = Duration::from_secs(5);
/// Жёсткий предел времени жизни `gsettings` в фоновом опросе.
const GSETTINGS_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Все цвета, которыми рисуется UI. Вместо прежних констант app.rs рендер
/// получает `Palette` параметром — тёмная и светлая темы согласованы.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    pub bg: Color32,
    pub card: Color32,
    pub border: Color32,
    pub ink: Color32,
    pub muted: Color32,
    pub blue: Color32,
    pub blue_soft: Color32,
    pub orange: Color32,
    pub green: Color32,
    pub red: Color32,
    /// Нейтральная soft-gray шапка (без фирменного зелёного Caramba).
    pub brand_header: Color32,
    /// Тёмный текст на нейтральной шапке.
    pub header_text: Color32,
    pub icon_green: Color32,
    pub about_bg: Color32,
}

pub const LIGHT: Palette = Palette {
    bg: Color32::from_rgb(245, 245, 247),     // #F5F5F7
    card: Color32::from_rgb(255, 255, 255),   // #FFFFFF
    border: Color32::from_rgb(229, 229, 234), // #E5E5EA
    ink: Color32::from_rgb(29, 29, 31),       // #1D1D1F
    muted: Color32::from_rgb(110, 110, 115),  // #6E6E73
    blue: Color32::from_rgb(0, 122, 255),     // #007AFF
    blue_soft: Color32::from_rgb(229, 241, 255), // #E5F1FF
    orange: Color32::from_rgb(255, 149, 0),   // #FF9500
    green: Color32::from_rgb(52, 199, 89),    // #34C759
    red: Color32::from_rgb(255, 59, 48),      // #FF3B30
    brand_header: Color32::from_rgb(229, 229, 234),
    header_text: Color32::from_rgb(29, 29, 31),
    icon_green: Color32::from_rgb(52, 199, 89),
    about_bg: Color32::from_rgb(255, 255, 255),
};

pub const DARK: Palette = Palette {
    bg: Color32::from_rgb(28, 28, 30),        // #1C1C1E
    card: Color32::from_rgb(44, 44, 46),      // #2C2C2E
    border: Color32::from_rgb(58, 58, 60),    // #3A3A3C
    ink: Color32::from_rgb(245, 245, 247),    // #F5F5F7
    muted: Color32::from_rgb(152, 152, 157),  // #98989D
    blue: Color32::from_rgb(10, 132, 255),    // #0A84FF
    blue_soft: Color32::from_rgb(31, 58, 95), // #1F3A5F
    orange: Color32::from_rgb(255, 159, 10),  // #FF9F0A
    green: Color32::from_rgb(48, 209, 88),    // #30D158
    red: Color32::from_rgb(255, 69, 58),      // #FF453A
    brand_header: Color32::from_rgb(229, 229, 234),
    header_text: Color32::from_rgb(29, 29, 31),
    icon_green: Color32::from_rgb(48, 209, 88),
    about_bg: Color32::from_rgb(28, 28, 30),  // #1C1C1E
};

/// Разрешение темы в палитру: `system` разворачивается по `system_prefers_dark`.
pub fn palette_for(theme: GuiTheme, system_prefers_dark: bool) -> Palette {
    let dark = prefers_dark(theme, system_prefers_dark);
    if dark { DARK } else { LIGHT }
}

/// Чистое решение «тёмная ли тема» для выбранного режима (unit-приёмка T3.4).
pub fn prefers_dark(theme: GuiTheme, system_prefers_dark: bool) -> bool {
    match theme {
        GuiTheme::Dark => true,
        GuiTheme::Light => false,
        GuiTheme::System => system_prefers_dark,
    }
}

/// M21: системную тему опрашиваем только для `gui.theme = system`; явные
/// `dark`/`light` не должны порождать `gsettings` вообще.
pub fn system_theme_probe_needed(theme: GuiTheme) -> bool {
    matches!(theme, GuiTheme::System)
}

/// Системная тёмная тема? gsettings → переменные окружения → false.
///
/// Вызывается только из фонового потока [`SystemThemeProbe`], не из UI:
/// `gsettings` — сторонний процесс с жёстким дедлайном.
pub fn detect_system_dark() -> bool {
    let gsettings = gsettings_color_scheme_output();
    resolve_system_dark(
        gsettings.as_deref(),
        std::env::var("GTK_THEME").ok().as_deref(),
        std::env::var("COLORFGBG").ok().as_deref(),
    )
}

/// Читает сырой `color-scheme` через gsettings; `None` — утилита/ключ
/// недоступны или процесс не уложился в дедлайн.
fn gsettings_color_scheme_output() -> Option<String> {
    let output = run_with_deadline(
        &["gsettings", "get", COLOR_SCHEME_SCHEMA, COLOR_SCHEME_KEY],
        None,
        GSETTINGS_PROBE_TIMEOUT,
    )
    .ok()?;
    if output.exit != Some(0) {
        return None;
    }
    Some(output.stdout)
}

/// Чистое решение по сырому выводу gsettings с фолбэком на окружение.
/// `default`/пустое значение — «схема не выбрана», а не светлая тема:
/// пробуем `GTK_THEME`/`COLORFGBG`, затем светлый фолбэк.
fn resolve_system_dark(
    gsettings_output: Option<&str>,
    gtk_theme: Option<&str>,
    colorfgbg: Option<&str>,
) -> bool {
    if let Some(output) = gsettings_output {
        if let Some(dark) = parse_gsettings_color_scheme_decision(output) {
            return dark;
        }
    }
    parse_env_dark(gtk_theme, colorfgbg).unwrap_or(false)
}

/// Решение для опроса: `default`/пустое — не предпочтение (`None` →
/// фолбэк), известные значения — как в `parse_gsettings_color_scheme`.
fn parse_gsettings_color_scheme_decision(output: &str) -> Option<bool> {
    let value = output.trim().trim_matches('\'').trim_matches('"');
    if value.is_empty() || value == "default" {
        return None;
    }
    parse_gsettings_color_scheme(output)
}

/// Парсинг вывода `gsettings get ... color-scheme`:
/// `prefer-dark` → Some(true), `prefer-light`/`default` → Some(false).
fn parse_gsettings_color_scheme(output: &str) -> Option<bool> {
    let value = output.trim().trim_matches('\'').trim_matches('"');
    match value {
        "prefer-dark" => Some(true),
        "prefer-light" | "default" | "" => Some(false),
        _ => None,
    }
}

/// Фолбэк по окружению: `GTK_THEME` (`Adwaita:dark`, `Adwaita-dark`) и
/// `COLORFGBG` («15;0» — фон 0-6 считается тёмным, конвенция rxvt).
fn parse_env_dark(gtk_theme: Option<&str>, colorfgbg: Option<&str>) -> Option<bool> {
    if let Some(theme) = gtk_theme {
        let lowered = theme.to_ascii_lowercase();
        if lowered.contains(":dark") || lowered.ends_with("-dark") {
            return Some(true);
        }
        if lowered.contains(":light") || lowered.ends_with("-light") {
            return Some(false);
        }
    }
    if let Some(value) = colorfgbg {
        if let Some(bg) = value.rsplit(';').next() {
            if let Ok(number) = bg.trim().parse::<u8>() {
                return Some(number <= 6);
            }
        }
    }
    None
}

/// M21: фоновый single-flight опрос системной темы с кешем-интервалом.
///
/// `poll` вызывается в `update()` каждый кадр и не блокирует UI: при
/// необходимости запускается один фоновый поток, результат забирается
/// неблокирующим `try_recv`. Пока поток в работе, новый `gsettings` не
/// порождается; явные темы опрос не запускают.
pub struct SystemThemeProbe {
    interval: Duration,
    probe: Arc<dyn Fn() -> bool + Send + Sync>,
    sender: mpsc::Sender<bool>,
    receiver: mpsc::Receiver<bool>,
    in_flight: Arc<AtomicBool>,
    last_started: Option<Instant>,
}

impl SystemThemeProbe {
    pub fn new() -> Self {
        Self::with_probe(
            SYSTEM_THEME_PROBE_INTERVAL,
            Arc::new(detect_system_dark),
        )
    }

    fn with_probe(
        interval: Duration,
        probe: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            interval,
            probe,
            sender,
            receiver,
            in_flight: Arc::new(AtomicBool::new(false)),
            last_started: None,
        }
    }

    /// Неблокирующий шаг: вернуть готовый результат (если пришёл) и, если
    /// опрос разрешён (`enabled`, т.е. тема `system`), интервал истёк и
    /// предыдущий процесс не в работе, — запустить один фоновый опрос.
    pub fn poll(&mut self, enabled: bool, now: Instant) -> Option<bool> {
        let mut refreshed = None;
        while let Ok(dark) = self.receiver.try_recv() {
            self.in_flight.store(false, Ordering::SeqCst);
            refreshed = Some(dark);
        }
        let due = self
            .last_started
            .is_none_or(|t| now.saturating_duration_since(t) >= self.interval);
        if enabled && due && !self.in_flight.swap(true, Ordering::SeqCst) {
            self.start(now);
        }
        refreshed
    }

    fn start(&mut self, now: Instant) {
        self.last_started = Some(now);
        let in_flight = Arc::clone(&self.in_flight);
        let probe = Arc::clone(&self.probe);
        let sender = self.sender.clone();
        let spawned = thread::Builder::new()
            .name("myswitcher-theme-probe".to_string())
            .spawn(move || {
                struct InFlightGuard(Arc<AtomicBool>);
                impl Drop for InFlightGuard {
                    fn drop(&mut self) {
                        self.0.store(false, Ordering::SeqCst);
                    }
                }
                let _guard = InFlightGuard(in_flight);
                let dark = probe();
                let _ = sender.send(dark);
            });
        if spawned.is_err() {
            self.in_flight.store(false, Ordering::SeqCst);
        }
    }
}

impl Default for SystemThemeProbe {
    fn default() -> Self {
        Self::new()
    }
}

/// Применение палитры к egui (вызывается раз в кадр). Также один раз за
/// процесс подгружает системный шрифт (с graceful fallback на встроенные
/// шрифты egui).
pub fn apply_theme(ctx: &egui::Context, palette: Palette) {
    install_fonts(ctx);
    ctx.set_visuals(build_visuals(palette));

    let mut style = (*ctx.style()).clone();
    style.text_styles.insert(
        egui::TextStyle::Heading,
        egui::FontId::new(22.0, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Body,
        egui::FontId::new(14.0, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        egui::FontId::new(14.0, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Small,
        egui::FontId::new(12.0, egui::FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Monospace,
        egui::FontId::new(13.0, egui::FontFamily::Monospace),
    );
    style.spacing.item_spacing = egui::vec2(14.0, 12.0);
    style.spacing.button_padding = egui::vec2(18.0, 11.0);
    style.spacing.indent = 18.0;
    style.spacing.window_margin = egui::Margin::same(16);
    style.spacing.menu_margin = egui::Margin::same(12);
    style.spacing.interact_size = egui::vec2(40.0, 32.0);
    ctx.set_style(style);
}

/// Чистое определение тёмной палитры по яркости фона (для Visuals::dark/light).
fn palette_is_dark(palette: Palette) -> bool {
    let [r, g, b, _] = palette.bg.to_srgba_unmultiplied();
    let luminance = 0.299 * f32::from(r) + 0.587 * f32::from(g) + 0.114 * f32::from(b);
    luminance < 128.0
}

/// Собирает egui `Visuals` в нейтральном Apple-подобном стиле: мягкие
/// скругления 10–12, тонкие бордеры, спокойный синий акцент.
fn build_visuals(palette: Palette) -> egui::Visuals {
    let dark = palette_is_dark(palette);
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    let border = Stroke::new(1.0_f32, palette.border);
    let accent = Stroke::new(1.0_f32, palette.blue);
    let ink = Stroke::new(1.0_f32, palette.ink);
    let control_radius = egui::CornerRadius::same(10);
    let surface_radius = egui::CornerRadius::same(12);

    visuals.dark_mode = dark;
    visuals.panel_fill = palette.bg;
    visuals.window_fill = palette.bg;
    visuals.window_stroke = border;
    visuals.window_corner_radius = surface_radius;
    visuals.menu_corner_radius = surface_radius;
    visuals.window_shadow = egui::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(40),
    };
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(32),
    };
    visuals.extreme_bg_color = palette.card;
    visuals.faint_bg_color = palette.card;
    visuals.code_bg_color = palette.blue_soft;
    visuals.override_text_color = Some(palette.ink);
    visuals.hyperlink_color = palette.blue;
    visuals.warn_fg_color = palette.orange;
    visuals.error_fg_color = palette.red;
    visuals.selection.bg_fill = palette.blue;
    visuals.selection.stroke = accent;

    visuals.widgets.noninteractive.bg_fill = palette.card;
    visuals.widgets.noninteractive.weak_bg_fill = palette.card;
    visuals.widgets.noninteractive.bg_stroke = border;
    visuals.widgets.noninteractive.fg_stroke = ink;
    visuals.widgets.noninteractive.corner_radius = surface_radius;
    visuals.widgets.noninteractive.expansion = 0.0;

    visuals.widgets.inactive.bg_fill = palette.card;
    visuals.widgets.inactive.weak_bg_fill = palette.card;
    visuals.widgets.inactive.bg_stroke = border;
    visuals.widgets.inactive.fg_stroke = ink;
    visuals.widgets.inactive.corner_radius = control_radius;
    visuals.widgets.inactive.expansion = 0.0;

    visuals.widgets.hovered.bg_fill = palette.blue_soft;
    visuals.widgets.hovered.weak_bg_fill = palette.blue_soft;
    visuals.widgets.hovered.bg_stroke = accent;
    visuals.widgets.hovered.fg_stroke = ink;
    visuals.widgets.hovered.corner_radius = control_radius;
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = palette.blue_soft;
    visuals.widgets.active.weak_bg_fill = palette.blue_soft;
    visuals.widgets.active.bg_stroke = accent;
    visuals.widgets.active.fg_stroke = ink;
    visuals.widgets.active.corner_radius = control_radius;
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.bg_fill = palette.card;
    visuals.widgets.open.weak_bg_fill = palette.card;
    visuals.widgets.open.bg_stroke = accent;
    visuals.widgets.open.fg_stroke = ink;
    visuals.widgets.open.corner_radius = control_radius;
    visuals.widgets.open.expansion = 0.0;

    visuals
}

/// Флаг однократной установки шрифтов на процесс (как и системный опрос
/// темы, установка не должна повторяться каждый кадр).
static FONTS_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Кандидаты системного пропорционального шрифта (Cantarell → Noto Sans →
/// DejaVu Sans). Порядок — предпочтение GNOME/KDE-стека.
fn system_font_candidates() -> Vec<PathBuf> {
    [
        "/usr/share/fonts/abattis-cantarell-vf-fonts/Cantarell-VF.otf",
        "/usr/share/fonts/abattis-cantarell-fonts/Cantarell-Regular.otf",
        "/usr/share/fonts/truetype/cantarell/Cantarell-Regular.ttf",
        "/usr/share/fonts/cantarell/Cantarell-Regular.otf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/google-noto-vf/NotoSans[wght].ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/liberation-sans-fonts/LiberationSans-Regular.ttf",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

/// Кандидаты системного моноширинного шрифта; если не найден — остаются
/// встроенные моноширинные шрифты egui.
fn system_mono_candidates() -> Vec<PathBuf> {
    [
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansMono-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
        "/usr/share/fonts/liberation-mono-fonts/LiberationMono-Regular.ttf",
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

/// Чистый резолвер шрифта: первый существующий файл из `candidates`.
/// Каталоги и отсутствующие пути пропускаются; `None` означает, что
/// нужно остаться на встроенных шрифтах egui.
pub fn resolve_system_font(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|path| path.is_file()).cloned()
}

/// Читает байты шрифта; пустой файл считается непригодным (fallback).
fn read_font_bytes(path: &Path) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

/// Добавляет шрифт первым в семейство (primary), сохраняя встроенные шрифты
/// egui как fallback-цепочку для отсутствующих глифов.
fn prepend_font(
    fonts: &mut egui::FontDefinitions,
    family: egui::FontFamily,
    name: &str,
    bytes: Vec<u8>,
) {
    fonts.font_data.insert(
        name.to_owned(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    fonts
        .families
        .entry(family)
        .or_default()
        .insert(0, name.to_owned());
}

/// Однократно загружает системный шрифт в egui (пропорциональный и, если
/// доступен, моноширинный). Никогда не паникует и не блокирует надолго:
/// при любой ошибке чтения/отсутствии файлов остаются встроенные шрифты.
pub fn install_fonts(ctx: &egui::Context) {
    if FONTS_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut fonts = egui::FontDefinitions::default();
    let mut changed = false;
    if let Some(path) = resolve_system_font(&system_font_candidates()) {
        if let Some(bytes) = read_font_bytes(&path) {
            prepend_font(
                &mut fonts,
                egui::FontFamily::Proportional,
                "system-proportional",
                bytes,
            );
            changed = true;
        }
    }
    if let Some(path) = resolve_system_font(&system_mono_candidates()) {
        if let Some(bytes) = read_font_bytes(&path) {
            prepend_font(
                &mut fonts,
                egui::FontFamily::Monospace,
                "system-monospace",
                bytes,
            );
            changed = true;
        }
    }
    if changed {
        ctx.set_fonts(fonts);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        palette_for, parse_env_dark, parse_gsettings_color_scheme,
        parse_gsettings_color_scheme_decision, prefers_dark, resolve_system_dark,
        system_theme_probe_needed, SystemThemeProbe, DARK, LIGHT,
    };
    use myswitcher_config::GuiTheme;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    #[test]
    fn theme_selection_maps_all_variants() {
        // Приёмка T3.4: unit выбора темы.
        assert!(!prefers_dark(GuiTheme::System, false));
        assert!(prefers_dark(GuiTheme::System, true));
        assert!(prefers_dark(GuiTheme::Dark, false));
        assert!(prefers_dark(GuiTheme::Dark, true));
        assert!(!prefers_dark(GuiTheme::Light, true));
        assert!(!prefers_dark(GuiTheme::Light, false));

        assert_eq!(palette_for(GuiTheme::System, false), LIGHT);
        assert_eq!(palette_for(GuiTheme::System, true), DARK);
        assert_eq!(palette_for(GuiTheme::Dark, false), DARK);
        assert_eq!(palette_for(GuiTheme::Light, true), LIGHT);
    }

    #[test]
    fn dark_palette_differs_from_light() {
        assert_ne!(DARK.bg, LIGHT.bg);
        assert_ne!(DARK.ink, LIGHT.ink);
        assert_ne!(DARK.card, LIGHT.card);
        // Фирменная зелёная шапка и чёрный текст на ней — общие для тем.
        assert_eq!(DARK.brand_header, LIGHT.brand_header);
        assert_eq!(DARK.header_text, LIGHT.header_text);
    }

    #[test]
    fn gsettings_color_scheme_parses_known_values() {
        assert_eq!(parse_gsettings_color_scheme("prefer-dark\n"), Some(true));
        assert_eq!(parse_gsettings_color_scheme("'prefer-dark'"), Some(true));
        assert_eq!(parse_gsettings_color_scheme("\"prefer-dark\""), Some(true));
        assert_eq!(parse_gsettings_color_scheme("prefer-light\n"), Some(false));
        assert_eq!(parse_gsettings_color_scheme("default"), Some(false));
        // Неизвестное значение — не угадываем; пустое — трактуем как светлую
        // (сам вызов gsettings при «ключ не найден» отсекается по status).
        assert_eq!(parse_gsettings_color_scheme("custom-brown"), None);
        assert_eq!(parse_gsettings_color_scheme(""), Some(false));
    }

    #[test]
    fn gsettings_default_falls_back_to_environment() {
        // M21: `default` — «схема не задана», не светлая тема.
        assert_eq!(parse_gsettings_color_scheme_decision("default"), None);
        assert_eq!(parse_gsettings_color_scheme_decision("'default'\n"), None);
        assert_eq!(parse_gsettings_color_scheme_decision("prefer-dark\n"), Some(true));
        assert_eq!(parse_gsettings_color_scheme_decision("prefer-light\n"), Some(false));

        // default/недоступный gsettings → тёмное окружение побеждает.
        assert!(resolve_system_dark(Some("default\n"), Some("Adwaita:dark"), None));
        assert!(resolve_system_dark(Some("default\n"), None, Some("15;0")));
        assert!(resolve_system_dark(None, Some("Adwaita-dark"), None));
        // Явный prefer-* имеет приоритет над окружением.
        assert!(!resolve_system_dark(Some("prefer-light"), Some("Adwaita:dark"), None));
        // default без подсказок окружения — светлый фолбэк.
        assert!(!resolve_system_dark(Some("default"), None, None));
    }

    #[test]
    fn system_theme_probe_needed_only_for_system_theme() {
        assert!(system_theme_probe_needed(GuiTheme::System));
        assert!(!system_theme_probe_needed(GuiTheme::Dark));
        assert!(!system_theme_probe_needed(GuiTheme::Light));
    }

    #[test]
    fn env_fallback_detects_dark_and_light() {
        assert_eq!(parse_env_dark(Some("Adwaita:dark"), None), Some(true));
        assert_eq!(parse_env_dark(Some("Adwaita-dark"), None), Some(true));
        assert_eq!(parse_env_dark(Some("Breeze:dark"), None), Some(true));
        assert_eq!(parse_env_dark(Some("Adwaita:light"), None), Some(false));
        assert_eq!(parse_env_dark(Some("Adwaita-light"), None), Some(false));
        // Тема без варианта — не угадываем, переходим к COLORFGBG.
        assert_eq!(parse_env_dark(Some("Adwaita"), Some("15;0")), Some(true));
        assert_eq!(parse_env_dark(None, Some("15;0")), Some(true));
        assert_eq!(parse_env_dark(None, Some("15;7")), Some(false));
        assert_eq!(parse_env_dark(None, Some("15;15")), Some(false));
        assert_eq!(parse_env_dark(None, None), None);
        assert_eq!(parse_env_dark(None, Some("not-a-number")), None);
    }

    #[test]
    fn system_theme_probe_skips_explicit_themes() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_probe = Arc::clone(&calls);
        let mut probe = SystemThemeProbe::with_probe(
            Duration::ZERO,
            Arc::new(move || {
                calls_probe.fetch_add(1, Ordering::SeqCst);
                true
            }),
        );
        let now = Instant::now();
        // Явная тема выключена: сколько ни опрашивай — процесс не порождается.
        for _ in 0..5 {
            assert_eq!(probe.poll(false, now), None);
        }
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn system_theme_probe_rate_limits_restarts() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_probe = Arc::clone(&calls);
        let mut probe = SystemThemeProbe::with_probe(
            Duration::from_secs(5),
            Arc::new(move || {
                calls_probe.fetch_add(1, Ordering::SeqCst);
                true
            }),
        );
        let t0 = Instant::now();
        probe.poll(true, t0);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut result = None;
        while result.is_none() && Instant::now() < deadline {
            result = probe.poll(true, Instant::now());
            if result.is_none() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(result, Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // В пределах интервала повторный gsettings не запускается.
        assert_eq!(probe.poll(true, t0 + Duration::from_secs(1)), None);
        assert_eq!(probe.poll(true, t0 + Duration::from_secs(4)), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Интервал истёк — запускается следующий опрос.
        probe.poll(true, t0 + Duration::from_secs(5));
        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn system_theme_probe_is_single_flight() {
        let calls = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release = Arc::new(Mutex::new(release_rx));
        let calls_probe = Arc::clone(&calls);
        let release_probe = Arc::clone(&release);
        let mut probe = SystemThemeProbe::with_probe(
            Duration::from_millis(1),
            Arc::new(move || {
                calls_probe.fetch_add(1, Ordering::SeqCst);
                let guard = release_probe.lock().expect("release channel lock");
                let _ = guard.recv();
                true
            }),
        );
        let t0 = Instant::now();
        probe.poll(true, t0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Первый процесс ещё висит: даже после интервала второй не стартует.
        assert_eq!(probe.poll(true, t0 + Duration::from_secs(60)), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        release_tx.send(()).expect("release blocked probe");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut result = None;
        while result.is_none() && Instant::now() < deadline {
            result = probe.poll(true, Instant::now());
            if result.is_none() {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert_eq!(result, Some(true));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod soft_touch_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn rgb(r: u8, g: u8, b: u8) -> Color32 {
        Color32::from_rgb(r, g, b)
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "myswitcher-theme-test-{}-{}-{}",
            std::process::id(),
            tag,
            nanos
        ))
    }

    #[test]
    fn neutral_apple_palette_tokens_match_spec() {
        assert_eq!(LIGHT.bg, rgb(245, 245, 247));
        assert_eq!(LIGHT.card, rgb(255, 255, 255));
        assert_eq!(LIGHT.border, rgb(229, 229, 234));
        assert_eq!(LIGHT.ink, rgb(29, 29, 31));
        assert_eq!(LIGHT.muted, rgb(110, 110, 115));
        assert_eq!(LIGHT.blue, rgb(0, 122, 255));
        assert_eq!(LIGHT.blue_soft, rgb(229, 241, 255));
        assert_eq!(LIGHT.orange, rgb(255, 149, 0));
        assert_eq!(LIGHT.green, rgb(52, 199, 89));
        assert_eq!(LIGHT.red, rgb(255, 59, 48));
        assert_eq!(LIGHT.about_bg, rgb(255, 255, 255));

        assert_eq!(DARK.bg, rgb(28, 28, 30));
        assert_eq!(DARK.card, rgb(44, 44, 46));
        assert_eq!(DARK.border, rgb(58, 58, 60));
        assert_eq!(DARK.ink, rgb(245, 245, 247));
        assert_eq!(DARK.muted, rgb(152, 152, 157));
        assert_eq!(DARK.blue, rgb(10, 132, 255));
        assert_eq!(DARK.blue_soft, rgb(31, 58, 95));
        assert_eq!(DARK.orange, rgb(255, 159, 10));
        assert_eq!(DARK.green, rgb(48, 209, 88));
        assert_eq!(DARK.red, rgb(255, 69, 58));
        // about_bg в тёмной теме действительно тёмный.
        let [r, g, b, _] = DARK.about_bg.to_srgba_unmultiplied();
        assert!(u16::from(r) + u16::from(g) + u16::from(b) < 300);
    }

    #[test]
    fn brand_header_is_neutral_not_caramba_green() {
        let old_caramba_green = rgb(144, 238, 144);
        for palette in [LIGHT, DARK] {
            assert_ne!(palette.brand_header, old_caramba_green);
            let [r, g, b, _] = palette.brand_header.to_srgba_unmultiplied();
            // Нейтральный серый: каналы почти равны, зелёный не доминирует.
            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            assert!(max - min <= 8, "brand_header not neutral: {r},{g},{b}");
            assert!(!(g > r.saturating_add(20) && g > b.saturating_add(20)));
        }
        // Текст нейтральной шапки — тёмный ink, читаемый на soft-gray фоне.
        assert_eq!(LIGHT.header_text, LIGHT.ink);
        let [hr, hg, hb, _] = LIGHT.header_text.to_srgba_unmultiplied();
        assert!(hr < 80 && hg < 80 && hb < 80);
    }

    #[test]
    fn build_visuals_applies_soft_touch_theme() {
        let light = build_visuals(LIGHT);
        assert!(!light.dark_mode);
        assert_eq!(light.panel_fill, LIGHT.bg);
        assert_eq!(light.window_fill, LIGHT.bg);
        assert_eq!(light.override_text_color, Some(LIGHT.ink));
        assert_eq!(light.selection.bg_fill, LIGHT.blue);
        assert_eq!(light.hyperlink_color, LIGHT.blue);
        assert_eq!(light.window_corner_radius, egui::CornerRadius::same(12));
        assert_eq!(
            light.widgets.noninteractive.corner_radius,
            egui::CornerRadius::same(12)
        );
        assert_eq!(
            light.widgets.inactive.corner_radius,
            egui::CornerRadius::same(10)
        );
        assert_eq!(light.widgets.inactive.bg_fill, LIGHT.card);
        assert_eq!(light.widgets.inactive.bg_stroke.color, LIGHT.border);
        assert_eq!(light.widgets.hovered.bg_fill, LIGHT.blue_soft);
        assert_eq!(light.widgets.hovered.bg_stroke.color, LIGHT.blue);
        assert_eq!(light.widgets.active.bg_stroke.color, LIGHT.blue);

        let dark = build_visuals(DARK);
        assert!(dark.dark_mode);
        assert_eq!(dark.panel_fill, DARK.bg);
        assert_eq!(dark.override_text_color, Some(DARK.ink));
        assert_eq!(dark.widgets.inactive.bg_fill, DARK.card);
        assert_eq!(dark.widgets.inactive.bg_stroke.color, DARK.border);
        assert_eq!(dark.widgets.hovered.bg_fill, DARK.blue_soft);
        assert_eq!(dark.selection.bg_fill, DARK.blue);
        assert_eq!(dark.error_fg_color, DARK.red);
        assert_eq!(dark.warn_fg_color, DARK.orange);
    }

    #[test]
    fn resolve_system_font_prefers_first_existing_file() {
        let base = unique_temp_dir("resolve");
        std::fs::create_dir_all(&base).expect("create temp dir");
        let missing = base.join("missing.ttf");
        let dir_candidate = base.join("not-a-font-dir");
        let first = base.join("first.ttf");
        let second = base.join("second.ttf");
        std::fs::create_dir_all(&dir_candidate).expect("create dir candidate");
        std::fs::write(&first, b"font-bytes").expect("write first");
        std::fs::write(&second, b"font-bytes").expect("write second");

        let resolved = resolve_system_font(&[
            missing.clone(),
            dir_candidate,
            first.clone(),
            second.clone(),
        ]);
        assert_eq!(resolved, Some(first));
        // Пустой список и только несуществующие/каталоги → None (fallback).
        assert_eq!(resolve_system_font(&[]), None);
        assert_eq!(resolve_system_font(&[missing]), None);

        std::fs::remove_dir_all(&base).expect("cleanup temp dir");
    }

    #[test]
    fn candidate_lists_cover_cantarell_noto_dejavu() {
        let proportional = system_font_candidates();
        assert!(proportional
            .iter()
            .any(|path| path.ends_with("Cantarell-VF.otf")));
        assert!(proportional
            .iter()
            .any(|path| path.to_string_lossy().contains("NotoSans")));
        assert!(proportional
            .iter()
            .any(|path| path.ends_with("DejaVuSans.ttf")));
        assert!(
            proportional
                .iter()
                .any(|path| path.ends_with("dejavu-sans-fonts/DejaVuSans.ttf")),
            "Fedora DejaVu path must be a candidate"
        );
        let mono = system_mono_candidates();
        assert!(mono
            .iter()
            .any(|path| path.to_string_lossy().contains("DejaVuSansMono")));
        assert!(mono
            .iter()
            .any(|path| path.ends_with("dejavu-sans-mono-fonts/DejaVuSansMono.ttf")));
    }

    #[test]
    fn prepend_font_keeps_builtin_fonts_as_fallback() {
        let mut fonts = egui::FontDefinitions::default();
        let before_proportional = fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        let before_mono = fonts
            .families
            .get(&egui::FontFamily::Monospace)
            .cloned()
            .unwrap_or_default();
        assert!(!before_proportional.is_empty());
        assert!(!before_mono.is_empty());

        prepend_font(
            &mut fonts,
            egui::FontFamily::Proportional,
            "system-proportional",
            vec![1, 2, 3, 4],
        );
        prepend_font(
            &mut fonts,
            egui::FontFamily::Monospace,
            "system-monospace",
            vec![5, 6, 7, 8],
        );

        let proportional = fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .expect("proportional family");
        assert_eq!(proportional.first().map(String::as_str), Some("system-proportional"));
        assert_eq!(&proportional[1..], before_proportional.as_slice());
        assert!(fonts.font_data.contains_key("system-proportional"));

        let mono = fonts
            .families
            .get(&egui::FontFamily::Monospace)
            .expect("mono family");
        assert_eq!(mono.first().map(String::as_str), Some("system-monospace"));
        assert_eq!(&mono[1..], before_mono.as_slice());
        assert!(fonts.font_data.contains_key("system-monospace"));
    }
}
