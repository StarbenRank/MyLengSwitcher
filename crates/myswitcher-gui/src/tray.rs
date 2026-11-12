//! Tray-меню (T3.4): идентификаторы пунктов, маппинг событий в действия и
//! применение тумблеров к конфигу — тестируемый слой без tray-icon/egui.
//!
//! Транспорты действий:
//! - «Автопереключение» — IPC `ClientRequest::SetAutoSwitch` (демон сам
//!   пишет config.toml, см. myswitcher-daemon/src/app.rs);
//! - «Звук», «Уведомления» — правка config.toml + `ReloadConfig`
//!   (как `save_config_and_reload` в app.rs);
//! - «Convert Selection» — IPC `ClientRequest::ConvertSelection`.

use myswitcher_config::AppConfig;
use myswitcher_ipc::ClientRequest;

use crate::settings::FeatureToggle;

pub const TRAY_ID_TOGGLE_AUTO: &str = "tray_toggle_auto";
pub const TRAY_ID_TOGGLE_SOUNDS: &str = "tray_toggle_sounds";
pub const TRAY_ID_TOGGLE_NOTIFICATIONS: &str = "tray_toggle_notifications";
pub const TRAY_ID_CONVERT: &str = "tray_convert_selection";
pub const TRAY_ID_SETTINGS: &str = "tray_settings";
pub const TRAY_ID_ABOUT: &str = "tray_about";
pub const TRAY_ID_QUIT: &str = "tray_quit";

/// Действие, которое GUI выполняет по клику в tray-меню.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleAutoSwitch,
    ToggleSounds,
    ToggleNotifications,
    ConvertSelection,
    OpenSettings,
    OpenAbout,
    Quit,
}

