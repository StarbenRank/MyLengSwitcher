use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    sync::Arc,
};

use anyhow::{anyhow, bail, Context, Result};
use eframe::egui::{self, Color32, RichText, Stroke};
use myswitcher_config::{AppConfig, AppPaths, UiLanguage};
use myswitcher_ipc::{request, ClientRequest, DaemonResponse, DaemonStatus, StatsSnapshot};
use myswitcher_platform::{probe_platform, PlatformDiagnostics, SupportLevel};
use tokio::runtime::Runtime;
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

const SERVICE_NAME: &str = "myswitcherd.service";

// Цветовая палитра
const BG: Color32 = Color32::from_rgb(244, 239, 231);
const CARD: Color32 = Color32::from_rgb(255, 252, 248);
const BORDER: Color32 = Color32::from_rgb(216, 223, 228);
const INK: Color32 = Color32::from_rgb(36, 49, 61);
const MUTED: Color32 = Color32::from_rgb(104, 116, 129);
const BLUE: Color32 = Color32::from_rgb(42, 84, 130);
const BLUE_SOFT: Color32 = Color32::from_rgb(226, 236, 248);
const ORANGE: Color32 = Color32::from_rgb(196, 97, 52);
const GREEN: Color32 = Color32::from_rgb(58, 126, 88);
const RED: Color32 = Color32::from_rgb(196, 52, 52);

/// Режим отображения GUI
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum GuiMode {
    #[default]
    Simple, // Простой режим - главное меню
    Settings, // Расширенный режим - настройки
}

/// Статус установки udev rules
#[derive(Debug, Clone, Default)]
struct UdevStatus {
    rules_installed: bool,
    user_in_group: bool,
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

pub struct MySwitcherGui {
    runtime: Runtime,
    paths: AppPaths,
    config_path: PathBuf,
    socket_path: PathBuf,
    config: AppConfig,
    gui_mode: GuiMode,
    daemon_status: Option<DaemonStatus>,
    local_platform: PlatformDiagnostics,
    stats_snapshot: Option<StatsSnapshot>,
    message: String,
    message_type: MessageType,
    udev_status: UdevStatus,
    service_status: ServiceStatus,
    install_in_progress: InstallInProgress,
    _tray: Option<TrayIcon>,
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
        let local_platform = probe_platform(config.backend.mode, Some(&config.backend));

        let mut gui = Self {
            runtime,
            paths: paths.clone(),
            config_path,
            socket_path,
            config,
            gui_mode: GuiMode::Simple,
            daemon_status: None,
            local_platform,
            stats_snapshot: None,
            message: String::new(),
            message_type: MessageType::Info,
            udev_status: UdevStatus::default(),
            service_status: ServiceStatus::default(),
            install_in_progress: InstallInProgress::new(),
            _tray: init_tray().ok(),
        };

        // Проверка статуса при запуске
        gui.local_platform = probe_platform(gui.config.backend.mode, Some(&gui.config.backend));
        gui.refresh_udev_status();
        gui.refresh_service_status();
        let _ = gui.refresh_status();
        let _ = gui.refresh_stats();

        // Проверка первого запуска
        gui.check_first_run();

        Ok(gui)
    }

    /// Проверка первого запуска - показать диалог если нужно
    fn check_first_run(&mut self) {
        if !self.udev_status.rules_installed || !self.udev_status.user_in_group {
            self.message = loc(
                self.config.gui.language,
                "Portable mode is ready. Install udev rules in Settings to enable full evdev access.",
                "Portable mode готов. Установите udev rules в Настройках, чтобы включить полный evdev-доступ.",
            )
            .to_string();
            self.message_type = MessageType::Info;
        }
    }

    /// Обновление статуса udev rules
    fn refresh_udev_status(&mut self) {
        let lang = self.config.gui.language;
        let rules_path = Path::new("/etc/udev/rules.d/99-myswitcher.rules");
        let rules_installed = rules_path.exists();

        // Проверка членства в группе myswitcher
        let user_in_group = check_user_in_group("myswitcher");

        let mut details = vec![];
        details.push(format!(
            "{}: {}",
            loc(lang, "udev rules", "udev правила"),
            bool_word(lang, rules_installed)
        ));
        details.push(format!(
            "{}: {}",
            loc(
                lang,
                "User in myswitcher group",
                "Пользователь в группе myswitcher"
            ),
            bool_word(lang, user_in_group)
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
                "User not in myswitcher group".to_string(),
                "Пользователь не в группе myswitcher".to_string(),
            ));
        }

