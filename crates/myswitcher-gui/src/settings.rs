//! Модель настроек T3.2 — тестируемый слой без egui.
//!
//! Здесь живёт чистая логика карточек Settings-окна: тумблеры «Фичи»,
//! редактор «Исключения приложений» и помощники редактора «Правила
//! пользователя» (сами правила ходят через IPC T2.3, здесь только
//! нормализация и сортировка для отображения), а также контент About-экрана
//! из конфига (T3.4: список хоткеев).
//!
//! Каждое изменение в UI: правка `AppConfig` → `AppConfig::save` →
//! `ClientRequest::ReloadConfig` демону (см. `MySwitcherGui::save_config_and_reload`).

use myswitcher_config::{AppConfig, UiLanguage};
use myswitcher_core::{UserRule, UserRuleTarget};

/// Тумблеры карточки «Фичи» (T3.2). Каждый тумблер — одно поле конфига;
/// порядок в `FEATURE_TOGGLES` == порядок чекбоксов в UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureToggle {
    /// `general.auto_switch` — мастер-тумблер автопереключения.
    AutoSwitch,
    /// `general.enable_typo_fix` (с учётом engine-оверрайда).
    TypoFix,
    /// `general.enable_case_fix` (с учётом engine-оверрайда).
    CaseFix,
    /// `general.enable_yofication` (с учётом engine-оверрайда).
    Yofication,
    /// `sounds.enabled` (T2.6).
    Sounds,
    /// `notifications.enabled` (T3.1).
    Notifications,
    /// `features.singleshift` (Д4, default off).
    Singleshift,
    /// `engine.noise_gate.enabled` (T2.2).
    NoiseGate,
    /// `engine.pair_dictionary.enabled` (T2.1).
    PairDictionary,
    /// `engine.pair_dictionary.strict` (T2.1, строгий «бинарный» режим).
    PairDictionaryStrict,
}

/// Все тумблеры карточки «Фичи» — единый источник для UI и round-trip тестов.
pub const FEATURE_TOGGLES: [FeatureToggle; 10] = [
    FeatureToggle::AutoSwitch,
    FeatureToggle::TypoFix,
    FeatureToggle::CaseFix,
    FeatureToggle::Yofication,
    FeatureToggle::Sounds,
    FeatureToggle::Notifications,
    FeatureToggle::Singleshift,
    FeatureToggle::NoiseGate,
    FeatureToggle::PairDictionary,
    FeatureToggle::PairDictionaryStrict,
];

impl FeatureToggle {
    /// Эффективное значение флага — то, что демон применит после
    /// ReloadConfig. Для typo/case/yo повторяет разрешение
    /// `AppConfig::engine_config` (myswitcher-config/src/lib.rs):
    /// `engine.enable_*: Option<bool>` переопределяет `general.enable_*`.
    pub fn get(self, config: &AppConfig) -> bool {
        match self {
            Self::AutoSwitch => config.general.auto_switch,
            Self::TypoFix => config
                .engine
                .enable_typo_fix
                .unwrap_or(config.general.enable_typo_fix),
            Self::CaseFix => config
                .engine
                .enable_case_fix
                .unwrap_or(config.general.enable_case_fix),
            Self::Yofication => config
                .engine
                .enable_yofication
                .unwrap_or(config.general.enable_yofication),
            Self::Sounds => config.sounds.enabled,
            Self::Notifications => config.notifications.enabled,
            Self::Singleshift => config.features.singleshift,
            Self::NoiseGate => config.engine.noise_gate.enabled,
            Self::PairDictionary => config.engine.pair_dictionary.enabled,
            Self::PairDictionaryStrict => config.engine.pair_dictionary.strict,
        }
    }

