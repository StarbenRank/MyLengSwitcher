//! Features screen of the redesigned GUI: the frequent user-facing controls
//! (interface, core toggles, mid-word/capture, sounds/notifications) plus the
//! exceptions-apps and user-rules editors.
//!
//! Every control writes through the standard path: mutate `app.config`
//! (via [`crate::settings`] helpers or direct fields) then call
//! [`MySwitcherGui::save_config_and_reload`], which merge-saves against the
//! snapshot (race C2) and reloads the daemon. The one exception is
//! `backend.capture_mode`: a running daemon rejects it on `ReloadConfig`, so
//! it goes through [`MySwitcherGui::save_config_merged`] and the restart
//! badge below offers the daemon restart instead.
//!
//! The app shell wraps the central content in a `ScrollArea`, so this module
//! never creates its own. All strings are bilingual via
//! [`crate::localize::bi`]/[`crate::localize::tr`]; icons are painter-drawn
//! (no emoji glyphs).
use eframe::egui::{self, Color32, Key, RichText, Sense};
use myswitcher_config::{AppConfig, CaptureMode, GuiTheme, UiLanguage};
use myswitcher_core::UserRuleTarget;

use crate::app::{MessageType, MySwitcherGui};
use crate::design::{self, IconKind};
use crate::localize::{bi, tr};
use crate::settings;
use crate::theme::Palette;

/// Drag range (ms) for `features.singleshift_window_ms` (`> 0` is required by
/// `config_bridge::validate_draft`; the drag clamps input, typed values are
/// caught by validation on commit).
const SINGLESHIFT_WINDOW_RANGE: std::ops::RangeInclusive<f64> = 50.0..=5000.0;
/// Drag range (ms) for `notifications.timeout_ms` (`> 0` and within the DBus
/// `expire_timeout` i32 — see `AppConfig::validate`).
const NOTIFICATION_TIMEOUT_RANGE: std::ops::RangeInclusive<f64> = 250.0..=30000.0;
/// Drag range for `sounds.volume` (0–100, see `AppConfig::validate`).
const VOLUME_RANGE: std::ops::RangeInclusive<u8> = 0..=100;

pub(crate) fn show(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    ui.add_space(design::SPACING_SM);
    interface_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    startup_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    core_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    midword_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    sounds_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    exceptions_card(app, ui, palette, lang);
    ui.add_space(design::SPACING_MD);
    user_rules_card(app, ui, palette, lang);
}

// ---------------------------------------------------------------------------
// Cards
// ---------------------------------------------------------------------------

/// Language and theme: GUI-only settings (merge-save, no daemon reload).
fn interface_card(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    lang: UiLanguage,
) {
    design::card(
        ui,
        palette,
        Some(bi(lang, "Interface", "Интерфейс")),
        |ui| {
            // в узкой колонке 520px строка
            // «метка + segmented» шире карточки и обрезала кнопки. Метка и
            // переключатель стекируются: метка на своей строке, segmented —
            // на всю ширину карточки.
            ui.label(
                RichText::new(tr(lang, "interface_language"))
                    .size(14.0)
                    .color(palette.ink),
            );
            let mut language = app.config.gui.language;
            if design::segmented(
                ui,
                palette,
                &mut language,
                &[(UiLanguage::English, "English"), (UiLanguage::Russian, "Русский")],
            ) {
                app.set_language(language);
            }
            ui.add_space(design::SPACING_SM);
            ui.label(
                RichText::new(tr(lang, "theme"))
                    .size(14.0)
                    .color(palette.ink),
            );
            let mut theme = app.config.gui.theme;
            if design::segmented(
                ui,
                palette,
                &mut theme,
                &[
                    (GuiTheme::System, tr(lang, "theme_system")),
                    (GuiTheme::Dark, tr(lang, "theme_dark")),
                    (GuiTheme::Light, tr(lang, "theme_light")),
                ],
            ) {
                app.set_theme(theme);
            }
            ui.add_space(design::SPACING_XS);
            design::hint_text(ui, palette, tr(lang, "theme_hint"));
        },
    );
}

