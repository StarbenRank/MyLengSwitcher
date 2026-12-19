//! Advanced screen: draft-style editing of every remaining `AppConfig` field
//! (general/engine thresholds and overrides, pair dictionary, noise gate,
//! engine timings, hotkeys with DoubleShift timings, backend selection with
//! device/window lists, exceptions), grouped into soft-touch cards.
//!
//! The screen edits `app.config` as a draft; nothing is written until
//! `Apply & Reload` validates the draft via `config_bridge::validate_draft`
//! and saves it with `save_config_and_reload`. `backend.*` changes cannot be
//! applied by the daemon's `ReloadConfig`, so they are saved with
//! `save_config_merged` and surfaced as a restart-required badge instead of a
//! false reload error.
use std::ops::RangeInclusive;
use std::path::PathBuf;

use eframe::egui;
use myswitcher_config::{AppConfig, BackendMode, CaptureMode, UiLanguage};

use crate::app::{MessageType, MySwitcherGui};
use crate::design::{
    card, hint_text, icon_button, paint_icon, primary_button, secondary_button, segmented,
    status_pill, toggle_row_with_hint, toggle_switch, IconKind, SPACING_MD, SPACING_SM,
};
use crate::localize::{bi, bool_word, tr};
use crate::theme::Palette;

/// Canonical `backend.wayland_method` choices (`AppConfig::validate` also
/// accepts underscore spellings; the combo keeps the dashed canonical form).
const WAYLAND_METHODS: &[&str] = &[
    "auto",
    "kde-dbus",
    "gnome",
    "sway-ipc",
    "hyprland-ipc",
    "evdev",
];

/// Hotkey choices (mirror the legacy hotkeys card in `app.rs`).
const CONVERT_LAST_WORD_OPTIONS: &[&str] =
    &["Pause", "Ctrl+Pause", "Alt+Pause", "Shift+Pause", "DoubleShift"];
const CONVERT_SELECTION_OPTIONS: &[&str] = &["Ctrl+Pause", "Alt+Pause", "Shift+Pause", "Pause"];
const TOGGLE_AUTO_OPTIONS: &[&str] = &["Ctrl+Shift+Space", "Ctrl+Space", "Shift", "Caps Lock"];
const SWITCH_LAYOUT_OPTIONS: &[&str] = &["Alt+Shift", "Ctrl+Shift", "Shift", "Caps Lock"];

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested below without a display)
// ---------------------------------------------------------------------------

/// Resolves an optional engine override: `Some` wins, otherwise the
/// `[general]` value applies (the same rule as `AppConfig::engine_config`).
fn effective_override<T: Copy>(override_value: Option<T>, general_value: T) -> T {
    override_value.unwrap_or(general_value)
}

/// Inline DoubleShift timing constraint check mirroring `AppConfig::validate`:
/// window/gap/hold must be positive and the gap must not exceed the window.
fn splitshift_timings_error(
    window_ms: u64,
    min_gap_ms: u64,
    hold_cancel_ms: u64,
) -> Option<&'static str> {
    if window_ms == 0 {
        Some("hotkeys.timings.splitshift_window_ms must be > 0")
    } else if min_gap_ms == 0 {
        Some("hotkeys.timings.splitshift_min_gap_ms must be > 0")
    } else if hold_cancel_ms == 0 {
        Some("hotkeys.timings.splitshift_hold_cancel_ms must be > 0")
    } else if min_gap_ms > window_ms {
        Some("hotkeys.timings.splitshift_min_gap_ms must not exceed splitshift_window_ms")
    } else {
        None
    }
}

/// ComboBox options: the base list plus the current value when a hand-edited
/// config uses a value outside it (so it stays visible and selectable).
fn option_list(current: &str, base: &[&str]) -> Vec<String> {
    let mut options: Vec<String> = base.iter().map(|option| (*option).to_string()).collect();
    if !current.is_empty() && !options.iter().any(|option| option == current) {
        options.push(current.to_string());
    }
    options
}

/// Adds a trimmed value unless it is empty or already present (ASCII
/// case-insensitive). Returns whether the list changed.
fn add_unique(items: &mut Vec<String>, raw: &str) -> bool {
    let value = raw.trim().to_string();
    if value.is_empty() || items.iter().any(|item| item.eq_ignore_ascii_case(&value)) {
        return false;
    }
    items.push(value);
    true
}

/// Stable display label for every `BackendMode` variant.
fn backend_mode_label(mode: BackendMode) -> &'static str {
    match mode {
        BackendMode::StdinDemo => "stdin-demo",
        BackendMode::Evdev => "evdev",
        BackendMode::X11 => "x11",
        BackendMode::X11Capture => "x11-capture",
        BackendMode::Wayland => "wayland",
    }
}

