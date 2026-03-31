use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{anyhow, bail, Context, Result};
use eframe::egui::{self, Color32, RichText, Stroke};
use myswitcher_config::{AppConfig, AppPaths, BackendMode, UiLanguage};
use myswitcher_core::{DecisionContext, FieldKind, Layout};
use myswitcher_ipc::{request, ClientRequest, DaemonResponse, DaemonStatus, StatsSnapshot};
use tokio::runtime::Runtime;
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

const SERVICE_NAME: &str = "myswitcherd.service";
const EMBEDDED_ICON_SVG: &str = include_str!("../../../assets/icon.svg");
const BG: Color32 = Color32::from_rgb(244, 239, 231);
const CARD: Color32 = Color32::from_rgb(255, 252, 248);
const BORDER: Color32 = Color32::from_rgb(216, 223, 228);
const INK: Color32 = Color32::from_rgb(36, 49, 61);
const MUTED: Color32 = Color32::from_rgb(104, 116, 129);
const BLUE: Color32 = Color32::from_rgb(42, 84, 130);
const BLUE_SOFT: Color32 = Color32::from_rgb(226, 236, 248);
const ORANGE: Color32 = Color32::from_rgb(196, 97, 52);
const ORANGE_SOFT: Color32 = Color32::from_rgb(253, 235, 226);
const GREEN: Color32 = Color32::from_rgb(58, 126, 88);
const GREEN_SOFT: Color32 = Color32::from_rgb(226, 241, 232);

#[derive(Debug, Clone, Default)]
struct ServiceState {
    installed: bool,
    enabled: bool,
    running: bool,
    unit_path: Option<PathBuf>,
    details: String,
}

#[derive(Debug, Clone, Default)]
struct DesktopState {
    menu_launcher_available: bool,
    desktop_shortcut_available: bool,
    app_launcher_path: PathBuf,
    desktop_shortcut_path: PathBuf,
    details: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Page {
    #[default]
    Overview,
    General,
    Hotkeys,
    Exceptions,
    Desktop,
    Diagnostics,
}

pub struct MySwitcherGui {
    runtime: Runtime,
    paths: AppPaths,
    config_path: PathBuf,
    socket_path: PathBuf,
    config: AppConfig,
    active_page: Page,
    daemon_status: Option<DaemonStatus>,
    stats_snapshot: Option<StatsSnapshot>,
    status_json: String,
    stats_json: String,
    service_message: String,
    desktop_message: String,
    config_message: String,
    sample_token: String,
    sample_result: String,
    export_path: String,
    import_path: String,
    apps_text: String,
    words_text: String,
    abbreviations_text: String,
    desired_autostart: bool,
    service_state: ServiceState,
    desktop_state: DesktopState,
    _tray: Option<TrayIcon>,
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

        let mut gui = Self {
            runtime,
            paths: paths.clone(),
            config_path,
            socket_path,
            config,
            active_page: Page::Overview,
            daemon_status: None,
            stats_snapshot: None,
            status_json: String::new(),
            stats_json: String::new(),
            service_message: String::new(),
            desktop_message: String::new(),
            config_message: String::new(),
            sample_token: "ghbdtn".to_string(),
            sample_result: String::new(),
            export_path: paths
                .state_dir
                .join("config-backup.toml")
                .to_string_lossy()
                .into_owned(),
            import_path: paths
                .state_dir
                .join("config-backup.toml")
                .to_string_lossy()
                .into_owned(),
            apps_text: String::new(),
            words_text: String::new(),
            abbreviations_text: String::new(),
            desired_autostart: false,
            service_state: ServiceState::default(),
            desktop_state: DesktopState::default(),
            _tray: init_tray().ok(),
        };

        gui.sync_form_from_config();
        gui.refresh_service_state()?;
        gui.refresh_desktop_state()?;
        let _ = gui.refresh_status();
        let _ = gui.refresh_stats();
        Ok(gui)
    }

    fn sync_form_from_config(&mut self) {
        self.apps_text = self.config.exceptions.apps.join("\n");
        self.words_text = self.config.exceptions.words.join("\n");
        self.abbreviations_text = self.config.exceptions.abbreviations.join("\n");
    }

    fn sync_config_from_form(&mut self) {
        self.config.exceptions.apps = parse_lines(&self.apps_text);
        self.config.exceptions.words = parse_lines(&self.words_text);
        self.config.exceptions.abbreviations = parse_lines(&self.abbreviations_text);
    }

    fn set_language(&mut self, language: UiLanguage) {
        if self.config.gui.language == language {
            return;
        }

        self.sync_config_from_form();
        self.config.gui.language = language;
        match self.config.save(&self.config_path) {
            Ok(()) => {
                self.config_message = loc_owned(
                    language,
                    "Interface language saved.".to_string(),
                    "Язык интерфейса сохранён.".to_string(),
                );
            }
            Err(error) => {
                self.config_message = loc_owned(
                    language,
                    format!("Failed to save interface language: {error:#}"),
                    format!("Не удалось сохранить язык интерфейса: {error:#}"),
                );
            }
        }
    }

    fn save_config(&mut self) -> Result<()> {
        self.sync_config_from_form();
        self.config.save(&self.config_path)?;
        self.config_message = loc_owned(
            self.config.gui.language,
            format!("Saved configuration to {}", self.config_path.display()),
            format!("Конфигурация сохранена в {}", self.config_path.display()),
        );
        Ok(())
    }

    fn save_and_reload_daemon(&mut self) -> Result<()> {
        self.save_config()?;
        match self.reload_daemon() {
            Ok(()) => {
                self.config_message = loc_owned(
                    self.config.gui.language,
                    "Configuration saved and daemon reloaded.".to_string(),
                    "Конфигурация сохранена, демон перезагружен.".to_string(),
                );
                Ok(())
            }
            Err(error) => {
                self.config_message = loc_owned(
                    self.config.gui.language,
                    format!("Configuration saved, but daemon reload failed: {error:#}"),
                    format!("Конфигурация сохранена, но перезагрузка демона не удалась: {error:#}"),
                );
                Err(error)
            }
        }
    }

    fn export_config(&mut self) -> Result<()> {
        self.sync_config_from_form();
        let target = PathBuf::from(self.export_path.trim());
        if target.as_os_str().is_empty() {
            bail!(loc(
                self.config.gui.language,
                "Export path is empty",
                "Путь экспорта пустой",
            ));
        }

        self.config.save(&target)?;
        self.config_message = loc_owned(
            self.config.gui.language,
            format!("Exported configuration to {}", target.display()),
            format!("Конфигурация экспортирована в {}", target.display()),
        );
        Ok(())
    }