/// Startup & window behaviour: GUI XDG autostart, daemon service autostart
/// and close-to-tray. Kept outside onboarding so both controls stay reachable
/// after the wizard was finished or skipped.
fn startup_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(
        ui,
        palette,
        Some(bi(lang, "Startup & window", "Запуск и окно")),
        |ui| {
            let mut gui_autostart = app.gui_autostart_enabled();
            if design::toggle_row_with_hint(
                ui,
                palette,
                bi(
                    lang,
                    "Start MySwitcher GUI at login",
                    "Запускать GUI MySwitcher при входе в систему",
                ),
                bi(
                    lang,
                    "Adds an XDG autostart entry; the GUI starts minimized in the tray.",
                    "Добавляет XDG-запись автозапуска; GUI стартует свёрнутым в трей.",
                ),
                &mut gui_autostart,
            ) {
                let _ = app.set_gui_autostart(gui_autostart);
            }

            ui.add_space(design::SPACING_MD);
            let mut daemon_autostart = app.service_status.enabled;
            if design::toggle_row_with_hint(
                ui,
                palette,
                bi(
                    lang,
                    "Start the daemon service at login",
                    "Запускать сервис демона при входе в систему",
                ),
                bi(
                    lang,
                    "Enables/disables the systemd user service myswitcherd; the installer enables it on a fresh install.",
                    "Включает/выключает пользовательский systemd-сервис myswitcherd; установщик включает его при установке.",
                ),
                &mut daemon_autostart,
            ) {
                let result = if daemon_autostart {
                    app.enable_autostart()
                } else {
                    app.disable_autostart()
                };
                if let Err(error) = result {
                    app.message = format!("{error:#}");
                    app.message_type = MessageType::Error;
                }
            }

            ui.add_space(design::SPACING_MD);
            let mut close_to_tray = app.gui_state.close_to_tray;
            if design::toggle_row_with_hint(
                ui,
                palette,
                bi(
                    lang,
                    "Close window to tray",
                    "Закрывать окно в трей",
                ),
                bi(
                    lang,
                    "The close button hides the window and keeps MySwitcher in the tray; exit via tray Quit. Works on Wayland via a background tray process.",
                    "Кнопка закрытия прячет окно и оставляет MySwitcher в трее; выход — «Выход» в меню трея. На Wayland работает через фоновый tray-процесс.",
                ),
                &mut close_to_tray,
            ) {
                app.gui_state.close_to_tray = close_to_tray;
                let _ = app.save_gui_state();
            }
        },
    );
}