/// Names of all draft-edited fields that differ between the snapshot (saved
/// config) and the current draft, in stable declaration order. Covers the
/// fields owned by this screen: `[general]`, `[engine]`, `[hotkeys]`,
/// `[backend]` (via `config_bridge::restart_required_fields`) and
/// `[exceptions]`.
fn draft_changed_fields(before: &AppConfig, after: &AppConfig) -> Vec<&'static str> {
    let mut fields = Vec::new();

    let (b, a) = (&before.general, &after.general);
    if b.min_auto_len != a.min_auto_len {
        fields.push("general.min_auto_len");
    }
    if b.correction_threshold != a.correction_threshold {
        fields.push("general.correction_threshold");
    }
    if b.confidence_margin != a.confidence_margin {
        fields.push("general.confidence_margin");
    }
    if b.enable_typo_fix != a.enable_typo_fix {
        fields.push("general.enable_typo_fix");
    }
    if b.enable_case_fix != a.enable_case_fix {
        fields.push("general.enable_case_fix");
    }
    if b.enable_yofication != a.enable_yofication {
        fields.push("general.enable_yofication");
    }
    if b.allow_manual_in_terminal != a.allow_manual_in_terminal {
        fields.push("general.allow_manual_in_terminal");
    }

    let (b, a) = (&before.engine, &after.engine);
    if b.min_auto_len != a.min_auto_len {
        fields.push("engine.min_auto_len");
    }
    if b.correction_threshold != a.correction_threshold {
        fields.push("engine.correction_threshold");
    }
    if b.confidence_margin != a.confidence_margin {
        fields.push("engine.confidence_margin");
    }
    if b.enable_typo_fix != a.enable_typo_fix {
        fields.push("engine.enable_typo_fix");
    }
    if b.enable_case_fix != a.enable_case_fix {
        fields.push("engine.enable_case_fix");
    }
    if b.enable_yofication != a.enable_yofication {
        fields.push("engine.enable_yofication");
    }
    if b.allow_manual_in_terminal != a.allow_manual_in_terminal {
        fields.push("engine.allow_manual_in_terminal");
    }
    if b.replace_on_enter != a.replace_on_enter {
        fields.push("engine.replace_on_enter");
    }
    if b.auto_requires_dict_output != a.auto_requires_dict_output {
        fields.push("engine.auto_requires_dict_output");
    }
    if b.auto_long_mapped_min_len != a.auto_long_mapped_min_len {
        fields.push("engine.auto_long_mapped_min_len");
    }
    if b.allow_short_pair_conversions != a.allow_short_pair_conversions {
        fields.push("engine.allow_short_pair_conversions");
    }
    if b.pair_dictionary.enabled != a.pair_dictionary.enabled {
        fields.push("engine.pair_dictionary.enabled");
    }
    if b.pair_dictionary.strict != a.pair_dictionary.strict {
        fields.push("engine.pair_dictionary.strict");
    }
    if b.noise_gate.enabled != a.noise_gate.enabled {
        fields.push("engine.noise_gate.enabled");
    }
    if b.timings.layout_activation_to_backspaces_ms != a.timings.layout_activation_to_backspaces_ms {
        fields.push("engine.timings.layout_activation_to_backspaces_ms");
    }
    if b.timings.backspaces_to_retyping_ms != a.timings.backspaces_to_retyping_ms {
        fields.push("engine.timings.backspaces_to_retyping_ms");
    }
    if b.timings.per_char_delay_ms != a.timings.per_char_delay_ms {
        fields.push("engine.timings.per_char_delay_ms");
    }
    if b.timings.layout_switch_verify_timeout_ms != a.timings.layout_switch_verify_timeout_ms {
        fields.push("engine.timings.layout_switch_verify_timeout_ms");
    }
    if b.timings.layout_switch_num_retries != a.timings.layout_switch_num_retries {
        fields.push("engine.timings.layout_switch_num_retries");
    }
    if b.timings.layout_switch_retry_delay_ms != a.timings.layout_switch_retry_delay_ms {
        fields.push("engine.timings.layout_switch_retry_delay_ms");
    }

    let (b, a) = (&before.hotkeys, &after.hotkeys);
    if b.convert_last_word != a.convert_last_word {
        fields.push("hotkeys.convert_last_word");
    }
    if b.convert_selection != a.convert_selection {
        fields.push("hotkeys.convert_selection");
    }
    if b.toggle_auto != a.toggle_auto {
        fields.push("hotkeys.toggle_auto");
    }
    if b.switch_layout != a.switch_layout {
        fields.push("hotkeys.switch_layout");
    }
    if b.timings.splitshift_window_ms != a.timings.splitshift_window_ms {
        fields.push("hotkeys.timings.splitshift_window_ms");
    }
    if b.timings.splitshift_min_gap_ms != a.timings.splitshift_min_gap_ms {
        fields.push("hotkeys.timings.splitshift_min_gap_ms");
    }
    if b.timings.splitshift_hold_cancel_ms != a.timings.splitshift_hold_cancel_ms {
        fields.push("hotkeys.timings.splitshift_hold_cancel_ms");
    }

    fields.extend(crate::screens::advanced_extra::draft_changed_fields(before, after));
    fields.extend(crate::config_bridge::restart_required_fields(before, after));

    let (b, a) = (&before.exceptions, &after.exceptions);
    if b.words != a.words {
        fields.push("exceptions.words");
    }
    if b.apps != a.apps {
        fields.push("exceptions.apps");
    }
    if b.abbreviations != a.abbreviations {
        fields.push("exceptions.abbreviations");
    }

    fields
}

/// Restart-required field names: draft `backend.*` changes plus fields
/// already saved but not yet applied to the running daemon (`app.
/// restart_required`). Deduplicated in stable order.
fn restart_field_names(
    before: &AppConfig,
    draft: &AppConfig,
    saved_pending: &[String],
) -> Vec<String> {
    let mut names: Vec<String> = crate::config_bridge::restart_required_fields(before, draft)
        .into_iter()
        .map(str::to_string)
        .collect();
    for field in saved_pending {
        if !names.contains(field) {
            names.push(field.clone());
        }
    }
    names
}

// ---------------------------------------------------------------------------
// Screen entry point
// ---------------------------------------------------------------------------

/// Advanced screen body (rendered inside the app shell scroll area).
pub(crate) fn show(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    draft_status_card(app, ui, palette);
    ui.add_space(SPACING_MD);
    engine_thresholds_card(app, ui, palette);
    ui.add_space(SPACING_MD);
    pair_dictionary_noise_card(app, ui, palette);
    ui.add_space(SPACING_MD);
    engine_timings_card(app, ui, palette);
    ui.add_space(SPACING_MD);
    hotkeys_card(app, ui, palette);
    ui.add_space(SPACING_MD);
    backend_card(app, ui, palette);
    ui.add_space(SPACING_MD);
    exceptions_card(app, ui, palette);
    ui.add_space(SPACING_MD);
    crate::screens::advanced_extra::show_section(app, ui, palette);
    ui.add_space(SPACING_MD);
    footer_card(app, ui, palette);
}