        self.udev_status = UdevStatus {
            rules_installed,
            user_in_group,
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

    /// Асинхронная установка udev rules через pkexec
    fn install_udev_rules(&mut self) {
        if self.install_in_progress.0.load(Ordering::SeqCst) {
            return;
        }

        self.install_in_progress.0.store(true, Ordering::SeqCst);

        // Поиск скрипта установки
        let script_path = find_install_script();

        let lang = self.config.gui.language;

        match script_path {
            Some(path) => {
                // Запуск pkexec - exec заменяет процесс, поэтому используем spawn
                match Command::new("pkexec").arg(&path).spawn() {
                    Ok(child) => {
                        // Ждём завершения процесса
                        let _ = child.wait_with_output();
                        self.message = loc_owned(
                            lang,
                            "udev rules installation completed.".to_string(),
                            "Установка udev rules завершена.".to_string(),
                        );
                        self.message_type = MessageType::Success;
                    }
                    Err(e) => {
                        self.message = loc_owned(
                            lang,
                            format!("Failed to execute pkexec: {}", e),
                            format!("Не удалось выполнить pkexec: {}", e),
                        );
                        self.message_type = MessageType::Error;
                    }
                }
            }
            None => {
                self.message = loc_owned(
                    lang,
                    "Install script not found. Please run from project directory.".to_string(),
                    "Скрипт установки не найден. Запустите из директории проекта.".to_string(),
                );
                self.message_type = MessageType::Error;
            }
        }

        self.install_in_progress.0.store(false, Ordering::SeqCst);

        // После установки обновить статус
        self.refresh_udev_status();
    }

    /// Переключение режима GUI
    fn toggle_mode(&mut self) {
        self.gui_mode = match self.gui_mode {
            GuiMode::Simple => GuiMode::Settings,
            GuiMode::Settings => GuiMode::Simple,
        };
    }

    /// Переключение языка
    fn set_language(&mut self, language: UiLanguage) {
        if self.config.gui.language == language {
            return;
        }

        self.config.gui.language = language;
        match self.config.save(&self.config_path) {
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

    fn save_config_and_reload(&mut self, success_en: &str, success_ru: &str) {
        let lang = self.config.gui.language;
        match self.config.save(&self.config_path) {
            Ok(()) => {
                let _ = self
                    .runtime
                    .block_on(request(&self.socket_path, &ClientRequest::ReloadConfig));
                self.message = loc(lang, success_en, success_ru).to_string();
                self.message_type = MessageType::Success;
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
    }

    /// Переключение Auto Switch
    fn toggle_auto_switch(&mut self) {
        self.config.general.auto_switch = !self.config.general.auto_switch;
        let _ = self.config.save(&self.config_path);

        let lang = self.config.gui.language;
        self.message = loc_owned(
            lang,
            format!(
                "Auto Switch {}",
                if self.config.general.auto_switch {
                    "enabled"
                } else {
                    "disabled"
                }
            ),
            format!(
                "Автопереключение {}",
                if self.config.general.auto_switch {
                    "включено"
                } else {
                    "выключено"
                }
            ),
        );
        self.message_type = MessageType::Success;

        // Уведомить демон
        let _ = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::ReloadConfig));
    }

    /// Обновление статуса демона
    fn refresh_status(&mut self) -> Result<()> {
        self.local_platform = probe_platform(self.config.backend.mode, Some(&self.config.backend));
        let response = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::Status))?;

        if let DaemonResponse::Status(status) = &response {
            self.daemon_status = Some(status.clone());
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

    /// Рендеринг верхнего бара
    fn render_top_bar(&mut self, ctx: &egui::Context) {
        let lang = self.config.gui.language;
        egui::TopBottomPanel::top("top_bar")
            .exact_height(64.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("MySwitcher").size(24.0).strong().color(INK));
                        ui.label(
                            RichText::new(loc(
                                lang,
                                "Smart keyboard layout switching",
                                "Умное переключение раскладки",
                            ))
                            .size(12.0)
                            .color(MUTED),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Кнопка возврата из настроек
                        if self.gui_mode == GuiMode::Settings {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("←").size(20.0).color(Color32::WHITE),
                                    )
                                    .fill(BLUE)
                                    .min_size(egui::vec2(40.0, 32.0)),
                                )
                                .clicked()
                            {
                                self.toggle_mode();
                            }
                            ui.add_space(8.0);
                        }

                        // Переключатель языка
                        render_language_switch(ui, lang, &mut |target| self.set_language(target));
                        ui.add_space(12.0);

                        // Кнопка настроек (только в простом режиме)
                        if self.gui_mode == GuiMode::Simple {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("⚙").size(20.0).color(Color32::WHITE),
                                    )
                                    .fill(MUTED)
                                    .min_size(egui::vec2(40.0, 32.0)),
                                )
                                .clicked()
                            {
                                self.toggle_mode();
                            }
                            ui.add_space(8.0);
                        }
                    });
                });
            });
    }

    /// Рендеринг простого режима
    fn render_simple_mode(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.gui.language;

        ui.add_space(24.0);

        // Карточка Auto Switch
        card(ui, "", "", |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(12.0);

                // Индикатор статуса
                let (_status_color, _status_text) = if self.config.general.auto_switch {
                    (GREEN, loc(lang, "ON", "ВКЛ"))
                } else {
                    (ORANGE, loc(lang, "OFF", "ВЫКЛ"))
                };

                ui.label(RichText::new("🟢").size(32.0).color(
                    if self.config.general.auto_switch {
                        GREEN
                    } else {
                        MUTED
                    },
                ));

                ui.label(
                    RichText::new(loc(lang, "Auto Switch", "Автопереключение"))
                        .size(22.0)
                        .strong()
                        .color(INK),
                );

                ui.add_space(16.0);

                // Переключатель ВКЛ/ВЫКЛ
                ui.horizontal(|ui| {
                    // Кнопка ВКЛ
                    let btn_vkl = egui::Button::new(
                        RichText::new(loc(lang, "ON", "ВКЛ"))
                            .size(16.0)
                            .strong()
                            .color(if self.config.general.auto_switch {
                                Color32::WHITE
                            } else {
                                INK
                            }),
                    )
                    .fill(if self.config.general.auto_switch {
                        GREEN
                    } else {
                        CARD
                    })
                    .stroke(Stroke::new(
                        2.0,
                        if self.config.general.auto_switch {
                            GREEN
                        } else {
                            BORDER
                        },
                    ))
                    .min_size(egui::vec2(100.0, 44.0));

                    if ui.add(btn_vkl).clicked() {
                        if !self.config.general.auto_switch {
                            self.toggle_auto_switch();
                        }
                    }

                    // Кнопка ВЫКЛ
                    let btn_vykl = egui::Button::new(
                        RichText::new(loc(lang, "OFF", "ВЫКЛ"))
                            .size(16.0)
                            .strong()
                            .color(if !self.config.general.auto_switch {
                                Color32::WHITE
                            } else {
                                INK
                            }),
                    )
                    .fill(if !self.config.general.auto_switch {
                        ORANGE
                    } else {
                        CARD
                    })
                    .stroke(Stroke::new(
                        2.0,
                        if !self.config.general.auto_switch {
                            ORANGE
                        } else {
                            BORDER
                        },
                    ))
                    .min_size(egui::vec2(100.0, 44.0));

                    if ui.add(btn_vykl).clicked() {
                        if self.config.general.auto_switch {
                            self.toggle_auto_switch();
                        }
                    }
                });

                ui.add_space(8.0);
                ui.label(
                    RichText::new(loc(
                        lang,
                        "Automatically switch keyboard layout when you type",
                        "Автоматически переключать раскладку при вводе",
                    ))
                    .size(13.0)
                    .color(MUTED),
                );
            });
        });

        ui.add_space(16.0);

        // Карточки горячих клавиш
        ui.columns(2, |columns| {
            // Double Shift
            card(&mut columns[0], "", "", |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("⌨").size(28.0));
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(loc(lang, "Double Shift", "Double Shift"))
                            .size(16.0)
                            .strong()
                            .color(INK),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "Convert last word",
                            "Конвертировать последнее слово",
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                });
            });

            // Single Shift
            card(&mut columns[1], "", "", |ui| {
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("⇧").size(28.0));
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(loc(lang, "Single Shift", "Single Shift"))
                            .size(16.0)
                            .strong()
                            .color(INK),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(loc(lang, "Fix word case", "Исправить регистр слова"))
                            .size(12.0)
                            .color(MUTED),
                    );
                });
            });
        });

        ui.add_space(24.0);

        let runtime = self
            .daemon_status
            .as_ref()
            .map(|status| &status.platform)
            .unwrap_or(&self.local_platform);
        card(
            ui,
            loc(lang, "Runtime", "Режим работы"),
            loc(
                lang,
                "Actual backend capabilities on this machine",
                "Реальные возможности backend’а на этой машине",
            ),
            |ui| {
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Backend", "Backend"),
                        runtime.backend.backend_name
                    ))
                    .size(14.0)
                    .color(INK),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Support", "Поддержка"),
                        support_level_label(lang, runtime.backend.support_level)
                    ))
                    .size(14.0)
                    .color(INK),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {:?}",
                        loc(lang, "Session", "Сессия"),
                        runtime.session_type
                    ))
                    .size(13.0)
                    .color(MUTED),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Clipboard", "Буфер обмена"),
                        if runtime.clipboard.available {
                            runtime
                                .clipboard
                                .backend
                                .clone()
                                .unwrap_or_else(|| "available".to_string())
                        } else {
                            loc(lang, "unavailable", "недоступен").to_string()
                        }
                    ))
                    .size(13.0)
                    .color(MUTED),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Portable Mode", "Portable mode"),
                        bool_word(lang, self.paths.portable_mode)
                    ))
                    .size(13.0)
                    .color(MUTED),
                );
            },
        );

        ui.add_space(24.0);

        // Нижние кнопки
        ui.horizontal_centered(|ui| {
            // Кнопка Настройки
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(loc(lang, "⚙ Settings", "⚙ Настройки"))
                            .size(15.0)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(BLUE)
                    .min_size(egui::vec2(140.0, 44.0)),
                )
                .clicked()
            {
                self.toggle_mode();
            }

            ui.add_space(16.0);

            // Кнопка О программе
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(loc(lang, "ℹ About", "ℹ О программе"))
                            .size(15.0)
                            .strong()
                            .color(INK),
                    )
                    .fill(CARD)
                    .stroke(Stroke::new(1.5, BORDER))
                    .min_size(egui::vec2(140.0, 44.0)),
                )
                .clicked()
            {
                self.show_about_dialog();
            }
        });
    }

    /// Рендеринг страницы настроек
    fn render_settings_mode(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.gui.language;

        ui.add_space(16.0);

        // Язык интерфейса
        card(
            ui,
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
                                INK
                            },
                        ))
                        .fill(if self.config.gui.language == UiLanguage::Russian {
                            BLUE
                        } else {
                            CARD
                        })
                        .stroke(Stroke::new(
                            2.0,
                            if self.config.gui.language == UiLanguage::Russian {
                                BLUE
                            } else {
                                BORDER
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
                                INK
                            },
                        ))
                        .fill(if self.config.gui.language == UiLanguage::English {
                            BLUE
                        } else {
                            CARD
                        })
                        .stroke(Stroke::new(
                            2.0,
                            if self.config.gui.language == UiLanguage::English {
                                BLUE
                            } else {
                                BORDER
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

        // Автозапуск
        card(
            ui,
            loc(lang, "Autostart", "Автозапуск"),
            "",
            |ui| {
                let checkbox = egui::Checkbox::new(
                    &mut self.service_status.enabled,
                    loc(
                        lang,
                        "Start MySwitcher when logging in",
                        "Запускать при входе в систему",
                    ),
                );

                if ui.add(checkbox).changed() {
                    // Применение автозапуска
                    if self.service_status.enabled {
                        let _ = self.enable_autostart();
                    } else {
                        let _ = self.disable_autostart();
                    }
                }
            },
        );

        ui.add_space(12.0);

        // Установка udev rules
        card(
            ui,
            loc(lang, "Device Setup", "Настройка устройств"),
            loc(
                lang,
                "Required for keyboard input handling",
                "Требуется для обработки ввода клавиатуры",
            ),
            |ui| {
                ui.vertical(|ui| {
                    // Статус
                    ui.horizontal(|ui| {
                        let (icon_color, status_text) =
                            if self.udev_status.rules_installed && self.udev_status.user_in_group {
                                (GREEN, loc(lang, "Configured", "Настроено"))
                            } else {
                                (ORANGE, loc(lang, "Setup required", "Требуется настройка"))
                            };

                        ui.label(
                            RichText::new(if self.udev_status.rules_installed {
                                "✅"
                            } else {
                                "⚠️"
                            })
                            .size(20.0),
                        );
                        ui.label(
                            RichText::new(status_text)
                                .size(14.0)
                                .strong()
                                .color(icon_color),
                        );
                    });

                    ui.add_space(8.0);

                    // Кнопка установки
                    let install_btn = egui::Button::new(
                        RichText::new(loc(
                            lang,
                            "🔧 Install udev rules",
                            "🔧 Установить udev rules",
                        ))
                        .size(15.0)
                        .strong()
                        .color(Color32::WHITE),
                    )
                    .fill(ORANGE)
                    .min_size(egui::vec2(200.0, 44.0));

                    if ui.add(install_btn).clicked() {
                        self.install_udev_rules();
                    }

                    ui.add_space(8.0);

                    ui.label(
                        RichText::new(loc(
                            lang,
                            "(requires administrator password)",
                            "(требуется пароль суперпользователя)",
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );

                    ui.add_space(8.0);

                    // Детали статуса
                    if !self.udev_status.details.is_empty() {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.udev_status.details.clone())
                                .desired_rows(3)
                                .font(egui::TextStyle::Monospace)
                                .text_color(MUTED)
                                .interactive(false),
                        );
                    }
                });
            },
        );

        ui.add_space(12.0);

        // Горячие клавиши
        card(
            ui,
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
                        .color(INK),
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
                            .color(INK),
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
                            .color(INK),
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
                            .color(INK),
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
                        ("🟢", GREEN, loc(lang, "Running", "Запущен"))
                    } else {
                        ("🔴", RED, loc(lang, "Stopped", "Остановлен"))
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
                    .color(INK),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Support", "Поддержка"),
                        support_level_label(lang, runtime.backend.support_level)
                    ))
                    .size(13.0)
                    .color(INK),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {:?}",
                        loc(lang, "Session", "Сессия"),
                        runtime.session_type
                    ))
                    .size(13.0)
                    .color(MUTED),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Clipboard", "Буфер обмена"),
                        runtime.clipboard.details
                    ))
                    .size(12.0)
                    .color(MUTED),
                );
                if !runtime.backend.notes.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(runtime.backend.notes.join(" • "))
                            .size(12.0)
                            .color(MUTED),
                    );
                }
                if let Some(status) = &self.daemon_status {
                    if let Some(error) = &status.last_error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(error).size(12.0).color(RED));
                    }
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            loc(lang, "Portable Mode", "Portable mode"),
                            bool_word(lang, status.portable_mode)
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                } else {
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "Daemon is offline; diagnostics shown from local GUI context.",
                            "Демон не запущен; показана локальная диагностика GUI.",
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                }
            },
        );
    }

    /// Показать диалог О программе
    fn show_about_dialog(&mut self) {
        // В простой реализации просто меняем сообщение
        let lang = self.config.gui.language;
        self.message = loc_owned(
            lang,
            "MySwitcher v0.1.0 - Smart keyboard layout switching for Linux".to_string(),
            "MySwitcher v0.1.0 - Умное переключение раскладки для Linux".to_string(),
        );
        self.message_type = MessageType::Info;
    }

    /// Включение автозапуска
    fn enable_autostart(&mut self) -> Result<()> {
        if !self.service_status.installed {
            self.install_service()?;
        }
        let _ = systemctl_user(&["enable", SERVICE_NAME]);
        self.refresh_service_status();
        Ok(())
    }

    /// Выключение автозапуска
    fn disable_autostart(&mut self) -> Result<()> {
        let _ = systemctl_user(&["disable", "--now", SERVICE_NAME]);
        self.refresh_service_status();
        Ok(())
    }

    /// Установка сервиса
    fn install_service(&mut self) -> Result<()> {
        let service_dir = home_dir()
            .ok_or_else(|| anyhow!("HOME is not set"))?
            .join(".config/systemd/user");
        fs::create_dir_all(&service_dir)?;

        let daemon_path = detect_daemon_executable()?;
        let unit_path = service_dir.join(SERVICE_NAME);
        let unit_content = build_user_service(&daemon_path);
        fs::write(&unit_path, unit_content)?;

        let _ = systemctl_user(&["daemon-reload"]);
        self.service_status.installed = true;
        Ok(())
    }
}

