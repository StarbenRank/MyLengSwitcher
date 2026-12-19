//! Tray-меню: минимальная модель действий и чистый маппинг id → действие.
//!
//! Минимальный состав пунктов: Power,
//! Auto-switch (галочка), разделитель, Open MySwitcher, Convert Selection,
//! Settings, разделитель, Quit. Транспорты действий:
//! - Power — `MySwitcherGui::power_off()/power_on()`;
//! - Auto-switch — IPC `ClientRequest::SetAutoSwitch`;
//! - Convert Selection — IPC `ClientRequest::ConvertSelection`;
//! - Open/Settings — показать окно (Settings открывает Features);
//! - Quit — выставить `quit_requested` и закрыть окно.

use myswitcher_config::AppConfig;
use myswitcher_ipc::ClientRequest;

use crate::viewmodel::ScreenPage;

pub const TRAY_ID_TOGGLE_POWER: &str = "tray_toggle_power";
pub const TRAY_ID_TOGGLE_AUTO: &str = "tray_toggle_auto";
pub const TRAY_ID_OPEN: &str = "tray_open";
pub const TRAY_ID_CONVERT: &str = "tray_convert_selection";
pub const TRAY_ID_SETTINGS: &str = "tray_settings";
pub const TRAY_ID_QUIT: &str = "tray_quit";

/// Действие, которое GUI выполняет по клику в tray-меню.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    TogglePower,
    ToggleAutoSwitch,
    OpenWindow,
    ConvertSelection,
    OpenSettings,
    Quit,
}

/// Маппинг id пункта меню (`event.id.0` из tray-icon) в действие.
pub fn tray_action_for(id: &str) -> Option<TrayAction> {
    match id {
        TRAY_ID_TOGGLE_POWER => Some(TrayAction::TogglePower),
        TRAY_ID_TOGGLE_AUTO => Some(TrayAction::ToggleAutoSwitch),
        TRAY_ID_OPEN => Some(TrayAction::OpenWindow),
        TRAY_ID_CONVERT => Some(TrayAction::ConvertSelection),
        TRAY_ID_SETTINGS => Some(TrayAction::OpenSettings),
        TRAY_ID_QUIT => Some(TrayAction::Quit),
        _ => None,
    }
}

impl TrayAction {
    /// IPC-запрос, который GUI отправляет демону для этого действия;
    /// `None` — действие не ходит в IPC (power, окно, выход).
    /// `SetAutoSwitch` строится от текущего состояния конфига — вызывающая
    /// сторона отправляет запрос ДО инверсии зеркала.
    pub fn ipc_request(self, config: &AppConfig) -> Option<ClientRequest> {
        match self {
            Self::ToggleAutoSwitch => Some(ClientRequest::SetAutoSwitch {
                enabled: !config.general.auto_switch,
            }),
            Self::ConvertSelection => Some(ClientRequest::ConvertSelection),
            Self::TogglePower | Self::OpenWindow | Self::OpenSettings | Self::Quit => None,
        }
    }

    /// Показывает ли действие главное окно (Open/ Settings).
    pub fn reveals_window(self) -> bool {
        matches!(self, Self::OpenWindow | Self::OpenSettings)
    }

    /// Страница, на которую переходит окно при показе: Settings открывает
    /// Features, Open сохраняет текущую страницу (`None` — без смены).
    pub fn target_page(self) -> Option<ScreenPage> {
        match self {
            Self::OpenSettings => Some(ScreenPage::Features),
            _ => None,
        }
    }

    /// Какое действие с питанием выполнить: `Some(true)` — выключить
    /// (демон был запущен), `Some(false)` — включить, `None` — не power.
    pub fn power_off_intent(self, daemon_running: bool) -> Option<bool> {
        match self {
            Self::TogglePower => Some(daemon_running),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        tray_action_for, TrayAction, TRAY_ID_CONVERT, TRAY_ID_OPEN, TRAY_ID_QUIT, TRAY_ID_SETTINGS,
        TRAY_ID_TOGGLE_AUTO, TRAY_ID_TOGGLE_POWER,
    };
    use crate::viewmodel::ScreenPage;
    use myswitcher_config::AppConfig;
    use myswitcher_ipc::ClientRequest;

    #[test]
    fn tray_action_mapping_covers_all_minimal_menu_ids() {
        assert_eq!(
            tray_action_for(TRAY_ID_TOGGLE_POWER),
            Some(TrayAction::TogglePower)
        );
        assert_eq!(
            tray_action_for(TRAY_ID_TOGGLE_AUTO),
            Some(TrayAction::ToggleAutoSwitch)
        );
        assert_eq!(tray_action_for(TRAY_ID_OPEN), Some(TrayAction::OpenWindow));
        assert_eq!(
            tray_action_for(TRAY_ID_CONVERT),
            Some(TrayAction::ConvertSelection)
        );
        assert_eq!(
            tray_action_for(TRAY_ID_SETTINGS),
            Some(TrayAction::OpenSettings)
        );
        assert_eq!(tray_action_for(TRAY_ID_QUIT), Some(TrayAction::Quit));
        assert_eq!(tray_action_for("tray_toggle_sounds"), None);
        assert_eq!(tray_action_for("tray_toggle_notifications"), None);
        assert_eq!(tray_action_for("tray_about"), None);
        assert_eq!(tray_action_for("tray_unknown"), None);
        assert_eq!(tray_action_for(""), None);
    }

    #[test]
    fn tray_ipc_requests_map_correctly() {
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
        assert!(TrayAction::TogglePower.ipc_request(&config).is_none());
        assert!(TrayAction::OpenWindow.ipc_request(&config).is_none());
        assert!(TrayAction::OpenSettings.ipc_request(&config).is_none());
        assert!(TrayAction::Quit.ipc_request(&config).is_none());
    }

    #[test]
    fn tray_window_actions_reveal_and_target_features_for_settings() {
        assert!(TrayAction::OpenWindow.reveals_window());
        assert!(TrayAction::OpenSettings.reveals_window());
        assert_eq!(TrayAction::OpenSettings.target_page(), Some(ScreenPage::Features));
        assert_eq!(TrayAction::OpenWindow.target_page(), None);
        for action in [
            TrayAction::TogglePower,
            TrayAction::ToggleAutoSwitch,
            TrayAction::ConvertSelection,
            TrayAction::Quit,
        ] {
            assert!(!action.reveals_window());
            assert_eq!(action.target_page(), None);
        }
    }

    #[test]
    fn tray_power_toggle_off_intent_tracks_running_state() {
        assert_eq!(TrayAction::TogglePower.power_off_intent(true), Some(true));
        assert_eq!(TrayAction::TogglePower.power_off_intent(false), Some(false));
        for action in [
            TrayAction::ToggleAutoSwitch,
            TrayAction::OpenWindow,
            TrayAction::ConvertSelection,
            TrayAction::OpenSettings,
            TrayAction::Quit,
        ] {
            assert_eq!(action.power_off_intent(true), None);
            assert_eq!(action.power_off_intent(false), None);
        }
    }
}