/// Top card: draft/dirty status for `app.config` vs `app.config_snapshot`
/// and the restart-required badge with a daemon restart button.
fn draft_status_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    let changed = draft_changed_fields(&app.config_snapshot, &app.config);
    let restart_fields =
        restart_field_names(&app.config_snapshot, &app.config, &app.restart_required);

    card(ui, palette, Some(bi(lang, "Draft", "Черновик")), |ui| {
        if changed.is_empty() {
            status_pill(ui, palette, bi(lang, "Saved", "Сохранено"), palette.green);
            hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "All advanced settings match the saved configuration.",
                    "Расширенные настройки совпадают с сохранённой конфигурацией.",
                ),
            );
        } else {
            status_pill(
                ui,
                palette,
                &format!(
                    "{}: {}",
                    bi(lang, "Unsaved", "Несохранено"),
                    changed.len()
                ),
                palette.orange,
            );
            ui.add(
                egui::Label::new(
                    egui::RichText::new(changed.join(", "))
                        .size(12.0)
                        .monospace()
                        .color(palette.muted),
                )
                .wrap(),
            );
            hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Use Apply & Reload below to validate and save the draft.",
                    "Кнопка Apply & Reload ниже проверит и сохранит черновик.",
                ),
            );
        }

        if !restart_fields.is_empty() {
            ui.add_space(SPACING_SM);
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                paint_icon(ui, IconKind::Warning, rect.center(), 20.0, palette.orange);
                status_pill(
                    ui,
                    palette,
                    bi(lang, "Restart required", "Требуется перезапуск"),
                    palette.orange,
                );
            });
            ui.add(
                egui::Label::new(
                    egui::RichText::new(restart_fields.join(", "))
                        .size(12.0)
                        .monospace()
                        .color(palette.muted),
                )
                .wrap(),
            );
            hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "backend.* changes apply only after a daemon restart (mode, socket_path and capture_mode are rejected on reload).",
                    "Изменения backend.* применяются только после перезапуска демона (mode, socket_path и capture_mode отклоняются при перезагрузке конфига).",
                ),
            );
            if secondary_button(
                ui,
                palette,
                bi(lang, "Restart daemon", "Перезапустить демон"),
            )
            .clicked()
            {
                app.restart_daemon();
            }
        }
    });
}

/// General values and optional `[engine]` overrides for the detection
/// thresholds and engine feature flags.
fn engine_thresholds_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    card(
        ui,
        palette,
        Some(bi(lang, "Detection thresholds", "Пороги распознавания")),
        |ui| {
            hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Words shorter than the minimum are never auto-converted; thresholds tune candidate scoring.",
                    "Слова короче минимума автоматически не конвертируются; пороги настраивают скоринг кандидатов.",
                ),
            );
            numeric_row(
                ui,
                palette,
                "general.min_auto_len",
                "",
                &mut app.config.general.min_auto_len,
                1.0..=64.0,
                1.0,
            );
            numeric_row(
                ui,
                palette,
                "general.correction_threshold",
                "",
                &mut app.config.general.correction_threshold,
                0.1..=10.0,
                0.05,
            );
            numeric_row(
                ui,
                palette,
                "general.confidence_margin",
                "",
                &mut app.config.general.confidence_margin,
                0.0..=10.0,
                0.05,
            );

            ui.add_space(SPACING_SM);
            ui.label(
                egui::RichText::new(bi(lang, "Engine overrides", "Переопределения движка"))
                    .size(14.0)
                    .strong()
                    .color(palette.ink),
            );
            hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Overrides take precedence over the general values above.",
                    "Переопределения имеют приоритет над общими значениями выше.",
                ),
            );
            option_numeric_row(
                ui,
                palette,
                "engine.min_auto_len",
                app.config.general.min_auto_len,
                &mut app.config.engine.min_auto_len,
                1.0..=64.0,
                1.0,
            );
            option_numeric_row(
                ui,
                palette,
                "engine.correction_threshold",
                app.config.general.correction_threshold,
                &mut app.config.engine.correction_threshold,
                0.1..=10.0,
                0.05,
            );
            option_numeric_row(
                ui,
                palette,
                "engine.confidence_margin",
                app.config.general.confidence_margin,
                &mut app.config.engine.confidence_margin,
                0.0..=10.0,
                0.05,
            );
            option_bool_row(
                ui,
                palette,
                lang,
                "engine.enable_typo_fix",
                app.config.general.enable_typo_fix,
                &mut app.config.engine.enable_typo_fix,
            );
            option_bool_row(
                ui,
                palette,
                lang,
                "engine.enable_case_fix",
                app.config.general.enable_case_fix,
                &mut app.config.engine.enable_case_fix,
            );
            option_bool_row(
                ui,
                palette,
                lang,
                "engine.enable_yofication",
                app.config.general.enable_yofication,
                &mut app.config.engine.enable_yofication,
            );
            option_bool_row(
                ui,
                palette,
                lang,
                "engine.allow_manual_in_terminal",
                app.config.general.allow_manual_in_terminal,
                &mut app.config.engine.allow_manual_in_terminal,
            );

            ui.add_space(SPACING_SM);
            ui.label(
                egui::RichText::new(bi(lang, "Engine behaviour", "Поведение движка"))
                    .size(14.0)
                    .strong()
                    .color(palette.ink),
            );
            toggle_row_with_hint(
                ui,
                palette,
                "engine.replace_on_enter",
                bi(
                    lang,
                    "Auto-replace also works when the word ends with Enter.",
                    "Автозамена работает и когда слово завершается Enter.",
                ),
                &mut app.config.engine.replace_on_enter,
            );
            toggle_row_with_hint(
                ui,
                palette,
                "engine.auto_requires_dict_output",
                bi(
                    lang,
                    "Auto-replace of a relaid word requires dictionary output.",
                    "Автозамена переложенного слова требует словарного результата.",
                ),
                &mut app.config.engine.auto_requires_dict_output,
            );
            numeric_row(
                ui,
                palette,
                "engine.auto_long_mapped_min_len",
                bi(
                    lang,
                    "Words of this length bypass the dictionary gate; 0 disables the bypass.",
                    "Слова такой длины обходят словарный гейт; 0 отключает послабление.",
                ),
                &mut app.config.engine.auto_long_mapped_min_len,
                0.0..=64.0,
                1.0,
            );
            toggle_row_with_hint(
                ui,
                palette,
                "engine.allow_short_pair_conversions",
                bi(
                    lang,
                    "Two-letter pair-dictionary hits bypass the minimum length.",
                    "Парные замены из двух букв обходят минимальную длину.",
                ),
                &mut app.config.engine.allow_short_pair_conversions,
            );

            ui.add_space(SPACING_SM);
            hint_text(
                ui,
                palette,
                &format!(
                    "{}: min_auto_len={}, correction_threshold={}, confidence_margin={}",
                    bi(lang, "Effective", "Эффективно"),
                    effective_override(
                        app.config.engine.min_auto_len,
                        app.config.general.min_auto_len
                    ),
                    effective_override(
                        app.config.engine.correction_threshold,
                        app.config.general.correction_threshold
                    ),
                    effective_override(
                        app.config.engine.confidence_margin,
                        app.config.general.confidence_margin
                    ),
                ),
            );
        },
    );
}