    fn import_config(&mut self) -> Result<()> {
        let source = PathBuf::from(self.import_path.trim());
        if source.as_os_str().is_empty() {
            bail!(loc(
                self.config.gui.language,
                "Import path is empty",
                "Путь импорта пустой",
            ));
        }
        if !source.exists() {
            bail!(
                "{}: {}",
                loc(
                    self.config.gui.language,
                    "Import path does not exist",
                    "Путь импорта не существует",
                ),
                source.display()
            );
        }

        self.config = AppConfig::load_or_default(&source)?;
        self.sync_form_from_config();
        self.config.save(&self.config_path)?;
        self.config_message = loc_owned(
            self.config.gui.language,
            format!(
                "Imported configuration from {} into {}",
                source.display(),
                self.config_path.display()
            ),
            format!(
                "Конфигурация импортирована из {} в {}",
                source.display(),
                self.config_path.display()
            ),
        );
        Ok(())
    }

    fn refresh_status(&mut self) -> Result<()> {
        let response = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::Status))?;

        if let DaemonResponse::Status(status) = &response {
            self.daemon_status = Some(status.clone());
        }
        self.status_json = serde_json::to_string_pretty(&response)?;
        Ok(())
    }

    fn refresh_stats(&mut self) -> Result<()> {
        let response = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::Stats))?;

        if let DaemonResponse::Stats(stats) = &response {
            self.stats_snapshot = Some(stats.clone());
        }
        self.stats_json = serde_json::to_string_pretty(&response)?;
        Ok(())
    }

    fn reload_daemon(&mut self) -> Result<()> {
        let response = self
            .runtime
            .block_on(request(&self.socket_path, &ClientRequest::ReloadConfig))?;
        self.status_json = serde_json::to_string_pretty(&response)?;
        let _ = self.refresh_status();
        Ok(())
    }

    fn sample_convert(&mut self) -> Result<()> {
        let response = self.runtime.block_on(request(
            &self.socket_path,
            &ClientRequest::ConvertToken {
                token: self.sample_token.clone(),
                context: DecisionContext {
                    active_layout: Layout::EnUs,
                    field_kind: FieldKind::Normal,
                    manual: true,
                    ..DecisionContext::default()
                },
            },
        ))?;

        self.sample_result = serde_json::to_string_pretty(&response)?;
        Ok(())
    }

    fn refresh_service_state(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        let unit_path = existing_service_unit_path();
        let active_result = systemctl_user(&["is-active", SERVICE_NAME]);
        let enabled_result = systemctl_user(&["is-enabled", SERVICE_NAME]);
        let status_output = systemctl_user(&["status", "--no-pager", "--lines=12", SERVICE_NAME]);

        let running = matches!(
            active_result.as_ref().map(|item| item.0.trim()),
            Ok("active")
        );
        let enabled = matches!(
            enabled_result.as_ref().map(|item| item.0.trim()),
            Ok("enabled")
        );
        let installed = unit_path.is_some();

        let mut details = vec![format!(
            "{}: {}",
            loc(lang, "Service installed", "Сервис установлен"),
            bool_word(lang, installed)
        )];
        if let Some(path) = unit_path.as_ref() {
            details.push(format!(
                "{}: {}",
                loc(lang, "Unit path", "Путь unit-файла"),
                path.display()
            ));
        } else {
            details.push(loc_owned(
                lang,
                "Unit path: not found in user/system locations".to_string(),
                "Путь unit-файла: не найден в пользовательских/системных локациях".to_string(),
            ));
        }
        details.push(format!(
            "{}: {}",
            loc(lang, "Running", "Запущен"),
            bool_word(lang, running)
        ));
        details.push(format!(
            "{}: {}",
            loc(lang, "Autostart enabled", "Автозапуск включён"),
            bool_word(lang, enabled)
        ));

        match status_output {
            Ok((stdout, stderr)) => {
                if !stdout.trim().is_empty() {
                    details.push(String::new());
                    details.push(stdout.trim().to_string());
                }
                if !stderr.trim().is_empty() {
                    details.push(String::new());
                    details.push(stderr.trim().to_string());
                }
            }
            Err(error) => details.push(loc_owned(
                lang,
                format!("Status query error: {error:#}"),
                format!("Ошибка запроса статуса: {error:#}"),
            )),
        }

        self.desired_autostart = enabled;
        self.service_state = ServiceState {
            installed,
            enabled,
            running,
            unit_path,
            details: details.join("\n"),
        };
        Ok(())
    }

    fn install_or_update_user_service(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        let service_dir = home_dir()
            .ok_or_else(|| anyhow!(loc(lang, "HOME is not set", "HOME не задан")))?
            .join(".config/systemd/user");
        fs::create_dir_all(&service_dir)
            .with_context(|| format!("failed to create {}", service_dir.display()))?;

        let daemon_path = detect_daemon_executable()?;
        let unit_path = service_dir.join(SERVICE_NAME);
        let unit_content = build_user_service(&daemon_path);
        fs::write(&unit_path, unit_content)
            .with_context(|| format!("failed to write {}", unit_path.display()))?;

        let (stdout, stderr) = systemctl_user(&["daemon-reload"])?;
        self.service_message = loc_owned(
            lang,
            format!(
                "Installed user service at {}\n{}{}",
                unit_path.display(),
                stdout,
                suffix_stderr(&stderr)
            ),
            format!(
                "Пользовательский сервис установлен в {}\n{}{}",
                unit_path.display(),
                stdout,
                suffix_stderr(&stderr)
            ),
        );
        self.refresh_service_state()?;
        Ok(())
    }

    fn remove_user_service(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        let unit_path = home_dir()
            .ok_or_else(|| anyhow!(loc(lang, "HOME is not set", "HOME не задан")))?
            .join(".config/systemd/user")
            .join(SERVICE_NAME);

        let _ = systemctl_user(&["disable", "--now", SERVICE_NAME]);
        if unit_path.exists() {
            fs::remove_file(&unit_path)
                .with_context(|| format!("failed to remove {}", unit_path.display()))?;
        }
        let _ = systemctl_user(&["daemon-reload"]);
        self.service_message = loc_owned(
            lang,
            format!("Removed user service {}", unit_path.display()),
            format!("Пользовательский сервис удалён {}", unit_path.display()),
        );
        self.refresh_service_state()?;
        Ok(())
    }

    fn apply_autostart(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        if self.desired_autostart && !self.service_state.installed {
            self.install_or_update_user_service()?;
        }

        let command = if self.desired_autostart {
            ["enable", SERVICE_NAME]
        } else {
            ["disable", SERVICE_NAME]
        };

        let (stdout, stderr) = systemctl_user(&command)?;
        self.service_message = loc_owned(
            lang,
            format!(
                "{}\n{}{}",
                if self.desired_autostart {
                    "Autostart enabled."
                } else {
                    "Autostart disabled."
                },
                stdout,
                suffix_stderr(&stderr)
            ),
            format!(
                "{}\n{}{}",
                if self.desired_autostart {
                    "Автозапуск включён."
                } else {
                    "Автозапуск выключен."
                },
                stdout,
                suffix_stderr(&stderr)
            ),
        );
        self.refresh_service_state()?;
        Ok(())
    }

    fn start_service(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        if !self.service_state.installed {
            self.install_or_update_user_service()?;
        }
        let (stdout, stderr) = systemctl_user(&["start", SERVICE_NAME])?;
        self.service_message = loc_owned(
            lang,
            format!("Daemon started.\n{}{}", stdout, suffix_stderr(&stderr)),
            format!("Демон запущен.\n{}{}", stdout, suffix_stderr(&stderr)),
        );
        self.refresh_service_state()?;
        let _ = self.refresh_status();
        Ok(())
    }

    fn stop_service(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        let (stdout, stderr) = systemctl_user(&["stop", SERVICE_NAME])?;
        self.service_message = loc_owned(
            lang,
            format!("Daemon stopped.\n{}{}", stdout, suffix_stderr(&stderr)),
            format!("Демон остановлен.\n{}{}", stdout, suffix_stderr(&stderr)),
        );
        self.refresh_service_state()?;
        Ok(())
    }

    fn restart_service(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        if !self.service_state.installed {
            self.install_or_update_user_service()?;
        }
        let (stdout, stderr) = systemctl_user(&["restart", SERVICE_NAME])?;
        self.service_message = loc_owned(
            lang,
            format!("Daemon restarted.\n{}{}", stdout, suffix_stderr(&stderr)),
            format!("Демон перезапущен.\n{}{}", stdout, suffix_stderr(&stderr)),
        );
        self.refresh_service_state()?;
        let _ = self.refresh_status();
        Ok(())
    }

    fn refresh_desktop_state(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        let app_launcher_path = home_dir()
            .ok_or_else(|| anyhow!(loc(lang, "HOME is not set", "HOME не задан")))?
            .join(".local/share/applications/myswitcher.desktop");
        let desktop_shortcut_path = desktop_dir()?.join("MySwitcher.desktop");

        let system_launcher = Path::new("/usr/share/applications/myswitcher.desktop");
        let system_icon = Path::new("/usr/share/icons/hicolor/scalable/apps/myswitcher.svg");
        let local_icon = home_dir()
            .ok_or_else(|| anyhow!(loc(lang, "HOME is not set", "HOME не задан")))?
            .join(".local/share/icons/hicolor/scalable/apps/myswitcher.svg");

        let menu_launcher_available = app_launcher_path.exists() || system_launcher.exists();
        let desktop_shortcut_available = desktop_shortcut_path.exists();

        self.desktop_state = DesktopState {
            menu_launcher_available,
            desktop_shortcut_available,
            app_launcher_path: app_launcher_path.clone(),
            desktop_shortcut_path: desktop_shortcut_path.clone(),
            details: loc_owned(
                lang,
                format!(
                    "Menu launcher: {}\nMenu path: {}\nDesktop shortcut: {}\nDesktop path: {}\nIcon installed: {}",
                    bool_word(lang, menu_launcher_available),
                    app_launcher_path_or_system(&app_launcher_path),
                    bool_word(lang, desktop_shortcut_available),
                    desktop_shortcut_path.display(),
                    bool_word(lang, local_icon.exists() || system_icon.exists())
                ),
                format!(
                    "Запись в меню: {}\nПуть в меню: {}\nЯрлык на рабочем столе: {}\nПуть ярлыка: {}\nИконка установлена: {}",
                    bool_word(lang, menu_launcher_available),
                    app_launcher_path_or_system(&app_launcher_path),
                    bool_word(lang, desktop_shortcut_available),
                    desktop_shortcut_path.display(),
                    bool_word(lang, local_icon.exists() || system_icon.exists())
                ),
            ),
        };
        Ok(())
    }

    fn install_menu_launcher(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        let home =
            home_dir().ok_or_else(|| anyhow!(loc(lang, "HOME is not set", "HOME не задан")))?;
        let applications_dir = home.join(".local/share/applications");
        let icons_dir = home.join(".local/share/icons/hicolor/scalable/apps");
        fs::create_dir_all(&applications_dir)
            .with_context(|| format!("failed to create {}", applications_dir.display()))?;
        fs::create_dir_all(&icons_dir)
            .with_context(|| format!("failed to create {}", icons_dir.display()))?;

        let desktop_file = applications_dir.join("myswitcher.desktop");
        let icon_file = icons_dir.join("myswitcher.svg");
        fs::write(&icon_file, EMBEDDED_ICON_SVG)
            .with_context(|| format!("failed to write {}", icon_file.display()))?;
        fs::write(
            &desktop_file,
            build_desktop_entry(&detect_gui_executable()?, "myswitcher"),
        )
        .with_context(|| format!("failed to write {}", desktop_file.display()))?;

        self.desktop_message = loc_owned(
            lang,
            format!(
                "Installed launcher in the application menu.\nDesktop file: {}\nIcon: {}",
                desktop_file.display(),
                icon_file.display()
            ),
            format!(
                "Запись в меню приложений установлена.\nDesktop-файл: {}\nИконка: {}",
                desktop_file.display(),
                icon_file.display()
            ),
        );
        self.refresh_desktop_state()?;
        Ok(())
    }

    fn install_desktop_shortcut(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        self.install_menu_launcher()?;

        let desktop_file = desktop_dir()?.join("MySwitcher.desktop");
        fs::write(
            &desktop_file,
            build_desktop_entry(&detect_gui_executable()?, "myswitcher"),
        )
        .with_context(|| format!("failed to write {}", desktop_file.display()))?;

        let mut permissions = fs::metadata(&desktop_file)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&desktop_file, permissions)?;

        self.desktop_message = loc_owned(
            lang,
            format!(
                "Desktop shortcut installed at {}.\nYou can now launch MySwitcher from the desktop or app menu.",
                desktop_file.display()
            ),
            format!(
                "Ярлык на рабочем столе установлен: {}.\nТеперь MySwitcher можно запускать с рабочего стола или из меню приложений.",
                desktop_file.display()
            ),
        );
        self.refresh_desktop_state()?;
        Ok(())
    }

    fn remove_desktop_shortcut(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        let desktop_file = desktop_dir()?.join("MySwitcher.desktop");
        if desktop_file.exists() {
            fs::remove_file(&desktop_file)
                .with_context(|| format!("failed to remove {}", desktop_file.display()))?;
        }
        self.desktop_message = loc_owned(
            lang,
            format!("Removed desktop shortcut {}", desktop_file.display()),
            format!("Ярлык на рабочем столе удалён {}", desktop_file.display()),
        );
        self.refresh_desktop_state()?;
        Ok(())
    }

    fn remove_menu_launcher(&mut self) -> Result<()> {
        let lang = self.config.gui.language;
        let home =
            home_dir().ok_or_else(|| anyhow!(loc(lang, "HOME is not set", "HOME не задан")))?;
        let desktop_file = home.join(".local/share/applications/myswitcher.desktop");
        let icon_file = home.join(".local/share/icons/hicolor/scalable/apps/myswitcher.svg");

        if desktop_file.exists() {
            fs::remove_file(&desktop_file)
                .with_context(|| format!("failed to remove {}", desktop_file.display()))?;
        }
        if icon_file.exists() {
            fs::remove_file(&icon_file)
                .with_context(|| format!("failed to remove {}", icon_file.display()))?;
        }

        self.desktop_message = loc_owned(
            lang,
            format!(
                "Removed local menu launcher {}\nRemoved local icon {}",
                desktop_file.display(),
                icon_file.display()
            ),
            format!(
                "Локальная запись в меню удалена {}\nЛокальная иконка удалена {}",
                desktop_file.display(),
                icon_file.display()
            ),
        );
        self.refresh_desktop_state()?;
        Ok(())
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        let lang = self.config.gui.language;
        egui::TopBottomPanel::top("top_bar")
            .exact_height(92.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new(loc(lang, "MySwitcher", "MySwitcher"))
                                .size(26.0)
                                .strong()
                                .color(INK),
                        );
                        ui.label(
                            RichText::new(loc(
                                lang,
                                "Smart offline keyboard layout switching for Linux",
                                "Умное офлайн-переключение раскладки для Linux",
                            ))
                            .size(14.0)
                            .color(MUTED),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(loc(
                                        lang,
                                        "Save & Apply",
                                        "Сохранить и применить",
                                    ))
                                    .color(Color32::WHITE),
                                )
                                .fill(ORANGE),
                            )
                            .clicked()
                        {
                            if let Err(error) = self.save_and_reload_daemon() {
                                self.config_message = loc_owned(
                                    lang,
                                    format!("Save/apply failed: {error:#}"),
                                    format!("Сохранение/применение не удалось: {error:#}"),
                                );
                            }
                        }

                        ui.add_space(12.0);
                        render_language_switch(ui, lang, &mut |target| self.set_language(target));
                        ui.add_space(12.0);
                        ui.checkbox(
                            &mut self.config.general.auto_switch,
                            loc(lang, "Automatic switching", "Автопереключение"),
                        );
                    });
                });
            });
    }

    fn render_side_bar(&mut self, ctx: &egui::Context) {
        let lang = self.config.gui.language;
        egui::SidePanel::left("side_bar")
            .resizable(false)
            .exact_width(220.0)
            .show(ctx, |ui| {
                ui.add_space(10.0);
                status_card(
                    ui,
                    loc(lang, "Daemon", "Демон"),
                    if self.service_state.running {
                        loc(lang, "Running", "Запущен")
                    } else {
                        loc(lang, "Stopped", "Остановлен")
                    },
                    if self.service_state.running {
                        GREEN_SOFT
                    } else {
                        ORANGE_SOFT
                    },
                    if self.service_state.running {
                        GREEN
                    } else {
                        ORANGE
                    },
                );
                ui.add_space(8.0);
                status_card(
                    ui,
                    loc(lang, "Autostart", "Автозапуск"),
                    if self.service_state.enabled {
                        loc(lang, "Enabled", "Включён")
                    } else {
                        loc(lang, "Disabled", "Выключен")
                    },
                    if self.service_state.enabled {
                        BLUE_SOFT
                    } else {
                        ORANGE_SOFT
                    },
                    if self.service_state.enabled {
                        BLUE
                    } else {
                        ORANGE
                    },
                );
                ui.add_space(16.0);

                for page in [
                    Page::Overview,
                    Page::General,
                    Page::Hotkeys,
                    Page::Exceptions,
                    Page::Desktop,
                    Page::Diagnostics,
                ] {
                    let selected = self.active_page == page;
                    let frame = egui::Frame::group(ui.style())
                        .fill(if selected { BLUE_SOFT } else { CARD })
                        .stroke(Stroke::new(1.0, if selected { BLUE } else { BORDER }))
                        .inner_margin(egui::Margin::same(12));

                    frame.show(ui, |ui| {
                        if ui
                            .selectable_label(
                                selected,
                                RichText::new(page_title(lang, page))
                                    .strong()
                                    .color(if selected { BLUE } else { INK }),
                            )
                            .clicked()
                        {
                            self.active_page = page;
                        }
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(page_subtitle(lang, page))
                                .size(12.0)
                                .color(MUTED),
                        );
                    });
                    ui.add_space(8.0);
                }
            });
    }

    fn render_overview(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.gui.language;
        card(
            ui,
            loc(lang, "Overview", "Обзор"),
            loc(
                lang,
                "A compact dashboard similar to a desktop utility panel: current state, quick actions, and the key switch.",
                "Компактная обзорная панель в стиле desktop utility: текущее состояние, быстрые действия и главный переключатель.",
            ),
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    render_badge(
                        ui,
                        loc(lang, "Automatic switching", "Автопереключение"),
                        if self.config.general.auto_switch {
                            loc(lang, "On", "Вкл")
                        } else {
                            loc(lang, "Off", "Выкл")
                        },
                        if self.config.general.auto_switch {
                            GREEN_SOFT
                        } else {
                            ORANGE_SOFT
                        },
                        if self.config.general.auto_switch {
                            GREEN
                        } else {
                            ORANGE
                        },
                    );
                    render_badge(
                        ui,
                        loc(lang, "Daemon", "Демон"),
                        if self.service_state.running {
                            loc(lang, "Running", "Запущен")
                        } else {
                            loc(lang, "Stopped", "Остановлен")
                        },
                        if self.service_state.running {
                            GREEN_SOFT
                        } else {
                            ORANGE_SOFT
                        },
                        if self.service_state.running {
                            GREEN
                        } else {
                            ORANGE
                        },
                    );
                    render_badge(
                        ui,
                        loc(lang, "Layout pair", "Пара раскладок"),
                        "EN / RU",
                        BLUE_SOFT,
                        BLUE,
                    );
                });
                ui.add_space(12.0);
                ui.horizontal_wrapped(|ui| {
                    action_button(ui, loc(lang, "Save & Apply", "Сохранить и применить"), ORANGE, || {
                        if let Err(error) = self.save_and_reload_daemon() {
                            self.config_message = loc_owned(
                                lang,
                                format!("Save/apply failed: {error:#}"),
                                format!("Сохранение/применение не удалось: {error:#}"),
                            );
                        }
                    });
                    action_button(ui, loc(lang, "Start daemon", "Запустить демон"), BLUE, || {
                        if let Err(error) = self.start_service() {
                            self.service_message = loc_owned(
                                lang,
                                format!("Start failed: {error:#}"),
                                format!("Запуск не удался: {error:#}"),
                            );
                        }
                    });
                    action_button(ui, loc(lang, "Restart daemon", "Перезапустить демон"), BLUE, || {
                        if let Err(error) = self.restart_service() {
                            self.service_message = loc_owned(
                                lang,
                                format!("Restart failed: {error:#}"),
                                format!("Перезапуск не удался: {error:#}"),
                            );
                        }
                    });
                    action_button(
                        ui,
                        loc(lang, "Create desktop icon", "Создать иконку на рабочем столе"),
                        BLUE,
                        || {
                            if let Err(error) = self.install_desktop_shortcut() {
                                self.desktop_message = loc_owned(
                                    lang,
                                    format!("Desktop shortcut install failed: {error:#}"),
                                    format!("Не удалось установить ярлык: {error:#}"),
                                );
                            }
                        },
                    );
                });
            },
        );

        ui.add_space(12.0);
        ui.columns(2, |columns| {
            card(
                &mut columns[0],
                loc(lang, "Current status", "Текущее состояние"),
                loc(
                    lang,
                    "Live state from the service and desktop integration.",
                    "Состояние сервиса и desktop-интеграции.",
                ),
                |ui| {
                    stat_row(
                        ui,
                        loc(lang, "Daemon", "Демон"),
                        if self.service_state.running {
                            loc(lang, "Running", "Запущен")
                        } else {
                            loc(lang, "Stopped", "Остановлен")
                        },
                    );
                    stat_row(
                        ui,
                        loc(lang, "Autostart", "Автозапуск"),
                        if self.service_state.enabled {
                            loc(lang, "Enabled", "Включён")
                        } else {
                            loc(lang, "Disabled", "Выключен")
                        },
                    );
                    stat_row(
                        ui,
                        loc(lang, "Menu launcher", "Запись в меню"),
                        bool_word(lang, self.desktop_state.menu_launcher_available),
                    );
                    stat_row(
                        ui,
                        loc(lang, "Desktop icon", "Иконка на рабочем столе"),
                        bool_word(lang, self.desktop_state.desktop_shortcut_available),
                    );
                },
            );

            card(
                &mut columns[1],
                loc(lang, "Statistics", "Статистика"),
                loc(
                    lang,
                    "Key counters from the daemon.",
                    "Ключевые счётчики из демона.",
                ),
                |ui| {
                    let stats = self.stats_snapshot.clone().unwrap_or_default();
                    stat_row(
                        ui,
                        loc(lang, "Corrected words", "Исправлено слов"),
                        &stats.corrected_words.to_string(),
                    );
                    stat_row(
                        ui,
                        loc(lang, "Manual conversions", "Ручные конверсии"),
                        &stats.manual_conversions.to_string(),
                    );
                    stat_row(
                        ui,
                        loc(lang, "Technical skips", "Пропуски техтекста"),
                        &stats.skipped_technical.to_string(),
                    );
                    stat_row(
                        ui,
                        loc(lang, "Context bypasses", "Пропуски по контексту"),
                        &stats.bypassed_contexts.to_string(),
                    );
                },
            );
        });
    }

    fn render_general(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.gui.language;
        card(
            ui,
            loc(lang, "General", "Общие"),
            loc(
                lang,
                "Core behavior, thresholds, correction features, and backend mode.",
                "Основное поведение, пороги, функции коррекции и режим backend-а.",
            ),
            |ui| {
                ui.checkbox(
                    &mut self.config.general.auto_switch,
                    loc(
                        lang,
                        "Enable automatic switching",
                        "Включить автоматическое переключение",
                    ),
                );
                ui.checkbox(
                    &mut self.config.general.enable_typo_fix,
                    loc(
                        lang,
                        "Enable typo correction",
                        "Включить исправление опечаток",
                    ),
                );
                ui.checkbox(
                    &mut self.config.general.enable_case_fix,
                    loc(
                        lang,
                        "Enable case correction",
                        "Включить исправление регистра",
                    ),
                );
                ui.checkbox(
                    &mut self.config.general.enable_yofication,
                    loc(lang, "Enable yo-fication", "Включить ёфикатор"),
                );
                ui.checkbox(
                    &mut self.config.general.allow_manual_in_terminal,
                    loc(
                        lang,
                        "Allow manual conversion in terminal-like contexts",
                        "Разрешить ручную конвертацию в терминалах и похожих контекстах",
                    ),
                );
                ui.checkbox(
                    &mut self.config.sounds.enabled,
                    loc(lang, "Enable sounds", "Включить звуки"),
                );
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(loc(
                        lang,
                        "Min auto length",
                        "Минимальная длина для автоисправления",
                    ));
                    ui.add(
                        egui::DragValue::new(&mut self.config.general.min_auto_len).range(1..=12),
                    );
                    ui.label(loc(lang, "Correction threshold", "Порог коррекции"));
                    ui.add(
                        egui::DragValue::new(&mut self.config.general.correction_threshold)
                            .speed(0.1),
                    );
                    ui.label(loc(lang, "Confidence margin", "Запас уверенности"));
                    ui.add(
                        egui::DragValue::new(&mut self.config.general.confidence_margin).speed(0.1),
                    );
                });
                ui.add_space(10.0);
                egui::ComboBox::from_label(loc(lang, "Backend mode", "Режим backend-а"))
                    .selected_text(backend_mode_label(lang, self.config.backend.mode))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.config.backend.mode,
                            BackendMode::StdinDemo,
                            backend_mode_label(lang, BackendMode::StdinDemo),
                        );
                        ui.selectable_value(
                            &mut self.config.backend.mode,
                            BackendMode::Evdev,
                            backend_mode_label(lang, BackendMode::Evdev),
                        );
                        ui.selectable_value(
                            &mut self.config.backend.mode,
                            BackendMode::X11,
                            backend_mode_label(lang, BackendMode::X11),
                        );
                        ui.selectable_value(
                            &mut self.config.backend.mode,
                            BackendMode::Wayland,
                            backend_mode_label(lang, BackendMode::Wayland),
                        );
                    });
                ui.horizontal(|ui| {
                    ui.label(loc(lang, "Debug level", "Уровень логирования"));
                    ui.text_edit_singleline(&mut self.config.debug.level);
                });
            },
        );
    }

    fn render_hotkeys(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.gui.language;
        card(
            ui,
            loc(lang, "Hotkeys", "Горячие клавиши"),
            loc(
                lang,
                "Key combinations for manual control and layout actions.",
                "Комбинации клавиш для ручного управления и действий с раскладкой.",
            ),
            |ui| {
                hotkey_row(
                    ui,
                    loc(
                        lang,
                        "Toggle auto switching",
                        "Переключить автопереключение",
                    ),
                    &mut self.config.hotkeys.toggle_auto,
                );
                hotkey_row(
                    ui,
                    loc(lang, "Convert last word", "Конвертировать последнее слово"),
                    &mut self.config.hotkeys.convert_last_word,
                );
                hotkey_row(
                    ui,
                    loc(lang, "Convert selection", "Конвертировать выделение"),
                    &mut self.config.hotkeys.convert_selection,
                );
                hotkey_row(
                    ui,
                    loc(
                        lang,
                        "Switch active layout",
                        "Переключить активную раскладку",
                    ),
                    &mut self.config.hotkeys.switch_layout,
                );
            },
        );
    }

    fn render_exceptions(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.gui.language;
        card(
            ui,
            loc(lang, "Exceptions", "Исключения"),
            loc(
                lang,
                "Tune false-positive protection: apps, words, and abbreviations that should be left alone.",
                "Настройка защиты от ложных срабатываний: приложения, слова и аббревиатуры, которые нельзя трогать.",
            ),
            |ui| {
                ui.label(loc(lang, "Excluded applications", "Исключённые приложения"));
                ui.add(egui::TextEdit::multiline(&mut self.apps_text).desired_rows(5));
                ui.add_space(8.0);
                ui.label(loc(lang, "Excluded words", "Исключённые слова"));
                ui.add(egui::TextEdit::multiline(&mut self.words_text).desired_rows(5));
                ui.add_space(8.0);
                ui.label(loc(lang, "Abbreviations", "Аббревиатуры"));
                ui.add(egui::TextEdit::multiline(&mut self.abbreviations_text).desired_rows(5));
            },
        );
    }

    fn render_desktop(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.gui.language;
        ui.columns(2, |columns| {
            card(
                &mut columns[0],
                loc(lang, "Service", "Сервис"),
                loc(
                    lang,
                    "Everything you need for daemon lifecycle and autostart, without a terminal.",
                    "Всё для управления демоном и автозапуском без терминала.",
                ),
                |ui| {
                    ui.checkbox(
                        &mut self.desired_autostart,
                        loc(
                            lang,
                            "Start MySwitcher automatically when you log in",
                            "Запускать MySwitcher автоматически при входе в систему",
                        ),
                    );
                    ui.horizontal_wrapped(|ui| {
                        action_button(ui, loc(lang, "Apply autostart", "Применить автозапуск"), ORANGE, || {
                            if let Err(error) = self.apply_autostart() {
                                self.service_message = loc_owned(
                                    lang,
                                    format!("Autostart update failed: {error:#}"),
                                    format!("Не удалось обновить автозапуск: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Install service", "Установить сервис"), BLUE, || {
                            if let Err(error) = self.install_or_update_user_service() {
                                self.service_message = loc_owned(
                                    lang,
                                    format!("Service install failed: {error:#}"),
                                    format!("Установка сервиса не удалась: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Remove service", "Удалить сервис"), BLUE, || {
                            if let Err(error) = self.remove_user_service() {
                                self.service_message = loc_owned(
                                    lang,
                                    format!("Service removal failed: {error:#}"),
                                    format!("Удаление сервиса не удалось: {error:#}"),
                                );
                            }
                        });
                    });
                    ui.horizontal_wrapped(|ui| {
                        action_button(ui, loc(lang, "Start", "Старт"), BLUE, || {
                            if let Err(error) = self.start_service() {
                                self.service_message = loc_owned(
                                    lang,
                                    format!("Start failed: {error:#}"),
                                    format!("Запуск не удался: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Stop", "Стоп"), BLUE, || {
                            if let Err(error) = self.stop_service() {
                                self.service_message = loc_owned(
                                    lang,
                                    format!("Stop failed: {error:#}"),
                                    format!("Остановка не удалась: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Restart", "Перезапуск"), BLUE, || {
                            if let Err(error) = self.restart_service() {
                                self.service_message = loc_owned(
                                    lang,
                                    format!("Restart failed: {error:#}"),
                                    format!("Перезапуск не удался: {error:#}"),
                                );
                            }
                        });
                    });
                    if let Some(path) = self.service_state.unit_path.as_ref() {
                        stat_row(
                            ui,
                            loc(lang, "Service unit", "Service unit"),
                            &path.display().to_string(),
                        );
                    }
                    if !self.service_message.is_empty() {
                        ui.label(RichText::new(&self.service_message).color(MUTED));
                    }
                    ui.add(
                        egui::TextEdit::multiline(&mut self.service_state.details)
                            .desired_rows(10)
                            .font(egui::TextStyle::Monospace)
                            .interactive(false),
                    );
                },
            );

            card(
                &mut columns[1],
                loc(lang, "Desktop integration", "Desktop-интеграция"),
                loc(
                    lang,
                    "Create menu entries and a desktop icon so the app behaves like a normal desktop utility.",
                    "Создание записи в меню и иконки на рабочем столе, чтобы приложение вело себя как обычная desktop-утилита.",
                ),
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        action_button(ui, loc(lang, "Install menu launcher", "Установить запись в меню"), BLUE, || {
                            if let Err(error) = self.install_menu_launcher() {
                                self.desktop_message = loc_owned(
                                    lang,
                                    format!("Menu launcher install failed: {error:#}"),
                                    format!("Установка записи в меню не удалась: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Create desktop icon", "Создать иконку на рабочем столе"), ORANGE, || {
                            if let Err(error) = self.install_desktop_shortcut() {
                                self.desktop_message = loc_owned(
                                    lang,
                                    format!("Desktop shortcut install failed: {error:#}"),
                                    format!("Установка ярлыка не удалась: {error:#}"),
                                );
                            }
                        });
                    });
                    ui.horizontal_wrapped(|ui| {
                        action_button(ui, loc(lang, "Remove menu launcher", "Удалить запись в меню"), BLUE, || {
                            if let Err(error) = self.remove_menu_launcher() {
                                self.desktop_message = loc_owned(
                                    lang,
                                    format!("Menu launcher removal failed: {error:#}"),
                                    format!("Удаление записи в меню не удалось: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Remove desktop icon", "Удалить иконку с рабочего стола"), BLUE, || {
                            if let Err(error) = self.remove_desktop_shortcut() {
                                self.desktop_message = loc_owned(
                                    lang,
                                    format!("Desktop shortcut removal failed: {error:#}"),
                                    format!("Удаление ярлыка не удалось: {error:#}"),
                                );
                            }
                        });
                    });
                    stat_row(
                        ui,
                        loc(lang, "Menu launcher path", "Путь записи в меню"),
                        &app_launcher_path_or_system(&self.desktop_state.app_launcher_path),
                    );
                    stat_row(
                        ui,
                        loc(lang, "Desktop icon path", "Путь иконки на рабочем столе"),
                        &self.desktop_state.desktop_shortcut_path.display().to_string(),
                    );
                    if !self.desktop_message.is_empty() {
                        ui.label(RichText::new(&self.desktop_message).color(MUTED));
                    }
                    ui.add(
                        egui::TextEdit::multiline(&mut self.desktop_state.details)
                            .desired_rows(10)
                            .font(egui::TextStyle::Monospace)
                            .interactive(false),
                    );
                },
            );
        });

        ui.add_space(12.0);
        card(
            ui,
            loc(lang, "Import / Export", "Импорт / Экспорт"),
            loc(
                lang,
                "Move configuration between machines or keep a safe backup before experiments.",
                "Перенос конфигурации между машинами или сохранение резервной копии перед экспериментами.",
            ),
            |ui| {
                ui.horizontal(|ui| {
                    ui.label(loc(lang, "Export path", "Путь экспорта"));
                    ui.text_edit_singleline(&mut self.export_path);
                    if ui.button(loc(lang, "Export", "Экспорт")).clicked() {
                        if let Err(error) = self.export_config() {
                            self.config_message = loc_owned(
                                lang,
                                format!("Export failed: {error:#}"),
                                format!("Экспорт не удался: {error:#}"),
                            );
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(loc(lang, "Import path", "Путь импорта"));
                    ui.text_edit_singleline(&mut self.import_path);
                    if ui.button(loc(lang, "Import", "Импорт")).clicked() {
                        if let Err(error) = self.import_config() {
                            self.config_message = loc_owned(
                                lang,
                                format!("Import failed: {error:#}"),
                                format!("Импорт не удался: {error:#}"),
                            );
                        }
                    }
                });
            },
        );
    }

    fn render_diagnostics(&mut self, ui: &mut egui::Ui) {
        let lang = self.config.gui.language;
        ui.columns(2, |columns| {
            card(
                &mut columns[0],
                loc(lang, "Daemon status", "Статус демона"),
                loc(
                    lang,
                    "Structured status and daemon counters.",
                    "Структурированный статус и счётчики демона.",
                ),
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        action_button(ui, loc(lang, "Refresh status", "Обновить статус"), BLUE, || {
                            if let Err(error) = self.refresh_status() {
                                self.status_json = loc_owned(
                                    lang,
                                    format!("Status refresh failed: {error:#}"),
                                    format!("Не удалось обновить статус: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Refresh stats", "Обновить статистику"), BLUE, || {
                            if let Err(error) = self.refresh_stats() {
                                self.stats_json = loc_owned(
                                    lang,
                                    format!("Stats refresh failed: {error:#}"),
                                    format!("Не удалось обновить статистику: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Reload daemon", "Перезагрузить демон"), ORANGE, || {
                            if let Err(error) = self.reload_daemon() {
                                self.status_json = loc_owned(
                                    lang,
                                    format!("Reload failed: {error:#}"),
                                    format!("Перезагрузка не удалась: {error:#}"),
                                );
                            }
                        });
                    });
                    ui.label(loc(lang, "Status payload", "Статус"));
                    ui.add(
                        egui::TextEdit::multiline(&mut self.status_json)
                            .desired_rows(10)
                            .font(egui::TextStyle::Monospace)
                            .interactive(false),
                    );
                    ui.label(loc(lang, "Stats payload", "Статистика"));
                    ui.add(
                        egui::TextEdit::multiline(&mut self.stats_json)
                            .desired_rows(10)
                            .font(egui::TextStyle::Monospace)
                            .interactive(false),
                    );
                },
            );

            card(
                &mut columns[1],
                loc(lang, "Manual conversion", "Ручная конвертация"),
                loc(
                    lang,
                    "A quick way to test the engine and preview how the daemon interprets a token.",
                    "Быстрый способ протестировать движок и посмотреть, как демон интерпретирует токен.",
                ),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(loc(lang, "Sample token", "Тестовый токен"));
                        ui.text_edit_singleline(&mut self.sample_token);
                    });
                    ui.horizontal_wrapped(|ui| {
                        action_button(ui, loc(lang, "Manual convert", "Конвертировать"), ORANGE, || {
                            if let Err(error) = self.sample_convert() {
                                self.sample_result = loc_owned(
                                    lang,
                                    format!("Conversion failed: {error:#}"),
                                    format!("Конвертация не удалась: {error:#}"),
                                );
                            }
                        });
                        action_button(ui, loc(lang, "Save only", "Только сохранить"), BLUE, || {
                            if let Err(error) = self.save_config() {
                                self.config_message = loc_owned(
                                    lang,
                                    format!("Save failed: {error:#}"),
                                    format!("Сохранение не удалось: {error:#}"),
                                );
                            }
                        });
                    });
                    ui.add(
                        egui::TextEdit::multiline(&mut self.sample_result)
                            .desired_rows(12)
                            .font(egui::TextStyle::Monospace)
                            .interactive(false),
                    );
                    ui.separator();
                    stat_row(
                        ui,
                        loc(lang, "Config path", "Путь конфига"),
                        &self.config_path.display().to_string(),
                    );
                    stat_row(
                        ui,
                        loc(lang, "Socket path", "Путь сокета"),
                        &self.socket_path.display().to_string(),
                    );
                    stat_row(
                        ui,
                        loc(lang, "State dir", "Каталог состояния"),
                        &self.paths.state_dir.display().to_string(),
                    );
                },
            );
        });
    }

    fn latest_message(&self) -> Option<&str> {
        [
            self.config_message.as_str(),
            self.service_message.as_str(),
            self.desktop_message.as_str(),
        ]
        .into_iter()
        .find(|item| !item.trim().is_empty())
    }
}

impl eframe::App for MySwitcherGui {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        apply_theme(ctx);
        self.render_top_bar(ctx);
        self.render_side_bar(ctx);

        egui::TopBottomPanel::bottom("status_bar")
            .exact_height(32.0)
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(self.latest_message().unwrap_or(loc(
                            self.config.gui.language,
                            "Ready.",
                            "Готово.",
                        )))
                        .color(MUTED),
                    );
                });
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| match self.active_page {
                Page::Overview => self.render_overview(ui),
                Page::General => self.render_general(ui),
                Page::Hotkeys => self.render_hotkeys(ui),
                Page::Exceptions => self.render_exceptions(ui),
                Page::Desktop => self.render_desktop(ui),
                Page::Diagnostics => self.render_diagnostics(ui),
            });
        });
    }
}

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

fn card(ui: &mut egui::Ui, title: &str, subtitle: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.label(RichText::new(title).size(20.0).strong().color(INK));
            ui.label(RichText::new(subtitle).size(13.0).color(MUTED));
            ui.add_space(10.0);
            add(ui);
        });
}

fn status_card(ui: &mut egui::Ui, title: &str, value: &str, fill: Color32, ink: Color32) {
    egui::Frame::group(ui.style())
        .fill(fill)
        .stroke(Stroke::new(1.0, ink))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.label(RichText::new(title).size(12.0).strong().color(ink));
            ui.label(RichText::new(value).size(18.0).strong().color(ink));
        });
}

fn render_badge(ui: &mut egui::Ui, label: &str, value: &str, fill: Color32, ink: Color32) {
    egui::Frame::group(ui.style())
        .fill(fill)
        .stroke(Stroke::new(1.0, ink))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(label).size(12.0).strong().color(ink));
                ui.separator();
                ui.label(RichText::new(value).size(12.0).strong().color(ink));
            });
        });
}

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

