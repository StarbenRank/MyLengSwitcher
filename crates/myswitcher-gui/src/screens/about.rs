//! About screen of the redesigned GUI: application identity and version,
//! daemon/backend status chips, the hotkeys legend and the offline privacy
//! note. Read-only by design: language and theme editing live in the
//! Features/Advanced screens of the shell.
use eframe::egui::{self, Color32, RichText, Sense};
use myswitcher_config::{HotkeyConfig, UiLanguage};

use crate::app::MySwitcherGui;
use crate::design::{self, IconKind};
use crate::localize::bi;
use crate::theme::Palette;

pub(crate) fn show(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    let daemon_running = app.daemon_status.is_some();
    let auto_switch = app.config.general.auto_switch;
    let version = env!("CARGO_PKG_VERSION");

    ui.add_space(design::SPACING_SM);

    // Identity: name, version pill, short description.
    design::card(ui, palette, None, |ui| {
        ui.horizontal(|ui| {
            inline_icon(ui, IconKind::About, 24.0, palette.blue);
            ui.label(
                RichText::new("MySwitcher")
                    .size(26.0)
                    .strong()
                    .color(palette.ink),
            );
            ui.add_space(design::SPACING_SM);
            design::status_pill(ui, palette, &format!("v{version}"), palette.blue);
        });
        ui.add_space(design::SPACING_XS);
        design::hint_text(
            ui,
            palette,
            bi(
                lang,
                "Offline ru/en keyboard layout auto-switcher for Linux: corrects typed words and the selected text without any network access.",
                "Офлайн-автопереключатель раскладки ru/en для Linux: исправляет набранные слова и выделенный текст без доступа к сети.",
            ),
        );
    });
    ui.add_space(design::SPACING_MD);

    // Daemon/backend status chips.
    design::card(ui, palette, None, |ui| {
        ui.horizontal_wrapped(|ui| {
            design::status_pill(
                ui,
                palette,
                if daemon_running {
                    bi(lang, "Daemon running", "Демон запущен")
                } else {
                    bi(lang, "Daemon stopped", "Демон остановлен")
                },
                if daemon_running {
                    palette.green
                } else {
                    palette.muted
                },
            );
            design::status_pill(
                ui,
                palette,
                &format!(
                    "{}: {:?}",
                    bi(lang, "Backend", "Бэкенд"),
                    app.config.backend.mode,
                ),
                palette.blue,
            );
            design::status_pill(
                ui,
                palette,
                if auto_switch {
                    bi(lang, "Auto-switch on", "Автопереключение включено")
                } else {
                    bi(lang, "Auto-switch off", "Автопереключение выключено")
                },
                if auto_switch {
                    palette.green
                } else {
                    palette.muted
                },
            );
        });
    });
    ui.add_space(design::SPACING_MD);

    // Hotkeys legend in soft cards.
    design::card(
        ui,
        palette,
        Some(bi(lang, "Hotkeys", "Горячие клавиши")),
        |ui| {
            let legend = hotkey_legend(lang, &app.config.hotkeys);
            // Responsive two-line/stacked rows: a two-column Grid measures
            // cells unbounded, so long RU labels plus key names expanded the
            // card past the 520px window. Wrapped rows keep every label and
            // key inside the content column in both languages.
            for (label, key) in legend {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(label).size(14.0).color(palette.ink),
                        )
                        .wrap(),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(key).size(14.0).strong().color(palette.blue),
                        )
                        .wrap(),
                    );
                });
                ui.add_space(design::SPACING_XS);
            }
        },
    );
    ui.add_space(design::SPACING_MD);

    // Privacy note: fully offline.
    design::card(ui, palette, None, |ui| {
        ui.horizontal(|ui| {
            inline_icon(ui, IconKind::Shield, 18.0, palette.green);
            ui.label(
                RichText::new(bi(lang, "Privacy", "Приватность"))
                    .size(14.0)
                    .strong()
                    .color(palette.ink),
            );
        });
        ui.add_space(design::SPACING_XS);
        design::hint_text(
            ui,
            palette,
            bi(
                lang,
                "MySwitcher works fully offline: no telemetry, no network requests, no cloud services. All layout decisions are computed locally on this machine.",
                "MySwitcher работает полностью офлайн: без телеметрии, сетевых запросов и облачных сервисов. Все решения о раскладке принимаются локально на этом компьютере.",
            ),
        );
    });

    // Simple link-free footer.
    ui.add_space(design::SPACING_LG);
    ui.vertical_centered(|ui| {
        design::hint_text(
            ui,
            palette,
            &format!(
                "MySwitcher v{version} — {}",
                bi(lang, "simple, local, offline", "просто, локально, офлайн"),
            ),
        );
    });
}

/// Bilingual hotkey legend rows `(label, key)` in the fixed order: convert
/// last word, convert selection, toggle auto-switch, switch layout. Pure
/// helper so the legend order is unit-tested without a display.
fn hotkey_legend(language: UiLanguage, hotkeys: &HotkeyConfig) -> Vec<(&'static str, String)> {
    vec![
        (
            bi(language, "Convert last word", "Исправить последнее слово"),
            hotkeys.convert_last_word.clone(),
        ),
        (
            bi(language, "Convert selection", "Исправить выделение"),
            hotkeys.convert_selection.clone(),
        ),
        (
            bi(language, "Toggle auto-switch", "Переключить автопереключение"),
            hotkeys.toggle_auto.clone(),
        ),
        (
            bi(language, "Switch layout", "Сменить раскладку"),
            hotkeys.switch_layout.clone(),
        ),
    ]
}

/// Allocates a small square and paints a vector [`IconKind`] into it
/// (decorative, non-interactive; no emoji glyphs by design).
fn inline_icon(ui: &mut egui::Ui, kind: IconKind, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    design::paint_icon(ui, kind, rect.center(), size, color);
}

#[cfg(test)]
mod tests {
    use super::hotkey_legend;
    use myswitcher_config::{HotkeyConfig, UiLanguage};

    #[test]
    fn hotkey_legend_lists_all_four_actions_in_order() {
        let hotkeys = HotkeyConfig::default();
        let rows = hotkey_legend(UiLanguage::English, &hotkeys);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].0, "Convert last word");
        assert_eq!(rows[0].1, hotkeys.convert_last_word);
        assert_eq!(rows[1].0, "Convert selection");
        assert_eq!(rows[1].1, hotkeys.convert_selection);
        assert_eq!(rows[2].0, "Toggle auto-switch");
        assert_eq!(rows[2].1, hotkeys.toggle_auto);
        assert_eq!(rows[3].0, "Switch layout");
        assert_eq!(rows[3].1, hotkeys.switch_layout);
    }

    #[test]
    fn hotkey_legend_localizes_labels_and_keeps_keys() {
        let hotkeys = HotkeyConfig::default();
        let rows = hotkey_legend(UiLanguage::Russian, &hotkeys);
        assert_eq!(rows[0].0, "Исправить последнее слово");
        assert_eq!(rows[1].0, "Исправить выделение");
        assert_eq!(rows[2].0, "Переключить автопереключение");
        assert_eq!(rows[3].0, "Сменить раскладку");
        // Keys are configuration data and are never translated.
        assert_eq!(rows[0].1, hotkeys.convert_last_word);
        assert_eq!(rows[3].1, hotkeys.switch_layout);
    }
}