/// `[engine.pair_dictionary]` and `[engine.noise_gate]` toggles.
fn pair_dictionary_noise_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    card(
        ui,
        palette,
        Some(bi(lang, "Pair dictionary & noise gate", "Парный словарь и шум-гейт")),
        |ui| {
            toggle_row_with_hint(
                ui,
                palette,
                "engine.pair_dictionary.enabled",
                bi(
                    lang,
                    "Exact ru-en pairs from the binary pair dictionary score strongly.",
                    "Точные пары ru-en из бинарного парного словаря получают большой бонус.",
                ),
                &mut app.config.engine.pair_dictionary.enabled,
            );
            toggle_row_with_hint(
                ui,
                palette,
                "engine.pair_dictionary.strict",
                bi(
                    lang,
                    "Strict mode: replace only on exact pair hits (requires enabled).",
                    "Строгий режим: замена только при точном попадании пары (нужен enabled).",
                ),
                &mut app.config.engine.pair_dictionary.strict,
            );
            toggle_row_with_hint(
                ui,
                palette,
                "engine.noise_gate.enabled",
                bi(
                    lang,
                    "Regex gate: skip abbreviation/article/digit-mix tokens (8+ letters).",
                    "Regex-гейт: пропускать аббревиатуры, артикулы и цифро-буквенные смеси (8+ букв).",
                ),
                &mut app.config.engine.noise_gate.enabled,
            );
        },
    );
}

/// `[engine.timings]`: reload-safe injection delays and layout-switch
/// verification parameters (the daemon re-reads them for every replacement).
fn engine_timings_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    card(
        ui,
        palette,
        Some(bi(lang, "Engine timings", "Тайминги движка")),
        |ui| {
            hint_text(
                ui,
                palette,
                bi(
                    lang,
                    "Applied by Apply & Reload — the daemon re-reads timings for every replacement.",
                    "Применяются кнопкой Apply & Reload — демон перечитывает тайминги при каждой замене.",
                ),
            );
            numeric_row(
                ui,
                palette,
                "engine.timings.layout_activation_to_backspaces_ms",
                bi(lang, "Layout switch confirmed -> erase old text.", "Смена раскладки подтверждена -> стирание старого текста."),
                &mut app.config.engine.timings.layout_activation_to_backspaces_ms,
                0.0..=1000.0,
                1.0,
            );
            numeric_row(
                ui,
                palette,
                "engine.timings.backspaces_to_retyping_ms",
                bi(lang, "Old text erased -> start retyping.", "Старый текст стёрт -> начало перенабора."),
                &mut app.config.engine.timings.backspaces_to_retyping_ms,
                0.0..=1000.0,
                1.0,
            );
            numeric_row(
                ui,
                palette,
                "engine.timings.per_char_delay_ms",
                bi(lang, "Pause after each injected character.", "Пауза после каждого инжектированного символа."),
                &mut app.config.engine.timings.per_char_delay_ms,
                0.0..=500.0,
                1.0,
            );
            numeric_row(
                ui,
                palette,
                "engine.timings.layout_switch_verify_timeout_ms",
                bi(lang, "Deadline for verifying the layout switch (> 0).", "Дедлайн подтверждения смены раскладки (> 0)."),
                &mut app.config.engine.timings.layout_switch_verify_timeout_ms,
                1.0..=2000.0,
                1.0,
            );
            numeric_row(
                ui,
                palette,
                "engine.timings.layout_switch_num_retries",
                bi(lang, "Retry count when the switch is not confirmed in time.", "Число повторов, если смена не подтвердилась вовремя."),
                &mut app.config.engine.timings.layout_switch_num_retries,
                0.0..=10.0,
                1.0,
            );
            numeric_row(
                ui,
                palette,
                "engine.timings.layout_switch_retry_delay_ms",
                bi(lang, "Pause between switch retries.", "Пауза между повторами смены раскладки."),
                &mut app.config.engine.timings.layout_switch_retry_delay_ms,
                0.0..=1000.0,
                1.0,
            );
        },
    );
}