    /// Подпись чекбокса тумблера в карточке «Фичи» (локализация EN/RU).
    pub fn label(self, language: UiLanguage) -> &'static str {
        let (en, ru) = match self {
            Self::AutoSwitch => ("Auto switch", "Автопереключение"),
            Self::TypoFix => ("Typo fix", "Исправление опечаток"),
            Self::CaseFix => ("Case fix", "Исправление регистра"),
            Self::Yofication => ("Yofication", "Ёфикация"),
            Self::Sounds => ("Switch sound", "Звук замены"),
            Self::Notifications => ("Switch notification", "Уведомление о замене"),
            Self::Singleshift => ("Single Shift (experimental)", "Single Shift (экспериментально)"),
            Self::NoiseGate => ("Noise gate", "Гейт шума"),
            Self::PairDictionary => ("Pair dictionary", "Парный словарь"),
            Self::PairDictionaryStrict => (
                "Pair dictionary strict mode",
                "Строгий режим парного словаря",
            ),
        };
        match language {
            UiLanguage::English => en,
            UiLanguage::Russian => ru,
        }
    }

    /// Записывает значение в конфиг. Для typo/case/yo тумблер становится
    /// авторитетным: новое значение уходит в `general.enable_*`, а
    /// engine-оверрайд сбрасывается в `None` — иначе зафиксированное в
    /// config.toml `Some(..)` перебило бы тумблер при `engine_config()`.
    pub fn set(self, config: &mut AppConfig, value: bool) {
        match self {
            Self::AutoSwitch => config.general.auto_switch = value,
            Self::TypoFix => {
                config.general.enable_typo_fix = value;
                config.engine.enable_typo_fix = None;
            }
            Self::CaseFix => {
                config.general.enable_case_fix = value;
                config.engine.enable_case_fix = None;
            }
            Self::Yofication => {
                config.general.enable_yofication = value;
                config.engine.enable_yofication = None;
            }
            Self::Sounds => config.sounds.enabled = value,
            Self::Notifications => config.notifications.enabled = value,
            Self::Singleshift => config.features.singleshift = value,
            Self::NoiseGate => config.engine.noise_gate.enabled = value,
            Self::PairDictionary => config.engine.pair_dictionary.enabled = value,
            Self::PairDictionaryStrict => config.engine.pair_dictionary.strict = value,
        }
    }
}

/// Результат добавления строки в редактор (для сообщений UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddResult {
    Added,
    /// Такая запись уже есть (сравнение без учёта регистра).
    Duplicate,
    /// Пустая/пробельная строка.
    Empty,
}

/// Добавляет приложение в `exceptions.apps`: trim, дубль — без учёта
/// регистра (как в `AppConfig::exception_set`, где исключения мержатся с
/// `backend.excluded_window_classes`).
pub fn add_exception_app(config: &mut AppConfig, raw: &str) -> AddResult {
    let app = raw.trim();
    if app.is_empty() {
        return AddResult::Empty;
    }
    if config
        .exceptions
        .apps
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(app))
    {
        return AddResult::Duplicate;
    }
    config.exceptions.apps.push(app.to_string());
    AddResult::Added
}

/// Удаляет приложение из `exceptions.apps` (без учёта регистра, как
/// добавление). `true` — элемент был и удалён.
pub fn remove_exception_app(config: &mut AppConfig, raw: &str) -> bool {
    let app = raw.trim();
    if app.is_empty() {
        return false;
    }
    let before = config.exceptions.apps.len();
    config
        .exceptions
        .apps
        .retain(|existing| !existing.eq_ignore_ascii_case(app));
    config.exceptions.apps.len() != before
}

/// Нормализует слово-триггер правила пользователя: trim; пустое — `None`.
pub fn normalize_rule_word(raw: &str) -> Option<String> {
    let word = raw.trim();
    if word.is_empty() {
        None
    } else {
        Some(word.to_string())
    }
}

/// Стабильный порядок списка правил в UI: сначала целевая раскладка
/// (ru, затем en), затем слово без учёта регистра.
pub fn sort_rules_for_display(rules: &mut [UserRule]) {
    let rank = |target: UserRuleTarget| match target {
        UserRuleTarget::Ru => 0,
        UserRuleTarget::En => 1,
    };
    rules.sort_by(|left, right| {
        rank(left.target)
            .cmp(&rank(right.target))
            .then_with(|| left.word.to_lowercase().cmp(&right.word.to_lowercase()))
    });
}