/// Маппинг id пункта меню (`event.id.0` из tray-icon) в действие.
pub fn tray_action_for(id: &str) -> Option<TrayAction> {
    match id {
        TRAY_ID_TOGGLE_AUTO => Some(TrayAction::ToggleAutoSwitch),
        TRAY_ID_TOGGLE_SOUNDS => Some(TrayAction::ToggleSounds),
        TRAY_ID_TOGGLE_NOTIFICATIONS => Some(TrayAction::ToggleNotifications),
        TRAY_ID_CONVERT => Some(TrayAction::ConvertSelection),
        TRAY_ID_SETTINGS => Some(TrayAction::OpenSettings),
        TRAY_ID_ABOUT => Some(TrayAction::OpenAbout),
        TRAY_ID_QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

/// Как действие доходит до системы:
/// - IPC-транспорт — `ipc_request` (SetAutoSwitch / ConvertSelection);
/// - «конфиг + ReloadConfig» — `flip_tray_toggle` + сохранение файла
///   (звук, уведомления);
/// - остальные действия — чисто GUI (открыть окно, выход).
impl TrayAction {
    /// IPC-запрос, который GUI должен отправить демону для этого действия;
    /// `None` — действие не ходит в IPC (тумблеры конфига, GUI-действия).
    /// `SetAutoSwitch` строится от текущего состояния конфига — вызывающая
    /// сторона отправляет запрос ДО инверсии зеркала.
    pub fn ipc_request(self, config: &AppConfig) -> Option<ClientRequest> {
        match self {
            Self::ToggleAutoSwitch => Some(ClientRequest::SetAutoSwitch {
                enabled: !config.general.auto_switch,
            }),
            Self::ConvertSelection => Some(ClientRequest::ConvertSelection),
            Self::ToggleSounds
            | Self::ToggleNotifications
            | Self::OpenSettings
            | Self::OpenAbout
            | Self::Quit => None,
        }
    }

    /// Тумблер конфига, который отражает состояние пункта меню (для
    /// CheckMenuItem). Для авто — зеркало состояния, само применение через
    /// IPC SetAutoSwitch.
    pub fn config_toggle(self) -> Option<FeatureToggle> {
        match self {
            Self::ToggleAutoSwitch => Some(FeatureToggle::AutoSwitch),
            Self::ToggleSounds => Some(FeatureToggle::Sounds),
            Self::ToggleNotifications => Some(FeatureToggle::Notifications),
            Self::ConvertSelection
            | Self::OpenSettings
            | Self::OpenAbout
            | Self::Quit => None,
        }
    }

    /// Новое состояние тумблера после клика (инверсия текущего).
    pub fn toggled_value(self, config: &AppConfig) -> Option<bool> {
        Some(!self.config_toggle()?.get(config))
    }
}

/// Переключает тумблер действия в конфиге (в памяти). Для звука и
/// уведомлений вызывающая сторона сохраняет файл и шлёт ReloadConfig; для
/// авто — шлёт IPC SetAutoSwitch (демон пишет config.toml сам), здесь
/// только зеркало состояния для чекбокса tray-меню.
pub fn flip_tray_toggle(config: &mut AppConfig, action: TrayAction) -> Option<bool> {
    let new_value = action.toggled_value(config)?;
    action.config_toggle()?.set(config, new_value);
    Some(new_value)
}

#[cfg(test)]
mod tests {
    use super::{flip_tray_toggle, tray_action_for, TrayAction};
    use myswitcher_config::AppConfig;
    use myswitcher_ipc::ClientRequest;

    #[test]
    fn tray_action_mapping_covers_all_menu_ids() {
        // Приёмка T3.4: tray-действия маппятся корректно.
        assert_eq!(
            tray_action_for("tray_toggle_auto"),
            Some(TrayAction::ToggleAutoSwitch)
        );
        assert_eq!(
            tray_action_for("tray_toggle_sounds"),
            Some(TrayAction::ToggleSounds)
        );
        assert_eq!(
            tray_action_for("tray_toggle_notifications"),
            Some(TrayAction::ToggleNotifications)
        );
        assert_eq!(
            tray_action_for("tray_convert_selection"),
            Some(TrayAction::ConvertSelection)
        );
        assert_eq!(
            tray_action_for("tray_settings"),
            Some(TrayAction::OpenSettings)
        );
        assert_eq!(tray_action_for("tray_about"), Some(TrayAction::OpenAbout));
        assert_eq!(tray_action_for("tray_quit"), Some(TrayAction::Quit));
        assert_eq!(tray_action_for("tray_unknown"), None);
        assert_eq!(tray_action_for(""), None);
    }

    #[test]
    fn tray_ipc_requests_map_correctly() {
        // Приёмка T3.4: авто — через IPC SetAutoSwitch (инверсия текущего
        // состояния), Convert Selection — IPC; тумблеры конфига и
        // GUI-действия в IPC не ходят. ClientRequest не реализует PartialEq,
        // поэтому сравнение через matches!.
        let mut config = AppConfig::default();
        assert!(matches!(
            TrayAction::ToggleAutoSwitch.ipc_request(&config),
            Some(ClientRequest::SetAutoSwitch { enabled: false })
        ));
        config.general.auto_switch = false;
        assert!(matches!(
            TrayAction::ToggleAutoSwitch.ipc_request(&config),
            Some(ClientRequest::SetAutoSwitch { enabled: true })
        ));
        assert!(matches!(
            TrayAction::ConvertSelection.ipc_request(&config),
            Some(ClientRequest::ConvertSelection)
        ));
        assert!(TrayAction::ToggleSounds.ipc_request(&config).is_none());
        assert!(TrayAction::ToggleNotifications.ipc_request(&config).is_none());
        assert!(TrayAction::OpenSettings.ipc_request(&config).is_none());
        assert!(TrayAction::OpenAbout.ipc_request(&config).is_none());
        assert!(TrayAction::Quit.ipc_request(&config).is_none());
    }

    #[test]
    fn flip_tray_toggle_flips_expected_config_fields() {
        let mut config = AppConfig::default();

        assert_eq!(
            flip_tray_toggle(&mut config, TrayAction::ToggleAutoSwitch),
            Some(false)
        );
        assert!(!config.general.auto_switch);

        assert_eq!(
            flip_tray_toggle(&mut config, TrayAction::ToggleSounds),
            Some(true)
        );
        assert!(config.sounds.enabled);

        assert_eq!(
            flip_tray_toggle(&mut config, TrayAction::ToggleNotifications),
            Some(false)
        );
        assert!(!config.notifications.enabled);

        // Не-тумблерные действия конфиг не трогают.
        assert_eq!(
            flip_tray_toggle(&mut config, TrayAction::ConvertSelection),
            None
        );
        assert_eq!(flip_tray_toggle(&mut config, TrayAction::Quit), None);
    }

    #[test]
    fn tray_toggles_round_trip_through_config_file() {
        use crate::tray::TRAY_ID_TOGGLE_SOUNDS;

        let mut config = AppConfig::default();
        flip_tray_toggle(&mut config, TrayAction::ToggleSounds);
        flip_tray_toggle(&mut config, TrayAction::ToggleAutoSwitch);

        let path = std::env::temp_dir().join(format!(
            "myswitcher-gui-tray-{}-{}.toml",
            std::process::id(),
            TRAY_ID_TOGGLE_SOUNDS
        ));
        config.save(&path).expect("save config");
        let loaded = AppConfig::load_or_default(&path).expect("load config");
        assert!(loaded.sounds.enabled);
        assert!(!loaded.general.auto_switch);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn toggled_value_is_inversion_of_current_state() {
        let mut config = AppConfig::default();
        assert_eq!(TrayAction::ToggleAutoSwitch.toggled_value(&config), Some(false));
        config.general.auto_switch = false;
        assert_eq!(TrayAction::ToggleAutoSwitch.toggled_value(&config), Some(true));
        assert_eq!(TrayAction::OpenSettings.toggled_value(&config), None);
    }
}
