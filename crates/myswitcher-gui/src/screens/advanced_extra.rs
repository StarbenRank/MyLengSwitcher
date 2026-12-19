//! Advanced-extra section of the redesigned GUI: dictionaries, learning,
//! tiny neural model, privacy invariants, debug logging, focus behaviour,
//! custom sound path and per-app profiles.
//!
//! The caller (`screens::advanced::show`) renders this section inside its
//! draft editor: fields mutate `app.config` live and are validated/saved by
//! the Advanced footer ("Apply & Reload" / "Reset draft"). The app-profiles
//! card is an exception: its rows live in `app.app_profiles_draft` (string
//! buffers, parsed only on Apply) and are saved/reloaded by its own buttons.

use std::path::PathBuf;

use eframe::egui::{self, Color32, RichText};
use myswitcher_config::UiLanguage;

use crate::app::MySwitcherGui;
use crate::design::{self, IconKind};
use crate::localize::bi;
use crate::settings;
use crate::theme::Palette;

const DEBUG_LEVELS: &[&str] = &["trace", "debug", "info", "warn", "error", "off"];

/// Field names owned by this section whose values differ between `before`
/// and `after` (stable declaration order). Used by `advanced.rs` for its
/// dirty indicator.
pub(crate) fn draft_changed_fields(before: &myswitcher_config::AppConfig, after: &myswitcher_config::AppConfig) -> Vec<&'static str> {
    let mut fields = Vec::new();
    let (b, a) = (&before.dictionaries, &after.dictionaries);
    if b.enable_external_dicts != a.enable_external_dicts {
        fields.push("dictionaries.enable_external_dicts");
    }
    if b.max_dict_words != a.max_dict_words {
        fields.push("dictionaries.max_dict_words");
    }
    if b.dict_path != a.dict_path {
        fields.push("dictionaries.dict_path");
    }
    let (b, a) = (&before.learning, &after.learning);
    if b.enabled != a.enabled {
        fields.push("learning.enabled");
    }
    if b.max_entries != a.max_entries {
        fields.push("learning.max_entries");
    }
    if b.observe_manual_corrections != a.observe_manual_corrections {
        fields.push("learning.observe_manual_corrections");
    }
    let (b, a) = (&before.tiny_nn, &after.tiny_nn);
    if b.enabled != a.enabled {
        fields.push("tiny_nn.enabled");
    }
    if b.max_samples != a.max_samples {
        fields.push("tiny_nn.max_samples");
    }
    if b.train_on_manual_corrections != a.train_on_manual_corrections {
        fields.push("tiny_nn.train_on_manual_corrections");
    }
    if b.train_on_false_positive_reverts != a.train_on_false_positive_reverts {
        fields.push("tiny_nn.train_on_false_positive_reverts");
    }
    if b.confidence_weight != a.confidence_weight {
        fields.push("tiny_nn.confidence_weight");
    }
    if b.min_samples_before_influence != a.min_samples_before_influence {
        fields.push("tiny_nn.min_samples_before_influence");
    }
    if b.background_training_interval_ms != a.background_training_interval_ms {
        fields.push("tiny_nn.background_training_interval_ms");
    }
    if b.learning_rate != a.learning_rate {
        fields.push("tiny_nn.learning_rate");
    }
    let (b, a) = (&before.privacy, &after.privacy);
    if b.offline_only != a.offline_only {
        fields.push("privacy.offline_only");
    }
    if b.telemetry_enabled != a.telemetry_enabled {
        fields.push("privacy.telemetry_enabled");
    }
    let (b, a) = (&before.debug, &after.debug);
    if b.level != a.level {
        fields.push("debug.level");
    }
    if b.log_to_file != a.log_to_file {
        fields.push("debug.log_to_file");
    }
    if before.sounds.sound_path != after.sounds.sound_path {
        fields.push("sounds.sound_path");
    }
    if before.features.switch_to_en_on_focus != after.features.switch_to_en_on_focus {
        fields.push("features.switch_to_en_on_focus");
    }
    if before.app_profiles != after.app_profiles {
        fields.push("app_profiles");
    }
    fields
}