/// Core conversion toggles: auto-switch (daemon-owned intent), typo/case/yo
/// fixes, manual-in-terminal, Singleshift (+ window), DoubleShift master and
/// selection, pure relayout for selection.
fn core_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(ui, palette, Some(bi(lang, "Core", "Основное")), |ui| {
        // Auto-switch is daemon-owned: the intent goes through IPC while the
        // daemon is alive (the offline owned-path write is handled inside the
        // method) — never a direct config write from the screen.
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
            if let Err(message) = app.set_auto_switch_intent(auto_on) {
                app.message = message;
                app.message_type = MessageType::Error;
            }
        }
        ui.add_space(design::SPACING_MD);

        // Typo/case/yo go through FeatureToggle: it writes the authoritative
        // general.* field and clears any engine override, so the toggle
        // always wins over a pinned `[engine]` value.
        feature_toggle(
            app,
            ui,
            palette,
            settings::FeatureToggle::TypoFix,
            bi(lang, "Typo fix", "Исправление опечаток"),
            bi(
                lang,
                "Fix words typed in the wrong layout using the dictionaries",
                "Исправлять слова, набранные в неверной раскладке, по словарям",
            ),
            "autocorrect_setting_saved",
        );
        ui.add_space(design::SPACING_MD);
        feature_toggle(
            app,
            ui,
            palette,
            settings::FeatureToggle::CaseFix,
            bi(lang, "Case fix", "Исправление регистра"),
            bi(
                lang,
                "Restore the letter case lost to a layout switch",
                "Восстанавливать регистр букв, потерянный при смене раскладки",
            ),
            "settings_saved",
        );
        ui.add_space(design::SPACING_MD);
        feature_toggle(
            app,
            ui,
            palette,
            settings::FeatureToggle::Yofication,
            bi(lang, "Yofication", "Ёфикация"),
            bi(
                lang,
                "Use «ё» where the dictionary says so",
                "Использовать «ё» там, где это следует из словаря",
            ),
            "settings_saved",
        );
        ui.add_space(design::SPACING_MD);

        plain_toggle(
            app,
            ui,
            palette,
            bi(
                lang,
                "Allow manual conversions in terminals",
                "Разрешать ручные замены в терминалах",
            ),
            bi(
                lang,
                "Manual hotkey conversions stay enabled in terminal windows",
                "Ручные замены по хоткею остаются доступны в окнах терминалов",
            ),
            |config| &mut config.general.allow_manual_in_terminal,
            "settings_saved",
        );
        ui.add_space(design::SPACING_MD);

        let mut single_on = app.config.features.singleshift;
        if design::toggle_row_with_hint(
            ui,
            palette,
            bi(lang, "Single Shift (experimental)", "Single Shift (экспериментально)"),
            bi(
                lang,
                "One lone Shift tap converts the last word",
                "Одиночный тап Shift исправляет последнее слово",
            ),
            &mut single_on,
        ) {
            app.config.features.singleshift = single_on;
            app.save_config_and_reload("single_shift_setting_saved");
        }
        ui.add_space(design::SPACING_SM);
        number_row(
            app,
            ui,
            palette,
            bi(lang, "Single Shift window (ms)", "Окно Single Shift (мс)"),
            bi(
                lang,
                "How long a lone Shift tap waits for the last word to convert",
                "Как долго одиночный тап Shift ждёт конвертации последнего слова",
            ),
            |config| config.features.singleshift_window_ms,
            |config, value| config.features.singleshift_window_ms = value,
            SINGLESHIFT_WINDOW_RANGE,
            10.0,
            "single_shift_setting_saved",
        );
        ui.add_space(design::SPACING_MD);

        plain_toggle(
            app,
            ui,
            palette,
            "Double Shift",
            bi(
                lang,
                "Double Shift converts the last word or the selected text",
                "Двойной Shift исправляет последнее слово или выделенный текст",
            ),
            |config| &mut config.features.double_shift_enabled,
            "double_shift_setting_saved",
        );
        ui.add_space(design::SPACING_MD);
        plain_toggle(
            app,
            ui,
            palette,
            bi(lang, "Double Shift on selection", "Double Shift по выделению"),
            bi(
                lang,
                "Convert the selected text on Double Shift",
                "Исправлять выделенный текст по двойному Shift",
            ),
            |config| &mut config.features.doubleshift_selection,
            "shift_selection_setting_saved",
        );
        ui.add_space(design::SPACING_MD);
        plain_toggle(
            app,
            ui,
            palette,
            bi(
                lang,
                "Pure relayout for selection",
                "Чистое перекладывание для выделения",
            ),
            bi(
                lang,
                "Convert selection strictly by the key table, keeping spaces and case",
                "Исправлять выделение строго по таблице клавиш, сохраняя пробелы и регистр",
            ),
            |config| &mut config.features.selection_pure_relayout,
            "settings_saved",
        );
    });
}

/// Mid-word conversion (direct and shadow) and the evdev capture mode with
/// the restart-required badge: `backend.capture_mode` cannot be applied by a
/// running daemon via `ReloadConfig`.
fn midword_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(
        ui,
        palette,
        Some(bi(lang, "Mid-word & capture", "Середина слова и захват")),
        |ui| {
            plain_toggle(
                app,
                ui,
                palette,
                bi(
                    lang,
                    "Mid-word conversion",
                    "Конвертация в середине слова",
                ),
                bi(
                    lang,
                    "Fix a wrong-layout word in the middle of typing",
                    "Исправлять слово в неверной раскладке посреди набора",
                ),
                |config| &mut config.features.midword_enabled,
                "settings_saved",
            );
            ui.add_space(design::SPACING_MD);
            plain_toggle(
                app,
                ui,
                palette,
                bi(lang, "Shadow mode", "Теневой режим"),
                bi(
                    lang,
                    "Logs metadata only and never changes text; wins when both are on",
                    "Только пишет метаданные в журнал и не меняет текст; при включённых обоих режимах приоритет у неё",
                ),
                |config| &mut config.features.midword_shadow,
                "settings_saved",
            );
            ui.add_space(design::SPACING_MD);

            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(bi(lang, "Capture mode", "Режим захвата"))
                        .size(14.0)
                        .color(palette.ink),
                );
                let mut capture = app.config.backend.capture_mode;
                if design::segmented(
                    ui,
                    palette,
                    &mut capture,
                    &[(CaptureMode::Passive, "Passive"), (CaptureMode::Grab, "Grab")],
                ) {
                    app.config.backend.capture_mode = capture;
                    save_capture_mode(app);
                }
            });
            design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "passive observes keyboards without EVIOCGRAB (input cannot stall); grab seizes devices and can absorb system hotkeys.",
                    "passive наблюдает клавиатуры без EVIOCGRAB (ввод не может застрять); grab изымает устройства и может поглощать системные хоткеи.",
                ),
            );
            restart_badge(app, ui, palette, lang);
        },
    );
}