/// `[hotkeys]` combos plus `[hotkeys.timings]` DoubleShift gesture timings
/// with inline validation mirroring `AppConfig::validate`.
fn hotkeys_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    card(ui, palette, Some(tr(lang, "hotkeys")), |ui| {
        choice_row(
            ui,
            palette,
            "advanced_convert_last_word",
            tr(lang, "convert_last_word"),
            CONVERT_LAST_WORD_OPTIONS,
            &mut app.config.hotkeys.convert_last_word,
        );
        ui.add_space(SPACING_SM);
        choice_row(
            ui,
            palette,
            "advanced_convert_selection",
            tr(lang, "convert_selection"),
            CONVERT_SELECTION_OPTIONS,
            &mut app.config.hotkeys.convert_selection,
        );
        ui.add_space(SPACING_SM);
        choice_row(
            ui,
            palette,
            "advanced_toggle_auto",
            tr(lang, "toggle_auto"),
            TOGGLE_AUTO_OPTIONS,
            &mut app.config.hotkeys.toggle_auto,
        );
        ui.add_space(SPACING_SM);
        choice_row(
            ui,
            palette,
            "advanced_switch_layout",
            tr(lang, "switch_layout"),
            SWITCH_LAYOUT_OPTIONS,
            &mut app.config.hotkeys.switch_layout,
        );

        ui.add_space(SPACING_SM);
        ui.label(
            egui::RichText::new(bi(lang, "Double Shift timings", "Тайминги Double Shift"))
                .size(14.0)
                .strong()
                .color(palette.ink),
        );
        numeric_row(
            ui,
            palette,
            "hotkeys.timings.splitshift_window_ms",
            bi(lang, "Window for the second tap after the first (> 0).", "Окно для второго тапа после первого (> 0)."),
            &mut app.config.hotkeys.timings.splitshift_window_ms,
            1.0..=2000.0,
            1.0,
        );
        numeric_row(
            ui,
            palette,
            "hotkeys.timings.splitshift_min_gap_ms",
            bi(lang, "Debounce pause between taps, must not exceed the window.", "Защита от дребезга между тапами, не больше окна."),
            &mut app.config.hotkeys.timings.splitshift_min_gap_ms,
            1.0..=2000.0,
            1.0,
        );
        numeric_row(
            ui,
            palette,
            "hotkeys.timings.splitshift_hold_cancel_ms",
            bi(lang, "Holding Shift longer than this cancels the gesture (> 0).", "Удержание Shift дольше этого отменяет жест (> 0)."),
            &mut app.config.hotkeys.timings.splitshift_hold_cancel_ms,
            1.0..=5000.0,
            1.0,
        );

        let timings = app.config.hotkeys.timings;
        if let Some(error) = splitshift_timings_error(
            timings.splitshift_window_ms,
            timings.splitshift_min_gap_ms,
            timings.splitshift_hold_cancel_ms,
        ) {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(error).size(12.0).color(palette.orange),
                )
                .wrap(),
            );
        }
    });
}

/// `[backend]`: mode/capture selection, per-stack enables, Wayland method,
/// DBus service, socket path and the device/window list editors. Every
/// change here requires a daemon restart (see the top badge).
fn backend_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    card(ui, palette, Some(bi(lang, "Backend", "Бэкенд")), |ui| {
        hint_text(
            ui,
            palette,
            bi(
                lang,
                "All backend changes are applied only after a daemon restart.",
                "Все изменения бэкенда применяются только после перезапуска демона.",
            ),
        );

        // стек «метка / комбобокс» вместо
        // одной строки, расширяющей карточку за 520px.
        ui.label(
            egui::RichText::new("backend.mode").size(14.0).color(palette.ink),
        );
        let current_label = backend_mode_label(app.config.backend.mode);
        egui::ComboBox::from_id_salt("advanced_backend_mode")
            .selected_text(current_label)
            .show_ui(ui, |ui| {
                let modes = [
                    (BackendMode::StdinDemo, "stdin-demo"),
                    (BackendMode::Evdev, "evdev"),
                    (BackendMode::X11, "x11"),
                    (BackendMode::X11Capture, "x11-capture"),
                    (BackendMode::Wayland, "wayland"),
                ];
                for (mode, label) in modes {
                    if ui
                        .selectable_label(app.config.backend.mode == mode, label)
                        .clicked()
                    {
                        app.config.backend.mode = mode;
                    }
                }
            });
        hint_text(
            ui,
            palette,
            bi(
                lang,
                "stdin-demo only echoes input; evdev is the recommended full-access mode.",
                "stdin-demo только показывает ввод; evdev — рекомендуемый full-access режим.",
            ),
        );

        ui.add_space(SPACING_SM);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("backend.capture_mode")
                    .size(14.0)
                    .color(palette.ink),
            );
            segmented(
                ui,
                palette,
                &mut app.config.backend.capture_mode,
                &[(CaptureMode::Passive, "passive"), (CaptureMode::Grab, "grab")],
            );
        });
        hint_text(
            ui,
            palette,
            bi(
                lang,
                "passive observes without EVIOCGRAB (input cannot stall); grab seizes devices.",
                "passive наблюдает без EVIOCGRAB (ввод не может застрять); grab изымает устройства.",
            ),
        );

        ui.add_space(SPACING_SM);
        toggle_row_with_hint(
            ui,
            palette,
            "backend.enable_evdev",
            "",
            &mut app.config.backend.enable_evdev,
        );
        toggle_row_with_hint(
            ui,
            palette,
            "backend.enable_x11",
            "",
            &mut app.config.backend.enable_x11,
        );
        toggle_row_with_hint(
            ui,
            palette,
            "backend.enable_wayland",
            "",
            &mut app.config.backend.enable_wayland,
        );

        ui.add_space(SPACING_SM);
        choice_row(
            ui,
            palette,
            "advanced_wayland_method",
            "backend.wayland_method",
            WAYLAND_METHODS,
            &mut app.config.backend.wayland_method,
        );

        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("backend.kde_dbus_service")
                    .size(14.0)
                    .color(palette.ink),
            );
            ui.add(
                egui::TextEdit::singleline(&mut app.config.backend.kde_dbus_service)
                    .desired_width(220.0),
            );
        });
        hint_text(
            ui,
            palette,
            bi(
                lang,
                "KDE keyboard DBus service; empty or org.kde.* is valid.",
                "DBus-сервис раскладок KDE; допустимы пусто или org.kde.*.",
            ),
        );

        ui.add_space(SPACING_SM);
        ui.label(
            egui::RichText::new("backend.socket_path")
                .size(14.0)
                .color(palette.ink),
        );
        let mut socket_text = app
            .config
            .backend
            .socket_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let socket_response = ui.add(
            egui::TextEdit::singleline(&mut socket_text)
                .hint_text(bi(lang, "empty = default", "пусто = по умолчанию"))
                // ширина поля не должна
                // расширять карточку за пределы узкой колонки 520px.
                .desired_width(ui.available_width().min(280.0)),
        );
        if socket_response.changed() {
            let trimmed = socket_text.trim().to_string();
            app.config.backend.socket_path = if trimmed.is_empty() {
                None
            } else {
                Some(PathBuf::from(trimmed))
            };
        }

        ui.add_space(SPACING_SM);
        string_list_editor(
            ui,
            palette,
            lang,
            "advanced_monitored_devices",
            bi(lang, "Monitored devices", "Отслеживаемые устройства"),
            bi(
                lang,
                "Event device paths to watch; empty list = all keyboards.",
                "Пути event-устройств; пустой список = все клавиатуры.",
            ),
            &mut app.config.backend.monitored_devices,
        );

        ui.add_space(SPACING_SM);
        string_list_editor(
            ui,
            palette,
            lang,
            "advanced_excluded_window_classes",
            bi(lang, "Excluded window classes", "Исключённые классы окон"),
            bi(
                lang,
                "Windows whose input is never touched (e.g. games).",
                "Окна, ввод в которых не трогается (например, игры).",
            ),
            &mut app.config.backend.excluded_window_classes,
        );
    });
}