#[cfg(test)]
mod tests {
    use super::{
        add_exception_app, normalize_rule_word, remove_exception_app, sort_rules_for_display,
        FeatureToggle, FEATURE_TOGGLES,
    };
    use crate::settings::AddResult;
    use myswitcher_config::AppConfig;
    use myswitcher_core::{UserRule, UserRuleTarget};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_config_path(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-settings-{}-{nanos}-{label}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir.join("config.toml")
    }

    #[test]
    fn feature_toggle_round_trip_preserves_all_toggles_through_file() {
        let path = temp_config_path("round-trip");
        let mut config = AppConfig::default();
        let before: Vec<bool> = FEATURE_TOGGLES
            .iter()
            .map(|toggle| toggle.get(&config))
            .collect();

        // Переключаем каждый тумблер в противоположное значение.
        for toggle in FEATURE_TOGGLES {
            let current = toggle.get(&config);
            toggle.set(&mut config, !current);
        }
        config.save(&path).expect("save config to temp file");

        let loaded = AppConfig::load_or_default(&path).expect("load round-tripped config");
        for (toggle, value) in FEATURE_TOGGLES.iter().zip(&before) {
            assert_eq!(
                toggle.get(&loaded),
                !*value,
                "toggle {toggle:?} must round-trip flipped"
            );
        }

        // Демон строит движок из engine_config(): тумблеры typo/case/yo и
        // engine-флаги обязаны там отразиться.
        let engine = loaded.engine_config();
        assert!(!engine.enable_typo_fix);
        assert!(!engine.enable_case_fix);
        assert!(!engine.enable_yofication);
        assert!(!engine.noise_gate.enabled);
        assert!(!engine.pair_dictionary.enabled);
        assert!(engine.pair_dictionary.strict);

        // Singleshift был выключен по умолчанию (Д4) — стал включённым.
        assert!(loaded.features.singleshift);
        assert!(!loaded.general.auto_switch);
        // sounds.enabled по умолчанию false — стал true; notifications —
        // наоборот (default true → false).
        assert!(loaded.sounds.enabled);
        assert!(!loaded.notifications.enabled);

        std::fs::remove_dir_all(path.parent().expect("temp dir parent")).ok();
    }

    #[test]
    fn feature_toggle_set_clears_engine_override() {
        // Конфиг пользователя с engine-оверрайдами: эффективное значение
        // определяет override, а не general.
        let mut config = AppConfig::default();
        config.engine.enable_typo_fix = Some(false);
        config.engine.enable_case_fix = Some(false);
        config.engine.enable_yofication = Some(false);

        assert!(!FeatureToggle::TypoFix.get(&config));
        assert!(!FeatureToggle::CaseFix.get(&config));
        assert!(!FeatureToggle::Yofication.get(&config));

        // Тумблер в GUI должен быть авторитетным: general обновляется,
        // оверрайд сбрасывается, engine_config() видит новое значение.
        FeatureToggle::TypoFix.set(&mut config, true);
        FeatureToggle::CaseFix.set(&mut config, true);
        FeatureToggle::Yofication.set(&mut config, true);

        assert!(FeatureToggle::TypoFix.get(&config));
        assert!(FeatureToggle::CaseFix.get(&config));
        assert!(FeatureToggle::Yofication.get(&config));
        assert_eq!(config.engine.enable_typo_fix, None);

        let engine = config.engine_config();
        assert!(engine.enable_typo_fix);
        assert!(engine.enable_case_fix);
        assert!(engine.enable_yofication);
    }