/// Switch sound and manual-conversion notification.
fn sounds_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(
        ui,
        palette,
        Some(bi(lang, "Sound & notifications", "Звук и уведомления")),
        |ui| {
            feature_toggle(
                app,
                ui,
                palette,
                settings::FeatureToggle::Sounds,
                bi(lang, "Switch sound", "Звук замены"),
                bi(
                    lang,
                    "Play a sound after a replacement",
                    "Звук после замены раскладки",
                ),
                "settings_saved",
            );
            ui.add_space(design::SPACING_SM);
            volume_row(
                app,
                ui,
                palette,
                bi(lang, "Volume", "Громкость"),
                bi(lang, "Sound volume, 0–100", "Громкость звука, 0–100"),
            );
            ui.add_space(design::SPACING_MD);
            feature_toggle(
                app,
                ui,
                palette,
                settings::FeatureToggle::Notifications,
                bi(lang, "Switch notification", "Уведомление о замене"),
                bi(
                    lang,
                    "Popup on manual conversions",
                    "Попап при ручных заменах",
                ),
                "settings_saved",
            );
            ui.add_space(design::SPACING_SM);
            number_row(
                app,
                ui,
                palette,
                bi(
                    lang,
                    "Notification timeout (ms)",
                    "Время показа уведомления (мс)",
                ),
                bi(
                    lang,
                    "How long the popup stays visible",
                    "Как долго попап остаётся на экране",
                ),
                |config| config.notifications.timeout_ms,
                |config, value| config.notifications.timeout_ms = value,
                NOTIFICATION_TIMEOUT_RANGE,
                50.0,
                "settings_saved",
            );
        },
    );
}

/// Exceptions-apps editor: apps where automatic corrections are disabled.
/// The saved list is tucked into a collapsed header so the screen stays
/// minimal; the add row is always visible.
fn exceptions_card(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    lang: UiLanguage,
) {
    design::card(ui, palette, Some(tr(lang, "app_exceptions")), |ui| {
        design::hint_text(ui, palette, tr(lang, "app_exceptions_subtitle"));
        ui.add_space(design::SPACING_SM);
        // перенос строки добавления вместо
        // расширения карточки за пределы 520px.
        ui.horizontal_wrapped(|ui| {
            let response = ui.add(
                egui::TextEdit::singleline(&mut app.new_exception_app)
                    .hint_text(tr(lang, "window_class_hint"))
                    .desired_width(ui.available_width().min(220.0)),
            );
            let submitted =
                response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
            if design::primary_button(ui, palette, tr(lang, "add")).clicked() || submitted {
                submit_exception_app(app);
            }
        });
        ui.add_space(design::SPACING_SM);
        let apps = app.config.exceptions.apps.clone();
        if apps.is_empty() {
            design::hint_text(ui, palette, tr(lang, "no_exceptions"));
            return;
        }
        egui::CollapsingHeader::new(
            RichText::new(bi(lang, "Configured apps", "Заданные приложения"))
                .size(14.0)
                .color(palette.ink),
        )
        .default_open(false)
        .show(ui, |ui| {
            for app_name in apps {
                // long configured app names must wrap
                // instead of sharing a non-wrapping right_to_left row with
                // the remove button at narrow widths.
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&app_name).size(14.0).color(palette.ink))
                            .wrap(),
                    );
                    if design::icon_button(
                        ui,
                        palette,
                        IconKind::Trash,
                        bi(lang, "Remove", "Удалить"),
                    )
                    .clicked()
                    {
                        remove_exception(app, &app_name);
                    }
                });
            }
        });
    });
}