pub(crate) fn show_section(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    dictionaries_card(app, ui, palette);
    ui.add_space(design::SPACING_MD);
    learning_card(app, ui, palette);
    ui.add_space(design::SPACING_MD);
    tiny_nn_card(app, ui, palette);
    ui.add_space(design::SPACING_MD);
    debug_card(app, ui, palette);
    ui.add_space(design::SPACING_MD);
    focus_and_sound_card(app, ui, palette);
    ui.add_space(design::SPACING_MD);
    privacy_card(app, ui, palette);
    ui.add_space(design::SPACING_MD);
    app_profiles_card(app, ui, palette);
}

fn dictionaries_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    design::card(
        ui,
        palette,
        Some(bi(lang, "Dictionaries", "Словари")),
        |ui| {
            design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "The lexicon is configured at daemon startup: changes apply after Restart daemon.",
                    "Словарь настраивается при старте демона: изменения применяются после перезапуска демона.",
                ),
            );
            ui.add_space(design::SPACING_SM);
            design::toggle_row_with_hint(
                ui,
                palette,
                bi(lang, "Use external dictionaries", "Использовать внешние словари"),
                bi(
                    lang,
                    "When off, only the built-in fallback lexicon is used.",
                    "Когда выключено, используется только встроенный резервный словарь.",
                ),
                &mut app.config.dictionaries.enable_external_dicts,
            );
            ui.add_space(design::SPACING_SM);
            // перенос длинных строк
            // настроек вместо расширения карточки за 520px.
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(bi(lang, "Max words per dictionary", "Максимум слов на словарь"))
                        .size(14.0)
                        .color(palette.ink),
                );
                ui.add(
                    egui::DragValue::new(&mut app.config.dictionaries.max_dict_words)
                        .range(0..=2_000_000)
                        .speed(1.0),
                );
            });
            design::hint_text(
                ui,
                palette,
                bi(lang, "0 = unlimited (default).", "0 = без ограничения (по умолчанию)."),
            );
            ui.add_space(design::SPACING_SM);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(bi(lang, "Extra dictionary directory", "Дополнительный каталог словарей"))
                        .size(14.0)
                        .color(palette.ink),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut app.config.dictionaries.dict_path)
                        .hint_text(bi(lang, "e.g. dictionaries", "например, dictionaries"))
                        .desired_width(ui.available_width().min(260.0)),
                );
            });
            design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Searched before the built-in chain; relative paths resolve against the data directory.",
                    "Ищется раньше встроенной цепочки; относительные пути считаются от каталога данных.",
                ),
            );
        },
    );
}

fn learning_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    design::card(
        ui,
        palette,
        Some(bi(lang, "Learning", "Обучение")),
        |ui| {
            design::toggle_row_with_hint(
                ui,
                palette,
                bi(lang, "Learning enabled", "Обучение включено"),
                bi(
                    lang,
                    "Remember manual choices to improve future suggestions.",
                    "Запоминать ручные выборы для улучшения будущих подсказок.",
                ),
                &mut app.config.learning.enabled,
            );
            ui.add_space(design::SPACING_SM);
            // перенос вместо расширения.
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(bi(lang, "Max learned entries", "Максимум записей обучения"))
                        .size(14.0)
                        .color(palette.ink),
                );
                ui.add(
                    egui::DragValue::new(&mut app.config.learning.max_entries)
                        .range(1..=1_000_000)
                        .speed(1.0),
                );
            });
            ui.add_space(design::SPACING_SM);
            design::toggle_row_with_hint(
                ui,
                palette,
                bi(
                    lang,
                    "Observe manual corrections",
                    "Учитывать ручные исправления",
                ),
                bi(
                    lang,
                    "Store corrections made with the manual hotkey.",
                    "Сохранять исправления, сделанные ручным хоткеем.",
                ),
                &mut app.config.learning.observe_manual_corrections,
            );
        },
    );
}

