//! First-run onboarding wizard for the redesigned GUI.
//!
//! Five steps persisted per-session in egui memory: language → what
//! MySwitcher does → Full Access Setup (pkexec helper path, relogin notice)
//! → autostart (daemon user service + GUI XDG autostart) → diagnostics
//! summary with Finish. Skip is available on every step and just marks the
//! wizard as done (`gui_state.onboarding_done`) without changing settings.
//!
//! The app shell shows this screen while `gui_state.onboarding_done` is
//! false; the "Re-run onboarding" button on the Diagnostics screen clears
//! the flag to bring the wizard back.

use eframe::egui::{self, RichText};
use myswitcher_config::UiLanguage;

use crate::app::{MessageType, MySwitcherGui};
use crate::design::{self, IconKind};
use crate::localize::{bi, bool_word, tr};
use crate::screens::diagnostics::{full_access_body, status_row, wrapped_hint};
use crate::theme::Palette;
use crate::viewmodel::{progress_percent, ScreenPage};

/// egui temp-storage key for the current wizard step (per-session).
const STEP_KEY: &str = "gui_onboarding_step";

/// egui temp-storage id for the current wizard step.
pub(crate) fn step_memory_id() -> egui::Id {
    egui::Id::new(STEP_KEY)
}

/// Total number of wizard steps.
pub(crate) const ONBOARDING_STEPS: usize = 5;

/// Step 1: interface language.
const STEP_LANGUAGE: usize = 0;
/// Step 2: what MySwitcher does (feature overview).
const STEP_WELCOME: usize = 1;
/// Step 3: Full Access Setup (udev rules, group, clipboard tools).
const STEP_FULL_ACCESS: usize = 2;
/// Step 4: autostart (daemon user service and GUI XDG entry).
const STEP_AUTOSTART: usize = 3;
/// Step 5: diagnostics summary and Finish.
const STEP_FINISH: usize = ONBOARDING_STEPS - 1;

/// One-frame navigation decision collected while drawing, applied once at
/// the end (avoids mutating egui memory and app state inside widget
/// closures).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepAction {
    None,
    Prev,
    Next,
    Finish,
}

// ---------------------------------------------------------------------------
// Pure step state machine (unit-tested without a display)
// ---------------------------------------------------------------------------

/// Clamps `step` into the valid `0..ONBOARDING_STEPS` range.
pub(crate) fn clamp_step(step: usize) -> usize {
    step.min(ONBOARDING_STEPS - 1)
}

/// Next step, clamped at the last one.
pub(crate) fn onboarding_next(step: usize) -> usize {
    clamp_step(step.saturating_add(1))
}

/// Previous step, clamped at the first one.
pub(crate) fn onboarding_prev(step: usize) -> usize {
    step.saturating_sub(1)
}

/// Localized step title shown on the progress bar.
pub(crate) fn step_title(step: usize, lang: UiLanguage) -> &'static str {
    match clamp_step(step) {
        STEP_LANGUAGE => bi(lang, "Language", "Язык"),
        STEP_WELCOME => bi(lang, "Overview", "Обзор"),
        STEP_FULL_ACCESS => tr(lang, "full_access_setup"),
        STEP_AUTOSTART => bi(lang, "Autostart", "Автозапуск"),
        _ => bi(lang, "Ready", "Готово"),
    }
}

// ---------------------------------------------------------------------------
// Screen
// ---------------------------------------------------------------------------