/// User-rules editor (forced word replacements). Rules are daemon-owned:
/// add/remove/list go over IPC (`app.add_user_rule`/`remove_user_rule`
/// refresh the cache themselves), no config write here.
fn user_rules_card(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    lang: UiLanguage,
) {
    design::card(ui, palette, Some(tr(lang, "user_rules")), |ui| {
        design::hint_text(ui, palette, tr(lang, "user_rules_subtitle"));
        ui.add_space(design::SPACING_SM);
        // перенос строки добавления вместо
        // расширения карточки за пределы 520px.
        ui.horizontal_wrapped(|ui| {
            let response = ui.add(
                egui::TextEdit::singleline(&mut app.new_rule_word)
                    .hint_text(tr(lang, "rule_word_hint"))
                    .desired_width(ui.available_width().min(160.0)),
            );
            let submitted =
                response.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter));
            let mut target = app.new_rule_target;
            if design::segmented(
                ui,
                palette,
                &mut target,
                &[(UserRuleTarget::Ru, "RU"), (UserRuleTarget::En, "EN")],
            ) {
                app.new_rule_target = target;
            }
            if design::primary_button(ui, palette, tr(lang, "add")).clicked() || submitted {
                app.add_user_rule();
            }
        });
        ui.add_space(design::SPACING_SM);
        match app.user_rules.clone() {
            Some(rules) => {
                let mut rules = rules;
                settings::sort_rules_for_display(&mut rules);
                if rules.is_empty() {
                    design::hint_text(ui, palette, tr(lang, "no_rules"));
                    return;
                }
                egui::CollapsingHeader::new(
                    RichText::new(bi(lang, "Saved rules", "Сохранённые правила"))
                        .size(14.0)
                        .color(palette.ink),
                )
                .default_open(false)
                .show(ui, |ui| {
                    for rule in rules {
                        // long rule words plus pill and
                        // remove button wrap within the card at 520px.
                        ui.horizontal_wrapped(|ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&rule.word).size(14.0).color(palette.ink),
                                )
                                .wrap(),
                            );
                            design::status_pill(
                                ui,
                                palette,
                                target_label(lang, rule.target),
                                target_color(rule.target, palette),
                            );
                            if design::icon_button(
                                ui,
                                palette,
                                IconKind::Trash,
                                bi(lang, "Remove rule", "Удалить правило"),
                            )
                            .clicked()
                            {
                                app.remove_user_rule(&rule.word);
                            }
                        });
                    }
                });
            }
            None => {
                design::hint_text(ui, palette, tr(lang, "rules_list_unavailable"));
                if design::secondary_button(ui, palette, tr(lang, "retry")).clicked() {
                    if let Err(error) = app.refresh_user_rules() {
                        app.message = error.to_string();
                        app.message_type = MessageType::Error;
                    }
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Row helpers
// ---------------------------------------------------------------------------

/// Feature toggle row backed by [`crate::settings::FeatureToggle`] (effective
/// value display + authoritative write clearing engine overrides).
fn feature_toggle(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    toggle: settings::FeatureToggle,
    label: &'static str,
    hint: &'static str,
    success_key: &'static str,
) {
    let mut on = toggle.get(&app.config);
    if design::toggle_row_with_hint(ui, palette, label, hint, &mut on) {
        toggle.set(&mut app.config, on);
        app.save_config_and_reload(success_key);
    }
}

/// Toggle row for a plain config bool addressed by a field accessor.
fn plain_toggle(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    label: &'static str,
    hint: &'static str,
    field: fn(&mut AppConfig) -> &mut bool,
    success_key: &'static str,
) {
    let mut on = *field(&mut app.config);
    if design::toggle_row_with_hint(ui, palette, label, hint, &mut on) {
        *field(&mut app.config) = on;
        app.save_config_and_reload(success_key);
    }
}

/// Numeric drag row with commit-on-edit-end: the value updates the draft
/// (`app.config`) live while the edit gesture runs, and the validated save +
/// daemon reload happen once when the gesture ends (drag released or text
/// field defocused) — dragging does not spam `ReloadConfig`. Validation
/// failures revert the edit and land in the message banner; the invalid
/// value never reaches disk.
// Помощник строки-редактора: 10 параметров — это «строка настроек» целиком
// (доступ к полю, диапазон, скорость, подписи); группировка в структуру
// усложнила бы все вызовы без выигрыша.
#[allow(clippy::too_many_arguments)]
fn number_row<T: egui::emath::Numeric>(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    label: &'static str,
    hint: &'static str,
    get: fn(&AppConfig) -> T,
    set: fn(&mut AppConfig, T),
    range: std::ops::RangeInclusive<f64>,
    speed: f64,
    success_key: &'static str,
) {
    let mut value = get(&app.config);
    // перенос вместо расширения карточки.
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(label).size(14.0).color(palette.ink));
        let response = ui.add(egui::DragValue::new(&mut value).range(range).speed(speed));
        if response.changed() {
            set(&mut app.config, value);
        }
        let edit_ended = response.drag_stopped() || response.lost_focus();
        let dirty = get(&app.config) != get(&app.config_snapshot);
        if edit_ended && dirty {
            save_validated(app, success_key);
        }
    });
    if !hint.is_empty() {
        design::hint_text(ui, palette, hint);
    }
}