fn tiny_nn_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    design::card(
        ui,
        palette,
        Some(bi(lang, "Tiny neural model", "Крошечная нейросеть")),
        |ui| {
            design::toggle_row_with_hint(
                ui,
                palette,
                bi(lang, "Tiny model enabled", "Крошечная модель включена"),
                bi(
                    lang,
                    "Local adaptive model that adjusts candidate scores.",
                    "Локальная адаптивная модель, корректирующая оценки кандидатов.",
                ),
                &mut app.config.tiny_nn.enabled,
            );
            ui.add_space(design::SPACING_SM);
            design::toggle_row_with_hint(
                ui,
                palette,
                bi(
                    lang,
                    "Train on manual corrections",
                    "Обучать на ручных исправлениях",
                ),
                bi(
                    lang,
                    "Feed manual conversions into the tiny model.",
                    "Передавать ручные конвертации в крошечную модель.",
                ),
                &mut app.config.tiny_nn.train_on_manual_corrections,
            );
            ui.add_space(design::SPACING_SM);
            design::toggle_row_with_hint(
                ui,
                palette,
                bi(
                    lang,
                    "Train on false-positive reverts",
                    "Обучать на откатах ложных срабатываний",
                ),
                bi(
                    lang,
                    "Learn from reverts of corrections considered wrong.",
                    "Учиться на откатах исправлений, признанных ошибочными.",
                ),
                &mut app.config.tiny_nn.train_on_false_positive_reverts,
            );
            ui.add_space(design::SPACING_SM);
            drag_row(
                ui,
                palette,
                bi(lang, "Max samples", "Максимум примеров"),
                &mut app.config.tiny_nn.max_samples,
                1.0..=100_000.0,
                1.0,
            );
            drag_row(
                ui,
                palette,
                bi(lang, "Min samples before influence", "Минимум примеров до влияния"),
                &mut app.config.tiny_nn.min_samples_before_influence,
                0.0..=100_000.0,
                1.0,
            );
            drag_row(
                ui,
                palette,
                bi(lang, "Confidence weight (0..1)", "Вес уверенности (0..1)"),
                &mut app.config.tiny_nn.confidence_weight,
                0.0..=1.0,
                0.01,
            );
            drag_row(
                ui,
                palette,
                bi(lang, "Learning rate", "Скорость обучения"),
                &mut app.config.tiny_nn.learning_rate,
                0.0001..=1.0,
                0.005,
            );
            drag_row(
                ui,
                palette,
                bi(
                    lang,
                    "Background training interval (ms)",
                    "Интервал фонового обучения (мс)",
                ),
                &mut app.config.tiny_nn.background_training_interval_ms,
                1.0..=3_600_000.0,
                100.0,
            );
            design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "min_samples_before_influence must not exceed max_samples; Apply validates before saving.",
                    "min_samples_before_influence не должен превышать max_samples; «Применить» проверяет значения до сохранения.",
                ),
            );
        },
    );
}

fn debug_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    design::card(
        ui,
        palette,
        Some(bi(lang, "Debug & logs", "Отладка и журналы")),
        |ui| {
            design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Logging is configured at daemon startup: changes apply after Restart daemon. RUST_LOG in the environment takes precedence over the level.",
                    "Журналирование настраивается при старте демона: изменения применяются после перезапуска. RUST_LOG в окружении имеет приоритет над уровнем.",
                ),
            );
            ui.add_space(design::SPACING_SM);
            // перенос вместо расширения.
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(bi(lang, "Log level", "Уровень логов"))
                        .size(14.0)
                        .color(palette.ink),
                );
                let current = app.config.debug.level.clone();
                egui::ComboBox::from_id_salt("advanced_extra_debug_level")
                    .selected_text(current.clone())
                    .show_ui(ui, |ui| {
                        for option in DEBUG_LEVELS {
                            if ui
                                .selectable_label(current == *option, *option)
                                .clicked()
                            {
                                app.config.debug.level = (*option).to_string();
                            }
                        }
                    });
            });
            ui.add_space(design::SPACING_SM);
            design::toggle_row_with_hint(
                ui,
                palette,
                bi(lang, "Write logs to file", "Писать логи в файл"),
                bi(
                    lang,
                    "Writes <state_dir>/logs/myswitcherd.log without needing a terminal.",
                    "Пишет <state_dir>/logs/myswitcherd.log без необходимости открывать терминал.",
                ),
                &mut app.config.debug.log_to_file,
            );
            ui.add_space(design::SPACING_XS);
            design::hint_text(
                ui,
                palette,
                &format!(
                    "{}: {}",
                    bi(lang, "Log file", "Файл логов"),
                    app.paths.log_dir.join("myswitcherd.log").display()
                ),
            );
        },
    );
}