/// `[exceptions]` list editors: words, abbreviations and apps.
fn exceptions_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    card(ui, palette, Some(bi(lang, "Exceptions", "Исключения")), |ui| {
        hint_text(
            ui,
            palette,
            bi(
                lang,
                "Words, abbreviations and applications excluded from auto-replacement.",
                "Слова, аббревиатуры и приложения, исключённые из автозамены.",
            ),
        );
        string_list_editor(
            ui,
            palette,
            lang,
            "advanced_exception_words",
            bi(lang, "Words", "Слова"),
            bi(
                lang,
                "Never auto-convert these words.",
                "Никогда не конвертировать эти слова автоматически.",
            ),
            &mut app.config.exceptions.words,
        );
        ui.add_space(SPACING_SM);
        string_list_editor(
            ui,
            palette,
            lang,
            "advanced_exception_abbreviations",
            bi(lang, "Abbreviations", "Аббревиатуры"),
            bi(
                lang,
                "Short uppercase-like tokens left untouched.",
                "Короткие «заглавные» токены не трогаются.",
            ),
            &mut app.config.exceptions.abbreviations,
        );
        ui.add_space(SPACING_SM);
        string_list_editor(
            ui,
            palette,
            lang,
            "advanced_exception_apps",
            bi(lang, "Apps (window class)", "Приложения (класс окна)"),
            bi(
                lang,
                "Window classes where automatic corrections are disabled.",
                "Классы окон, где автозамены отключены.",
            ),
            &mut app.config.exceptions.apps,
        );
    });
}

/// Footer card: Apply & Reload (validated) and Reset draft.
fn footer_card(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    card(ui, palette, None, |ui| {
        ui.horizontal_wrapped(|ui| {
            if primary_button(
                ui,
                palette,
                bi(lang, "Apply & Reload", "Применить и перезагрузить"),
            )
            .clicked()
            {
                apply_draft(app);
            }
            if secondary_button(ui, palette, bi(lang, "Reset draft", "Сбросить черновик"))
                .clicked()
            {
                app.config = app.config_snapshot.clone();
                app.app_profiles_draft = crate::settings::profiles_to_drafts(&app.config.app_profiles);
                app.message = bi(
                    lang,
                    "Draft reverted to the saved configuration.",
                    "Черновик возвращён к сохранённой конфигурации.",
                )
                .to_string();
                app.message_type = MessageType::Info;
            }
        });
        hint_text(
            ui,
            palette,
            bi(
                lang,
                "Apply validates the draft first; invalid values are reported without saving.",
                "Применение сначала проверяет черновик; некорректные значения сообщаются без сохранения.",
            ),
        );
    });
}

/// Validates and saves the draft. Backend changes skip the daemon reload
/// round-trip (its `ReloadConfig` rejects them until restart): the merged
/// config is written and the restart-required badge is armed instead.
fn apply_draft(app: &mut MySwitcherGui) {
    let lang = app.config.gui.language;
    let draft = app.config.clone();

    if let Err(error) = crate::config_bridge::validate_draft(&draft) {
        app.message = format!(
            "{}: {error:#}",
            bi(
                lang,
                "Invalid settings — nothing saved",
                "Некорректные настройки — ничего не сохранено",
            )
        );
        app.message_type = MessageType::Error;
        return;
    }

    let backend_changes = crate::config_bridge::restart_required_fields(&app.config_snapshot, &draft);
    if backend_changes.is_empty() {
        app.save_config_and_reload("settings_saved");
        return;
    }

    match app.save_config_merged() {
        Ok(()) => {
            for field in backend_changes {
                if !app.restart_required.iter().any(|saved| saved == field) {
                    app.restart_required.push(field.to_string());
                }
            }
            app.message = format!(
                "{}. {}",
                bi(lang, "Settings saved", "Настройки сохранены"),
                crate::config_bridge::build_restart_notes(&app.restart_required),
            );
            app.message_type = MessageType::Info;
        }
        Err(error) => {
            app.message = tr(lang, "settings_save_failed").replace("{error}", &format!("{error:#}"));
            app.message_type = MessageType::Error;
        }
    }
}