/// Volume slider (0–100) with the same commit-on-edit-end semantics as
/// [`number_row`].
fn volume_row(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    label: &'static str,
    hint: &'static str,
) {
    let mut volume = app.config.sounds.volume;
    // перенос вместо расширения карточки.
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(label).size(14.0).color(palette.ink));
        let response = ui.add(egui::Slider::new(&mut volume, VOLUME_RANGE));
        if response.changed() {
            app.config.sounds.volume = volume;
        }
        let edit_ended = response.drag_stopped() || response.lost_focus();
        let dirty = app.config.sounds.volume != app.config_snapshot.sounds.volume;
        if edit_ended && dirty {
            save_validated(app, "settings_saved");
        }
    });
    design::hint_text(ui, palette, hint);
}

/// Validates the draft and saves + reloads the daemon. On validation error
/// the draft is reverted to the snapshot (nothing reaches disk) and the
/// reason lands in the shared message banner.
fn save_validated(app: &mut MySwitcherGui, success_key: &'static str) {
    if let Err(error) = crate::config_bridge::validate_draft(&app.config) {
        let lang = app.config.gui.language;
        app.config = app.config_snapshot.clone();
        app.message = format!(
            "{}{error:#}",
            bi(
                lang,
                "Invalid value — the edit was reverted: ",
                "Недопустимое значение — правка отменена: ",
            )
        );
        app.message_type = MessageType::Error;
        return;
    }
    app.save_config_and_reload(success_key);
}

/// Persists a capture-mode change. `backend.capture_mode` is rejected by the
/// daemon's `ReloadConfig`, so the save is merge-only
/// ([`MySwitcherGui::save_config_merged`], which also maintains
/// `app.restart_required`); the restart badge offers the restart.
fn save_capture_mode(app: &mut MySwitcherGui) {
    let lang = app.config.gui.language;
    match app.save_config_merged() {
        Ok(()) => {
            app.message = bi(
                lang,
                "Capture mode saved — restart the daemon to apply it.",
                "Режим захвата сохранён — для применения перезапустите демон.",
            )
            .to_string();
            app.message_type = MessageType::Success;
        }
        Err(error) => {
            app.message = tr(lang, "settings_save_failed").replace("{error}", &format!("{error:#}"));
            app.message_type = MessageType::Error;
        }
    }
}

/// Restart-required badge for backend changes: lists the pending fields and
/// offers the daemon restart. `app.restart_required` is the authoritative
/// list maintained by saves/restarts; the pure snapshot diff also catches
/// unsaved in-flight edits.
fn restart_badge(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    let mut fields: Vec<String> = app.restart_required.clone();
    for field in pending_restart_fields(&app.config_snapshot, &app.config) {
        if !fields.iter().any(|existing| existing == field) {
            fields.push(field.to_string());
        }
    }
    if fields.is_empty() {
        return;
    }
    ui.add_space(design::SPACING_SM);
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
    design::hint_text(
        ui,
        palette,
        &format!(
            "{}: {}",
            bi(lang, "Changed fields", "Изменённые поля"),
            fields.join(", ")
        ),
    );
    ui.add_space(design::SPACING_XS);
    if design
        ::primary_button(ui, palette, bi(lang, "Restart daemon", "Перезапустить демон"))
        .clicked()
    {
        app.restart_daemon();
    }
}