fn focus_and_sound_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    design::card(
        ui,
        palette,
        Some(bi(lang, "Focus & custom sound", "Фокус и свой звук")),
        |ui| {
            design::toggle_row_with_hint(
                ui,
                palette,
                bi(
                    lang,
                    "Switch layout to EN on focus change",
                    "Переключать раскладку на EN при смене фокуса",
                ),
                bi(
                    lang,
                    "X11 only: focus-change events are unavailable on Wayland, so the toggle has no effect there.",
                    "Только X11: на Wayland события смены фокуса недоступны, поэтому там переключатель не действует.",
                ),
                &mut app.config.features.switch_to_en_on_focus,
            );
            ui.add_space(design::SPACING_MD);
            ui.label(
                RichText::new(bi(lang, "Custom sound file", "Свой звуковой файл"))
                    .size(14.0)
                    .color(palette.ink),
            );
            let mut raw = app
                .config
                .sounds
                .sound_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            let response = ui.add(
                egui::TextEdit::singleline(&mut raw)
                    .hint_text(bi(lang, "empty = bundled switch.wav", "пусто = встроенный switch.wav"))
                    // ширина поля не должна
                    // расширять карточку за пределы узкой колонки 520px.
                    .desired_width(ui.available_width().min(320.0)),
            );
            if response.changed() {
                app.config.sounds.sound_path = if raw.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(raw))
                };
            }
            design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Optional RIFF/WAVE file; relative paths resolve against the data directory. The switch sound on/off and volume are on the Features page.",
                    "Необязательный файл RIFF/WAVE; относительный путь считается от каталога данных. Включение звука и громкость — на странице «Функции».",
                ),
            );
        },
    );
}

fn privacy_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    design::card(
        ui,
        palette,
        Some(bi(lang, "Privacy", "Приватность")),
        |ui| {
            privacy_row(
                ui,
                palette,
                lang,
                bi(lang, "Offline only", "Только офлайн"),
                bi(
                    lang,
                    "All processing stays on this computer; no network features exist.",
                    "Вся обработка идёт на этом компьютере; сетевых функций нет.",
                ),
                bi(lang, "always on", "всегда включено"),
                palette.green,
            );
            ui.add_space(design::SPACING_SM);
            privacy_row(
                ui,
                palette,
                lang,
                bi(lang, "Telemetry", "Телеметрия"),
                bi(
                    lang,
                    "No telemetry or analytics are collected.",
                    "Телеметрия и аналитика не собираются.",
                ),
                bi(lang, "always off", "всегда выключена"),
                palette.green,
            );
            design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "These invariants are enforced by config validation and cannot be changed.",
                    "Эти инварианты проверяются валидацией конфига и не могут быть изменены.",
                ),
            );
        },
    );
}

fn privacy_row(
    ui: &mut egui::Ui,
    palette: Palette,
    _lang: UiLanguage,
    label: &str,
    description: &str,
    badge: &str,
    color: Color32,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(label).size(14.0).color(palette.ink));
        design::status_pill(ui, palette, badge, color);
    });
    design::hint_text(ui, palette, description);
}

