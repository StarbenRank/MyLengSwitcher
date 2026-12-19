//! Home screen of the redesigned GUI: hero card with the master power
//! switch, prominent Auto-switch and Double Shift toggles, quick stats and
//! the one-click Convert Selection action.
//!
//! The screen is a plain function taking the shared [`MySwitcherGui`] state;
//! the app shell wraps the central content in a `ScrollArea`, so this module
//! never creates its own. All strings are bilingual via
//! [`crate::localize::bi`]; icons are painter-drawn (no emoji glyphs).

use eframe::egui::{self, Color32, RichText, Sense};
use myswitcher_ipc::{request, ClientRequest, DaemonResponse};

use crate::app::{selection_conversion_banner, MessageType, MySwitcherGui};
use crate::design::{self, IconKind};
use crate::localize::bi;
use crate::theme::Palette;

pub(crate) fn show(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    let daemon_running = app.daemon_status.is_some();
    let auto_switch = app.config.general.auto_switch;
    let last_error = app
        .daemon_status
        .as_ref()
        .and_then(|status| status.last_error.clone());
    let restart_pending = !app.restart_required.is_empty();

    ui.add_space(design::SPACING_SM);

    // Hero: big title, power-state pill, master power switch.
    design::card(ui, palette, None, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("MySwitcher")
                    .size(28.0)
                    .strong()
                    .color(palette.ink),
            );
            ui.add_space(design::SPACING_SM);
            design::status_pill(
                ui,
                palette,
                crate::viewmodel::power_state_label(daemon_running, auto_switch, lang),
                power_pill_color(daemon_running, auto_switch, palette),
            );
        });
        ui.add_space(design::SPACING_XS);
        design::hint_text(
            ui,
            palette,
            bi(
                lang,
                "Offline ru/en keyboard layout auto-switcher for Linux.",
                "Офлайн-автопереключатель раскладки ru/en для Linux.",
            ),
        );
        ui.add_space(design::SPACING_MD);

        // Master power switch: turning it off
        // stops the daemon (systemctl --user or the portable path), turning
        // it on starts it again. Tray and the rest of the GUI stay available.
        // VIS-POWER-ROW: метка и кнопки в одной non-wrapping строке накладывались
        // друг на друга в узкой колонке 520px. Когда строка помещается (860px),
        // метка слева и кнопки справа остаются в одной строке; на узкой ширине
        // метка выносится на свою строку, а кнопки переносятся, не залезая на неё.
        let power_label = bi(lang, "Power", "Питание");
        let power_button = if daemon_running {
            bi(lang, "Power off", "Выключить питание")
        } else {
            bi(lang, "Power on", "Включить питание")
        };
        let restart_button = bi(lang, "Restart daemon", "Перезапустить демон");
        let gap = ui.spacing().item_spacing.x;
        let label_width = 20.0 + gap + text_width(ui, palette, power_label, 16.0);
        let buttons_width =
            button_width(ui, palette, power_button) + gap + button_width(ui, palette, restart_button);
        let inline_controls = label_width + gap + buttons_width <= ui.available_width();
        if inline_controls {
            ui.horizontal(|ui| {
                power_label_icon(ui, palette, power_label, daemon_running);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    power_action_buttons(app, ui, palette, lang, daemon_running);
                });
            });
        } else {
            ui.horizontal(|ui| {
                power_label_icon(ui, palette, power_label, daemon_running);
            });
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
                |ui| {
                    power_action_buttons(app, ui, palette, lang, daemon_running);
                },
            );
        }
    });
    ui.add_space(design::SPACING_MD);

    // Restart-required badge: daemon reload rejects backend.* changes.
    if restart_pending {
        design::card(ui, palette, None, |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, IconKind::Warning, 18.0, palette.orange);
                ui.label(
                    RichText::new(bi(
                        lang,
                        "Restart daemon required",
                        "Требуется перезапуск демона",
                    ))
                    .size(14.0)
                    .strong()
                    .color(palette.orange),
                );
            });
            ui.add_space(design::SPACING_XS);
            let fields = app.restart_required.join(", ");
            design::hint_text(
                ui,
                palette,
                &format!(
                    "{}: {fields}",
                    bi(lang, "Changed fields", "Изменённые поля"),
                ),
            );
            ui.add_space(design::SPACING_SM);
            let restart = design::primary_button(
                ui,
                palette,
                bi(lang, "Restart daemon", "Перезапустить демон"),
            );
            if restart.clicked() {
                app.restart_daemon();
            }
        });
        ui.add_space(design::SPACING_MD);
    }

    // Last daemon error as a subtle warning card.
    if let Some(error) = &last_error {
        design::card(ui, palette, None, |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, IconKind::Warning, 18.0, palette.orange);
                ui.label(
                    RichText::new(bi(lang, "Last daemon error", "Последняя ошибка демона"))
                        .size(13.0)
                        .color(palette.orange),
                );
            });
            ui.add_space(design::SPACING_XS);
            design::hint_text(ui, palette, error);
        });
        ui.add_space(design::SPACING_MD);
    }

    // Prominent toggles: Auto-switch (daemon-owned intent) and Double Shift.
    design::card(
        ui,
        palette,
        Some(bi(lang, "Controls", "Управление")),
        |ui| {
            let mut auto_on = app.config.general.auto_switch;
            if design::toggle_row_with_hint(
                ui,
                palette,
                bi(lang, "Auto-switch", "Автопереключение"),
                bi(
                    lang,
                    "Automatically fix the layout of typed words",
                    "Автоматически исправлять раскладку набранных слов",
                ),
                &mut auto_on,
            ) {
                // Daemon-owned setting: the intent goes through IPC while the
                // daemon is alive (offline owned-path write is handled inside
                // the method) — never a direct config write from the screen.
                if let Err(message) = app.set_auto_switch_intent(auto_on) {
                    app.message = message;
                    app.message_type = MessageType::Error;
                }
            }
            ui.add_space(design::SPACING_MD);
            let mut double_shift_on = app.config.features.double_shift_enabled;
            if design::toggle_row_with_hint(
                ui,
                palette,
                "Double Shift",
                bi(
                    lang,
                    "Double Shift converts the last word or the selected text",
                    "Двойной Shift исправляет последнее слово или выделенный текст",
                ),
                &mut double_shift_on,
            ) {
                app.config.features.double_shift_enabled = double_shift_on;
                app.save_config_and_reload("double_shift_setting_saved");
            }
        },
    );
    ui.add_space(design::SPACING_MD);

    // Quick stats with a graceful empty state.
    design::card(
        ui,
        palette,
        Some(bi(lang, "Quick stats", "Статистика")),
        |ui| {
            match app.stats_snapshot.as_ref() {
                Some(stats) => {
                    egui::Grid::new("home_quick_stats")
                        .num_columns(2)
                        .spacing([design::SPACING_XL, design::SPACING_MD])
                        .show(ui, |ui| {
                            stat_cell(
                                ui,
                                palette,
                                format_count(stats.corrected_words),
                                bi(lang, "Corrected words", "Исправлено слов"),
                            );
                            stat_cell(
                                ui,
                                palette,
                                format_count(stats.manual_conversions),
                                bi(lang, "Manual conversions", "Ручные исправления"),
                            );
                            ui.end_row();
                            stat_cell(
                                ui,
                                palette,
                                format_count(stats.selected_text_conversions),
                                bi(lang, "Selection conversions", "Исправления выделения"),
                            );
                            stat_cell(
                                ui,
                                palette,
                                format_count(stats.total_keystrokes),
                                bi(lang, "Keystrokes", "Нажатия клавиш"),
                            );
                            ui.end_row();
                        });
                }
                None => {
                    design::hint_text(
                        ui,
                        palette,
                        bi(
                            lang,
                            "No statistics yet — the daemon is stopped or has not reported any data.",
                            "Статистики пока нет — демон остановлен или ещё не прислал данные.",
                        ),
                    );
                }
            }
        },
    );
    ui.add_space(design::SPACING_MD);

    // Quick action: Convert selection over IPC.
    design::card(
        ui,
        palette,
        Some(bi(lang, "Quick action", "Быстрое действие")),
        |ui| {
            ui.horizontal(|ui| {
                inline_icon(ui, IconKind::Convert, 18.0, palette.blue);
                let convert = design::primary_button(
                    ui,
                    palette,
                    bi(lang, "Convert selection", "Исправить выделение"),
                );
                if convert.clicked() {
                    convert_selection(app);
                }
            });
            ui.add_space(design::SPACING_XS);
            design::hint_text(
                ui,
                palette,
                &format!(
                    "{}: {}",
                    bi(lang, "Hotkey", "Хоткей"),
                    app.config.hotkeys.convert_selection,
                ),
            );
        },
    );
}

