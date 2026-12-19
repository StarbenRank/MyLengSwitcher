//! Модель настроек T3.2 — тестируемый слой без egui.
//!
//! Здесь живёт чистая логика карточек Settings-окна: тумблеры «Фичи»,
//! редактор «Исключения приложений» и помощники редактора «Правила
//! пользователя» (сами правила ходят через IPC T2.3, здесь только
//! нормализация и сортировка для отображения), а также контент About-экрана
//! из конфига (T3.4: список хоткеев).
//!
//! Каждое изменение в UI: правка `AppConfig` → `merge_saved_config` +
//! сохранение → `ClientRequest::ReloadConfig` демону (см.
//! `MySwitcherGui::save_config_and_reload`). Merge нужен из-за гонки
//! конфига GUI↔демон: демон параллельно пишет тот же
//! файл, поэтому GUI перед записью перечитывает диск и переносит в него
//! только свои изменения.

use myswitcher_config::{AppConfig, AppProfile, UiLanguage};
use myswitcher_core::{UserRule, UserRuleTarget};

/// Тумблеры карточки «Фичи» (T3.2). Каждый тумблер — одно поле конфига;
/// порядок в `FEATURE_TOGGLES` == порядок чекбоксов в UI.
///
/// Часть вариантов (AutoSwitch, Singleshift, NoiseGate, PairDictionary*) в
/// текущем UI конструируется только юнит-тестами: соответствующие строки
/// экранов рендерятся собственными помощниками. Модель остаётся полным
/// тестируемым источником истины слоя настроек.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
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
#[allow(dead_code)] // используется тестами; экран «Фичи» рендерит строки сам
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
    /// Эффективное значение флага — единый резолв
    /// [`AppConfig::effective_flags`] (myswitcher-config/src/lib.rs): тот же
    /// источник, из которого демон строит движок (`engine_config`) и
    /// применяет флаги после ReloadConfig.
    pub fn get(self, config: &AppConfig) -> bool {
        let flags = config.effective_flags();
        match self {
            Self::AutoSwitch => flags.auto_switch,
            Self::TypoFix => flags.typo_fix,
            Self::CaseFix => flags.case_fix,
            Self::Yofication => flags.yofication,
            Self::Sounds => flags.sounds,
            Self::Notifications => flags.notifications,
            Self::Singleshift => flags.singleshift,
            Self::NoiseGate => flags.noise_gate,
            Self::PairDictionary => flags.pair_dictionary,
            Self::PairDictionaryStrict => flags.pair_dictionary_strict,
        }
    }

    /// Подпись чекбокса тумблера в карточке «Фичи» (локализация EN/RU).
    /// Экран «Фичи» пока передаёт подписи явно; метод остаётся тестируемым
    /// единым источником текстов тумблеров.
    #[allow(dead_code)]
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

/// Круги-тумблеры About-экрана (K9+K10). В `FEATURE_TOGGLES` не входят
/// (карточка «Фичи» не меняется), но пишут конфиг тем же путём, что и круг
/// Single Shift: инверт поля + `save_config_and_reload` (ReloadConfig демону).
/// В текущем UI используется только тестами (круги рендерятся на About
/// напрямую); модель сохранена как тестируемый слой настроек.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AboutToggle {
    /// Автокоррект: `general.enable_typo_fix` с учётом engine-оверрайда —
    /// эффективное значение, как у [`FeatureToggle::TypoFix`].
    Autocorrect,
    /// Выделение по Shift: `features.doubleshift_selection` (K10, default on).
    DoubleshiftSelection,
    /// Жест Double Shift целиком: `features.double_shift_enabled` (K15,
    /// default on) — главный выключатель трекинга тапов Shift.
    DoubleShift,
}

impl AboutToggle {
    /// Эффективное значение флага — тот же резолв, из которого демон строит
    /// движок (`effective_flags` / `engine_config`): круг показывает то,
    /// что реально делает демон, а не «голое» поле конфига.
    #[allow(dead_code)] // используется тестами; см. доку AboutToggle
    pub fn get(self, config: &AppConfig) -> bool {
        match self {
            Self::Autocorrect => config.effective_flags().typo_fix,
            Self::DoubleshiftSelection => config.features.doubleshift_selection,
            Self::DoubleShift => config.features.double_shift_enabled,
        }
    }

