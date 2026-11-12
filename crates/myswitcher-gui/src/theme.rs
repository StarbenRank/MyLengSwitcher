//! Тема GUI (T3.4): выбор `gui.theme: system|dark|light` и палитра egui.
//!
//! Решение о теме — чистая логика (тестируется без дисплея): для `system`
//! системная настройка читается через `gsettings get
//! org.gnome.desktop.interface color-scheme` (тот же инструмент, что и в
//! gnome.rs платформенного крейта) с фолбэком на переменные окружения
//! `GTK_THEME`/`COLORFGBG`. Никаких новых зависимостей (`dark-light` не
//! подключается — см. Д8).
//!
//! Палитра — единственный источник цветов UI: `LIGHT` повторяет прежние
//! константы app.rs, `DARK` — согласованный тёмный вариант.

use std::process::Command;

use eframe::egui::{self, Color32, Stroke};
use myswitcher_config::GuiTheme;

/// Ключ gsettings с системной цветовой схемой (GNOME/KDE-совместимые DE).
const COLOR_SCHEME_SCHEMA: &str = "org.gnome.desktop.interface";
const COLOR_SCHEME_KEY: &str = "color-scheme";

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
    /// Зелёная шапка окна — фирменный цвет Caramba Classic (#90EE90),
    /// одинаков в обеих темах.
    pub brand_header: Color32,
    /// Текст на брендовой шапке (чёрный, как у Caramba).
    pub header_text: Color32,
    pub icon_green: Color32,
    pub about_bg: Color32,
}

pub const LIGHT: Palette = Palette {
    bg: Color32::from_rgb(244, 239, 231),
    card: Color32::from_rgb(255, 252, 248),
    border: Color32::from_rgb(216, 223, 228),
    ink: Color32::from_rgb(36, 49, 61),
    muted: Color32::from_rgb(104, 116, 129),
    blue: Color32::from_rgb(42, 84, 130),
    blue_soft: Color32::from_rgb(226, 236, 248),
    orange: Color32::from_rgb(196, 97, 52),
    green: Color32::from_rgb(58, 126, 88),
    red: Color32::from_rgb(196, 52, 52),
    brand_header: Color32::from_rgb(144, 238, 144),
    header_text: Color32::BLACK,
    icon_green: Color32::from_rgb(0, 150, 0),
    about_bg: Color32::WHITE,
};

pub const DARK: Palette = Palette {
    bg: Color32::from_rgb(24, 28, 34),
    card: Color32::from_rgb(32, 38, 46),
    border: Color32::from_rgb(62, 70, 82),
    ink: Color32::from_rgb(222, 228, 235),
    muted: Color32::from_rgb(150, 160, 172),
    blue: Color32::from_rgb(78, 130, 190),
    blue_soft: Color32::from_rgb(42, 58, 82),
    orange: Color32::from_rgb(212, 118, 66),
    green: Color32::from_rgb(92, 172, 122),
    red: Color32::from_rgb(222, 90, 90),
    brand_header: Color32::from_rgb(144, 238, 144),
    header_text: Color32::BLACK,
    icon_green: Color32::from_rgb(72, 198, 108),
    about_bg: Color32::from_rgb(28, 31, 36),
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

/// Системная тёмная тема? gsettings → переменные окружения → false.
///
/// Вызывается редко (GUI кеширует результат), а не на каждый кадр:
/// `gsettings` — сторонний процесс.
pub fn detect_system_dark() -> bool {
    if let Some(dark) = gsettings_color_scheme() {
        return dark;
    }
    parse_env_dark(
        std::env::var("GTK_THEME").ok().as_deref(),
        std::env::var("COLORFGBG").ok().as_deref(),
    )
    .unwrap_or(false)
}

/// Читает `color-scheme` через gsettings; `None` — утилита/ключ недоступны.
fn gsettings_color_scheme() -> Option<bool> {
    let output = Command::new("gsettings")
        .args(["get", COLOR_SCHEME_SCHEMA, COLOR_SCHEME_KEY])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_gsettings_color_scheme(&String::from_utf8_lossy(&output.stdout))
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

/// Применение палитры к egui (вызывается раз в кадр).
pub fn apply_theme(ctx: &egui::Context, palette: Palette) {
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = palette.bg;
    visuals.window_fill = palette.bg;
    visuals.extreme_bg_color = palette.card;
    visuals.faint_bg_color = palette.card;
    visuals.override_text_color = Some(palette.ink);
    visuals.selection.bg_fill = palette.blue;
    visuals.widgets.noninteractive.bg_fill = palette.card;
    visuals.widgets.inactive.bg_fill = palette.card;
    visuals.widgets.hovered.bg_fill = palette.blue_soft;
    visuals.widgets.active.bg_fill = palette.blue_soft;
    visuals.widgets.open.bg_fill = palette.card;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette.border);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette.border);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette.blue);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette.blue);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(12.0, 10.0);
    style.spacing.button_padding = egui::vec2(14.0, 10.0);
    style.spacing.indent = 18.0;
    ctx.set_style(style);
}

#[cfg(test)]
mod tests {
    use super::{palette_for, parse_env_dark, parse_gsettings_color_scheme, prefers_dark, DARK, LIGHT};
    use myswitcher_config::GuiTheme;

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
}