/// Sends `ConvertSelection` over IPC and surfaces the outcome in the shared
/// message banner. No process spawning here: the daemon owns the conversion.
fn convert_selection(app: &mut MySwitcherGui) {
    let lang = app.config.gui.language;
    let response = app
        .runtime
        .block_on(request(&app.socket_path, &ClientRequest::ConvertSelection));
    match response {
        Ok(DaemonResponse::SelectedTextConversion { text }) => {
            let (message, message_type) = selection_conversion_banner(lang, &text);
            app.message = message;
            app.message_type = message_type;
        }
        Ok(DaemonResponse::Error { message }) => {
            app.message = message;
            app.message_type = MessageType::Error;
        }
        Ok(other) => {
            app.message = format!(
                "{}: {other:?}",
                bi(
                    lang,
                    "Unexpected daemon response to ConvertSelection",
                    "Неожиданный ответ демона на ConvertSelection",
                ),
            );
            app.message_type = MessageType::Error;
        }
        Err(error) => {
            app.message = format!(
                "{}: {error:#}",
                bi(
                    lang,
                    "Failed to convert selection",
                    "Не удалось исправить выделение",
                ),
            );
            app.message_type = MessageType::Error;
        }
    }
}

/// Decorative painter icon + localized Power label used in the hero row.
fn power_label_icon(
    ui: &mut egui::Ui,
    palette: Palette,
    label: &str,
    daemon_running: bool,
) {
    inline_icon(
        ui,
        IconKind::Power,
        20.0,
        if daemon_running {
            palette.green
        } else {
            palette.muted
        },
    );
    ui.label(
        RichText::new(label)
            .size(16.0)
            .strong()
            .color(palette.ink),
    );
}