fn app_profiles_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    design::card(
        ui,
        palette,
        Some(bi(lang, "App profiles", "Профили приложений")),
        |ui| {
            design::hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Per-window delays: the first profile whose match is a case-insensitive substring of the window class or app name overrides the two replacement delays. Use the card buttons to save.",
                    "Задержки для отдельных окон: первый профиль, чей match (без учёта регистра) входит в класс окна или имя приложения, переопределяет две задержки замены. Сохранение — кнопками карточки.",
                ),
            );
            ui.add_space(design::SPACING_SM);
            let mut remove_index = None;
            for (index, draft) in app.app_profiles_draft.iter_mut().enumerate() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("#{}", index + 1))
                            .size(13.0)
                            .color(palette.muted),
                    );
                    ui.label(RichText::new("match").size(12.0).color(palette.muted));
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.r#match)
                            .hint_text("konsole / firefox")
                            .desired_width(160.0),
                    );
                    ui.label(
                        RichText::new(bi(lang, "inject ms", "задержка мс"))
                            .size(12.0)
                            .color(palette.muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.injection_delay_ms)
                            .desired_width(64.0),
                    );
                    ui.label(
                        RichText::new(bi(lang, "switch ms", "переключение мс"))
                            .size(12.0)
                            .color(palette.muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut draft.layout_switch_delay_ms)
                            .desired_width(64.0),
                    );
                    if design::icon_button(
                        ui,
                        palette,
                        IconKind::Trash,
                        bi(lang, "Remove profile", "Удалить профиль"),
                    )
                    .clicked()
                    {
                        remove_index = Some(index);
                    }
                });
            }
            if let Some(index) = remove_index {
                app.app_profiles_draft.remove(index);
            }
            if app.app_profiles_draft.is_empty() {
                design::hint_text(ui, palette, bi(lang, "No profiles configured.", "Профили не заданы."));
            }
            ui.add_space(design::SPACING_SM);
            ui.horizontal_wrapped(|ui| {
                if design::secondary_button(
                    ui,
                    palette,
                    bi(lang, "Add profile", "Добавить профиль"),
                )
                .clicked()
                {
                    let blank = settings::blank_profile_draft(
                        app.config.engine.timings.per_char_delay_ms,
                        app.config.engine.timings.layout_activation_to_backspaces_ms,
                    );
                    app.app_profiles_draft.push(blank);
                }
                if design::primary_button(
                    ui,
                    palette,
                    bi(lang, "Apply profiles", "Применить профили"),
                )
                .clicked()
                {
                    app.apply_app_profiles_draft();
                }
                if design::secondary_button(
                    ui,
                    palette,
                    bi(lang, "Reset profiles", "Сбросить профили"),
                )
                .clicked()
                {
                    app.reset_app_profiles_draft();
                }
            });
        },
    );
}

fn drag_row<T: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    palette: Palette,
    label: &str,
    value: &mut T,
    range: std::ops::RangeInclusive<f64>,
    speed: f64,
) {
    // перенос вместо расширения.
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(label).size(14.0).color(palette.ink));
        ui.add(egui::DragValue::new(value).range(range).speed(speed));
    });
}

#[cfg(test)]
mod tests {
    use super::{draft_changed_fields, DEBUG_LEVELS};
    use myswitcher_config::{AppConfig, AppProfile};

    #[test]
    fn extra_draft_changed_fields_reports_each_created_field() {
        let base = AppConfig::default();
        assert!(draft_changed_fields(&base, &base).is_empty());

        let mut cfg = base.clone();
        cfg.dictionaries.max_dict_words = 10;
        assert_eq!(draft_changed_fields(&base, &cfg), vec!["dictionaries.max_dict_words"]);

        let mut cfg = base.clone();
        cfg.learning.enabled = !base.learning.enabled;
        assert_eq!(draft_changed_fields(&base, &cfg), vec!["learning.enabled"]);

        let mut cfg = base.clone();
        cfg.tiny_nn.learning_rate += 0.01;
        assert_eq!(draft_changed_fields(&base, &cfg), vec!["tiny_nn.learning_rate"]);

        let mut cfg = base.clone();
        cfg.debug.level = "debug".to_string();
        assert_eq!(draft_changed_fields(&base, &cfg), vec!["debug.level"]);

        let mut cfg = base.clone();
        cfg.sounds.sound_path = Some(std::path::PathBuf::from("/tmp/s.wav"));
        assert_eq!(draft_changed_fields(&base, &cfg), vec!["sounds.sound_path"]);

        let mut cfg = base.clone();
        cfg.features.switch_to_en_on_focus = true;
        assert_eq!(
            draft_changed_fields(&base, &cfg),
            vec!["features.switch_to_en_on_focus"]
        );

        let mut cfg = base.clone();
        cfg.app_profiles.push(AppProfile {
            r#match: "kitty".to_string(),
            injection_delay_ms: 20,
            layout_switch_delay_ms: 15,
        });
        assert_eq!(draft_changed_fields(&base, &cfg), vec!["app_profiles"]);
    }

    #[test]
    fn debug_level_options_match_config_validation() {
        for level in DEBUG_LEVELS {
            let mut cfg = AppConfig::default();
            cfg.debug.level = (*level).to_string();
            cfg.validate().unwrap_or_else(|error| panic!("{level} must validate: {error}"));
        }
    }
}
