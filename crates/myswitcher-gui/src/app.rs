use std::{
    env, fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    sync::Arc,
};

use anyhow::{anyhow, bail, Context, Result};
use eframe::egui::{self, Color32, RichText, Stroke};
use myswitcher_config::{AppConfig, AppPaths, BackendMode, UiLanguage};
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
    session_in_group: bool,
    relogin_required: bool,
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
        gui.refresh_setup_state();
        let _ = gui.refresh_status();
        let _ = gui.refresh_stats();

        // Проверка первого запуска
        gui.check_first_run();

        Ok(gui)
    }

    /// Проверка первого запуска - показать диалог если нужно
    fn check_first_run(&mut self) {
        if !self.udev_status.rules_installed
            || !self.udev_status.user_in_group
            || !self.local_platform.clipboard.available
        {
            self.message = loc(
                self.config.gui.language,
                "Portable mode is ready. Use Settings to install full-access device support, user service, and clipboard tools.",
                "Portable mode готов. Используйте Настройки, чтобы установить full-access доступ к устройствам, user service и clipboard tools.",
            )
            .to_string();
            self.message_type = MessageType::Info;
        }
    }

    fn refresh_setup_state(&mut self) {
        self.local_platform = probe_platform(self.config.backend.mode, Some(&self.config.backend));
        self.refresh_udev_status();
        self.refresh_service_status();
    }

    /// Обновление статуса udev rules
    fn refresh_udev_status(&mut self) {
        let lang = self.config.gui.language;
        let rules_path = [
            Path::new("/etc/udev/rules.d/99-myswitcher.rules"),
            Path::new("/usr/lib/udev/rules.d/99-myswitcher.rules"),
            Path::new("/lib/udev/rules.d/99-myswitcher.rules"),
        ]
        .into_iter()
        .find(|path| path.exists());
        let rules_installed = rules_path.is_some();

        let user_name = current_user_name();
        let user_in_group = user_name
            .as_deref()
            .map(|user| check_account_group_membership(user, "myswitcher"))
            .unwrap_or(false);
        let session_in_group = check_session_group_membership("myswitcher");
        let relogin_required = user_in_group && !session_in_group;

        let mut details = vec![];
        details.push(format!(
            "{}: {}",
            loc(lang, "udev rules", "udev правила"),
            bool_word(lang, rules_installed)
        ));
        if let Some(path) = rules_path {
            details.push(format!(
                "{}: {}",
                loc(lang, "Rules path", "Путь правил"),
                path.display()
            ));
        }
        details.push(format!(
            "{}: {}",
            loc(
                lang,
                "User account in myswitcher group",
                "Учётная запись в группе myswitcher"
            ),
            bool_word(lang, user_in_group)
        ));
        details.push(format!(
            "{}: {}",
            loc(
                lang,
                "Current session in myswitcher group",
                "Текущая сессия в группе myswitcher"
            ),
            bool_word(lang, session_in_group)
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
                "User account is not yet in myswitcher group".to_string(),
                "Учётная запись ещё не добавлена в группу myswitcher".to_string(),
            ));
        }
        if relogin_required {
            details.push(loc_owned(
                lang,
                "Group membership is configured, but re-login is required for the current session."
                    .to_string(),
                "Членство в группе уже настроено, но для текущей сессии требуется повторный вход."
                    .to_string(),
            ));
        }

        self.udev_status = UdevStatus {
            rules_installed,
            user_in_group,
            session_in_group,
            relogin_required,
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

    fn run_privileged_setup(
        &mut self,
        script_args: &[&str],
        success_en: &str,
        success_ru: &str,
    ) -> Result<()> {
        if self.install_in_progress.0.load(Ordering::SeqCst) {
            bail!("another setup action is already in progress");
        }

        self.install_in_progress.0.store(true, Ordering::SeqCst);
        let lang = self.config.gui.language;
        let result = (|| -> Result<()> {
            let script_path = find_install_script().ok_or_else(|| {
                anyhow!(
                    "{}",
                    loc(
                        lang,
                        "Install script not found. Please run from project directory.",
                        "Скрипт установки не найден. Запустите из директории проекта."
                    )
                )
            })?;

            let output = Command::new("pkexec")
                .arg(&script_path)
                .args(script_args)
                .output()
                .with_context(|| {
                    format!("failed to execute pkexec for {}", script_path.display())
                })?;

            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
                self.message = if stdout.is_empty() {
                    loc(lang, success_en, success_ru).to_string()
                } else {
                    stdout
                };
                self.message_type = MessageType::Success;
                return Ok(());
            }

            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let failure = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                loc(
                    lang,
                    "privileged setup failed",
                    "не удалось выполнить привилегированную настройку",
                )
                .to_string()
            };
            bail!("{failure}");
        })();

        self.install_in_progress.0.store(false, Ordering::SeqCst);
        self.refresh_setup_state();

        result
    }

    fn install_udev_rules(&mut self) {
        if let Err(error) = self.run_privileged_setup(
            &["--udev-only"],
            "Device access setup completed.",
            "Настройка доступа к устройствам завершена.",
        ) {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
        }
    }

    fn install_clipboard_tools(&mut self) {
        if let Err(error) = self.run_privileged_setup(
            &["--clipboard-only"],
            "Clipboard tools installed.",
            "Clipboard tools установлены.",
        ) {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
        }
    }

    fn enable_full_access_path(&mut self) {
        let lang = self.config.gui.language;
        if let Err(error) = self.run_privileged_setup(
            &["--full-access"],
            "Full-access prerequisites installed.",
            "Необходимые зависимости для full-access установлены.",
        ) {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
            return;
        }

        if let Err(error) = self.ensure_full_access_backend_config() {
            self.message = error.to_string();
            self.message_type = MessageType::Error;
            return;
        }

        match self.enable_autostart() {
            Ok(()) => {
                self.refresh_setup_state();
                self.message = if self.udev_status.relogin_required {
                    loc(
                        lang,
                        "Device access and clipboard tools are installed. The service is enabled, but you need to log out and back in before full-access mode can start.",
                        "Доступ к устройствам и clipboard tools установлены. Сервис включён, но для запуска full-access режима нужно выйти из сеанса и войти снова.",
                    )
                    .to_string()
                } else {
                    loc(
                        lang,
                        "Full-access path is installed and the user service is enabled.",
                        "Full-access path установлен, user service включён.",
                    )
                    .to_string()
                };
                self.message_type = MessageType::Success;
            }
            Err(error) => {
                self.message = error.to_string();
                self.message_type = MessageType::Error;
            }
        }
    }

    fn ensure_full_access_backend_config(&mut self) -> Result<()> {
        if normalize_full_access_backend(&mut self.config) {
            self.config.save(&self.config_path)?;
            let _ = self
                .runtime
                .block_on(request(&self.socket_path, &ClientRequest::ReloadConfig));
        }

        Ok(())
    }

    fn disable_myswitcher(&mut self) {
        let lang = self.config.gui.language;
        let mut warnings = Vec::new();

        if self.config.general.auto_switch {
            self.config.general.auto_switch = false;
            if let Err(error) = self.config.save(&self.config_path) {
                self.message = loc_owned(
                    lang,
                    format!("Failed to save disabled state: {error:#}"),
                    format!("Не удалось сохранить состояние отключения: {error:#}"),
                );
                self.message_type = MessageType::Error;
                return;
            }
            let _ = self
                .runtime
                .block_on(request(&self.socket_path, &ClientRequest::ReloadConfig));
        }

        if let Err(error) = stop_and_disable_service(true) {
            warnings.push(error.to_string());
        }
        let _ = systemctl_user(&["reset-failed", SERVICE_NAME]);

        self.refresh_setup_state();
        self.daemon_status = None;

        if warnings.is_empty() {
            self.message = loc(
                lang,
                "MySwitcher is disabled: auto mode is off and the user service is stopped.",
                "MySwitcher отключен: авто-режим выключен, user service остановлен.",
            )
            .to_string();
            self.message_type = MessageType::Success;
        } else {
            self.message = loc_owned(
                lang,
                format!(
                    "MySwitcher was partially disabled. Warnings: {}",
                    warnings.join(" | ")
                ),
                format!(
                    "MySwitcher отключён частично. Предупреждения: {}",
                    warnings.join(" | ")
                ),
            );
            self.message_type = MessageType::Info;
        }
    }

    fn clean_uninstall_traces(&mut self) {
        let lang = self.config.gui.language;
        let mut warnings = Vec::new();

        if let Err(error) = stop_and_disable_service(true) {
            warnings.push(error.to_string());
        }
        let _ = systemctl_user(&["reset-failed", SERVICE_NAME]);

        if let Err(error) = self.run_privileged_setup(
            &["--uninstall"],
            "System-wide MySwitcher traces were removed.",
            "Системные следы MySwitcher удалены.",
        ) {
            warnings.push(error.to_string());
        }

        if let Err(error) = remove_local_traces(&self.paths, &self.socket_path) {
            self.message = loc_owned(
                lang,
                format!("Failed to remove local traces: {error:#}"),
                format!("Не удалось удалить локальные следы: {error:#}"),
            );
            self.message_type = MessageType::Error;
            return;
        }

        self.service_status = ServiceStatus::default();
        self.udev_status = UdevStatus::default();
        self.daemon_status = None;
        self.stats_snapshot = None;
        self.config = AppConfig::default();
        self.local_platform = probe_platform(self.config.backend.mode, Some(&self.config.backend));

        if warnings.is_empty() {
            self.message = loc(
                lang,
                "MySwitcher traces were removed. You can close the app now.",
                "Следы MySwitcher удалены. Приложение можно закрыть.",
            )
            .to_string();
            self.message_type = MessageType::Success;
        } else {
            self.message = loc_owned(
                lang,
                format!(
                    "Local traces were removed, but some system cleanup steps failed: {}",
                    warnings.join(" | ")
                ),
                format!(
                    "Локальные следы удалены, но часть системной очистки завершилась с ошибкой: {}",
                    warnings.join(" | ")
                ),
            );
            self.message_type = MessageType::Info;
        }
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
                let mut enabled = self.service_status.enabled;
                let checkbox = egui::Checkbox::new(
                    &mut enabled,
                    loc(
                        lang,
                        "Start MySwitcher when logging in",
                        "Запускать при входе в систему",
                    ),
                );

                if ui.add(checkbox).changed() {
                    let result = if enabled {
                        self.enable_autostart()
                    } else {
                        self.disable_autostart()
                    };

                    if let Err(error) = result {
                        self.message = error.to_string();
                        self.message_type = MessageType::Error;
                        self.refresh_setup_state();
                    }
                }

                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Installed", "Установлен"),
                        bool_word(lang, self.service_status.installed)
                    ))
                    .size(13.0)
                    .color(MUTED),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Enabled", "Включён"),
                        bool_word(lang, self.service_status.enabled)
                    ))
                    .size(13.0)
                    .color(MUTED),
                );
                ui.label(
                    RichText::new(format!(
                        "{}: {}",
                        loc(lang, "Running", "Запущен"),
                        bool_word(lang, self.service_status.running)
                    ))
                    .size(13.0)
                    .color(MUTED),
                );

                if self.service_status.enabled && self.udev_status.relogin_required {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "The service is enabled, but the current session still needs a re-login before full-access mode can start.",
                            "Сервис включён, но текущей сессии всё ещё нужен повторный вход, прежде чем full-access режим сможет стартовать.",
                        ))
                        .size(12.0)
                        .color(ORANGE),
                    );
                }
            },
        );

        ui.add_space(12.0);

        // Установка udev rules
        card(
            ui,
            loc(lang, "Full Access Setup", "Настройка full access"),
            loc(
                lang,
                "Install device access, user service prerequisites, and selected-text clipboard tools",
                "Установите доступ к устройствам, prerequisites для user service и clipboard tools для работы с выделением",
            ),
            |ui| {
                ui.vertical(|ui| {
                    let full_access_ready = self.local_platform.evdev_access
                        && self.local_platform.uinput_access
                        && self.udev_status.rules_installed
                        && self.udev_status.user_in_group;
                    let clipboard_ready = self.local_platform.clipboard.available;
                    let install_busy = self.install_in_progress.0.load(Ordering::SeqCst);
                    ui.horizontal(|ui| {
                        let (icon, icon_color, status_text) = if full_access_ready && clipboard_ready
                        {
                            ("✅", GREEN, loc(lang, "Ready", "Готово"))
                        } else if self.udev_status.relogin_required {
                            ("⏳", ORANGE, loc(lang, "Re-login required", "Нужен повторный вход"))
                        } else {
                            ("⚠️", ORANGE, loc(lang, "Setup required", "Требуется настройка"))
                        };

                        ui.label(RichText::new(icon).size(20.0));
                        ui.label(
                            RichText::new(status_text)
                                .size(14.0)
                                .strong()
                                .color(icon_color),
                        );
                    });

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            loc(lang, "Readable /dev/input", "Читается /dev/input"),
                            bool_word(lang, self.local_platform.evdev_access)
                        ))
                        .size(13.0)
                        .color(MUTED),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            loc(lang, "Writable /dev/uinput", "Доступна запись в /dev/uinput"),
                            bool_word(lang, self.local_platform.uinput_access)
                        ))
                        .size(13.0)
                        .color(MUTED),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            loc(
                                lang,
                                "Selected-text conversion",
                                "Конвертация выделенного текста"
                            ),
                            bool_word(lang, clipboard_ready)
                        ))
                        .size(13.0)
                        .color(MUTED),
                    );

                    if !self.local_platform.clipboard.missing_tools.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "{}: {}",
                                loc(
                                    lang,
                                    "Missing clipboard tools",
                                    "Отсутствуют clipboard tools"
                                ),
                                self.local_platform.clipboard.missing_tools.join(", ")
                            ))
                            .size(12.0)
                            .color(MUTED),
                        );
                    }

                    if self.udev_status.relogin_required {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(loc(
                                lang,
                                "The myswitcher group is already configured for your account. Log out and back in so this session gets the new device permissions.",
                                "Группа myswitcher уже настроена для вашей учётной записи. Выйдите из сеанса и войдите снова, чтобы эта сессия получила новые права на устройства.",
                            ))
                            .size(12.0)
                            .color(ORANGE),
                        );
                    }

                    ui.add_space(10.0);

                    let full_access_btn = egui::Button::new(
                        RichText::new(loc(
                            lang,
                            "One-click full access setup",
                            "One-click настройка full access",
                        ))
                        .size(15.0)
                        .strong()
                        .color(Color32::WHITE),
                    )
                    .fill(ORANGE)
                    .min_size(egui::vec2(220.0, 44.0));

                    if ui.add_enabled(!install_busy, full_access_btn).clicked() {
                        self.enable_full_access_path();
                    }

                    ui.add_space(10.0);

                    ui.horizontal_wrapped(|ui| {
                        let device_btn = egui::Button::new(loc(
                            lang,
                            "Install device access only",
                            "Только доступ к устройствам",
                        ))
                        .min_size(egui::vec2(210.0, 38.0));
                        if ui.add_enabled(!install_busy, device_btn).clicked() {
                            self.install_udev_rules();
                        }

                        let clipboard_btn = egui::Button::new(loc(
                            lang,
                            "Install clipboard tools",
                            "Установить clipboard tools",
                        ))
                        .min_size(egui::vec2(210.0, 38.0));
                        if ui.add_enabled(!install_busy, clipboard_btn).clicked() {
                            self.install_clipboard_tools();
                        }

                        let refresh_btn = egui::Button::new(loc(
                            lang,
                            "Refresh diagnostics",
                            "Обновить диагностику",
                        ))
                        .min_size(egui::vec2(190.0, 38.0));
                        if ui.add(refresh_btn).clicked() {
                            self.refresh_setup_state();
                            let _ = self.refresh_status();
                        }
                    });

                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "One-click full-access installs udev rules, ensures uinput support, adds your account to the myswitcher group, installs clipboard tools, switches backend mode to evdev, and then enables the user service when possible.",
                            "One-click full-access устанавливает udev rules, включает поддержку uinput, добавляет вашу учётную запись в группу myswitcher, ставит clipboard tools, переключает backend в evdev и затем включает user service, когда это возможно.",
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );
                    ui.label(
                        RichText::new(loc(
                            lang,
                            "(requires administrator password for privileged setup)",
                            "(для привилегированной настройки требуется пароль администратора)",
                        ))
                        .size(12.0)
                        .color(MUTED),
                    );

                    if !self.udev_status.details.is_empty() {
                        let mut details = self.udev_status.details.clone();
                        ui.add(
                            egui::TextEdit::multiline(&mut details)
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

        card(
            ui,
            loc(lang, "Disable And Cleanup", "Отключение и очистка"),
            loc(
                lang,
                "Disable MySwitcher instantly or remove local/system traces",
                "Мгновенно отключить MySwitcher или удалить локальные/системные следы",
            ),
            |ui| {
                let busy = self.install_in_progress.0.load(Ordering::SeqCst);

                ui.horizontal_wrapped(|ui| {
                    let disable_btn = egui::Button::new(
                        RichText::new(loc(lang, "Disable MySwitcher", "Отключить MySwitcher"))
                            .size(15.0)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(ORANGE)
                    .min_size(egui::vec2(220.0, 42.0));

                    if ui.add_enabled(!busy, disable_btn).clicked() {
                        self.disable_myswitcher();
                    }

                    let uninstall_btn = egui::Button::new(
                        RichText::new(loc(
                            lang,
                            "Remove All Traces",
                            "Удалить все следы",
                        ))
                        .size(15.0)
                        .strong()
                        .color(Color32::WHITE),
                    )
                    .fill(RED)
                    .min_size(egui::vec2(220.0, 42.0));

                    if ui.add_enabled(!busy, uninstall_btn).clicked() {
                        self.clean_uninstall_traces();
                    }
                });

                ui.add_space(8.0);
                ui.label(
                    RichText::new(loc(
                        lang,
                        "Disable: turns off auto mode and stops/disables user service.",
                        "Отключить: выключает авто-режим и останавливает/выключает user service.",
                    ))
                    .size(12.0)
                    .color(MUTED),
                );
                ui.label(
                    RichText::new(loc(
                        lang,
                        "Remove All Traces: removes user data/state/service files and runs privileged cleanup for udev/uinput/group settings.",
                        "Удалить все следы: удаляет пользовательские данные/состояние/service-файлы и запускает привилегированную очистку udev/uinput/группы.",
                    ))
                    .size(12.0)
                    .color(MUTED),
                );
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
        let lang = self.config.gui.language;
        // Always (re)sync the unit file so stale ExecStart paths are repaired automatically.
        self.install_service()?;
        if self.can_start_service_now() {
            systemctl_user(&["enable", "--now", SERVICE_NAME])?;
            self.message = loc(
                lang,
                "User service enabled and started.",
                "User service включён и запущен.",
            )
            .to_string();
        } else {
            systemctl_user(&["enable", SERVICE_NAME])?;
            self.message = if self.udev_status.relogin_required {
                loc(
                    lang,
                    "User service enabled. It will start with full-access permissions after you log out and back in.",
                    "User service включён. Он стартует с full-access правами после выхода из сеанса и повторного входа.",
                )
                .to_string()
            } else {
                loc(
                    lang,
                    "User service enabled. Start it after device access becomes available.",
                    "User service включён. Запустите его после того, как доступ к устройствам станет доступен.",
                )
                .to_string()
            };
        }
        self.message_type = MessageType::Success;
        self.refresh_setup_state();
        Ok(())
    }

    /// Выключение автозапуска
    fn disable_autostart(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        systemctl_user(&["disable", "--now", SERVICE_NAME])?;
        self.message = loc(lang, "User service disabled.", "User service выключён.").to_string();
        self.message_type = MessageType::Success;
        self.refresh_setup_state();
        Ok(())
    }

    fn can_start_service_now(&self) -> bool {
        self.udev_status.session_in_group
            && self.local_platform.evdev_access
            && self.local_platform.uinput_access
    }

    /// Установка сервиса
    fn install_service(&mut self) -> Result<()> {
        let service_dir = home_dir()
            .ok_or_else(|| anyhow!("HOME is not set"))?
            .join(".config/systemd/user");
        fs::create_dir_all(&service_dir)?;

        let daemon_path = detect_daemon_executable()?;
        let unit_path = service_dir.join(SERVICE_NAME);
        let unit_content = build_user_service(&daemon_path, self.paths.portable_root.as_deref());
        fs::write(&unit_path, unit_content)?;

        systemctl_user(&["daemon-reload"])?;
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
fn current_user_name() -> Option<String> {
    if let Ok(user) = env::var("USER") {
        let trimmed = user.trim();
        if !trimmed.is_empty() && trimmed != "root" {
            return Some(trimmed.to_string());
        }
    }

    let output = Command::new("id").arg("-un").output().ok()?;
    if !output.status.success() {
        return None;
    }

    let user = String::from_utf8(output.stdout).ok()?;
    let trimmed = user.trim();
    if trimmed.is_empty() || trimmed == "root" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn check_account_group_membership(user_name: &str, group_name: &str) -> bool {
    group_listing(&["-nG", user_name])
        .map(|groups| groups.iter().any(|group| group == group_name))
        .unwrap_or(false)
}

fn check_session_group_membership(group_name: &str) -> bool {
    group_listing(&["-nG"])
        .map(|groups| groups.iter().any(|group| group == group_name))
        .unwrap_or(false)
}

fn group_listing(args: &[&str]) -> Option<Vec<String>> {
    let output = Command::new("id").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }

    let groups = String::from_utf8(output.stdout).ok()?;
    Some(groups.split_whitespace().map(str::to_string).collect())
}

/// Поиск скрипта установки
fn find_install_script() -> Option<PathBuf> {
    if let Some(root) = current_bundle_root() {
        for portable_script in [
            root.join("scripts/install-udev-polkit.sh"),
            root.join("systemd/install-udev.sh"),
        ] {
            if portable_script.exists() {
                return Some(portable_script);
            }
        }
    }

    let cwd_script = PathBuf::from("scripts/install-udev-polkit.sh");
    if cwd_script.exists() {
        return Some(cwd_script);
    }

    for packaged_script in [
        PathBuf::from("/usr/share/myswitcher/install-udev-polkit.sh"),
        PathBuf::from("/usr/share/myswitcher/install-udev.sh"),
    ] {
        if packaged_script.exists() {
            return Some(packaged_script);
        }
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

fn systemctl_user_ignore_missing(args: &[&str]) -> Result<()> {
    match systemctl_user(args) {
        Ok(_) => Ok(()),
        Err(error) => {
            if is_missing_unit_error(&error.to_string()) {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

fn is_missing_unit_error(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    normalized.contains("could not be found")
        || normalized.contains("unit not found")
        || normalized.contains("not loaded")
        || normalized.contains("no such file")
        || normalized.contains("not-found")
}

fn stop_and_disable_service(_best_effort: bool) -> Result<()> {
    let mut failures = Vec::new();

    if let Err(error) = systemctl_user_ignore_missing(&["disable", "--now", SERVICE_NAME]) {
        failures.push(error.to_string());
    }

    if let Err(error) = systemctl_user_ignore_missing(&["stop", SERVICE_NAME]) {
        failures.push(error.to_string());
    }

    if let Err(error) = systemctl_user_ignore_missing(&["disable", SERVICE_NAME]) {
        failures.push(error.to_string());
    }

    if failures.is_empty() {
        Ok(())
    } else {
        bail!("{}", failures.join(" | "))
    }
}

fn remove_local_traces(paths: &AppPaths, socket_path: &Path) -> Result<()> {
    let mut remove_file_targets = vec![
        paths.config_path.as_path(),
        paths.learning_path.as_path(),
        paths.stats_path.as_path(),
        paths.ml_model_path.as_path(),
        paths.ml_feedback_path.as_path(),
        paths.crash_state_path.as_path(),
        paths.socket_path.as_path(),
    ];
    if socket_path != paths.socket_path.as_path() {
        remove_file_targets.push(socket_path);
    }

    for file in remove_file_targets {
        remove_file_if_exists(file)?;
    }

    if let Some(home) = home_dir() {
        for unit_path in [
            home.join(".config/systemd/user").join(SERVICE_NAME),
            home.join(".config/systemd/user/default.target.wants")
                .join(SERVICE_NAME),
            home.join(".local/share/systemd/user").join(SERVICE_NAME),
        ] {
            remove_file_if_exists(&unit_path)?;
        }
    }

    for dir in [&paths.log_dir, &paths.state_dir, &paths.data_dir, &paths.config_dir] {
        remove_dir_all_if_exists(dir)?;
    }

    if paths.portable_mode {
        if let Some(root) = &paths.portable_root {
            let portable_root = root.join(".myswitcher-portable");
            remove_dir_if_empty(&portable_root)?;
        }
    }

    let _ = systemctl_user_ignore_missing(&["daemon-reload"]);
    Ok(())
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

fn remove_dir_all_if_exists(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }

    fs::remove_dir_all(path).with_context(|| format!("failed to remove {}", path.display()))
}

fn remove_dir_if_empty(path: &Path) -> Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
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
        if let Some(candidate) = first_existing_daemon_candidate(&root) {
            return Ok(candidate);
        }

        // Source checkout fallback: if daemon binary is missing but Cargo.toml exists,
        // try building myswitcherd once so one-click setup can recover automatically.
        if root.join("Cargo.toml").exists() {
            let build_status = Command::new("cargo")
                .current_dir(&root)
                .args(["build", "-p", "myswitcher-daemon"])
                .status()
                .context("failed to invoke cargo build for myswitcher-daemon")?;

            if build_status.success() {
                if let Some(candidate) = first_existing_daemon_candidate(&root) {
                    return Ok(candidate);
                }
            }
        }
    }

    let packaged = PathBuf::from("/usr/bin/myswitcherd");
    if packaged.exists() {
        return Ok(packaged);
    }

    bail!("could not locate myswitcherd next to the GUI executable or in /usr/bin")
}

fn first_existing_daemon_candidate(root: &Path) -> Option<PathBuf> {
    for candidate in [
        root.join("bin/myswitcherd"),
        root.join("target/debug/myswitcherd"),
        root.join("target/release/myswitcherd"),
    ] {
        if candidate.exists() {
            return Some(candidate);
        }
    }

    None
}

fn build_user_service(daemon_path: &Path, portable_root: Option<&Path>) -> String {
    let mut unit = vec![
        "[Unit]".to_string(),
        "Description=MySwitcher keyboard layout daemon".to_string(),
        "After=graphical-session.target".to_string(),
        "PartOf=graphical-session.target".to_string(),
        String::new(),
        "[Service]".to_string(),
        "Type=simple".to_string(),
        format!(
            "ExecStart={} --mode configured",
            systemd_quote(&daemon_path.to_string_lossy())
        ),
        "Restart=on-failure".to_string(),
        "RestartSec=2".to_string(),
        format!("Environment={}", systemd_quote("RUST_LOG=info")),
    ];

    if let Some(root) = portable_root {
        let root_str = root.to_string_lossy();
        unit.push(format!("WorkingDirectory={root_str}"));
        unit.push(format!(
            "Environment={}",
            systemd_quote(&format!("MYSWITCHER_PORTABLE_ROOT={root_str}"))
        ));
    }

    unit.extend([
        String::new(),
        "[Install]".to_string(),
        "WantedBy=default.target".to_string(),
    ]);

    format!("{}\n", unit.join("\n"))
}

fn systemd_quote(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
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

fn normalize_full_access_backend(config: &mut AppConfig) -> bool {
    let mut changed = false;

    if config.backend.mode != BackendMode::Evdev {
        config.backend.mode = BackendMode::Evdev;
        changed = true;
    }

    if !config.backend.enable_evdev {
        config.backend.enable_evdev = true;
        changed = true;
    }

    if !config.backend.enable_wayland {
        config.backend.enable_wayland = true;
        changed = true;
    }

    if !config.backend.enable_x11 {
        config.backend.enable_x11 = true;
        changed = true;
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::{build_user_service, normalize_full_access_backend, systemd_quote};
    use myswitcher_config::{AppConfig, BackendMode};
    use std::path::Path;

    #[test]
    fn systemd_quote_escapes_special_characters() {
        assert_eq!(
            systemd_quote("/tmp/MySwitcher \"portable\"\\bundle"),
            "\"/tmp/MySwitcher \\\"portable\\\"\\\\bundle\""
        );
    }

    #[test]
    fn build_user_service_preserves_portable_root() {
        let unit = build_user_service(
            Path::new("/tmp/MySwitcher/bin/myswitcherd"),
            Some(Path::new("/tmp/MySwitcher bundle")),
        );

        assert!(unit.contains("ExecStart=\"/tmp/MySwitcher/bin/myswitcherd\" --mode configured"));
        assert!(unit.contains("WorkingDirectory=/tmp/MySwitcher bundle"));
        assert!(unit.contains("Environment=\"MYSWITCHER_PORTABLE_ROOT=/tmp/MySwitcher bundle\""));
    }

    #[test]
    fn normalize_full_access_backend_switches_mode_and_capabilities() {
        let mut config = AppConfig::default();
        config.backend.mode = BackendMode::X11;
        config.backend.enable_evdev = false;
        config.backend.enable_wayland = false;
        config.backend.enable_x11 = false;

        let changed = normalize_full_access_backend(&mut config);

        assert!(changed);
        assert_eq!(config.backend.mode, BackendMode::Evdev);
        assert!(config.backend.enable_evdev);
        assert!(config.backend.enable_wayland);
        assert!(config.backend.enable_x11);
    }

    #[test]
    fn normalize_full_access_backend_is_idempotent() {
        let mut config = AppConfig::default();
        let changed = normalize_full_access_backend(&mut config);
        assert!(!changed);
    }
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