fn action_button(ui: &mut egui::Ui, label: &str, fill: Color32, on_click: impl FnOnce()) {
    if ui
        .add(
            egui::Button::new(RichText::new(label).color(Color32::WHITE))
                .fill(fill)
                .stroke(Stroke::NONE),
        )
        .clicked()
    {
        on_click();
    }
}

fn hotkey_row(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.text_edit_singleline(value);
    });
}

fn stat_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).strong().color(INK));
        ui.label(RichText::new(value).color(MUTED));
    });
}

fn init_tray() -> Result<TrayIcon> {
    let icon = Icon::from_rgba(build_icon_rgba(), 16, 16).context("failed to build tray icon")?;
    TrayIconBuilder::new()
        .with_tooltip("MySwitcher")
        .with_icon(icon)
        .build()
        .context("failed to create tray icon")
}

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

fn parse_lines(value: &str) -> Vec<String> {
    value
        .lines()
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn page_title(language: UiLanguage, page: Page) -> &'static str {
    match page {
        Page::Overview => loc(language, "Overview", "Обзор"),
        Page::General => loc(language, "General", "Общие"),
        Page::Hotkeys => loc(language, "Hotkeys", "Горячие клавиши"),
        Page::Exceptions => loc(language, "Exceptions", "Исключения"),
        Page::Desktop => loc(language, "Desktop", "Рабочий стол"),
        Page::Diagnostics => loc(language, "Diagnostics", "Диагностика"),
    }
}