/// Onboarding wizard entry point (called by the app shell on first run).
pub(crate) fn show(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette) {
    let lang = app.config.gui.language;
    let ctx = ui.ctx().clone();
    // Keep every label in this screen wrapping within the content column,
    // including labels inside shared status rows and horizontal rows.
    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
    let step = ctx
        .data(|data| data.get_temp::<usize>(step_memory_id()))
        .unwrap_or(STEP_LANGUAGE);
    let mut action = StepAction::None;

    // Header: painter icon + wrapped title.
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(30.0, 30.0), egui::Sense::hover());
        design::paint_icon(ui, IconKind::Translate, rect.center(), 20.0, palette.blue);
        ui.add(
            egui::Label::new(
                RichText::new(bi(
                    lang,
                    "Welcome to MySwitcher",
                    "Добро пожаловать в MySwitcher",
                ))
                .size(22.0)
                .strong()
                .color(palette.ink),
            )
            .wrap(),
        );
    });
    ui.add_space(design::SPACING_SM);
    wrapped_hint(
        ui,
        palette,
        bi(
            lang,
            "Setup takes about a minute. Every step can be skipped and repeated later from \
             the Diagnostics screen.",
            "Настройка займёт около минуты. Любой шаг можно пропустить и повторить позже \
             на экране «Диагностика».",
        ),
    );
    ui.add_space(design::SPACING_MD);
    let fraction = f32::from(progress_percent(step + 1, ONBOARDING_STEPS)) / 100.0;
    ui.add(egui::ProgressBar::new(fraction).text(step_title(step, lang)));
    ui.add_space(design::SPACING_LG);

    match step {
        STEP_LANGUAGE => language_step(app, ui, palette, lang),
        STEP_WELCOME => welcome_step(ui, palette, lang),
        STEP_FULL_ACCESS => full_access_step(app, ui, palette, lang),
        STEP_AUTOSTART => autostart_step(app, ui, palette, lang),
        _ => finish_step(app, ui, palette, lang),
    }

    ui.add_space(design::SPACING_LG);
    ui.separator();
    ui.add_space(design::SPACING_MD);
    ui.horizontal_wrapped(|ui| {
        if step > 0 && design::secondary_button(ui, palette, bi(lang, "Back", "Назад")).clicked()
        {
            action = StepAction::Prev;
        }
        let next_label = if step == STEP_FINISH {
            bi(lang, "Finish", "Готово")
        } else {
            bi(lang, "Next", "Далее")
        };
        if design::primary_button(ui, palette, next_label).clicked() {
            action = if step == STEP_FINISH {
                StepAction::Finish
            } else {
                StepAction::Next
            };
        }
        if design::secondary_button(ui, palette, bi(lang, "Skip setup", "Пропустить")).clicked()
        {
            action = StepAction::Finish;
        }
    });

    match action {
        StepAction::None => {}
        StepAction::Prev => {
            ctx.data_mut(|data| data.insert_temp(step_memory_id(), onboarding_prev(step)))
        }
        StepAction::Next => {
            ctx.data_mut(|data| data.insert_temp(step_memory_id(), onboarding_next(step)))
        }
        StepAction::Finish => {
            reset_onboarding_step(&ctx);
            finish_onboarding(app);
        }
    }
}

/// Resets the per-session wizard step to the first page (used when finishing
/// or when the wizard is re-opened from Diagnostics).
pub(crate) fn reset_onboarding_step(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        data.insert_temp(step_memory_id(), STEP_LANGUAGE);
    });
}

/// Marks the wizard as done and persists GUI-only state. The shell hides the
/// wizard once `gui_state.onboarding_done` is true; `last_screen` is pointed
/// at Home so the user lands on the main screen after finishing or skipping.
fn finish_onboarding(app: &mut MySwitcherGui) {
    app.gui_state.onboarding_done = true;
    app.page = ScreenPage::Home;
    app.gui_state.last_screen = ScreenPage::Home.as_str().to_string();
    let _ = app.save_gui_state();
}

/// Step 1: interface language with an instant preview of the labels.
fn language_step(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(ui, palette, Some(tr(lang, "interface_language")), |ui| {
        let mut selected = app.config.gui.language;
        if design::segmented(
            ui,
            palette,
            &mut selected,
            &[
                (UiLanguage::English, "English"),
                (UiLanguage::Russian, "Русский"),
            ],
        ) {
            app.set_language(selected);
        }
        ui.add_space(design::SPACING_SM);
        wrapped_hint(
            ui,
            palette,
            bi(
                lang,
                "The choice is saved to the configuration and applies everywhere in \
                     MySwitcher immediately.",
                "Выбор сохраняется в конфигурацию и сразу применяется во всём \
                     интерфейсе MySwitcher.",
            ),
        );
    });
}

/// Step 2: short feature overview with painter icons.
fn welcome_step(ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(
        ui,
        palette,
        Some(bi(lang, "What MySwitcher does", "Что делает MySwitcher")),
        |ui| {
            icon_row(
                ui,
                palette,
                IconKind::Translate,
                bi(
                    lang,
                    "Auto-switch: types a Russian word in the English layout (or vice versa) — \
                 the layout is corrected automatically as you type.",
                    "Автопереключение: набираете русское слово в английской раскладке (или \
                 наоборот) — раскладка исправляется автоматически по мере ввода.",
                ),
            );
            icon_row(
                ui,
                palette,
                IconKind::Keyboard,
                bi(
                    lang,
                    "Single Shift: quickly changes the keyboard layout by the hotkey.",
                    "Single Shift: быстро меняет раскладку клавиатуры по горячей клавише.",
                ),
            );
            icon_row(
                ui,
                palette,
                IconKind::Convert,
                bi(
                    lang,
                    "Double Shift: converts the last typed word or the selected text.",
                    "Double Shift: конвертирует последнее набранное слово или выделенный текст.",
                ),
            );
            icon_row(
                ui,
                palette,
                IconKind::Check,
                bi(
                    lang,
                    "Autocorrect fixes frequent typos, and you can add your own word rules.",
                    "Автокоррект исправляет частые опечатки, свои правила для слов можно \
                 добавить отдельно.",
                ),
            );
            icon_row(
                ui,
                palette,
                IconKind::Power,
                bi(
                    lang,
                    "The tray icon turns MySwitcher on and off; closing the window only hides \
                 it to the tray.",
                    "Иконка в трее включает и выключает MySwitcher; закрытие окна просто \
                 сворачивает его в трей.",
                ),
            );
        },
    );
}

