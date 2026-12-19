//! Pure view-model helpers shared by the redesigned GUI screens and shell:
//! screen/page identifiers with localized labels and small derived-display
//! helpers. No egui or design-system imports; `MySwitcherGui` remains the
//! single source of truth for application state.

use myswitcher_config::UiLanguage;

/// Top-level pages of the redesigned window navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ScreenPage {
    #[default]
    Home,
    Features,
    Advanced,
    Diagnostics,
    About,
}

impl ScreenPage {
    /// Navigation order in the sidebar.
    pub(crate) fn all() -> [ScreenPage; 5] {
        [
            ScreenPage::Home,
            ScreenPage::Features,
            ScreenPage::Advanced,
            ScreenPage::Diagnostics,
            ScreenPage::About,
        ]
    }

    /// Stable persisted identifier (`gui_state.last_screen`).
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            ScreenPage::Home => "home",
            ScreenPage::Features => "features",
            ScreenPage::Advanced => "advanced",
            ScreenPage::Diagnostics => "diagnostics",
            ScreenPage::About => "about",
        }
    }

    /// Parses a persisted screen id; unknown values fall back to Home.
    pub(crate) fn from_str(value: &str) -> ScreenPage {
        match value {
            "home" => ScreenPage::Home,
            "features" => ScreenPage::Features,
            "advanced" => ScreenPage::Advanced,
            "diagnostics" => ScreenPage::Diagnostics,
            "about" => ScreenPage::About,
            _ => ScreenPage::Home,
        }
    }

    /// Localized page title shown in the sidebar.
    pub(crate) fn label(&self, language: UiLanguage) -> &'static str {
        match (self, language) {
            (ScreenPage::Home, UiLanguage::English) => "Home",
            (ScreenPage::Home, UiLanguage::Russian) => "Главная",
            (ScreenPage::Features, UiLanguage::English) => "Features",
            (ScreenPage::Features, UiLanguage::Russian) => "Функции",
            (ScreenPage::Advanced, UiLanguage::English) => "Advanced",
            (ScreenPage::Advanced, UiLanguage::Russian) => "Дополнительно",
            (ScreenPage::Diagnostics, UiLanguage::English) => "Diagnostics",
            (ScreenPage::Diagnostics, UiLanguage::Russian) => "Диагностика",
            (ScreenPage::About, UiLanguage::English) => "About",
            (ScreenPage::About, UiLanguage::Russian) => "О программе",
        }
    }
}

/// Whether the first-run onboarding wizard should be shown (`!onboarding_done`).
pub(crate) fn onboarding_required(state: &crate::state::GuiState) -> bool {
    !state.onboarding_done
}

/// Localized short power-state label for the home hero card:
/// stopped when the daemon is not running, paused when running with
/// auto-switch disabled, running otherwise.
pub(crate) fn power_state_label(
    daemon_running: bool,
    auto_switch: bool,
    language: UiLanguage,
) -> &'static str {
    match (daemon_running, auto_switch, language) {
        (false, _, UiLanguage::English) => "Stopped",
        (false, _, UiLanguage::Russian) => "Остановлен",
        (true, false, UiLanguage::English) => "Paused",
        (true, false, UiLanguage::Russian) => "Пауза",
        (true, true, UiLanguage::English) => "Running",
        (true, true, UiLanguage::Russian) => "Запущен",
    }
}

/// Progress in percent (0..=100) for onboarding/summary progress bars.
/// Zero total yields 0; values above total clamp to 100.
pub(crate) fn progress_percent(current: usize, total: usize) -> u8 {
    if total == 0 {
        return 0;
    }
    let clamped = current.min(total) as u128;
    ((clamped * 100) / total as u128).min(100) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::GuiState;

    #[test]
    fn default_page_is_home_and_all_lists_every_page_once() {
        assert_eq!(ScreenPage::default(), ScreenPage::Home);
        let all = ScreenPage::all();
        assert_eq!(all.len(), 5);
        for (index, page) in all.iter().enumerate() {
            for other in all.iter().skip(index + 1) {
                assert_ne!(page, other, "duplicate page in ScreenPage::all()");
            }
        }
        assert_eq!(all.first(), Some(&ScreenPage::Home));
        assert_eq!(all.last(), Some(&ScreenPage::About));
    }

    #[test]
    fn as_str_and_from_str_roundtrip() {
        for page in ScreenPage::all() {
            let id = page.as_str();
            assert_eq!(ScreenPage::from_str(id), page, "roundtrip for {id}");
        }
        assert_eq!(ScreenPage::from_str("unknown"), ScreenPage::Home);
        assert_eq!(ScreenPage::from_str(""), ScreenPage::Home);
    }

    #[test]
    fn labels_are_localized_in_english_and_russian() {
        let expected = [
            (ScreenPage::Home, "Home", "Главная"),
            (ScreenPage::Features, "Features", "Функции"),
            (ScreenPage::Advanced, "Advanced", "Дополнительно"),
            (ScreenPage::Diagnostics, "Diagnostics", "Диагностика"),
            (ScreenPage::About, "About", "О программе"),
        ];
        for (page, en, ru) in expected {
            assert_eq!(page.label(UiLanguage::English), en);
            assert_eq!(page.label(UiLanguage::Russian), ru);
        }
    }

    #[test]
    fn onboarding_required_is_inverse_of_onboarding_done() {
        let mut state = GuiState::default();
        assert!(!state.onboarding_done);
        assert!(onboarding_required(&state));
        state.onboarding_done = true;
        assert!(!onboarding_required(&state));
    }

    #[test]
    fn power_state_label_covers_running_paused_stopped() {
        assert_eq!(
            power_state_label(false, true, UiLanguage::English),
            "Stopped"
        );
        assert_eq!(
            power_state_label(false, false, UiLanguage::Russian),
            "Остановлен"
        );
        assert_eq!(
            power_state_label(true, false, UiLanguage::English),
            "Paused"
        );
        assert_eq!(power_state_label(true, false, UiLanguage::Russian), "Пауза");
        assert_eq!(
            power_state_label(true, true, UiLanguage::English),
            "Running"
        );
        assert_eq!(
            power_state_label(true, true, UiLanguage::Russian),
            "Запущен"
        );
    }

    #[test]
    fn progress_percent_handles_zero_full_and_overflow() {
        assert_eq!(progress_percent(0, 0), 0);
        assert_eq!(progress_percent(0, 5), 0);
        assert_eq!(progress_percent(1, 4), 25);
        assert_eq!(progress_percent(4, 4), 100);
        assert_eq!(progress_percent(9, 5), 100);
        assert_eq!(progress_percent(usize::MAX, usize::MAX), 100);
    }
}