fn page_subtitle(language: UiLanguage, page: Page) -> &'static str {
    match page {
        Page::Overview => loc(
            language,
            "Status and quick actions",
            "Статус и быстрые действия",
        ),
        Page::General => loc(
            language,
            "Engine behavior and backend mode",
            "Поведение движка и режим backend-а",
        ),
        Page::Hotkeys => loc(language, "Key combinations", "Комбинации клавиш"),
        Page::Exceptions => loc(
            language,
            "Words, apps, abbreviations",
            "Слова, приложения, аббревиатуры",
        ),
        Page::Desktop => loc(
            language,
            "Service, autostart, launchers",
            "Сервис, автозапуск, ярлыки",
        ),
        Page::Diagnostics => loc(
            language,
            "Status payloads and manual test",
            "Диагностика и ручной тест",
        ),
    }
}

fn backend_mode_label(language: UiLanguage, mode: BackendMode) -> &'static str {
    match mode {
        BackendMode::StdinDemo => loc(language, "stdin demo", "stdin демо"),
        BackendMode::Evdev => "evdev",
        BackendMode::X11 => "x11",
        BackendMode::Wayland => "wayland",
    }
}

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
        );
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

fn detect_gui_executable() -> Result<PathBuf> {
    env::current_exe().context("failed to resolve current GUI executable")
}