impl eframe::App for MySwitcherGui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        apply_theme(ctx);

        self.render_top_bar(ctx);

        // Статус бар внизу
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
                        MessageType::Success => GREEN,
                        MessageType::Error => RED,
                        MessageType::Info => MUTED,
                    };

                    ui.label(RichText::new(msg).size(12.0).color(color));
                });
            });

        // Центральная панель
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match self.gui_mode {
                GuiMode::Simple => self.render_simple_mode(ui),
                GuiMode::Settings => self.render_settings_mode(ui),
            });
        });
    }
}

/// Применение темы
fn apply_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = BG;
    visuals.window_fill = BG;
    visuals.extreme_bg_color = CARD;
    visuals.faint_bg_color = CARD;
    visuals.override_text_color = Some(INK);
    visuals.selection.bg_fill = BLUE;
    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.inactive.bg_fill = CARD;
    visuals.widgets.hovered.bg_fill = BLUE_SOFT;
    visuals.widgets.active.bg_fill = BLUE_SOFT;
    visuals.widgets.open.bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BLUE);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, BLUE);
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(12.0, 10.0);
    style.spacing.button_padding = egui::vec2(14.0, 10.0);
    style.spacing.indent = 18.0;
    ctx.set_style(style);
}

/// Карточка с заголовком и подзаголовком
fn card(ui: &mut egui::Ui, title: &str, subtitle: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            if !title.is_empty() {
                ui.label(RichText::new(title).size(18.0).strong().color(INK));
            }
            if !subtitle.is_empty() {
                ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
                ui.add_space(8.0);
            }
            add(ui);
        });
}