// ---------------------------------------------------------------------------
// Reusable widget rows
// ---------------------------------------------------------------------------

/// Label + drag-value row for a numeric config field with an optional hint.
fn numeric_row<T: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    palette: Palette,
    label: &str,
    hint: &str,
    value: &mut T,
    range: RangeInclusive<f64>,
    speed: f64,
) {
    // перенос вместо расширения карточки
    // за пределы окна 520px — длинная метка переносится, drag-value уходит
    // на следующую строку, когда не помещается.
    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(label).size(14.0).color(palette.ink));
        ui.add(egui::DragValue::new(value).range(range).speed(speed));
    });
    if !hint.is_empty() {
        hint_text(ui, palette, hint);
    }
}

/// Optional engine override row: checkbox enables the override (seeding it
/// with the general default), a drag value edits it when present.
fn option_numeric_row<T>(
    ui: &mut egui::Ui,
    palette: Palette,
    label: &str,
    default_value: T,
    value: &mut Option<T>,
    range: RangeInclusive<f64>,
    speed: f64,
) where
    T: Copy + egui::emath::Numeric + std::fmt::Display,
{
    // перенос вместо расширения карточки.
    ui.horizontal_wrapped(|ui| {
        let mut overridden = value.is_some();
        if ui.checkbox(&mut overridden, label).changed() {
            *value = if overridden {
                Some(default_value)
            } else {
                None
            };
        }
        match value.as_mut() {
            Some(inner) => {
                ui.add(egui::DragValue::new(inner).range(range).speed(speed));
            }
            None => {
                ui.label(
                    egui::RichText::new(format!("(default: {default_value})"))
                        .size(12.0)
                        .color(palette.muted),
                );
            }
        }
    });
}

/// Optional boolean override row: checkbox enables the override (seeded with
/// the general default), a painter toggle edits it when present.
fn option_bool_row(
    ui: &mut egui::Ui,
    palette: Palette,
    lang: UiLanguage,
    label: &str,
    default_value: bool,
    value: &mut Option<bool>,
) {
    // перенос вместо расширения карточки
    // (чекбокс с длинным именем поля + toggle уходят на разные строки).
    ui.horizontal_wrapped(|ui| {
        let mut overridden = value.is_some();
        if ui.checkbox(&mut overridden, label).changed() {
            *value = if overridden {
                Some(default_value)
            } else {
                None
            };
        }
        match value.as_mut() {
            Some(inner) => {
                toggle_switch(ui, palette, inner);
            }
            None => {
                ui.label(
                    egui::RichText::new(format!(
                        "({}: {})",
                        bi(lang, "default", "по умолчанию"),
                        bool_word(lang, default_value)
                    ))
                    .size(12.0)
                    .color(palette.muted),
                );
            }
        }
    });
}

/// Label + ComboBox row over a fixed option list; the current value is kept
/// visible even when a hand-edited config uses something outside the list.
fn choice_row(
    ui: &mut egui::Ui,
    palette: Palette,
    id_salt: &str,
    label: &str,
    base_options: &[&str],
    value: &mut String,
) {
    // стек «метка / комбобокс»: ComboBox
    // минимально шире самого длинного варианта и в одной строке с длинной
    // меткой выходит за карточку 520px.
    ui.label(egui::RichText::new(label).size(14.0).color(palette.ink));
    let current = value.clone();
    let options = option_list(&current, base_options);
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(current)
        .show_ui(ui, |ui| {
            for option in &options {
                if ui
                    .selectable_label(*value == *option, option.as_str())
                    .clicked()
                {
                    *value = option.clone();
                }
            }
        });
}

/// String list editor: existing items with painter remove buttons and an add
/// row backed by an egui-memory buffer (kept across frames, never persisted
/// to disk). Empty and duplicate entries are rejected; rejected input is
/// restored so the user can fix it.
fn string_list_editor(
    ui: &mut egui::Ui,
    palette: Palette,
    lang: UiLanguage,
    id_salt: &str,
    label: &str,
    hint: &str,
    items: &mut Vec<String>,
) {
    ui.label(egui::RichText::new(label).size(14.0).color(palette.ink));
    if !hint.is_empty() {
        hint_text(ui, palette, hint);
    }

    let snapshot = items.clone();
    for (index, item) in snapshot.iter().enumerate() {
        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(item.as_str()).size(13.0).color(palette.ink));
            if icon_button(ui, palette, IconKind::Close, bi(lang, "Remove", "Удалить"))
                .clicked()
            {
                items.remove(index);
            }
        });
    }

    let ctx = ui.ctx().clone();
    let id = egui::Id::new(("advanced_list_buffer", id_salt));
    let mut buffer: String = ctx.data(|data| data.get_temp(id).unwrap_or_default());
    let mut pending: Option<String> = None;
    // перенос вместо расширения карточки.
    ui.horizontal_wrapped(|ui| {
        let input = ui.add(
            egui::TextEdit::singleline(&mut buffer)
                .hint_text(bi(lang, "new value", "новое значение"))
                .desired_width(ui.available_width().min(220.0)),
        );
        let add_clicked = ui.button(tr(lang, "add")).clicked()
            || input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        if add_clicked {
            pending = Some(std::mem::take(&mut buffer));
        }
        ctx.data_mut(|data| data.insert_temp(id, buffer));
    });
    if let Some(value) = pending {
        if !add_unique(items, &value) {
            // Keep the rejected text in the input so the user can edit it.
            ctx.data_mut(|data| data.insert_temp(id, value));
        }
    }
}

