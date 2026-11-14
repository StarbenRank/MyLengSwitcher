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
//! конфига GUI↔демон (аудит 2026-11-13, C2): демон параллельно пишет тот же
//! файл, поэтому GUI перед записью перечитывает диск и переносит в него
//! только свои изменения.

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Гонка конфига GUI↔демон (аудит 2026-11-13, C2): GUI и демон пишут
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
/// В отслеживаемых секциях — `general`, `engine` (овeррайды и подсекции),
/// `hotkeys`, `exceptions`, `features`, `gui`, `sounds`, `notifications`,
/// `backend.*`, `app_profiles` — поле берётся из `current`, только если GUI
/// изменил его относительно снимка; иначе остаётся дисковое значение, и
/// демонские/сторонние правки не затираются. Секции вне списка
/// (`dictionaries`, `learning`, `privacy`, `tiny_nn`, `debug`) GUI не
/// редактирует — берутся с диска как есть.
pub fn merge_saved_config(
    snapshot: &AppConfig,
    current: &AppConfig,
    disk: &AppConfig,
) -> AppConfig {
    /// GUI-значение поля, если GUI менял его относительно снимка, иначе
    /// дисковое.
    fn pick<T>(changed: bool, gui: T, disk: T) -> T {
        if changed { gui } else { disk }
    }

    let mut merged = disk.clone();

    // [general]
    merged.general.auto_switch = pick(
        current.general.auto_switch != snapshot.general.auto_switch,
        current.general.auto_switch,
        disk.general.auto_switch,
    );
    merged.general.min_auto_len = pick(
        current.general.min_auto_len != snapshot.general.min_auto_len,
        current.general.min_auto_len,
        disk.general.min_auto_len,
    );
    merged.general.correction_threshold = pick(
        current.general.correction_threshold != snapshot.general.correction_threshold,
        current.general.correction_threshold,
        disk.general.correction_threshold,
    );
    merged.general.confidence_margin = pick(
        current.general.confidence_margin != snapshot.general.confidence_margin,
        current.general.confidence_margin,
        disk.general.confidence_margin,
    );
    merged.general.enable_typo_fix = pick(
        current.general.enable_typo_fix != snapshot.general.enable_typo_fix,
        current.general.enable_typo_fix,
        disk.general.enable_typo_fix,
    );
    merged.general.enable_case_fix = pick(
        current.general.enable_case_fix != snapshot.general.enable_case_fix,
        current.general.enable_case_fix,
        disk.general.enable_case_fix,
    );
    merged.general.enable_yofication = pick(
        current.general.enable_yofication != snapshot.general.enable_yofication,
        current.general.enable_yofication,
        disk.general.enable_yofication,
    );
    merged.general.allow_manual_in_terminal = pick(
        current.general.allow_manual_in_terminal != snapshot.general.allow_manual_in_terminal,
        current.general.allow_manual_in_terminal,
        disk.general.allow_manual_in_terminal,
    );

    // [engine]: оверрайды Option<..>, replace-флаг и подсекции — тоже
    // поле за полем (тумблер GUI сбрасывает оверрайд в None, это изменение
    // обязано доехать до файла).
    merged.engine.min_auto_len = pick(
        current.engine.min_auto_len != snapshot.engine.min_auto_len,
        current.engine.min_auto_len,
        disk.engine.min_auto_len,
    );
    merged.engine.correction_threshold = pick(
        current.engine.correction_threshold != snapshot.engine.correction_threshold,
        current.engine.correction_threshold,
        disk.engine.correction_threshold,
    );
    merged.engine.confidence_margin = pick(
        current.engine.confidence_margin != snapshot.engine.confidence_margin,
        current.engine.confidence_margin,
        disk.engine.confidence_margin,
    );
    merged.engine.enable_typo_fix = pick(
        current.engine.enable_typo_fix != snapshot.engine.enable_typo_fix,
        current.engine.enable_typo_fix,
        disk.engine.enable_typo_fix,
    );
    merged.engine.enable_case_fix = pick(
        current.engine.enable_case_fix != snapshot.engine.enable_case_fix,
        current.engine.enable_case_fix,
        disk.engine.enable_case_fix,
    );
    merged.engine.enable_yofication = pick(
        current.engine.enable_yofication != snapshot.engine.enable_yofication,
        current.engine.enable_yofication,
        disk.engine.enable_yofication,
    );
    merged.engine.allow_manual_in_terminal = pick(
        current.engine.allow_manual_in_terminal != snapshot.engine.allow_manual_in_terminal,
        current.engine.allow_manual_in_terminal,
        disk.engine.allow_manual_in_terminal,
    );
    merged.engine.replace_on_enter = pick(
        current.engine.replace_on_enter != snapshot.engine.replace_on_enter,
        current.engine.replace_on_enter,
        disk.engine.replace_on_enter,
    );
    merged.engine.pair_dictionary.enabled = pick(
        current.engine.pair_dictionary.enabled != snapshot.engine.pair_dictionary.enabled,
        current.engine.pair_dictionary.enabled,
        disk.engine.pair_dictionary.enabled,
    );
    merged.engine.pair_dictionary.strict = pick(
        current.engine.pair_dictionary.strict != snapshot.engine.pair_dictionary.strict,
        current.engine.pair_dictionary.strict,
        disk.engine.pair_dictionary.strict,
    );
    merged.engine.noise_gate.enabled = pick(
        current.engine.noise_gate.enabled != snapshot.engine.noise_gate.enabled,
        current.engine.noise_gate.enabled,
        disk.engine.noise_gate.enabled,
    );
    merged.engine.timings.layout_activation_to_backspaces_ms = pick(
        current.engine.timings.layout_activation_to_backspaces_ms
            != snapshot.engine.timings.layout_activation_to_backspaces_ms,
        current.engine.timings.layout_activation_to_backspaces_ms,
        disk.engine.timings.layout_activation_to_backspaces_ms,
    );
    merged.engine.timings.backspaces_to_retyping_ms = pick(
        current.engine.timings.backspaces_to_retyping_ms
            != snapshot.engine.timings.backspaces_to_retyping_ms,
        current.engine.timings.backspaces_to_retyping_ms,
        disk.engine.timings.backspaces_to_retyping_ms,
    );
    merged.engine.timings.per_char_delay_ms = pick(
        current.engine.timings.per_char_delay_ms != snapshot.engine.timings.per_char_delay_ms,
        current.engine.timings.per_char_delay_ms,
        disk.engine.timings.per_char_delay_ms,
    );
    merged.engine.timings.layout_switch_verify_timeout_ms = pick(
        current.engine.timings.layout_switch_verify_timeout_ms
            != snapshot.engine.timings.layout_switch_verify_timeout_ms,
        current.engine.timings.layout_switch_verify_timeout_ms,
        disk.engine.timings.layout_switch_verify_timeout_ms,
    );
    merged.engine.timings.layout_switch_num_retries = pick(
        current.engine.timings.layout_switch_num_retries
            != snapshot.engine.timings.layout_switch_num_retries,
        current.engine.timings.layout_switch_num_retries,
        disk.engine.timings.layout_switch_num_retries,
    );
    merged.engine.timings.layout_switch_retry_delay_ms = pick(
        current.engine.timings.layout_switch_retry_delay_ms
            != snapshot.engine.timings.layout_switch_retry_delay_ms,
        current.engine.timings.layout_switch_retry_delay_ms,
        disk.engine.timings.layout_switch_retry_delay_ms,
    );

    // [hotkeys]
    merged.hotkeys.toggle_auto = pick(
        current.hotkeys.toggle_auto != snapshot.hotkeys.toggle_auto,
        current.hotkeys.toggle_auto.clone(),
        disk.hotkeys.toggle_auto.clone(),
    );
    merged.hotkeys.convert_last_word = pick(
        current.hotkeys.convert_last_word != snapshot.hotkeys.convert_last_word,
        current.hotkeys.convert_last_word.clone(),
        disk.hotkeys.convert_last_word.clone(),
    );
    merged.hotkeys.convert_selection = pick(
        current.hotkeys.convert_selection != snapshot.hotkeys.convert_selection,
        current.hotkeys.convert_selection.clone(),
        disk.hotkeys.convert_selection.clone(),
    );
    merged.hotkeys.switch_layout = pick(
        current.hotkeys.switch_layout != snapshot.hotkeys.switch_layout,
        current.hotkeys.switch_layout.clone(),
        disk.hotkeys.switch_layout.clone(),
    );
    merged.hotkeys.timings.splitshift_window_ms = pick(
        current.hotkeys.timings.splitshift_window_ms
            != snapshot.hotkeys.timings.splitshift_window_ms,
        current.hotkeys.timings.splitshift_window_ms,
        disk.hotkeys.timings.splitshift_window_ms,
    );
    merged.hotkeys.timings.splitshift_min_gap_ms = pick(
        current.hotkeys.timings.splitshift_min_gap_ms
            != snapshot.hotkeys.timings.splitshift_min_gap_ms,
        current.hotkeys.timings.splitshift_min_gap_ms,
        disk.hotkeys.timings.splitshift_min_gap_ms,
    );
    merged.hotkeys.timings.splitshift_hold_cancel_ms = pick(
        current.hotkeys.timings.splitshift_hold_cancel_ms
            != snapshot.hotkeys.timings.splitshift_hold_cancel_ms,
        current.hotkeys.timings.splitshift_hold_cancel_ms,
        disk.hotkeys.timings.splitshift_hold_cancel_ms,
    );

    // [exceptions]
    merged.exceptions.words = pick(
        current.exceptions.words != snapshot.exceptions.words,
        current.exceptions.words.clone(),
        disk.exceptions.words.clone(),
    );
    merged.exceptions.apps = pick(
        current.exceptions.apps != snapshot.exceptions.apps,
        current.exceptions.apps.clone(),
        disk.exceptions.apps.clone(),
    );
    merged.exceptions.abbreviations = pick(
        current.exceptions.abbreviations != snapshot.exceptions.abbreviations,
        current.exceptions.abbreviations.clone(),
        disk.exceptions.abbreviations.clone(),
    );

    // [features]
    merged.features.singleshift = pick(
        current.features.singleshift != snapshot.features.singleshift,
        current.features.singleshift,
        disk.features.singleshift,
    );
    merged.features.singleshift_window_ms = pick(
        current.features.singleshift_window_ms != snapshot.features.singleshift_window_ms,
        current.features.singleshift_window_ms,
        disk.features.singleshift_window_ms,
    );
    merged.features.switch_to_en_on_focus = pick(
        current.features.switch_to_en_on_focus != snapshot.features.switch_to_en_on_focus,
        current.features.switch_to_en_on_focus,
        disk.features.switch_to_en_on_focus,
    );

    // [gui]
    merged.gui.language = pick(
        current.gui.language != snapshot.gui.language,
        current.gui.language,
        disk.gui.language,
    );
    merged.gui.theme = pick(
        current.gui.theme != snapshot.gui.theme,
        current.gui.theme,
        disk.gui.theme,
    );

    // [sounds]
    merged.sounds.enabled = pick(
        current.sounds.enabled != snapshot.sounds.enabled,
        current.sounds.enabled,
        disk.sounds.enabled,
    );
    merged.sounds.sound_path = pick(
        current.sounds.sound_path != snapshot.sounds.sound_path,
        current.sounds.sound_path.clone(),
        disk.sounds.sound_path.clone(),
    );
    merged.sounds.volume = pick(
        current.sounds.volume != snapshot.sounds.volume,
        current.sounds.volume,
        disk.sounds.volume,
    );

    // [notifications]
    merged.notifications.enabled = pick(
        current.notifications.enabled != snapshot.notifications.enabled,
        current.notifications.enabled,
        disk.notifications.enabled,
    );
    merged.notifications.timeout_ms = pick(
        current.notifications.timeout_ms != snapshot.notifications.timeout_ms,
        current.notifications.timeout_ms,
        disk.notifications.timeout_ms,
    );

    // [backend]
    merged.backend.mode = pick(
        current.backend.mode != snapshot.backend.mode,
        current.backend.mode,
        disk.backend.mode,
    );
    merged.backend.capture_mode = pick(
        current.backend.capture_mode != snapshot.backend.capture_mode,
        current.backend.capture_mode,
        disk.backend.capture_mode,
    );
    merged.backend.enable_evdev = pick(
        current.backend.enable_evdev != snapshot.backend.enable_evdev,
        current.backend.enable_evdev,
        disk.backend.enable_evdev,
    );
    merged.backend.enable_x11 = pick(
        current.backend.enable_x11 != snapshot.backend.enable_x11,
        current.backend.enable_x11,
        disk.backend.enable_x11,
    );
    merged.backend.enable_wayland = pick(
        current.backend.enable_wayland != snapshot.backend.enable_wayland,
        current.backend.enable_wayland,
        disk.backend.enable_wayland,
    );
    merged.backend.wayland_method = pick(
        current.backend.wayland_method != snapshot.backend.wayland_method,
        current.backend.wayland_method.clone(),
        disk.backend.wayland_method.clone(),
    );
    merged.backend.kde_dbus_service = pick(
        current.backend.kde_dbus_service != snapshot.backend.kde_dbus_service,
        current.backend.kde_dbus_service.clone(),
        disk.backend.kde_dbus_service.clone(),
    );
    merged.backend.monitored_devices = pick(
        current.backend.monitored_devices != snapshot.backend.monitored_devices,
        current.backend.monitored_devices.clone(),
        disk.backend.monitored_devices.clone(),
    );
    merged.backend.excluded_window_classes = pick(
        current.backend.excluded_window_classes != snapshot.backend.excluded_window_classes,
        current.backend.excluded_window_classes.clone(),
        disk.backend.excluded_window_classes.clone(),
    );
    merged.backend.socket_path = pick(
        current.backend.socket_path != snapshot.backend.socket_path,
        current.backend.socket_path.clone(),
        disk.backend.socket_path.clone(),
    );

    // app_profiles — список редактируется как единое целое.
    merged.app_profiles = pick(
        current.app_profiles != snapshot.app_profiles,
        current.app_profiles.clone(),
        disk.app_profiles.clone(),
    );

    merged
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
        // наоборот (K4: default false → true).
        assert!(loaded.sounds.enabled);
        assert!(loaded.notifications.enabled);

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
    fn about_circle_toggles_round_trip_through_config_file() {
        // K9+K10+K15: круги «Автокоррект», «Выделение» и «Double Shift»
        // пишут конфиг тем же путём, что tray-тумблеры — правка модели,
        // сохранение в файл, перечитывание (модельный слой, без egui).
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

    #[test]
    fn about_autocorrect_circle_reads_effective_flag_not_general() {
        // Круг должен показывать то, что делает демон: при engine-оверрайде
        // Some(false) эффективный флаг выключен, хотя
        // general.enable_typo_fix == true (иначе круг зелёный, а
        // автокоррект не работает).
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
    /// в неотслеживаемых (`[debug]` и т.п.).
    #[test]
    fn merge_saved_config_transfers_gui_fields_and_keeps_disk_edits() {
        let snapshot = AppConfig::default();

        let mut current = snapshot.clone();
        current.gui.language = UiLanguage::Russian;
        current.general.auto_switch = false;
        current.exceptions.apps = vec!["code".to_string()];

        let mut disk = snapshot.clone();
        disk.backend.mode = BackendMode::X11;
        disk.hotkeys.toggle_auto = "F1".to_string();
        disk.debug.level = "trace".to_string();

        let merged = merge_saved_config(&snapshot, &current, &disk);

        // GUI-поля перенесены на диск.
        assert_eq!(merged.gui.language, UiLanguage::Russian);
        assert!(!merged.general.auto_switch);
        assert_eq!(merged.exceptions.apps, vec!["code".to_string()]);
        // Демонские/ручные правки диска сохранены.
        assert_eq!(merged.backend.mode, BackendMode::X11);
        assert_eq!(merged.hotkeys.toggle_auto, "F1");
        // Неотслеживаемая секция GUI не трогает — значение с диска.
        assert_eq!(merged.debug.level, "trace");
    }

    /// Пока GUI сам не менял поле (current == snapshot), дисковое значение
    /// выигрывает: зеркало auto_switch могло ещё не успеть синхронизироваться
    /// из DaemonStatus — чужое значение не возвращается назад.
    #[test]
    fn merge_saved_config_takes_disk_value_when_gui_did_not_change_field() {
        let snapshot = AppConfig::default();

        let current = snapshot.clone(); // GUI это поле не менял
        let mut disk = snapshot.clone();
        disk.general.auto_switch = false; // демон выключил флаг хоткеем

        let merged = merge_saved_config(&snapshot, &current, &disk);
        assert!(!merged.general.auto_switch);
    }

    /// Engine-оверрайды и подсекции переносятся поле за полем: сброс
    /// оверрайда тумблером доезжает до файла, а не изменённые GUI поля
    /// engine (тайминги) остаются дисковыми.
    #[test]
    fn merge_saved_config_transfers_engine_override_field_by_field() {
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

        let merged = merge_saved_config(&snapshot, &current, &disk);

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