/// One feature line: painter icon + wrapped description.
fn icon_row(ui: &mut egui::Ui, palette: Palette, kind: IconKind, text: &'static str) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
        design::paint_icon(ui, kind, rect.center(), 16.0, palette.blue);
        ui.add(egui::Label::new(RichText::new(text).size(13.0).color(palette.ink)).wrap());
    });
    ui.add_space(design::SPACING_XS);
}

/// Step 3: Full Access Setup — status and the privileged setup buttons.
fn full_access_step(
    app: &mut MySwitcherGui,
    ui: &mut egui::Ui,
    palette: Palette,
    lang: UiLanguage,
) {
    design::card(ui, palette, Some(tr(lang, "full_access_setup")), |ui| {
        wrapped_hint(ui, palette, tr(lang, "full_access_setup_subtitle"));
        ui.add_space(design::SPACING_SM);
        full_access_body(app, ui, palette, lang);
        if app.udev_status.relogin_required {
            ui.add_space(design::SPACING_SM);
            ui.add(
                egui::Label::new(
                    RichText::new(tr(lang, "relogin_required_details"))
                        .size(12.0)
                        .color(palette.orange),
                )
                .wrap(),
            );
        }
    });
}

/// Step 4: daemon user service autostart and the GUI XDG autostart entry.
fn autostart_step(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(ui, palette, Some(tr(lang, "autostart")), |ui| {
        // Daemon (systemd user service).
        let running = app.service_status.running;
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
        });
        ui.add_space(design::SPACING_XS);
        status_row(
            ui,
            palette,
            app.service_status.installed,
            tr(lang, "installed"),
            bool_word(lang, app.service_status.installed),
        );
        status_row(
            ui,
            palette,
            app.service_status.enabled,
            tr(lang, "enabled"),
            bool_word(lang, app.service_status.enabled),
        );
        status_row(
            ui,
            palette,
            app.service_status.running,
            tr(lang, "running"),
            bool_word(lang, app.service_status.running),
        );
        ui.add_space(design::SPACING_SM);
        ui.horizontal_wrapped(|ui| {
            if app.service_status.enabled {
                if design::secondary_button(
                    ui,
                    palette,
                    bi(
                        lang,
                        "Disable daemon autostart",
                        "Выключить автозапуск демона",
                    ),
                )
                .clicked()
                {
                    if let Err(error) = app.disable_autostart() {
                        app.message = format!("{error:#}");
                        app.message_type = MessageType::Error;
                    }
                }
            } else if design::primary_button(
                ui,
                palette,
                bi(
                    lang,
                    "Enable daemon autostart",
                    "Включить автозапуск демона",
                ),
            )
            .clicked()
            {
                if let Err(error) = app.enable_autostart() {
                    app.message = format!("{error:#}");
                    app.message_type = MessageType::Error;
                }
            }
        });
        if app.service_status.enabled && app.udev_status.relogin_required {
            wrapped_hint(ui, palette, tr(lang, "service_enabled_relogin_note"));
        }

        ui.add_space(design::SPACING_MD);
        // GUI XDG autostart (separate from the daemon service).
        let mut gui_auto = app.gui_autostart_enabled();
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
            &mut gui_auto,
        ) {
            if let Err(error) = app.set_gui_autostart(gui_auto) {
                app.message = format!("{error:#}");
                app.message_type = MessageType::Error;
            }
        }
    });
}

