//! Localization table and helpers for the GUI (extracted from app.rs).
//!
//! Existing string ids stay compatible with the old localization table. New
//! screens may use [`bi`] for inline English/Russian pairs instead of adding
//! table entries; [`tr`] panics on an unknown id so tests catch typos.
use myswitcher_config::UiLanguage;

/// Строка таблицы локализации: ключ `id` и пара текстов {ru, en}.
pub(crate) struct LocalizedString {
    id: &'static str,
    ru: &'static str,
    en: &'static str,
}

/// Единая таблица строк GUI: id -> {ru, en}. Плейсхолдеры `{message}`,
/// `{error}` и `{warnings}` в шаблонах подставляются на месте вызова через
/// `str::replace` (format! не принимает ключ из таблицы).
pub(crate) const STRING_TABLE: &[LocalizedString] = &[
    LocalizedString {
        id: "portable_mode_ready",
        ru: "Portable mode готов. Используйте Настройки, чтобы установить full-access доступ к устройствам, user service и clipboard tools.",
        en: "Portable mode is ready. Use Settings to install full-access device support, user service, and clipboard tools.",
    },
    LocalizedString {
        id: "udev_rules",
        ru: "udev правила",
        en: "udev rules",
    },
    LocalizedString {
        id: "rules_path",
        ru: "Путь правил",
        en: "Rules path",
    },
    LocalizedString {
        id: "user_account_in_group",
        ru: "Учётная запись в группе myswitcher",
        en: "User account in myswitcher group",
    },
    LocalizedString {
        id: "current_session_in_group",
        ru: "Текущая сессия в группе myswitcher",
        en: "Current session in myswitcher group",
    },
    LocalizedString {
        id: "udev_rules_not_installed",
        ru: "udev правила не установлены",
        en: "udev rules not installed",
    },
    LocalizedString {
        id: "user_not_in_group",
        ru: "Учётная запись ещё не добавлена в группу myswitcher",
        en: "User account is not yet in myswitcher group",
    },
    LocalizedString {
        id: "relogin_required_details",
        ru: "Членство в группе уже настроено, но для текущей сессии требуется повторный вход.",
        en: "Group membership is configured, but re-login is required for the current session.",
    },
    LocalizedString {
        id: "install_script_not_found",
        ru: "Скрипт установки не найден. Запустите из директории проекта.",
        en: "Install script not found. Please run from project directory.",
    },
    LocalizedString {
        id: "privileged_setup_failed",
        ru: "не удалось выполнить привилегированную настройку",
        en: "privileged setup failed",
    },
    LocalizedString {
        id: "device_access_setup_completed",
        ru: "Настройка доступа к устройствам завершена.",
        en: "Device access setup completed.",
    },
    LocalizedString {
        id: "clipboard_tools_installed",
        ru: "Clipboard tools установлены.",
        en: "Clipboard tools installed.",
    },
    LocalizedString {
        id: "full_access_prerequisites_installed",
        ru: "Необходимые зависимости для full-access установлены.",
        en: "Full-access prerequisites installed.",
    },
    LocalizedString {
        id: "full_access_relogin_message",
        ru: "Доступ к устройствам и clipboard tools установлены. Сервис включён, но для запуска full-access режима нужно выйти из сеанса и войти снова.",
        en: "Device access and clipboard tools are installed. The service is enabled, but you need to log out and back in before full-access mode can start.",
    },
    LocalizedString {
        id: "full_access_installed_message",
        ru: "Full-access path установлен, user service включён.",
        en: "Full-access path is installed and the user service is enabled.",
    },
    LocalizedString {
        id: "disable_state_save_failed",
        ru: "Не удалось сохранить состояние отключения: {message}",
        en: "Failed to save disabled state: {message}",
    },
    LocalizedString {
        id: "myswitcher_disabled",
        ru: "MySwitcher отключен: авто-режим выключен, user service остановлен.",
        en: "MySwitcher is disabled: auto mode is off and the user service is stopped.",
    },
    LocalizedString {
        id: "myswitcher_partially_disabled",
        ru: "MySwitcher отключён частично. Предупреждения: {warnings}",
        en: "MySwitcher was partially disabled. Warnings: {warnings}",
    },
    LocalizedString {
        id: "confirm_remove_traces_title",
        ru: "Удалить все следы MySwitcher?",
        en: "Remove all MySwitcher traces?",
    },
    LocalizedString {
        id: "confirm_remove_traces_body",
        ru: "Это остановит демона, удалит конфигурацию, данные обучения, статистику и user service, а также запустит привилегированную очистку udev/uinput/группы. Отменить будет нельзя.",
        en: "This stops the daemon, deletes the configuration, learning data, statistics and the user service, and runs the privileged cleanup for udev/uinput/group settings. This cannot be undone.",
    },
    LocalizedString {
        id: "cancel",
        ru: "Отмена",
        en: "Cancel",
    },
    LocalizedString {
        id: "remove_everything",
        ru: "Удалить всё",
        en: "Remove everything",
    },
    LocalizedString {
        id: "system_traces_removed",
        ru: "Системные следы MySwitcher удалены.",
        en: "System-wide MySwitcher traces were removed.",
    },
    LocalizedString {
        id: "remove_local_traces_failed",
        ru: "Не удалось удалить локальные следы: {error}",
        en: "Failed to remove local traces: {error}",
    },
    LocalizedString {
        id: "myswitcher_traces_removed",
        ru: "Следы MySwitcher удалены. Приложение можно закрыть.",
        en: "MySwitcher traces were removed. You can close the app now.",
    },
    LocalizedString {
        id: "local_traces_removed_cleanup_failed",
        ru: "Локальные следы удалены, но часть системной очистки завершилась с ошибкой: {warnings}",
        en: "Local traces were removed, but some system cleanup steps failed: {warnings}",
    },
    LocalizedString {
        id: "daemon_started",
        ru: "Демон запущен",
        en: "Daemon started",
    },
    LocalizedString {
        id: "failed_to_start_daemon",
        ru: "Не удалось запустить демон",
        en: "Failed to start daemon",
    },
    LocalizedString {
        id: "daemon_not_found",
        ru: "Демон не найден",
        en: "Daemon not found",
    },
    LocalizedString {
        id: "interface_language_saved",
        ru: "Язык интерфейса сохранён.",
        en: "Interface language saved.",
    },
    LocalizedString {
        id: "interface_language_save_failed",
        ru: "Не удалось сохранить язык интерфейса: {error}",
        en: "Failed to save interface language: {error}",
    },
    LocalizedString {
        id: "settings_saved",
        ru: "Настройки сохранены.",
        en: "Settings saved.",
    },
    LocalizedString {
        id: "single_shift_setting_saved",
        ru: "Настройка Single Shift сохранена.",
        en: "Single Shift setting saved.",
    },
    LocalizedString {
        id: "double_shift_setting_saved",
        ru: "Настройка Double Shift сохранена.",
        en: "Double Shift setting saved.",
    },
    LocalizedString {
        id: "autocorrect_setting_saved",
        ru: "Настройка автокоррекции сохранена.",
        en: "Autocorrect setting saved.",
    },
    LocalizedString {
        id: "shift_selection_setting_saved",
        ru: "Настройка выделения сохранена.",
        en: "Shift selection setting saved.",
    },
    LocalizedString {
        id: "hotkeys_saved",
        ru: "Горячие клавиши сохранены.",
        en: "Hotkeys saved.",
    },
    LocalizedString {
        id: "reload_rejected",
        ru: "Настройки сохранены, но демон отклонил перезагрузку: {message}",
        en: "Settings saved, but the daemon rejected the reload: {message}",
    },
    LocalizedString {
        id: "reload_unexpected_response",
        ru: "Настройки сохранены, но демон вернул неожиданный ответ на перезагрузку.",
        en: "Settings saved, but the daemon returned an unexpected response to reload.",
    },
    LocalizedString {
        id: "reload_daemon_not_running",
        ru: "Настройки сохранены, но демон не запущен и не применил их: {error}",
        en: "Settings saved, but the daemon is not running to apply them: {error}",
    },
    LocalizedString {
        id: "settings_save_failed",
        ru: "Не удалось сохранить настройки: {error}",
        en: "Failed to save settings: {error}",
    },
    LocalizedString {
        id: "theme_saved",
        ru: "Тема сохранена.",
        en: "Theme saved.",
    },
    LocalizedString {
        id: "theme_save_failed",
        ru: "Не удалось сохранить тему: {error}",
        en: "Failed to save theme: {error}",
    },
    LocalizedString {
        id: "refresh_stats_failed",
        ru: "Не удалось обновить статистику: {error}",
        en: "Failed to refresh stats: {error}",
    },
    LocalizedString {
        id: "rule_word_empty",
        ru: "Слово правила не может быть пустым.",
        en: "Rule word must not be empty.",
    },
    LocalizedString {
        id: "rule_added",
        ru: "Правило добавлено.",
        en: "Rule added.",
    },
    LocalizedString {
        id: "rule_removed",
        ru: "Правило удалено.",
        en: "Rule removed.",
    },
    LocalizedString {
        id: "smart_layout_switching",
        ru: "Умное переключение раскладки",
        en: "Smart keyboard layout switching",
    },
    LocalizedString {
        id: "back",
        ru: "Назад",
        en: "Back",
    },
    LocalizedString {
        id: "settings_heading",
        ru: "НАСТРОЙКИ",
        en: "SETTINGS",
    },
    LocalizedString {
        id: "auto_switching",
        ru: "Автопереключение",
        en: "Auto switching",
    },
    LocalizedString {
        id: "autocorrect",
        ru: "Автокоррект",
        en: "Autocorrect",
    },
    LocalizedString {
        id: "selection",
        ru: "Выделение",
        en: "Selection",
    },
    LocalizedString {
        id: "settings",
        ru: "Настройки",
        en: "Settings",
    },
    LocalizedString {
        id: "legend_double_shift",
        ru: " — переключить слово или выделение",
        en: " — switch word or selection",
    },
    LocalizedString {
        id: "legend_single_shift",
        ru: " — поменять раскладку клавиатуры",
        en: " — change keyboard layout",
    },
    LocalizedString {
        id: "legend_toggle_auto",
        ru: " — вкл/выключить автопереключение",
        en: " — switch auto switching on/off",
    },
    LocalizedString {
        id: "daemon_running",
        ru: "Демон запущен",
        en: "Daemon running",
    },
    LocalizedString {
        id: "daemon_stopped",
        ru: "Демон остановлен",
        en: "Daemon stopped",
    },
    LocalizedString {
        id: "start",
        ru: "Запустить",
        en: "Start",
    },
    LocalizedString {
        id: "interface_language",
        ru: "Язык интерфейса",
        en: "Interface Language",
    },
    LocalizedString {
        id: "theme",
        ru: "Тема",
        en: "Theme",
    },
    LocalizedString {
        id: "theme_hint",
        ru: "\"Системная\" следует цветовой схеме окружения (gsettings).",
        en: "\"System\" follows the desktop color scheme (gsettings).",
    },
    LocalizedString {
        id: "theme_system",
        ru: "Системная",
        en: "System",
    },
    LocalizedString {
        id: "theme_dark",
        ru: "Тёмная",
        en: "Dark",
    },
    LocalizedString {
        id: "theme_light",
        ru: "Светлая",
        en: "Light",
    },
    LocalizedString {
        id: "autostart",
        ru: "Автозапуск",
        en: "Autostart",
    },
    LocalizedString {
        id: "autostart_checkbox",
        ru: "Запускать при входе в систему",
        en: "Start MySwitcher when logging in",
    },
    LocalizedString {
        id: "installed",
        ru: "Установлен",
        en: "Installed",
    },
    LocalizedString {
        id: "enabled",
        ru: "Включён",
        en: "Enabled",
    },
    LocalizedString {
        id: "running",
        ru: "Запущен",
        en: "Running",
    },
    LocalizedString {
        id: "service_enabled_relogin_note",
        ru: "Сервис включён, но текущей сессии всё ещё нужен повторный вход, прежде чем full-access режим сможет стартовать.",
        en: "The service is enabled, but the current session still needs a re-login before full-access mode can start.",
    },
    LocalizedString {
        id: "full_access_setup",
        ru: "Настройка full access",
        en: "Full Access Setup",
    },
    LocalizedString {
        id: "full_access_setup_subtitle",
        ru: "Установите доступ к устройствам, prerequisites для user service и clipboard tools для работы с выделением",
        en: "Install device access, user service prerequisites, and selected-text clipboard tools",
    },
    LocalizedString {
        id: "ready",
        ru: "Готово",
        en: "Ready",
    },
    LocalizedString {
        id: "relogin_required",
        ru: "Нужен повторный вход",
        en: "Re-login required",
    },
    LocalizedString {
        id: "setup_required",
        ru: "Требуется настройка",
        en: "Setup required",
    },
    LocalizedString {
        id: "readable_dev_input",
        ru: "Читается /dev/input",
        en: "Readable /dev/input",
    },
    LocalizedString {
        id: "writable_dev_uinput",
        ru: "Доступна запись в /dev/uinput",
        en: "Writable /dev/uinput",
    },
    LocalizedString {
        id: "selected_text_conversion",
        ru: "Конвертация выделенного текста",
        en: "Selected-text conversion",
    },
    LocalizedString {
        id: "missing_clipboard_tools",
        ru: "Отсутствуют clipboard tools",
        en: "Missing clipboard tools",
    },
    LocalizedString {
        id: "group_configured_relogin",
        ru: "Группа myswitcher уже настроена для вашей учётной записи. Выйдите из сеанса и войдите снова, чтобы эта сессия получила новые права на устройства.",
        en: "The myswitcher group is already configured for your account. Log out and back in so this session gets the new device permissions.",
    },
    LocalizedString {
        id: "one_click_full_access",
        ru: "One-click настройка full access",
        en: "One-click full access setup",
    },
    LocalizedString {
        id: "install_device_access_only",
        ru: "Только доступ к устройствам",
        en: "Install device access only",
    },
    LocalizedString {
        id: "install_clipboard_tools",
        ru: "Установить clipboard tools",
        en: "Install clipboard tools",
    },
    LocalizedString {
        id: "refresh_diagnostics",
        ru: "Обновить диагностику",
        en: "Refresh diagnostics",
    },
    LocalizedString {
        id: "one_click_full_access_details",
        ru: "One-click full-access устанавливает udev rules, включает поддержку uinput, добавляет вашу учётную запись в группу myswitcher, ставит clipboard tools, переключает backend в evdev и затем включает user service, когда это возможно.",
        en: "One-click full-access installs udev rules, ensures uinput support, adds your account to the myswitcher group, installs clipboard tools, switches backend mode to evdev, and then enables the user service when possible.",
    },
    LocalizedString {
        id: "admin_password_required",
        ru: "(для привилегированной настройки требуется пароль администратора)",
        en: "(requires administrator password for privileged setup)",
    },
    LocalizedString {
        id: "disable_and_cleanup",
        ru: "Отключение и очистка",
        en: "Disable And Cleanup",
    },
    LocalizedString {
        id: "disable_and_cleanup_subtitle",
        ru: "Мгновенно отключить MySwitcher или удалить локальные/системные следы",
        en: "Disable MySwitcher instantly or remove local/system traces",
    },
    LocalizedString {
        id: "disable_myswitcher",
        ru: "Отключить MySwitcher",
        en: "Disable MySwitcher",
    },
    LocalizedString {
        id: "remove_all_traces",
        ru: "Удалить все следы",
        en: "Remove All Traces",
    },
    LocalizedString {
        id: "disable_description",
        ru: "Отключить: выключает авто-режим и останавливает/выключает user service.",
        en: "Disable: turns off auto mode and stops/disables user service.",
    },
    LocalizedString {
        id: "remove_all_traces_description",
        ru: "Удалить все следы: удаляет пользовательские данные/состояние/service-файлы и запускает привилегированную очистку udev/uinput/группы.",
        en: "Remove All Traces: removes user data/state/service files and runs privileged cleanup for udev/uinput/group settings.",
    },
    LocalizedString {
        id: "hotkeys",
        ru: "Горячие клавиши",
        en: "Hotkeys",
    },
    LocalizedString {
        id: "convert_last_word",
        ru: "Исправить последнее слово:",
        en: "Convert Last Word:",
    },
    LocalizedString {
        id: "convert_selection",
        ru: "Исправить выделение:",
        en: "Convert Selection:",
    },
    LocalizedString {
        id: "toggle_auto",
        ru: "Переключить автоисправление:",
        en: "Toggle Auto:",
    },
    LocalizedString {
        id: "switch_layout",
        ru: "Сменить раскладку:",
        en: "Switch Layout:",
    },
    LocalizedString {
        id: "daemon_status",
        ru: "Статус демона",
        en: "Daemon Status",
    },
    LocalizedString {
        id: "stopped",
        ru: "Остановлен",
        en: "Stopped",
    },
    LocalizedString {
        id: "backend",
        ru: "Backend",
        en: "Backend",
    },
    LocalizedString {
        id: "support",
        ru: "Поддержка",
        en: "Support",
    },
    LocalizedString {
        id: "session",
        ru: "Сессия",
        en: "Session",
    },
    LocalizedString {
        id: "clipboard",
        ru: "Буфер обмена",
        en: "Clipboard",
    },
    LocalizedString {
        id: "portable_mode",
        ru: "Portable mode",
        en: "Portable Mode",
    },
    LocalizedString {
        id: "daemon_offline_local",
        ru: "Демон не запущен; показана локальная диагностика GUI.",
        en: "Daemon is offline; diagnostics shown from local GUI context.",
    },
    LocalizedString {
        id: "features",
        ru: "Фичи",
        en: "Features",
    },
    LocalizedString {
        id: "app_exceptions",
        ru: "Исключения приложений",
        en: "App Exceptions",
    },
    LocalizedString {
        id: "app_exceptions_subtitle",
        ru: "Приложения, где автозамены отключены (класс окна)",
        en: "Apps where automatic corrections are disabled (window class)",
    },
    LocalizedString {
        id: "no_exceptions",
        ru: "Исключения не заданы.",
        en: "No exceptions configured.",
    },
    LocalizedString {
        id: "window_class_hint",
        ru: "класс окна, например code",
        en: "window class, e.g. code",
    },
    LocalizedString {
        id: "add",
        ru: "Добавить",
        en: "Add",
    },
    LocalizedString {
        id: "exception_removed",
        ru: "Исключение удалено.",
        en: "Exception removed.",
    },
    LocalizedString {
        id: "exception_added",
        ru: "Исключение добавлено.",
        en: "Exception added.",
    },
    LocalizedString {
        id: "exception_duplicate",
        ru: "Это приложение уже есть в списке исключений.",
        en: "This app is already in the exceptions list.",
    },
    LocalizedString {
        id: "exception_empty",
        ru: "Имя приложения не может быть пустым.",
        en: "App name must not be empty.",
    },
    LocalizedString {
        id: "user_rules",
        ru: "Правила пользователя",
        en: "User Rules",
    },
    LocalizedString {
        id: "user_rules_subtitle",
        ru: "Принудительная замена конкретных слов, например vbh -> привет",
        en: "Forced replacement for specific words, e.g. vbh -> привет",
    },
    LocalizedString {
        id: "rules_list_unavailable",
        ru: "Демон не запущен; список правил недоступен.",
        en: "Daemon is offline; the rules list is unavailable.",
    },
    LocalizedString {
        id: "retry",
        ru: "Повторить",
        en: "Retry",
    },
    LocalizedString {
        id: "no_rules",
        ru: "Правил пока нет.",
        en: "No rules yet.",
    },
    LocalizedString {
        id: "rule_word_hint",
        ru: "слово, например vbh",
        en: "word, e.g. vbh",
    },
    LocalizedString {
        id: "user_service_enabled_started",
        ru: "User service включён и запущен.",
        en: "User service enabled and started.",
    },
    LocalizedString {
        id: "user_service_enabled_relogin",
        ru: "User service включён. Он стартует с full-access правами после выхода из сеанса и повторного входа.",
        en: "User service enabled. It will start with full-access permissions after you log out and back in.",
    },
    LocalizedString {
        id: "user_service_enabled_after_devices",
        ru: "User service включён. Запустите его после того, как доступ к устройствам станет доступен.",
        en: "User service enabled. Start it after device access becomes available.",
    },
    LocalizedString {
        id: "user_service_disabled",
        ru: "User service выключён.",
        en: "User service disabled.",
    },
    LocalizedString {
        id: "daemon_did_not_apply_switch",
        ru: "Демон запущен, но не применил переключение; попробуйте ещё раз.",
        en: "Daemon is running but did not apply the switch; try again.",
    },
    LocalizedString {
        id: "offline_auto_switch_save_failed",
        ru: "Не удалось сохранить состояние автопереключения офлайн: {error}",
        en: "Failed to save auto-switch state offline: {error}",
    },
    LocalizedString {
        id: "tray_auto_switch",
        ru: "Автопереключение",
        en: "Auto switch",
    },
    LocalizedString {
        id: "tray_switch_sound",
        ru: "Звук замены",
        en: "Switch sound",
    },
    LocalizedString {
        id: "tray_switch_notification",
        ru: "Уведомление о замене",
        en: "Switch notification",
    },
    LocalizedString {
        id: "tray_convert_selection",
        ru: "Исправить выделение",
        en: "Convert Selection",
    },
    LocalizedString {
        id: "about",
        ru: "О программе",
        en: "About",
    },
    LocalizedString {
        id: "quit",
        ru: "Выход",
        en: "Quit",
    },
    LocalizedString {
        id: "app_profiles",
        ru: "Профили приложений",
        en: "App profiles",
    },
    LocalizedString {
        id: "app_profiles_subtitle",
        ru: "Индивидуальные задержки замены для конкретных приложений; действует первый подходящий профиль",
        en: "Per-app replacement delays; the first matching profile wins",
    },
    LocalizedString {
        id: "no_app_profiles",
        ru: "Профилей нет — используются глобальные тайминги",
        en: "No profiles — global timings are used",
    },
    LocalizedString {
        id: "app_profiles_match_hint",
        ru: "подстрока окна (напр. kitty)",
        en: "window substring (e.g. kitty)",
    },
    LocalizedString {
        id: "app_profiles_injection_hint",
        ru: "инжекция, мс",
        en: "injection, ms",
    },
    LocalizedString {
        id: "app_profiles_layout_hint",
        ru: "раскладка, мс",
        en: "layout, ms",
    },
    LocalizedString {
        id: "apply_changes",
        ru: "Применить изменения",
        en: "Apply changes",
    },
    LocalizedString {
        id: "reset_draft",
        ru: "Сбросить черновик",
        en: "Reset draft",
    },
    LocalizedString {
        id: "app_profiles_saved",
        ru: "Профили приложений сохранены",
        en: "App profiles saved",
    },
    LocalizedString {
        id: "app_profiles_draft_reset",
        ru: "Черновик профилей сброшен",
        en: "Profile draft reset",
    },
];