    /// Записывает значение. Для автокорректа тумблер авторитетный: новое
    /// значение уходит в `general.enable_typo_fix`, engine-оверрайд
    /// сбрасывается в `None` (как в [`FeatureToggle::set`]) — иначе
    /// зафиксированный в config.toml `Some(..)` перебил бы тумблер.
    #[allow(dead_code)] // используется тестами; см. доку AboutToggle
    pub fn set(self, config: &mut AppConfig, value: bool) {
        match self {
            Self::Autocorrect => {
                config.general.enable_typo_fix = value;
                config.engine.enable_typo_fix = None;
            }
            Self::DoubleshiftSelection => config.features.doubleshift_selection = value,
            Self::DoubleShift => config.features.double_shift_enabled = value,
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

/// Черновик строки редактора «Профили приложений» (app_profiles). Задержки
/// хранятся строками: недопечатанное число не должно ни паниковать, ни
/// молча сбрасываться при наборе — парсинг происходит только на Apply, а
/// ошибка уходит в баннер `message` (MessageType::Error).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileDraft {
    /// Подстрока window_class/app_name (см. `AppProfile::matches_window`).
    pub r#match: String,
    /// `injection_delay_ms` — буфер ввода.
    pub injection_delay_ms: String,
    /// `layout_switch_delay_ms` — буфер ввода.
    pub layout_switch_delay_ms: String,
}

/// Черновики из конфига (числа форматируются `u64::to_string` — обратимо).
pub fn profiles_to_drafts(profiles: &[AppProfile]) -> Vec<ProfileDraft> {
    profiles
        .iter()
        .map(|profile| ProfileDraft {
            r#match: profile.r#match.clone(),
            injection_delay_ms: profile.injection_delay_ms.to_string(),
            layout_switch_delay_ms: profile.layout_switch_delay_ms.to_string(),
        })
        .collect()
}

/// Пустая строка «+ Add» с предзаполненными задержками из глобальных таймингов
/// движка (профиль переопределяет именно эти две задержки — см. доку
/// `AppProfile`), поэтому стартовая точка сразу осмысленна.
pub fn blank_profile_draft(
    per_char_delay_ms: u64,
    layout_activation_to_backspaces_ms: u64,
) -> ProfileDraft {
    ProfileDraft {
        r#match: String::new(),
        injection_delay_ms: per_char_delay_ms.to_string(),
        layout_switch_delay_ms: layout_activation_to_backspaces_ms.to_string(),
    }
}

/// Парсит текстовое поле задержки в `u64` (мс). Trim; пустое/нечисловое —
/// ошибка с именем поля: GUI показывает её в баннере, паники исключены.
pub fn parse_delay_ms(raw: &str, field: &str) -> Result<u64, String> {
    let text = raw.trim();
    text.parse::<u64>()
        .map_err(|_| format!("{field}: expected a whole number of milliseconds, got \"{text}\""))
}

/// Собирает `Vec<AppProfile>` из черновиков. Чистая функция без egui:
///
/// - `match` тримится; пустой и дубль (без учёта регистра, как в
///   `matches_window`/`exception_set`) — ошибка с индексом строки (с 1);
/// - задержки — [`parse_delay_ms`].
///
/// Ошибка — человекочитаемый текст пути `app_profiles[N].field`; Apply в
/// GUI показывает его в баннере `message` и не сохраняет конфиг.
pub fn profiles_from_drafts(drafts: &[ProfileDraft]) -> Result<Vec<AppProfile>, String> {
    let mut profiles = Vec::with_capacity(drafts.len());
    for (index, draft) in drafts.iter().enumerate() {
        let field = |suffix: &str| format!("app_profiles[{}].{suffix}", index + 1);
        let match_field = field("match");
        let match_text = draft.r#match.trim();
        if match_text.is_empty() {
            return Err(format!("{match_field}: match substring must not be empty"));
        }
        if profiles
            .iter()
            .any(|existing: &AppProfile| existing.r#match.eq_ignore_ascii_case(match_text))
        {
            return Err(format!("{match_field}: duplicate match \"{match_text}\""));
        }
        let injection_delay_ms = parse_delay_ms(&draft.injection_delay_ms, &field("injection_delay_ms"))?;
        let layout_switch_delay_ms =
            parse_delay_ms(&draft.layout_switch_delay_ms, &field("layout_switch_delay_ms"))?;
        profiles.push(AppProfile {
            r#match: match_text.to_string(),
            injection_delay_ms,
            layout_switch_delay_ms,
        });
    }
    Ok(profiles)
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

/// Гонка конфига GUI↔демон: GUI и демон пишут
/// `config.toml` из несинхронизированных снимков — любое сохранение GUI
/// затирало чужие правки. Лечение: перед записью GUI перечитывает файл с
/// диска и накладывает на него только поля, изменённые самим GUI. Чистая
/// функция без egui/tray-icon:
///
/// - `snapshot` — снимок конфига после последней загрузки/сохранения GUI
///   (у `MySwitcherGui` это поле `config_snapshot`);
/// - `current` — текущее состояние конфига в GUI (виден в UI);
/// - `disk` — свежепрочитанный `config.toml` (включая чужие правки: демон
///   пишет `general.auto_switch` после SetAutoSwitch/хоткея, пользователь
///   мог править файл руками).
///
/// Реализация — data-driven трёхсторонний TOML-merge в config-крейтре
/// (`merge_config_three_way`): значение берётся из `current`, только если
/// GUI изменил его относительно снимка; иначе остаётся дисковое. Пути
/// `DAEMON_OWNED_CONFIG_PATHS` (`general.auto_switch`) GUI не владеет —
/// всегда дисковые (демон — источник истины, зеркало синхронизируется
/// из DaemonStatus). Списков полей здесь нет: рекурсия по TOML-дереву,
/// включая удаление ключей (сброс Option-оверрайдов).
pub fn merge_saved_config(
    snapshot: &AppConfig,
    current: &AppConfig,
    disk: &AppConfig,
) -> anyhow::Result<AppConfig> {
    // Data-driven делегирование в config-крейт: рекурсивный трёхсторонний
    // TOML-merge без списка полей. GUI владеет всем, кроме
    // DAEMON_OWNED_CONFIG_PATHS (general.auto_switch — демон).
    // Ошибка пробрасывается вызывающему: молчаливый fallback на диск
    // терял бы все правки GUI этого сохранения без следа.
    myswitcher_config::merge_config_three_way(
        snapshot,
        current,
        disk,
        myswitcher_config::DAEMON_OWNED_CONFIG_PATHS,
    )
}







#[cfg(test)]
mod tests {
    use super::{
        add_exception_app, merge_saved_config, normalize_rule_word, remove_exception_app,
        sort_rules_for_display, AboutToggle, FeatureToggle, FEATURE_TOGGLES,
    };
    use crate::settings::AddResult;
    use myswitcher_config::{AppConfig, AppProfile, BackendMode, UiLanguage};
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
    fn feature_toggles_round_trip_and_clear_engine_overrides() {
        // Конфиг пользователя с engine-оверрайдами: эффективное значение
        // определяет override, а не general.
        {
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

        // Полный круг через файл: каждый тумблер в противоположное значение.
        {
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
            // наоборот (K4: default false → true).
            assert!(loaded.sounds.enabled);
            assert!(loaded.notifications.enabled);

            std::fs::remove_dir_all(path.parent().expect("temp dir parent")).ok();
        }
    }

    #[test]
    fn about_circle_toggles_drive_effective_flags_and_round_trip() {
        // Круг должен показывать то, что делает демон: при engine-оверрайде
        // Some(false) эффективный флаг выключен, хотя
        // general.enable_typo_fix == true (иначе круг зелёный, а
        // автокоррект не работает).
        {
            let mut config = AppConfig::default();
            config.engine.enable_typo_fix = Some(false);
            assert!(config.general.enable_typo_fix);
            assert!(!AboutToggle::Autocorrect.get(&config));

            // Клик по кругу делает general авторитетным: general обновляется,
            // оверрайд сбрасывается.
            AboutToggle::Autocorrect.set(&mut config, true);
            assert_eq!(config.engine.enable_typo_fix, None);
            assert!(config.general.enable_typo_fix);
            assert!(AboutToggle::Autocorrect.get(&config));
        }

        // K9+K10+K15: круги «Автокоррект», «Выделение» и «Double Shift»
        // пишут конфиг тем же путём, что tray-тумблеры — правка модели,
        // сохранение в файл, перечитывание (модельный слой, без egui).
        {
            let mut config = AppConfig::default();
            // Дефолты: автокоррект (general.enable_typo_fix), выделение по
            // Shift (features.doubleshift_selection) и сам жест Double Shift
            // (features.double_shift_enabled) включены.
            assert!(AboutToggle::Autocorrect.get(&config));
            assert!(AboutToggle::DoubleshiftSelection.get(&config));
            assert!(AboutToggle::DoubleShift.get(&config));

            // Клик по каждому кругу — инверт текущего эффективного значения
            // (тот же код, что в render_about_mode перед save_config_and_reload).
            for toggle in [
                AboutToggle::Autocorrect,
                AboutToggle::DoubleshiftSelection,
                AboutToggle::DoubleShift,
            ] {
                let value = toggle.get(&config);
                toggle.set(&mut config, !value);
            }

            let path = temp_config_path("about-circles");
            config.save(&path).expect("save config to temp file");
            let loaded = AppConfig::load_or_default(&path).expect("load round-tripped config");
            assert!(!AboutToggle::Autocorrect.get(&loaded));
            assert!(!AboutToggle::DoubleshiftSelection.get(&loaded));
            assert!(!AboutToggle::DoubleShift.get(&loaded));
            // Круг «Автокоррект» — авторитетный тумблер: engine-оверрайд
            // сброшен, демон после ReloadConfig видит выключенный автокоррект.
            assert_eq!(loaded.engine.enable_typo_fix, None);
            assert!(!loaded.engine_config().enable_typo_fix);

            // Обратные клики возвращают дефолты и тоже переживают файл.
            AboutToggle::Autocorrect.set(&mut config, true);
            AboutToggle::DoubleshiftSelection.set(&mut config, true);
            AboutToggle::DoubleShift.set(&mut config, true);
            let back_path = temp_config_path("about-circles-back");
            config.save(&back_path).expect("save reverted config");
            let reloaded = AppConfig::load_or_default(&back_path).expect("load reverted config");
            assert!(AboutToggle::Autocorrect.get(&reloaded));
            assert!(AboutToggle::DoubleshiftSelection.get(&reloaded));
            assert!(AboutToggle::DoubleShift.get(&reloaded));

            std::fs::remove_dir_all(path.parent().expect("temp dir parent")).ok();
            std::fs::remove_dir_all(back_path.parent().expect("temp dir parent")).ok();
        }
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

    /// Приёмка гонки конфига C2: merge переносит GUI-поля и НЕ затирает
    /// чужие (демонские/ручные) правки на диске — в отслеживаемых секциях и
    /// в неотслеживаемых (`[debug]` и т.п.). Пока GUI сам не менял поле
    /// (current == snapshot), дисковое значение выигрывает: зеркало
    /// auto_switch могло ещё не успеть синхронизироваться из DaemonStatus —
    /// чужое значение не возвращается назад. Engine-оверрайды и подсекции
    /// переносятся поле за полем: сброс оверрайда тумблером доезжает до
    /// файла, а неизменённые GUI поля engine (тайминги) остаются дисковыми.
    #[test]
    fn merge_saved_config_matrix() {
        {
            let snapshot = AppConfig::default();

            let mut current = snapshot.clone();
            current.gui.language = UiLanguage::Russian;
            current.general.auto_switch = false;
            current.exceptions.apps = vec!["code".to_string()];

            let mut disk = snapshot.clone();
            disk.backend.mode = BackendMode::X11;
            disk.hotkeys.toggle_auto = "F1".to_string();
            disk.debug.level = "trace".to_string();

            let merged =
                merge_saved_config(&snapshot, &current, &disk).expect("merge must succeed");

            // GUI-поля перенесены на диск.
            assert_eq!(merged.gui.language, UiLanguage::Russian);
            // general.auto_switch — owned-путь демона: GUI-правка не переносится,
            // остаётся дисковое значение (default = true).
            assert!(merged.general.auto_switch);
            assert_eq!(merged.exceptions.apps, vec!["code".to_string()]);
            // Демонские/ручные правки диска сохранены.
            assert_eq!(merged.backend.mode, BackendMode::X11);
            assert_eq!(merged.hotkeys.toggle_auto, "F1");
            // Неотслеживаемая секция GUI не трогает — значение с диска.
            assert_eq!(merged.debug.level, "trace");
        }

        {
            let snapshot = AppConfig::default();

            let current = snapshot.clone(); // GUI это поле не менял
            let mut disk = snapshot.clone();
            disk.general.auto_switch = false; // демон выключил флаг хоткеем

            let merged =
                merge_saved_config(&snapshot, &current, &disk).expect("merge must succeed");
            assert!(!merged.general.auto_switch);
        }

        {
            let mut snapshot = AppConfig::default();
            snapshot.engine.enable_typo_fix = Some(false);
            snapshot.engine.pair_dictionary.strict = false;

            let mut current = snapshot.clone();
            // Тумблер GUI: general становится авторитетным, оверрайд сбрасывается.
            current.engine.enable_typo_fix = None;
            current.general.enable_typo_fix = true;
            current.engine.pair_dictionary.strict = true;
            current.app_profiles = vec![AppProfile {
                r#match: "code".to_string(),
                injection_delay_ms: 20,
                layout_switch_delay_ms: 15,
            }];

            let mut disk = snapshot.clone();
            disk.engine.timings.per_char_delay_ms = 7; // демон правит тайминги

            let merged =
                merge_saved_config(&snapshot, &current, &disk).expect("merge must succeed");

            // GUI-изменения перенесены.
            assert_eq!(merged.engine.enable_typo_fix, None);
            assert!(merged.general.enable_typo_fix);
            assert!(merged.engine.pair_dictionary.strict);
            assert_eq!(merged.app_profiles.len(), 1);
            // Поле engine, которое GUI не менял, взято с диска.
            assert_eq!(merged.engine.timings.per_char_delay_ms, 7);
            assert_eq!(
                merged.engine.pair_dictionary.enabled,
                disk.engine.pair_dictionary.enabled
            );
        }
    }

    #[test]
    fn profile_drafts_round_trip_through_config_and_file() {
        use super::{profiles_from_drafts, profiles_to_drafts};
        use crate::settings::ProfileDraft;

        // Конфиг → черновики → конфиг: значения и трим сохраняются.
        let profiles = vec![
            AppProfile {
                r#match: "kitty".to_string(),
                injection_delay_ms: 20,
                layout_switch_delay_ms: 15,
            },
            AppProfile {
                r#match: "jetbrains-idea".to_string(),
                injection_delay_ms: 30,
                layout_switch_delay_ms: 45,
            },
        ];
        let drafts = profiles_to_drafts(&profiles);
        assert_eq!(drafts.len(), 2);
        assert_eq!(drafts[0].r#match, "kitty");
        assert_eq!(drafts[0].injection_delay_ms, "20");
        assert_eq!(drafts[1].layout_switch_delay_ms, "45");
        let parsed = profiles_from_drafts(&drafts).expect("valid drafts must parse");
        assert_eq!(parsed, profiles);

        // Трим поля match и задержек: пробелы не попадают в конфиг.
        let trimmed = profiles_from_drafts(&[ProfileDraft {
            r#match: "  code  ".to_string(),
            injection_delay_ms: " 20 ".to_string(),
            layout_switch_delay_ms: "\t15\n".to_string(),
        }])
        .expect("whitespace-only padding must be trimmed");
        assert_eq!(trimmed[0].r#match, "code");
        assert_eq!(trimmed[0].injection_delay_ms, 20);
        assert_eq!(trimmed[0].layout_switch_delay_ms, 15);

        // Полный круг через файл: отредактированные черновики переживают запись.
        let path = temp_config_path("app-profiles");
        let config = AppConfig {
            app_profiles: profiles_from_drafts(&[ProfileDraft {
                r#match: "virt-manager".to_string(),
                injection_delay_ms: 25.to_string(),
                layout_switch_delay_ms: 40.to_string(),
            }])
            .expect("valid draft must parse"),
            ..AppConfig::default()
        };
        config.save(&path).expect("save config");
        let loaded = AppConfig::load_or_default(&path).expect("load config");
        assert_eq!(loaded.app_profiles.len(), 1);
        assert_eq!(loaded.app_profiles[0].r#match, "virt-manager");
        assert_eq!(loaded.app_profiles[0].injection_delay_ms, 25);
        assert_eq!(loaded.app_profiles[0].layout_switch_delay_ms, 40);
        assert_eq!(
            profiles_to_drafts(&loaded.app_profiles),
            profiles_to_drafts(&config.app_profiles)
        );

        std::fs::remove_dir_all(path.parent().expect("temp dir parent")).ok();
    }

    #[test]
    fn profiles_from_drafts_rejects_invalid_rows_without_panicking() {
        use super::{parse_delay_ms, profiles_from_drafts};
        use crate::settings::ProfileDraft;

        let draft = |r#match: &str, injection: &str, layout: &str| ProfileDraft {
            r#match: r#match.to_string(),
            injection_delay_ms: injection.to_string(),
            layout_switch_delay_ms: layout.to_string(),
        };

        // Пустой match.
        let error = profiles_from_drafts(&[draft("   ", "20", "15")])
            .expect_err("empty match must be rejected");
        assert!(error.contains("app_profiles[1].match"), "got: {error}");

        // Нечисловые/отрицательные/дробные задержки: имя поля и значение в
        // тексте ошибки, никаких паник.
        for (injection, layout) in [
            ("abc", "15"),
            ("12.5", "15"),
            ("-3", "15"),
            ("", "15"),
            ("99999999999999999999999", "15"),
        ] {
            let error = profiles_from_drafts(&[draft("kitty", injection, layout)])
                .expect_err("invalid injection delay must be rejected");
            assert!(
                error.contains("app_profiles[1].injection_delay_ms"),
                "got: {error}"
            );
        }
        let error = profiles_from_drafts(&[draft("kitty", "20", "o")])
            .expect_err("invalid layout delay must be rejected");
        assert!(error.contains("app_profiles[1].layout_switch_delay_ms"), "got: {error}");

        // Дубль match без учёта регистра (как в matches_window).
        let error = profiles_from_drafts(&[
            draft("kitty", "20", "15"),
            draft("  KITTY ", "30", "45"),
        ])
        .expect_err("duplicate match must be rejected");
        assert!(error.contains("app_profiles[2].match"), "got: {error}");
        assert!(error.contains("duplicate"), "got: {error}");

        // Пустой список валиден: app_profiles = [] — дефолт конфига.
        assert!(profiles_from_drafts(&[]).expect("empty drafts are valid").is_empty());

        // parse_delay_ms называет поле и не паникует ни на каком входе.
        assert_eq!(parse_delay_ms(" 7 ", "f").expect("trimmed number"), 7);
        assert!(parse_delay_ms("", "f").is_err());
    }

    #[test]
    fn feature_toggle_labels_are_localized_unique_and_distinct_from_russian() {
        // Каждый тумблер обязан иметь непустые EN/RU подписи: они же текст
        // чекбоксов карточки «Фичи», пустая строка сломала бы клик-зону.
        for toggle in FEATURE_TOGGLES {
            let en = toggle.label(UiLanguage::English);
            let ru = toggle.label(UiLanguage::Russian);
            assert!(!en.is_empty(), "empty EN label for {toggle:?}");
            assert!(!ru.is_empty(), "empty RU label for {toggle:?}");
        }

        // Точечные проверки текста карточки (языки различаются).
        assert_eq!(FeatureToggle::AutoSwitch.label(UiLanguage::English), "Auto switch");
        assert_eq!(
            FeatureToggle::AutoSwitch.label(UiLanguage::Russian),
            "Автопереключение"
        );
        assert_eq!(FeatureToggle::TypoFix.label(UiLanguage::English), "Typo fix");
        assert_eq!(
            FeatureToggle::TypoFix.label(UiLanguage::Russian),
            "Исправление опечаток"
        );

        // Все 10 подписей в пределах одного языка различны: дубликат сделал бы
        // два чекбокса неразличимыми.
        for language in [UiLanguage::English, UiLanguage::Russian] {
            let mut labels: Vec<&str> =
                FEATURE_TOGGLES.iter().map(|toggle| toggle.label(language)).collect();
            labels.sort_unstable();
            let unique = labels.len();
            labels.dedup();
            assert_eq!(labels.len(), unique, "duplicate label in {language:?}");
            assert_eq!(unique, FEATURE_TOGGLES.len());
        }
    }

    #[test]
    fn blank_profile_draft_prefills_engine_timings() {
        use super::{blank_profile_draft, profiles_from_drafts};

        let draft = blank_profile_draft(5, 10);
        assert!(draft.r#match.is_empty());
        assert_eq!(draft.injection_delay_ms, "5");
        assert_eq!(draft.layout_switch_delay_ms, "10");

        // Черновик пустой строки парсится (кроме match) — Add не создаёт
        // «битых» строк: ошибка только про пустой match, как и задумано.
        let parsed = profiles_from_drafts(&[draft]);
        let error = parsed.expect_err("blank match must still be rejected");
        assert!(error.contains("match"), "got: {error}");
    }
}