// ---------------------------------------------------------------------------
// Tests (pure helpers, no display)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_changed_fields_empty_when_configs_equal() {
        let config = AppConfig::default();
        assert!(draft_changed_fields(&config, &config).is_empty());
    }

    #[test]
    fn draft_changed_fields_reports_each_edited_section_exactly() {
        let base = AppConfig::default();

        let mut config = base.clone();
        config.general.min_auto_len = 5;
        assert_eq!(
            draft_changed_fields(&base, &config),
            vec!["general.min_auto_len"]
        );

        let mut config = base.clone();
        config.engine.noise_gate.enabled = !base.engine.noise_gate.enabled;
        assert_eq!(
            draft_changed_fields(&base, &config),
            vec!["engine.noise_gate.enabled"]
        );

        let mut config = base.clone();
        config.engine.timings.per_char_delay_ms += 1;
        assert_eq!(
            draft_changed_fields(&base, &config),
            vec!["engine.timings.per_char_delay_ms"]
        );

        let mut config = base.clone();
        config.hotkeys.timings.splitshift_window_ms += 1;
        assert_eq!(
            draft_changed_fields(&base, &config),
            vec!["hotkeys.timings.splitshift_window_ms"]
        );

        let mut config = base.clone();
        config.exceptions.words.push("Test".to_string());
        assert_eq!(
            draft_changed_fields(&base, &config),
            vec!["exceptions.words"]
        );
    }

    #[test]
    fn draft_changed_fields_routes_backend_changes_to_restart_names() {
        let base = AppConfig::default();

        let mut config = base.clone();
        config.backend.capture_mode = CaptureMode::Grab;
        assert_eq!(
            draft_changed_fields(&base, &config),
            vec!["backend.capture_mode"]
        );

        let mut config = base.clone();
        config.backend.monitored_devices.push("/dev/input/event7".to_string());
        assert_eq!(
            draft_changed_fields(&base, &config),
            vec!["backend.monitored_devices"]
        );
    }

    #[test]
    fn restart_field_names_merges_draft_and_saved_pending_without_duplicates() {
        let base = AppConfig::default();
        let mut draft = base.clone();
        draft.backend.mode = BackendMode::Wayland;

        assert_eq!(
            restart_field_names(&base, &draft, &[]),
            vec!["backend.mode".to_string()]
        );
        assert_eq!(
            restart_field_names(&base, &draft, &["backend.mode".to_string()]),
            vec!["backend.mode".to_string()]
        );
        assert_eq!(
            restart_field_names(&base, &draft, &["backend.capture_mode".to_string()]),
            vec![
                "backend.mode".to_string(),
                "backend.capture_mode".to_string()
            ]
        );
    }

    #[test]
    fn effective_override_prefers_override_then_general() {
        assert_eq!(effective_override(Some(7_usize), 3), 7);
        assert_eq!(effective_override(None, 3), 3);
        assert!((effective_override(Some(2.5_f32), 1.4) - 2.5).abs() < f32::EPSILON);
        assert!((effective_override(None, 1.4_f32) - 1.4).abs() < f32::EPSILON);
    }

    #[test]
    fn splitshift_timings_error_mirrors_validate_rules() {
        assert!(splitshift_timings_error(300, 30, 750).is_none());
        assert_eq!(
            splitshift_timings_error(0, 30, 750),
            Some("hotkeys.timings.splitshift_window_ms must be > 0")
        );
        assert_eq!(
            splitshift_timings_error(300, 0, 750),
            Some("hotkeys.timings.splitshift_min_gap_ms must be > 0")
        );
        assert_eq!(
            splitshift_timings_error(300, 30, 0),
            Some("hotkeys.timings.splitshift_hold_cancel_ms must be > 0")
        );
        assert_eq!(
            splitshift_timings_error(300, 400, 750),
            Some("hotkeys.timings.splitshift_min_gap_ms must not exceed splitshift_window_ms")
        );
    }

    #[test]
    fn option_list_keeps_base_and_appends_unknown_current() {
        assert_eq!(
            option_list("Ctrl+Space", &["Ctrl+Space", "Shift"]),
            vec!["Ctrl+Space".to_string(), "Shift".to_string()]
        );
        assert_eq!(
            option_list("Custom", &["A", "B"]),
            vec!["A".to_string(), "B".to_string(), "Custom".to_string()]
        );
        assert_eq!(option_list("", &["A"]), vec!["A".to_string()]);
    }

    #[test]
    fn add_unique_trims_and_rejects_empty_and_duplicates() {
        let mut items = vec!["code".to_string()];
        assert!(add_unique(&mut items, "  kitty  "));
        assert_eq!(items, vec!["code".to_string(), "kitty".to_string()]);
        assert!(!add_unique(&mut items, "CODE"));
        assert!(!add_unique(&mut items, "   "));
        assert_eq!(items, vec!["code".to_string(), "kitty".to_string()]);
    }

    #[test]
    fn backend_mode_label_covers_every_variant() {
        assert_eq!(backend_mode_label(BackendMode::StdinDemo), "stdin-demo");
        assert_eq!(backend_mode_label(BackendMode::Evdev), "evdev");
        assert_eq!(backend_mode_label(BackendMode::X11), "x11");
        assert_eq!(backend_mode_label(BackendMode::X11Capture), "x11-capture");
        assert_eq!(backend_mode_label(BackendMode::Wayland), "wayland");
    }
}