/// Adds an app to `exceptions.apps` and persists. The specific AddResult
/// message replaces the generic "Settings saved." only when the whole
/// save+reload path succeeded, so daemon reload failures stay visible.
fn submit_exception_app(app: &mut MySwitcherGui) {
    let lang = app.config.gui.language;
    match settings::add_exception_app(&mut app.config, &app.new_exception_app) {
        settings::AddResult::Added => {
            app.new_exception_app.clear();
            app.save_config_and_reload("settings_saved");
            if app.message_type == MessageType::Success {
                app.message = tr(lang, "exception_added").to_string();
            }
        }
        settings::AddResult::Duplicate => {
            app.message = tr(lang, "exception_duplicate").to_string();
            app.message_type = MessageType::Error;
        }
        settings::AddResult::Empty => {
            app.message = tr(lang, "exception_empty").to_string();
            app.message_type = MessageType::Error;
        }
    }
}

/// Removes an app from `exceptions.apps` and persists (same message policy
/// as [`submit_exception_app`]).
fn remove_exception(app: &mut MySwitcherGui, app_name: &str) {
    let lang = app.config.gui.language;
    if settings::remove_exception_app(&mut app.config, app_name) {
        app.save_config_and_reload("settings_saved");
        if app.message_type == MessageType::Success {
            app.message = tr(lang, "exception_removed").to_string();
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested without a display)
// ---------------------------------------------------------------------------

/// Pure helper: backend config fields changed against the snapshot — a
/// restart is needed before the daemon can apply them.
fn pending_restart_fields(snapshot: &AppConfig, current: &AppConfig) -> Vec<&'static str> {
    crate::config_bridge::restart_required_fields(snapshot, current)
}

/// Label of a user-rule target pill (bilingual).
fn target_label(lang: UiLanguage, target: UserRuleTarget) -> &'static str {
    match target {
        UserRuleTarget::Ru => bi(lang, "to ru", "в ru"),
        UserRuleTarget::En => bi(lang, "to en", "в en"),
    }
}

/// Pill color of a user-rule target: blue for ru, green for en.
fn target_color(target: UserRuleTarget, palette: Palette) -> Color32 {
    match target {
        UserRuleTarget::Ru => palette.blue,
        UserRuleTarget::En => palette.green,
    }
}

/// Allocates a small square and paints a vector [`IconKind`] into it
/// (decorative, non-interactive; no emoji glyphs by design).
fn inline_icon(ui: &mut egui::Ui, kind: IconKind, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    design::paint_icon(ui, kind, rect.center(), size, color);
}

#[cfg(test)]
mod tests {
    use super::{pending_restart_fields, target_color, target_label};
    use crate::theme::LIGHT;
    use myswitcher_config::{AppConfig, CaptureMode, UiLanguage};
    use myswitcher_core::UserRuleTarget;

    #[test]
    fn unchanged_config_has_no_pending_restart_fields() {
        let config = AppConfig::default();
        assert!(pending_restart_fields(&config, &config).is_empty());
    }

    #[test]
    fn capture_mode_change_is_pending_restart_and_volume_change_is_not() {
        let base = AppConfig::default();

        let mut capture = base.clone();
        capture.backend.capture_mode = CaptureMode::Grab;
        assert_eq!(
            pending_restart_fields(&base, &capture),
            vec!["backend.capture_mode"],
            "capture mode cannot be applied by ReloadConfig and must request a restart"
        );

        let mut volume = base.clone();
        volume.sounds.volume = 77;
        assert!(pending_restart_fields(&base, &volume).is_empty());
    }

    #[test]
    fn target_labels_are_bilingual_and_colors_differ_by_target() {
        assert_eq!(target_label(UiLanguage::English, UserRuleTarget::Ru), "to ru");
        assert_eq!(target_label(UiLanguage::Russian, UserRuleTarget::Ru), "в ru");
        assert_eq!(target_color(UserRuleTarget::Ru, LIGHT), LIGHT.blue);
        assert_eq!(target_color(UserRuleTarget::En, LIGHT), LIGHT.green);
        assert_ne!(
            target_color(UserRuleTarget::Ru, LIGHT),
            target_color(UserRuleTarget::En, LIGHT)
        );
    }
}