/// Локализованная строка таблицы `STRING_TABLE` по ключу `id`.
pub(crate) fn tr(language: UiLanguage, id: &str) -> &'static str {
    let entry = STRING_TABLE
        .iter()
        .find(|entry| entry.id == id)
        .unwrap_or_else(|| panic!("unknown GUI string id: {id}"));
    match language {
        UiLanguage::English => entry.en,
        UiLanguage::Russian => entry.ru,
    }
}

pub(crate) fn bool_word(language: UiLanguage, value: bool) -> &'static str {
    match (language, value) {
        (UiLanguage::English, true) => "yes",
        (UiLanguage::English, false) => "no",
        (UiLanguage::Russian, true) => "да",
        (UiLanguage::Russian, false) => "нет",
    }
}

/// Inline bilingual pair for screens: returns `en` for English and `ru` for
/// Russian. `ru` is non-ASCII; callers should pass exact UI labels.
pub(crate) fn bi(language: UiLanguage, en: &'static str, ru: &'static str) -> &'static str {
    match language {
        UiLanguage::English => en,
        UiLanguage::Russian => ru,
    }
}

#[cfg(test)]
mod tests {
    use super::{bi, bool_word, tr, STRING_TABLE};
    use myswitcher_config::UiLanguage;
    use std::collections::HashSet;

    #[test]
    fn gui_string_table_no_duplicate_keys() {
        let mut ids = HashSet::new();
        for entry in STRING_TABLE {
            assert!(
                ids.insert(entry.id),
                "duplicate localization key: {}",
                entry.id
            );
            assert!(!entry.en.is_empty(), "empty English string for {}", entry.id);
            assert!(!entry.ru.is_empty(), "empty Russian string for {}", entry.id);
        }
    }

    #[test]
    fn tr_and_bi_return_expected_language() {
        assert_eq!(bi(UiLanguage::English, "Power", "Питание"), "Power");
        assert_eq!(bi(UiLanguage::Russian, "Power", "Питание"), "Питание");
        assert_eq!(tr(UiLanguage::English, "settings"), "Settings");
        assert_eq!(tr(UiLanguage::Russian, "settings"), "Настройки");
        assert_eq!(bool_word(UiLanguage::English, true), "yes");
        assert_eq!(bool_word(UiLanguage::Russian, false), "нет");
    }
}