fn detect_daemon_executable() -> Result<PathBuf> {
    let gui_executable = detect_gui_executable()?;
    if let Some(parent) = gui_executable.parent() {
        let sibling = parent.join("myswitcherd");
        if sibling.exists() {
            return Ok(sibling);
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

fn build_desktop_entry(gui_path: &Path, icon_name: &str) -> String {
    format!(
        "[Desktop Entry]
Type=Application
Version=1.0
Name=MySwitcher
Comment=Offline keyboard layout auto-switcher for Linux
Exec={}
Icon={}
Categories=Utility;Settings;
Keywords=keyboard;layout;input;switcher;
Terminal=false
StartupNotify=true
",
        gui_path.display(),
        icon_name
    )
}

fn desktop_dir() -> Result<PathBuf> {
    if let Ok(path) = env::var("XDG_DESKTOP_DIR") {
        let candidate = PathBuf::from(path);
        if !candidate.as_os_str().is_empty() {
            return Ok(candidate);
        }
    }

    if let Ok(output) = Command::new("xdg-user-dir").arg("DESKTOP").output() {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() && !path.is_empty() {
            return Ok(PathBuf::from(path));
        }
    }

    home_dir()
        .map(|home| home.join("Desktop"))
        .ok_or_else(|| anyhow!("failed to resolve desktop directory"))
}

fn app_launcher_path_or_system(local_path: &Path) -> String {
    if local_path.exists() {
        return local_path.display().to_string();
    }

    let system = Path::new("/usr/share/applications/myswitcher.desktop");
    if system.exists() {
        return system.display().to_string();
    }

    "not installed".to_string()
}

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

fn suffix_stderr(stderr: &str) -> String {
    if stderr.is_empty() {
        String::new()
    } else {
        format!("\n{stderr}")
    }
}