    #[test]
    fn feature_toggles_cover_expected_config_fields() {
        // Полный список T3.2: 10 тумблеров (pair_dictionary — два).
        assert_eq!(FEATURE_TOGGLES.len(), 10);
        let config = AppConfig::default();
        for toggle in FEATURE_TOGGLES {
            // get() не паникует на дефолтном конфиге и возвращает валидный флаг.
            let _ = toggle.get(&config);
        }
    }

    #[test]
    fn exception_apps_add_remove_trims_and_rejects_duplicates() {
        let mut config = AppConfig::default();
        config.exceptions.apps.clear();

        assert_eq!(add_exception_app(&mut config, "  code  "), AddResult::Added);
        assert_eq!(config.exceptions.apps, vec!["code".to_string()]);

        // Дубль без учёта регистра (как в exception_set()).
        assert_eq!(add_exception_app(&mut config, "CODE"), AddResult::Duplicate);
        assert_eq!(config.exceptions.apps.len(), 1);

        assert_eq!(add_exception_app(&mut config, "   "), AddResult::Empty);
        assert_eq!(add_exception_app(&mut config, ""), AddResult::Empty);

        assert!(remove_exception_app(&mut config, "Code"));
        assert!(config.exceptions.apps.is_empty());
        assert!(!remove_exception_app(&mut config, "code"));
    }

    #[test]
    fn exceptions_round_trip_through_file() {
        let path = temp_config_path("exceptions");
        let mut config = AppConfig::default();
        config.exceptions.apps = vec!["steam_app".to_string(), "virt-manager".to_string()];
        config.save(&path).expect("save config");

        let loaded = AppConfig::load_or_default(&path).expect("load config");
        assert_eq!(loaded.exceptions.apps, config.exceptions.apps);

        let set = loaded.exception_set();
        assert!(set.apps.iter().any(|app| app == "steam_app"));
        assert!(set.apps.iter().any(|app| app == "virt-manager"));

        std::fs::remove_dir_all(path.parent().expect("temp dir parent")).ok();
    }

    #[test]
    fn rule_word_normalization_rejects_empty() {
        assert_eq!(normalize_rule_word("  vbh  "), Some("vbh".to_string()));
        assert_eq!(normalize_rule_word("руддщ"), Some("руддщ".to_string()));
        assert_eq!(normalize_rule_word("   "), None);
        assert_eq!(normalize_rule_word(""), None);
    }

    #[test]
    fn rule_target_parse_accepts_common_spellings() {
        // UI выбирает цель комбобоксом, но парсинг строк из UserRuleTarget
        // остаётся контрактом CLI/GUI-ввода (T2.3) — фиксируем его здесь.
        assert_eq!(UserRuleTarget::parse("ru"), Some(UserRuleTarget::Ru));
        assert_eq!(UserRuleTarget::parse(" RU "), Some(UserRuleTarget::Ru));
        assert_eq!(UserRuleTarget::parse("en_US"), Some(UserRuleTarget::En));
        assert_eq!(UserRuleTarget::parse("english"), Some(UserRuleTarget::En));
        assert_eq!(UserRuleTarget::parse("de"), None);
    }

    #[test]
    fn rules_for_display_sort_by_target_then_word() {
        let mut rules = vec![
            UserRule {
                word: "руддщ".to_string(),
                target: UserRuleTarget::En,
                created_at_unix: 2,
            },
            UserRule {
                word: "VBH".to_string(),
                target: UserRuleTarget::Ru,
                created_at_unix: 3,
            },
            UserRule {
                word: "vbh".to_string(),
                target: UserRuleTarget::Ru,
                created_at_unix: 1,
            },
        ];
        sort_rules_for_display(&mut rules);

        let keys: Vec<(UserRuleTarget, String)> = rules
            .iter()
            .map(|rule| (rule.target, rule.word.clone()))
            .collect();
        assert_eq!(
            keys,
            vec![
                (UserRuleTarget::Ru, "VBH".to_string()),
                (UserRuleTarget::Ru, "vbh".to_string()),
                (UserRuleTarget::En, "руддщ".to_string()),
            ]
        );
    }
}