/// Step 5: diagnostics summary and Finish.
fn finish_step(app: &mut MySwitcherGui, ui: &mut egui::Ui, palette: Palette, lang: UiLanguage) {
    design::card(ui, palette, Some(bi(lang, "Ready", "Готово")), |ui| {
        let daemon_running = app.daemon_status.is_some();
        status_row(
            ui,
            palette,
            daemon_running,
            bi(lang, "Daemon", "Демон"),
            if daemon_running {
                tr(lang, "daemon_running")
            } else {
                tr(lang, "daemon_stopped")
            },
        );
        let full_access_ok = app.udev_status.rules_installed
            && app.udev_status.user_in_group
            && app.local_platform.clipboard.available;
        status_row(
            ui,
            palette,
            full_access_ok,
            tr(lang, "full_access_setup"),
            if full_access_ok {
                bi(lang, "ready", "готово")
            } else {
                tr(lang, "setup_required")
            },
        );
        status_row(
            ui,
            palette,
            app.service_status.enabled,
            bi(lang, "Daemon autostart", "Автозапуск демона"),
            bool_word(lang, app.service_status.enabled),
        );
        status_row(
            ui,
            palette,
            app.gui_autostart_enabled(),
            bi(lang, "GUI autostart", "Автозапуск GUI"),
            bool_word(lang, app.gui_autostart_enabled()),
        );
        if app.udev_status.relogin_required {
            ui.add_space(design::SPACING_SM);
            ui.add(
                egui::Label::new(
                    RichText::new(tr(lang, "group_configured_relogin"))
                        .size(12.0)
                        .color(palette.orange),
                )
                .wrap(),
            );
        }
        ui.add_space(design::SPACING_SM);
        wrapped_hint(
            ui,
            palette,
            bi(
                lang,
                "Everything can be changed later: settings on Advanced, diagnostics and the \
                 wizard re-run on Diagnostics.",
                "Всё можно изменить позже: настройки — на «Дополнительно», диагностику и \
                 повторный запуск мастера — на «Диагностике».",
            ),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_navigation_clamps_at_both_ends() {
        assert_eq!(onboarding_next(STEP_LANGUAGE), STEP_WELCOME);
        assert_eq!(onboarding_prev(STEP_WELCOME), STEP_LANGUAGE);
        assert_eq!(onboarding_prev(STEP_LANGUAGE), STEP_LANGUAGE);
        assert_eq!(onboarding_next(STEP_FINISH), STEP_FINISH);
        assert_eq!(
            onboarding_next(ONBOARDING_STEPS.saturating_sub(1)),
            ONBOARDING_STEPS - 1
        );
    }

    #[test]
    fn clamp_step_bounds_out_of_range_values() {
        assert_eq!(clamp_step(0), 0);
        assert_eq!(clamp_step(ONBOARDING_STEPS - 1), ONBOARDING_STEPS - 1);
        assert_eq!(clamp_step(usize::MAX), ONBOARDING_STEPS - 1);
    }

    #[test]
    fn all_steps_are_reachable_forward_from_first() {
        let mut step = STEP_LANGUAGE;
        for expected in 0..ONBOARDING_STEPS {
            assert_eq!(step, expected);
            step = onboarding_next(step);
        }
        assert_eq!(step, STEP_FINISH);
    }

    #[test]
    fn step_titles_are_localized() {
        let en = UiLanguage::English;
        let ru = UiLanguage::Russian;
        assert_eq!(step_title(STEP_LANGUAGE, en), "Language");
        assert_eq!(step_title(STEP_LANGUAGE, ru), "Язык");
        assert_eq!(step_title(STEP_WELCOME, en), "Overview");
        assert_eq!(step_title(STEP_FULL_ACCESS, en), "Full Access Setup");
        assert_eq!(step_title(STEP_FULL_ACCESS, ru), "Настройка full access");
        assert_eq!(step_title(STEP_AUTOSTART, ru), "Автозапуск");
        assert_eq!(step_title(STEP_FINISH, en), "Ready");
        assert_eq!(step_title(STEP_FINISH, ru), "Готово");
        // Out-of-range step falls back to the last one.
        assert_eq!(step_title(99, en), "Ready");
    }

    #[test]
    fn step_action_copy_semantics() {
        // StepAction is a plain Copy enum: assignments never move state.
        let mut action = StepAction::None;
        let second = action;
        action = StepAction::Next;
        assert_eq!(second, StepAction::None);
        assert_eq!(action, StepAction::Next);
    }

    #[test]
    fn reset_onboarding_step_sets_language_step_in_context() {
        let ctx = egui::Context::default();
        ctx.data_mut(|data| {
            data.insert_temp(step_memory_id(), 4usize);
        });
        reset_onboarding_step(&ctx);
        let step = ctx
            .data(|data| data.get_temp::<usize>(step_memory_id()))
            .unwrap_or(999);
        assert_eq!(step, STEP_LANGUAGE);
    }
}