/// Power-off/on + explicit restart action buttons for the hero card. The
/// prominent restart badge below appears only while backend.* changes await
/// a daemon restart.
fn power_action_buttons(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    lang: myswitcher_config::UiLanguage,
    daemon_running: bool,
) {
    let restart_clicked = design::secondary_button(
        ui,
        palette,
        bi(lang, "Restart daemon", "Перезапустить демон"),
    )
    .clicked();
    if restart_clicked {
        app.restart_daemon();
    }
    // Exactly one power button: off (secondary) when running, on (primary)
    // when stopped.
    let power_clicked = if daemon_running {
        design::secondary_button(ui, palette, bi(lang, "Power off", "Выключить питание")).clicked()
    } else {
        design::primary_button(ui, palette, bi(lang, "Power on", "Включить питание")).clicked()
    };
    if power_clicked {
        if daemon_running {
            app.power_off();
        } else {
            app.power_on();
        }
    }
}

/// Text width used only to decide the responsive power-row layout; matches
/// the font size passed to [`RichText::size`].
fn text_width(ui: &egui::Ui, palette: Palette, text: &str, size: f32) -> f32 {
    ui.painter()
        .layout_no_wrap(
            text.to_owned(),
            egui::FontId::proportional(size),
            palette.ink,
        )
        .size()
        .x
}

/// Width of a standard pill button (font 14, horizontal padding 20, min 76)
/// as rendered by [`design::primary_button`]/[`design::secondary_button`].
fn button_width(ui: &egui::Ui, palette: Palette, text: &str) -> f32 {
    (text_width(ui, palette, text, 14.0) + 40.0).max(76.0)
}

/// Allocates a small square and paints a vector [`IconKind`] into it
/// (decorative, non-interactive; no emoji glyphs by design).
fn inline_icon(ui: &mut egui::Ui, kind: IconKind, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    design::paint_icon(ui, kind, rect.center(), size, color);
}

/// One quick-stat cell: large accent value with a muted caption below.
fn stat_cell(ui: &mut egui::Ui, palette: Palette, value: String, label: &str) {
    ui.vertical(|ui| {
        ui.label(
            RichText::new(value)
                .size(20.0)
                .strong()
                .color(palette.blue),
        );
        ui.label(RichText::new(label).size(12.0).color(palette.muted));
    });
}

/// Groups the digits of `value` in threes with plain spaces. ASCII-only:
/// unicode thin spaces rendered as tofu in the fallback font (2026-11-06).
fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let total = digits.len();
    let mut out = String::with_capacity(total + total / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (total - index).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// Pill color for the hero power state: green when running with auto-switch
/// on, orange when running but paused (auto-switch off), muted when stopped.
fn power_pill_color(daemon_running: bool, auto_switch: bool, palette: Palette) -> Color32 {
    if !daemon_running {
        palette.muted
    } else if auto_switch {
        palette.green
    } else {
        palette.orange
    }
}

#[cfg(test)]
mod tests {
    use super::{format_count, power_pill_color};
    use crate::theme::LIGHT;

    #[test]
    fn format_count_groups_thousands_with_spaces() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(7), "7");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1 000");
        assert_eq!(format_count(12_345), "12 345");
        assert_eq!(format_count(123_456_789), "123 456 789");
        assert_eq!(format_count(u64::MAX), "18 446 744 073 709 551 615");
    }

    #[test]
    fn power_pill_color_maps_running_paused_stopped() {
        assert_eq!(power_pill_color(false, true, LIGHT), LIGHT.muted);
        assert_eq!(power_pill_color(false, false, LIGHT), LIGHT.muted);
        assert_eq!(power_pill_color(true, true, LIGHT), LIGHT.green);
        assert_eq!(power_pill_color(true, false, LIGHT), LIGHT.orange);
    }
}