/// Переключатель языка
fn render_language_switch(
    ui: &mut egui::Ui,
    language: UiLanguage,
    on_change: &mut impl FnMut(UiLanguage),
) {
    ui.horizontal(|ui| {
        for (lang, label) in [(UiLanguage::English, "EN"), (UiLanguage::Russian, "RU")] {
            let selected = language == lang;
            let button = egui::Button::new(RichText::new(label).strong().color(if selected {
                Color32::WHITE
            } else {
                INK
            }))
            .fill(if selected { BLUE } else { CARD })
            .stroke(Stroke::new(1.0, if selected { BLUE } else { BORDER }));
            if ui.add(button).clicked() {
                on_change(lang);
            }
        }
    });
}

/// Инициализация tray icon
fn init_tray() -> Result<TrayIcon> {
    let icon = Icon::from_rgba(build_icon_rgba(), 16, 16).context("failed to build tray icon")?;
    TrayIconBuilder::new()
        .with_tooltip("MySwitcher")
        .with_icon(icon)
        .build()
        .context("failed to create tray icon")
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
fn check_user_in_group(group_name: &str) -> bool {
    if let Ok(output) = Command::new("groups").output() {
        if let Ok(groups) = String::from_utf8(output.stdout) {
            return groups.contains(group_name);
        }
    }
    false
}

/// Поиск скрипта установки
fn find_install_script() -> Option<PathBuf> {
    if let Some(root) = current_bundle_root() {
        let portable_script = root.join("scripts/install-udev-polkit.sh");
        if portable_script.exists() {
            return Some(portable_script);
        }
    }

    let cwd_script = PathBuf::from("scripts/install-udev-polkit.sh");
    if cwd_script.exists() {
        return Some(cwd_script);
    }

    let packaged_script = PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh");
    if packaged_script.exists() {
        return Some(packaged_script);
    }

    None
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
        for candidate in [
            root.join("bin/myswitcherd"),
            root.join("target/release/myswitcherd"),
            root.join("target/debug/myswitcherd"),
        ] {
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }

    let packaged = PathBuf::from("/usr/bin/myswitcherd");
    if packaged.exists() {
        return Ok(packaged);
    }

    bail!("could not locate myswitcherd next to the GUI executable or in /usr/bin")
}

fn build_user_service(daemon_path: &Path) -> String {
    format!(
        "[Unit]
Description=MySwitcher keyboard layout daemon
After=graphical-session.target
PartOf=graphical-session.target

[Service]
Type=simple
ExecStart={} --mode configured
Restart=on-failure
RestartSec=2
Environment=RUST_LOG=info

[Install]
WantedBy=default.target
",
        daemon_path.display()
    )
}

fn current_bundle_root() -> Option<PathBuf> {
    if let Some(root) = env::var_os("MYSWITCHER_PORTABLE_ROOT").map(PathBuf::from) {
        return Some(root);
    }

    let exe = env::current_exe().ok()?;
    let parent = exe.parent()?.to_path_buf();
    if parent.file_name().and_then(|name| name.to_str()) == Some("release")
        || parent.file_name().and_then(|name| name.to_str()) == Some("debug")
    {
        if parent.parent()?.file_name().and_then(|name| name.to_str()) == Some("target") {
            return parent.parent()?.parent().map(|path| path.to_path_buf());
        }
    }

    Some(parent)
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
