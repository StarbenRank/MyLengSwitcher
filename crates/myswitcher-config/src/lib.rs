use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use myswitcher_core::lexicon::LexiconSettings;
use myswitcher_core::{EngineConfig, ExceptionSet, LearningStore, TinyModelConfig};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub dictionaries: DictionaryConfig,
    pub engine: EngineSection,
    pub hotkeys: HotkeyConfig,
    pub backend: BackendConfig,
    pub exceptions: ExceptionsConfig,
    pub learning: LearningConfig,
    pub privacy: PrivacyConfig,
    pub tiny_nn: TinyModelConfig,
    pub debug: DebugConfig,
    pub sounds: SoundConfig,
    pub notifications: NotificationConfig,
    pub features: FeaturesConfig,
    pub gui: GuiConfig,
    /// Профили приложений (T4.2): переопределение таймингов replace-пути
    /// для отдельных окон. Пустой список (дефолт) — только глобальный
    /// `[engine.timings]`.
    pub app_profiles: Vec<AppProfile>,
}

impl AppConfig {
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }

        let content = fs::read_to_string(path)
            .with_context(|| format!("failed to read config from {}", path.display()))?;
        // битый TOML (обрыв записи при крахе, синтаксическая ошибка
        // ручной правки) не должен валить старт демона в systemd restart
        // loop: файл карантинится в `<name>.bad`, старт продолжается на
        // дефолтах. Ошибки чтения и validate() — настоящие ошибки и
        // наружу возвращаются как раньше.
        let config = match toml::from_str::<Self>(&content) {
            Ok(config) => config,
            Err(error) => return Ok(quarantine_bad_config(path, &error)),
        };
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let payload = toml::to_string_pretty(self).context("failed to serialize config")?;
        write_atomic(path, &payload)
    }

    /// Запись только собственных (owned) путей поверх ТЕКУЩЕГО диска:
    /// снимок демона не перезаписывает файл целиком — читается актуальный
    /// `path`, из снимка переносятся лишь `owned_paths`, всё остальное
    /// (правки GUI/пользователя после последнего reload) выживает.
    /// Отсутствующий файл — базой служит текущий снимок.
    pub fn save_owned_only(&self, path: &Path, owned_paths: &[&str]) -> Result<()> {
        // Лок на всё окно read-merge-write: второй писатель (GUI merge-save)
        // не может вклиниться между чтением диска и rename.
        let _lock = lock_config_writes(path)?;
        let snapshot_value = toml_value_of(self)?;
        let edits = toml_at_paths(&snapshot_value, owned_paths);
        let mut disk_value = if path.exists() {
            let content = fs::read_to_string(path)
                .with_context(|| format!("failed to read config from {}", path.display()))?;
            content
                .parse::<toml::Value>()
                .with_context(|| format!("failed to parse config {}", path.display()))?
        } else {
            snapshot_value
        };
        merge_toml_edits(&mut disk_value, &edits, &[]);
        let payload =
            toml::to_string_pretty(&disk_value).context("failed to serialize config")?;
        write_atomic(path, &payload)
    }

    /// Единый резолв эффективных флагов фич: то, что демон реально применит
    /// после ReloadConfig. `engine.enable_*: Option<bool>` переопределяет
    /// `general.enable_*`; остальные секции — прямой источник. Единственная
    /// точка правды — и `engine_config()` (движок), и тумблеры GUI
    /// (`FeatureToggle::get`) читают отсюда.
    pub fn effective_flags(&self) -> EffectiveFlags {
        EffectiveFlags {
            auto_switch: self.general.auto_switch,
            typo_fix: self
                .engine
                .enable_typo_fix
                .unwrap_or(self.general.enable_typo_fix),
            case_fix: self
                .engine
                .enable_case_fix
                .unwrap_or(self.general.enable_case_fix),
            yofication: self
                .engine
                .enable_yofication
                .unwrap_or(self.general.enable_yofication),
            allow_manual_in_terminal: self
                .engine
                .allow_manual_in_terminal
                .unwrap_or(self.general.allow_manual_in_terminal),
            sounds: self.sounds.enabled,
            notifications: self.notifications.enabled,
            singleshift: self.features.singleshift,
            noise_gate: self.engine.noise_gate.enabled,
            pair_dictionary: self.engine.pair_dictionary.enabled,
            pair_dictionary_strict: self.engine.pair_dictionary.strict,
        }
    }

    pub fn engine_config(&self) -> EngineConfig {
        let flags = self.effective_flags();
        EngineConfig {
            min_auto_len: self
                .engine
                .min_auto_len
                .unwrap_or(self.general.min_auto_len),
            correction_threshold: self
                .engine
                .correction_threshold
                .unwrap_or(self.general.correction_threshold),
            confidence_margin: self
                .engine
                .confidence_margin
                .unwrap_or(self.general.confidence_margin),
            enable_typo_fix: flags.typo_fix,
            enable_case_fix: flags.case_fix,
            enable_yofication: flags.yofication,
            allow_manual_in_terminal: flags.allow_manual_in_terminal,
            allow_short_pair_conversions: self.engine.allow_short_pair_conversions,
            pair_dictionary: myswitcher_core::PairDictionaryConfig {
                enabled: flags.pair_dictionary,
                strict: flags.pair_dictionary_strict,
            },
            noise_gate: myswitcher_core::NoiseGateConfig {
                enabled: flags.noise_gate,
            },
            learning_enabled: self.learning.enabled,
            auto_requires_dict_output: self.engine.auto_requires_dict_output,
            auto_long_mapped_min_len: self.engine.auto_long_mapped_min_len,
            tiny_nn: self.tiny_nn.clone(),
        }
    }

    /// T4.2: первый профиль `app_profiles`, подходящий окну по подстроке
    /// в window_class/app_name (без регистра; порядок объявления задаёт
    /// приоритет). `None` — профиль не задан, тайминги глобальные.
    pub fn matching_app_profile<'p>(
        &'p self,
        window_class: Option<&str>,
        app_name: Option<&str>,
    ) -> Option<&'p AppProfile> {
        self.app_profiles
            .iter()
            .find(|profile| profile.matches_window(window_class, app_name))
    }

    pub fn exception_set(&self) -> ExceptionSet {
        let mut apps = self.exceptions.apps.clone();
        for item in &self.backend.excluded_window_classes {
            if !apps
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(item))
            {
                apps.push(item.clone());
            }
        }

        ExceptionSet {
            words: self.exceptions.words.clone(),
            apps,
            abbreviations: self.exceptions.abbreviations.clone(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        let wayland_method = self.backend.wayland_method.trim().to_ascii_lowercase();
        let debug_level = self.debug.level.trim().to_ascii_lowercase();

        if let Some(value) = self.engine.min_auto_len {
            anyhow::ensure!(value > 0, "engine.min_auto_len must be > 0");
        }
        if let Some(value) = self.engine.correction_threshold {
            anyhow::ensure!(value > 0.0, "engine.correction_threshold must be > 0");
            anyhow::ensure!(
                value.is_finite(),
                "engine.correction_threshold must be finite"
            );
        }
        if let Some(value) = self.engine.confidence_margin {
            anyhow::ensure!(value >= 0.0, "engine.confidence_margin must be >= 0");
            anyhow::ensure!(value.is_finite(), "engine.confidence_margin must be finite");
        }

        anyhow::ensure!(
            self.general.min_auto_len > 0,
            "general.min_auto_len must be > 0"
        );
        anyhow::ensure!(
            self.general.correction_threshold > 0.0,
            "general.correction_threshold must be > 0"
        );
        anyhow::ensure!(
            self.general.confidence_margin >= 0.0,
            "general.confidence_margin must be >= 0"
        );
        anyhow::ensure!(
            self.general.correction_threshold.is_finite(),
            "general.correction_threshold must be finite"
        );
        anyhow::ensure!(
            self.general.confidence_margin.is_finite(),
            "general.confidence_margin must be finite"
        );
        anyhow::ensure!(
            self.tiny_nn.max_samples > 0,
            "tiny_nn.max_samples must be > 0"
        );
        anyhow::ensure!(
            self.tiny_nn.confidence_weight.is_finite(),
            "tiny_nn.confidence_weight must be finite"
        );
        anyhow::ensure!(
            (0.0..=1.0).contains(&self.tiny_nn.confidence_weight),
            "tiny_nn.confidence_weight must be between 0.0 and 1.0"
        );
        anyhow::ensure!(
            self.tiny_nn.learning_rate.is_finite() && self.tiny_nn.learning_rate > 0.0,
            "tiny_nn.learning_rate must be a positive finite number"
        );
        anyhow::ensure!(
            self.tiny_nn.background_training_interval_ms > 0,
            "tiny_nn.background_training_interval_ms must be > 0"
        );
        anyhow::ensure!(
            self.tiny_nn.min_samples_before_influence <= self.tiny_nn.max_samples,
            "tiny_nn.min_samples_before_influence must not exceed tiny_nn.max_samples"
        );
        anyhow::ensure!(
            matches!(
                debug_level.as_str(),
                "trace" | "debug" | "info" | "warn" | "error" | "off"
            ),
            "debug.level must be one of: trace, debug, info, warn, error, off"
        );
        anyhow::ensure!(
            matches!(
                wayland_method.as_str(),
                "auto"
                    | "kde-dbus"
                    | "kde_dbus"
                    | "gnome"
                    | "gnome-gsettings"
                    | "sway-ipc"
                    | "sway_ipc"
                    | "hyprland-ipc"
                    | "hyprland_ipc"
                    | "evdev"
            ),
            "backend.wayland_method must be one of: auto, kde-dbus, gnome, sway-ipc, hyprland-ipc, evdev"
        );
        anyhow::ensure!(
            self.backend.kde_dbus_service.is_empty()
                || self.backend.kde_dbus_service.starts_with("org.kde."),
            "backend.kde_dbus_service must point to KDE keyboard DBus service"
        );
        anyhow::ensure!(
            self.engine.timings.layout_switch_verify_timeout_ms > 0,
            "engine.timings.layout_switch_verify_timeout_ms must be > 0"
        );
        anyhow::ensure!(
            self.hotkeys.timings.splitshift_window_ms > 0,
            "hotkeys.timings.splitshift_window_ms must be > 0"
        );
        anyhow::ensure!(
            self.hotkeys.timings.splitshift_min_gap_ms > 0,
            "hotkeys.timings.splitshift_min_gap_ms must be > 0"
        );
        anyhow::ensure!(
            self.hotkeys.timings.splitshift_hold_cancel_ms > 0,
            "hotkeys.timings.splitshift_hold_cancel_ms must be > 0"
        );
        anyhow::ensure!(
            self.hotkeys.timings.splitshift_min_gap_ms
                <= self.hotkeys.timings.splitshift_window_ms,
            "hotkeys.timings.splitshift_min_gap_ms must not exceed splitshift_window_ms"
        );
        anyhow::ensure!(
            self.sounds.volume <= 100,
            "sounds.volume must be between 0 and 100"
        );
        anyhow::ensure!(
            self.notifications.timeout_ms > 0,
            "notifications.timeout_ms must be > 0"
        );
        anyhow::ensure!(
            self.notifications.timeout_ms <= i32::MAX as u64,
            "notifications.timeout_ms must fit into DBus expire_timeout (i32)"
        );
        anyhow::ensure!(
            self.privacy.offline_only,
            "privacy.offline_only must stay true for this offline-only application"
        );
        anyhow::ensure!(
            !self.privacy.telemetry_enabled,
            "privacy.telemetry_enabled must be false; telemetry is not supported"
        );
        Ok(())
    }
}

/// Эффективные флаги фич уровня приложения — результат
/// [`AppConfig::effective_flags`]. Имена полей соответствуют тумблерам
/// карточки «Фичи» GUI (`FeatureToggle`) и полям `EngineConfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveFlags {
    pub auto_switch: bool,
    pub typo_fix: bool,
    pub case_fix: bool,
    pub yofication: bool,
    pub allow_manual_in_terminal: bool,
    pub sounds: bool,
    pub notifications: bool,
    pub singleshift: bool,
    pub noise_gate: bool,
    pub pair_dictionary: bool,
    pub pair_dictionary_strict: bool,
}

/// Канонические дефолты полей `[general]` и опциональных оверрайдов
/// `[engine]` (а также подсекций `engine.pair_dictionary`/`engine.noise_gate`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct GeneralEngineDefaults {
    auto_switch: bool,
    min_auto_len: usize,
    correction_threshold: f32,
    confidence_margin: f32,
    enable_typo_fix: bool,
    enable_case_fix: bool,
    enable_yofication: bool,
    allow_manual_in_terminal: bool,
    allow_short_pair_conversions: bool,
    replace_on_enter: bool,
    auto_requires_dict_output: bool,
    auto_long_mapped_min_len: usize,
    pair_dictionary_enabled: bool,
    pair_dictionary_strict: bool,
    noise_gate_enabled: bool,
}

/// Единственный источник дефолтов `[general]`/`[engine]`: из него читают
/// `GeneralConfig::default()`, `EngineSection::default()` и дефолты его
/// подсекций, а `effective_flags()`/`engine_config()` резолвят `None`-оверрайды
/// `[engine]` в `[general]`, чьи дефолты — те же значения (FULL compatibility:
/// значения не менять, ключи не удалять и не переименовывать).
const GENERAL_ENGINE_DEFAULTS: GeneralEngineDefaults = GeneralEngineDefaults {
    auto_switch: true,
    min_auto_len: 3,
    correction_threshold: 1.4,
    confidence_margin: 1.0,
    enable_typo_fix: true,
    enable_case_fix: true,
    enable_yofication: true,
    allow_manual_in_terminal: true,
    allow_short_pair_conversions: true,
    replace_on_enter: true,
    auto_requires_dict_output: true,
    auto_long_mapped_min_len: 8,
    pair_dictionary_enabled: true,
    pair_dictionary_strict: false,
    noise_gate_enabled: true,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub auto_switch: bool,
    pub min_auto_len: usize,
    pub correction_threshold: f32,
    pub confidence_margin: f32,
    pub enable_typo_fix: bool,
    pub enable_case_fix: bool,
    pub enable_yofication: bool,
    pub allow_manual_in_terminal: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineSection {
    pub min_auto_len: Option<usize>,
    pub correction_threshold: Option<f32>,
    pub confidence_margin: Option<f32>,
    pub enable_typo_fix: Option<bool>,
    pub enable_case_fix: Option<bool>,
    pub enable_yofication: Option<bool>,
    pub allow_manual_in_terminal: Option<bool>,
    /// Enter ('\n') поддерживает автозамену: слово и сам Enter стираются,
    /// слово перенабирается, '\n' инжектируется заново (parity с Caramba).
    pub replace_on_enter: bool,
    /// K14: авто-Replace remap-кандидата (LayoutMapped) требует словарного
    /// output: в авто-режиме переложенное слово заменяется только если оно
    /// имеет вес в словаре целевой раскладки или пришло из парного словаря.
    /// Нормализационные правки (регистр, ёфикация) и ручной режим не
    /// ограничиваются.
    pub auto_requires_dict_output: bool,
    /// K14: порог длины (в буквах) для обхода `auto_requires_dict_output`
    /// длинным переложенным словом; `0` выключает послабление.
    pub auto_long_mapped_min_len: usize,
    /// T3: точная двухбуквенная пара парного словаря (`yt` → `не`) обходит
    /// гейт `min_auto_len` в авто-режиме; `false` — прежнее поведение.
    pub allow_short_pair_conversions: bool,
    /// Парный словарь ru↔en (T2.1).
    pub pair_dictionary: PairDictionarySection,
    /// Regex-гейт шума Caramba (T2.2).
    pub noise_gate: NoiseGateSection,
    /// Задержки инъекции и verify-параметры смены раскладки.
    pub timings: EngineTimings,
}

impl Default for EngineSection {
    fn default() -> Self {
        Self {
            min_auto_len: None,
            correction_threshold: None,
            confidence_margin: None,
            enable_typo_fix: None,
            enable_case_fix: None,
            enable_yofication: None,
            allow_manual_in_terminal: None,
            replace_on_enter: GENERAL_ENGINE_DEFAULTS.replace_on_enter,
            auto_requires_dict_output: GENERAL_ENGINE_DEFAULTS.auto_requires_dict_output,
            auto_long_mapped_min_len: GENERAL_ENGINE_DEFAULTS.auto_long_mapped_min_len,
            allow_short_pair_conversions: GENERAL_ENGINE_DEFAULTS.allow_short_pair_conversions,
            pair_dictionary: PairDictionarySection::default(),
            noise_gate: NoiseGateSection::default(),
            timings: EngineTimings::default(),
        }
    }
}

/// `[engine.pair_dictionary]`: точные пары ru↔en из
/// `dictionaries/pairs_ru_en.bin` (T2.1, бинарный словарь Caramba).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PairDictionarySection {
    /// Парный словарь включён: точная пара даёт бонус +4.0 к скору
    /// парного кандидата (или Replace в strict-режиме).
    pub enabled: bool,
    /// Строгий «бинарный» режим Caramba: Replace возможен ТОЛЬКО при точном
    /// попадании пары; пороги скоринга не применяются, слова без пары не
    /// заменяются вовсе. При `enabled = false` не действует.
    pub strict: bool,
}

impl Default for PairDictionarySection {
    fn default() -> Self {
        Self {
            enabled: GENERAL_ENGINE_DEFAULTS.pair_dictionary_enabled,
            strict: GENERAL_ENGINE_DEFAULTS.pair_dictionary_strict,
        }
    }
}

/// `[engine.noise_gate]`: regex-гейт шума Caramba:
/// токен с ≥8 значимыми (кириллическими) байтами, совпавший с одним из
/// паттернов шума (аббревиатура/артикул/цифро-буквенная смесь/QWERTY-мусор),
/// не заменяется.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NoiseGateSection {
    /// Гейт шума включён.
    pub enabled: bool,
}

impl Default for NoiseGateSection {
    fn default() -> Self {
        Self {
            enabled: GENERAL_ENGINE_DEFAULTS.noise_gate_enabled,
        }
    }
}

/// `[engine.timings]`: задержки замены и verify-параметры переключения
/// раскладки (аналог модели Feats Caramba, задачи T1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineTimings {
    /// Пауза между подтверждённой активацией целевой раскладки и стиранием
    /// старого текста (Feats: delay_between_layout_activation_and_backspaces).
    pub layout_activation_to_backspaces_ms: u64,
    /// Пауза между стиранием старого текста и перенабором хвоста
    /// (Feats: delay_between_backspaces_and_retyping).
    pub backspaces_to_retyping_ms: u64,
    /// Пауза после каждого инжектированного символа.
    pub per_char_delay_ms: u64,
    /// Дедлайн verify-поллинга `current_layout` после `switch_to` (мс):
    /// раскладка должна реально смениться до начала перенабора.
    pub layout_switch_verify_timeout_ms: u64,
    /// Число повторных `switch_to`, когда раскладка не подтвердилась в срок.
    pub layout_switch_num_retries: u32,
    /// Пауза между повторными `switch_to` (мс).
    pub layout_switch_retry_delay_ms: u64,
}

impl Default for EngineTimings {
    fn default() -> Self {
        Self {
            layout_activation_to_backspaces_ms: 10,
            backspaces_to_retyping_ms: 5,
            per_char_delay_ms: 5,
            layout_switch_verify_timeout_ms: 80,
            layout_switch_num_retries: 2,
            layout_switch_retry_delay_ms: 50,
        }
    }
}

/// Профиль приложения (T4.2): персональные задержки replace-пути для окон,
/// чей window_class или app_name содержит подстроку `match` (сравнение без
/// регистра). Из подходящих профилей действует первый в порядке объявления;
/// он переопределяет только две задержки — `injection_delay_ms`
/// (`engine.timings.per_char_delay_ms`) и `layout_switch_delay_ms`
/// (`engine.timings.layout_activation_to_backspaces_ms`), остальные
/// тайминги остаются глобальными. Дефолт — пустой список.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppProfile {
    /// Подстрока для поиска в window_class/app_name (сравнивается в
    /// lowercase). Пустая строка не матчится ни с одним окном.
    #[serde(rename = "match")]
    pub r#match: String,
    /// Пауза (мс) после каждого инжектированного символа.
    pub injection_delay_ms: u64,
    /// Пауза (мс) между подтверждением смены раскладки и началом стирания.
    pub layout_switch_delay_ms: u64,
}

impl AppProfile {
    /// Матчится ли профиль с окном: `match` — подстрока window_class или
    /// app_name, оба сравниваются в lowercase. Отсутствующие поля окна
    /// совпадение не дают.
    pub fn matches_window(&self, window_class: Option<&str>, app_name: Option<&str>) -> bool {
        let needle = self.r#match.trim().to_lowercase();
        if needle.is_empty() {
            return false;
        }
        window_class.is_some_and(|haystack| haystack.to_lowercase().contains(&needle))
            || app_name.is_some_and(|haystack| haystack.to_lowercase().contains(&needle))
    }
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            auto_switch: GENERAL_ENGINE_DEFAULTS.auto_switch,
            min_auto_len: GENERAL_ENGINE_DEFAULTS.min_auto_len,
            correction_threshold: GENERAL_ENGINE_DEFAULTS.correction_threshold,
            confidence_margin: GENERAL_ENGINE_DEFAULTS.confidence_margin,
            enable_typo_fix: GENERAL_ENGINE_DEFAULTS.enable_typo_fix,
            enable_case_fix: GENERAL_ENGINE_DEFAULTS.enable_case_fix,
            enable_yofication: GENERAL_ENGINE_DEFAULTS.enable_yofication,
            allow_manual_in_terminal: GENERAL_ENGINE_DEFAULTS.allow_manual_in_terminal,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    pub toggle_auto: String,
    pub convert_last_word: String,
    pub convert_selection: String,
    pub switch_layout: String,
    /// Тайминги жеста DoubleShift (T1.5).
    pub timings: HotkeyTimings,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            toggle_auto: "Ctrl+Shift+Space".to_string(),
            convert_last_word: "DoubleShift".to_string(),
            convert_selection: "Ctrl+Pause".to_string(),
            switch_layout: "Alt+Shift".to_string(),
            timings: HotkeyTimings::default(),
        }
    }
}

/// `[hotkeys.timings]`: тайминги стейт-машины двойного Shift (задача T1.5,
/// автомат с таймингами 30/300/750 мс: дребезг-пауза 30 мс, окно 300 мс,
/// удержание 750 мс).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyTimings {
    /// Окно (мс) для нажатия второго тапа после отпускания первого: пауза
    /// больше окна начинает новую последовательность.
    pub splitshift_window_ms: u64,
    /// Минимальная пауза (мс) между отпусканием первого тапа и нажатием
    /// второго: защита от дребезга контактов и слишком быстрого набора.
    pub splitshift_min_gap_ms: u64,
    /// Удержание Shift дольше этого срока (мс) — не тап, а модификатор:
    /// последовательность отменяется.
    pub splitshift_hold_cancel_ms: u64,
}

impl Default for HotkeyTimings {
    fn default() -> Self {
        Self {
            splitshift_window_ms: 300,
            splitshift_min_gap_ms: 30,
            splitshift_hold_cancel_ms: 750,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BackendConfig {
    #[serde(default = "default_backend_mode")]
    pub mode: BackendMode,
    /// Захват клавиатуры: passive (наблюдение без EVIOCGRAB) или grab
    /// (изъятие устройств). По умолчанию passive — отказ демона не может
    /// остановить ввод (см. [`CaptureMode`]).
    #[serde(default)]
    pub capture_mode: CaptureMode,
    pub enable_evdev: bool,
    pub enable_x11: bool,
    pub enable_wayland: bool,
    /// Wayland method preference: auto, kde-dbus, gnome, gnome-gsettings,
    /// sway-ipc, hyprland-ipc, evdev (в `validate` также варианты с '_').
    #[serde(default = "default_wayland_method")]
    pub wayland_method: String,
    #[serde(default = "default_kde_dbus_service")]
    pub kde_dbus_service: String,
    pub monitored_devices: Vec<String>,
    pub excluded_window_classes: Vec<String>,
    pub socket_path: Option<PathBuf>,
}

fn default_backend_mode() -> BackendMode {
    BackendMode::Evdev
}

fn default_wayland_method() -> String {
    "auto".to_string()
}

fn default_kde_dbus_service() -> String {
    "org.kde.keyboard".to_string()
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            mode: BackendMode::Evdev,
            capture_mode: CaptureMode::default(),
            enable_evdev: true,
            enable_x11: true,
            enable_wayland: true,
            wayland_method: "auto".to_string(),
            kde_dbus_service: default_kde_dbus_service(),
            monitored_devices: Vec::new(),
            excluded_window_classes: vec![
                "steam_app".to_string(),
                "gamescope".to_string(),
                "virt-manager".to_string(),
            ],
            socket_path: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendMode {
    StdinDemo,
    Evdev,
    X11,
    X11Capture,
    Wayland,
}

/// Способ захвата клавиатуры evdev-бэкендом.
///
/// - `passive` (по умолчанию) — клавиатуры читаются без `EVIOCGRAB`: события
///   свободно доходят до системы, демон только наблюдает ввод и инжектирует
///   исправления через uinput. Отказ/зависание демона не может убить ввод —
///   модель пассивного хука Caramba (LL hook не глотает клавиши).
/// - `grab` — изъятие устройств (EVIOCGRAB) с переигрыванием через uinput:
///   демон может поглощать клавиши (нужно для перехвата системных хоткеев),
///   но зависание цикла останавливает ввод всей системы.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    #[default]
    Passive,
    Grab,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DictionaryConfig {
    /// When `false` only the built-in fallback lexicon is used and no
    /// dictionary directory is searched.
    pub enable_external_dicts: bool,
    /// Cap on words kept from each dictionary file (highest weights win);
    /// `0` means unlimited.
    pub max_dict_words: usize,
    /// Extra dictionary directory searched before the built-in chain
    /// (`MYSWITCHER_DICT_DIR`, cwd/executable ancestors, `/usr/share`).
    /// Empty string disables the override. Relative paths resolve against
    /// the data dir (`AppPaths::data_dir`).
    pub dict_path: String,
}

impl DictionaryConfig {
    /// Settings for `myswitcher_core::lexicon::configure`.
    pub fn lexicon_settings(&self, data_dir: &Path) -> LexiconSettings {
        LexiconSettings {
            external_enabled: self.enable_external_dicts,
            max_dict_words: Some(self.max_dict_words).filter(|limit| *limit > 0),
            configured_path: self.resolved_dict_path(data_dir),
        }
    }

    /// Resolved `dict_path`: empty string disables the override; relative
    /// paths anchor to `data_dir` (portable-mode aware).
    pub fn resolved_dict_path(&self, data_dir: &Path) -> Option<PathBuf> {
        let trimmed = self.dict_path.trim();
        if trimmed.is_empty() {
            return None;
        }
        let path = PathBuf::from(trimmed);
        if path.is_absolute() {
            Some(path)
        } else {
            Some(data_dir.join(path))
        }
    }
}

impl Default for DictionaryConfig {
    fn default() -> Self {
        Self {
            enable_external_dicts: true,
            max_dict_words: 0,
            dict_path: "dictionaries".to_string(),
        }
    }
}

/// `[exceptions]`: слова/приложения/аббревиатуры, исключённые из
/// авто-замены.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ExceptionsConfig {
    pub words: Vec<String>,
    /// Приложения-исключения: точное сравнение без регистра с
    /// идентификатором приложения активного окна — app_id на Wayland,
    /// WM_CLASS на X11 (например `"org.kde.konsole"`).
    /// Активное окно трекается и на Wayland — KWin
    /// (KDE) через `org_kde_plasma_window_management`, wlroots-композиторы
    /// через `zwlr_foreign_toplevel_manager_v1`, — поэтому матчинг
    /// работает и там, а не только на X11.
    pub apps: Vec<String>,
    pub abbreviations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LearningConfig {
    pub enabled: bool,
    pub max_entries: usize,
    pub observe_manual_corrections: bool,
}

impl Default for LearningConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_entries: 2048,
            observe_manual_corrections: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyConfig {
    pub offline_only: bool,
    pub telemetry_enabled: bool,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            offline_only: true,
            telemetry_enabled: false,
        }
    }
}

/// `[debug]`: logging behaviour of the daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DebugConfig {
    /// Default daemon log level: trace, debug, info, warn, error or off.
    /// `RUST_LOG` (when set in the environment) takes precedence.
    pub level: String,
    /// When `true` the daemon writes logs to `<state_dir>/logs/myswitcherd.log`.
    pub log_to_file: bool,
}

impl Default for DebugConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            // По умолчанию включено: без файла логов живые отказы демона
            // (инжекция/DBus/grab) недиагностируемы (сеанс 2026-11-06).
            log_to_file: true,
        }
    }
}

/// `[sounds]`: звук автозамены (T2.6). Демон выбирает плеер один раз по PATH
/// (paplay, pw-play, aplay, canberra-gtk-play) и запускает его detached;
/// ошибки воспроизведения пишутся тихо в `last_error`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundConfig {
    /// Звук сопровождает автозамену.
    pub enabled: bool,
    /// Собственный RIFF/WAVE-файл (PCM); `None` — поставляемый
    /// `assets/sounds/switch.wav`. Пустая строка (как и `dict_path`)
    /// отключает кастом; относительные пути якорятся к data dir.
    pub sound_path: Option<PathBuf>,
    /// Громкость 0-100.
    pub volume: u8,
}

impl Default for SoundConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            sound_path: None,
            volume: 70,
        }
    }
}

/// `[notifications]`: popup-уведомление о конвертации (T3.1, аналог
/// SwitchingNotification Caramba). Демон отправляет `org.freedesktop.Notifications.Notify`
/// в сессионную шину; ошибки DBus пропускаются тихо.
/// K4: попап сопровождает ТОЛЬКО ручные конвертации (DecisionReason::
/// ManualRequest) и по умолчанию выключен.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    /// Уведомление сопровождает ручную конвертацию (K4: авто-замены — без
    /// уведомлений; дефолт выключен).
    pub enabled: bool,
    /// Время показа (мс) — уходит в `expire_timeout` Notify; 0 у части
    /// демонов уведомлений означает «не скрывать никогда», поэтому
    /// запрещён валидацией.
    pub timeout_ms: u64,
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self {
            // K4: по умолчанию выключены — авто-замены не всплывают, попап
            // включают осознанно (GUI/tray/конфиг) для ручных конвертаций.
            enabled: false,
            // Паритет Caramba: авто-скрытие popup через 4 с (SetTimer(hwnd,1,4000)).
            timeout_ms: 4000,
        }
    }
}

/// `[features]`: флаги фич уровня приложения (тумблеры T3.2). Флаги здесь
/// не пересекаются с `[general]`/`[engine]`: это самостоятельные фичи,
/// у которых нет «общего» поля в другой секции.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeaturesConfig {
    /// Singleshift: одиночный тап Shift (нажатие+отпускание без других
    /// клавиш в окне N мс) переключает раскладку последнего слова. Default
    /// off — семантика оригинала в Caramba не восстановлена.
    pub singleshift: bool,
    /// Окно (мс), в течение которого после завершённого одиночного тапа
    /// ждём второй тап (конфликт с DoubleShift решается в его пользу — см.
    /// `SingleShiftDetector`): второй тап в окне отменяет одиночный, окно
    /// без второго тапа и других клавиш — конвертация последнего слова.
    pub singleshift_window_ms: u64,
    /// Переключение на EN при смене активного окна (T4.1, паритет Caramba
    /// `Feats.switch_to_en_on_focus`): при событии смены фокуса активная
    /// раскладка принудительно устанавливается в EnUs. Default off.
    /// Доступно только на X11: там событие смены окна подключено к демону
    /// (`_NET_ACTIVE_WINDOW`). На Wayland активное окно
    /// отслеживается (KWin — `org_kde_plasma_window_management`, wlroots —
    /// `zwlr_foreign_toplevel_manager_v1`), и по нему работают guard'ы
    /// полей и `exceptions.apps`; но событие смены окна в сброс слова и в
    /// этот флаг пока не проброшено — это не сделано.
    pub switch_to_en_on_focus: bool,
    /// DoubleShift над выделением (K10, паритет Caramba): при включённом
    /// флаге завершённый жест двойного Shift сначала читает primary
    /// selection (до 500 мс, БЕЗ мьютекса DaemonApp); непустое выделение
    /// уходит в ConvertSelection-путь, пустое/недоступное — в обычную
    /// конвертацию последнего слова. Выключенный флаг возвращает жесту
    /// классическое поведение: всегда последнее слово, чтения selection
    /// не происходит вовсе. Default on.
    pub doubleshift_selection: bool,
    /// Главный выключатель жеста DoubleShift (K15, `hotkeys.
    /// convert_last_word = "DoubleShift"`). При `false` демон вообще не
    /// трекает тапы Shift: стейт-машина DoubleShift не кормится, одиночный
    /// тап (`features.singleshift`) не запускается — Shift остаётся
    /// обычным модификатором (комбо вида Alt+Shift обслуживает система).
    /// Default on.
    pub double_shift_enabled: bool,
    /// Wave A3: DoubleShift по выделению использует чистое перекладывание
    /// строго по таблице клавиш (сохранение пробелов/переносов/регистра,
    /// без словарных гейтов движка). `false` — откат к прежнему
    /// ConvertSelection-пути через движок. IPC `ConvertSelection` остаётся
    /// на движке независимо от флага. Default on.
    pub selection_pure_relayout: bool,
    /// T5: mid-word ревизии токена в grab-режиме (переворот уже набранного
    /// префикса в противоположную раскладку). Default off; passive-режим
    /// не затрагивается. Включается только явным конфигом.
    pub midword_enabled: bool,
    /// T5: теневой mid-word режим — только вычисление, guard'ы и лог
    /// метаданных, без инъекций и без смены раскладки. Если true вместе с
    /// `midword_enabled`, побеждает shadow. Default off.
    pub midword_shadow: bool,
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            singleshift: false,
            singleshift_window_ms: 350,
            switch_to_en_on_focus: false,
            doubleshift_selection: true,
            double_shift_enabled: true,
            selection_pure_relayout: true,
            midword_enabled: false,
            midword_shadow: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguage {
    #[default]
    English,
    Russian,
}

/// Тема GUI (T3.4): `system` следует системной настройке (gsettings/env),
/// `dark`/`light` фиксируют выбор вручную.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum GuiTheme {
    #[default]
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GuiConfig {
    pub language: UiLanguage,
    pub theme: GuiTheme,
}

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub portable_mode: bool,
    pub portable_root: Option<PathBuf>,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub log_dir: PathBuf,
    pub socket_path: PathBuf,
    pub config_path: PathBuf,
    pub learning_path: PathBuf,
    pub stats_path: PathBuf,
    pub ml_model_path: PathBuf,
    pub ml_feedback_path: PathBuf,
    pub crash_state_path: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Result<Self> {
        if let Some(root) = portable_root_from_env() {
            return Self::resolve_portable(root);
        }

        let dirs = ProjectDirs::from("io", "myswitcher", "MySwitcher")
            .context("failed to resolve XDG directories")?;

        let config_dir = dirs.config_dir().to_path_buf();
        let data_dir = dirs.data_local_dir().to_path_buf();
        let state_dir = dirs
            .state_dir()
            .unwrap_or_else(|| dirs.cache_dir())
            .to_path_buf();
        let log_dir = state_dir.join("logs");

        Ok(Self {
            portable_mode: false,
            portable_root: None,
            socket_path: state_dir.join("myswitcherd.sock"),
            config_path: config_dir.join("config.toml"),
            learning_path: data_dir.join("learning.json"),
            stats_path: state_dir.join("stats.json"),
            ml_model_path: data_dir.join("tiny_model.json"),
            ml_feedback_path: data_dir.join("ml_feedback.json"),
            crash_state_path: state_dir.join("crash_state.json"),
            config_dir,
            data_dir,
            state_dir,
            log_dir,
        })
    }

    fn resolve_portable(root: PathBuf) -> Result<Self> {
        let portable_dir = root.join(".myswitcher-portable");
        let config_dir = portable_dir.join("config");
        let data_dir = portable_dir.join("data");
        let state_dir = portable_dir.join("state");
        let log_dir = state_dir.join("logs");

        Ok(Self {
            portable_mode: true,
            portable_root: Some(root),
            socket_path: state_dir.join("myswitcherd.sock"),
            config_path: config_dir.join("config.toml"),
            learning_path: data_dir.join("learning.json"),
            stats_path: state_dir.join("stats.json"),
            ml_model_path: data_dir.join("tiny_model.json"),
            ml_feedback_path: data_dir.join("ml_feedback.json"),
            crash_state_path: state_dir.join("crash_state.json"),
            config_dir,
            data_dir,
            state_dir,
            log_dir,
        })
    }

    pub fn ensure(&self) -> Result<()> {
        for path in [
            &self.config_dir,
            &self.data_dir,
            &self.state_dir,
            &self.log_dir,
        ] {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(path)
                .with_context(|| format!("failed to create {}", path.display()))?;
            // SEC-APPPATHS-DIRS: tighten pre-existing directories created with
            // a wider umask (e.g. 0755) as well.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("failed to chmod {}", path.display()))?;
            }
        }
        Ok(())
    }
}

/// переименование файла в `<file name>.bad` в том же каталоге
/// (rename заменяет старый `.bad`). Возвращает путь `.bad` и результат
/// переименования — вызывающий решает, что делать с ошибкой.
fn rename_to_bad(path: &Path) -> (PathBuf, std::io::Result<()>) {
    let mut bad_os = path.as_os_str().to_owned();
    bad_os.push(".bad");
    let bad_path = PathBuf::from(bad_os);
    let result = fs::rename(path, &bad_path);
    (bad_path, result)
}

/// карантин непарсируемого конфига — дефолтный конфиг вместо
/// ошибки; предупреждение в stderr (tracing в этом крейте нет). Сбой
/// переименования не меняет решение: демон обязан стартовать, а не
/// крутиться в restart loop.
fn quarantine_bad_config(path: &Path, parse_error: &toml::de::Error) -> AppConfig {
    let (bad_path, rename_result) = rename_to_bad(path);
    match rename_result {
        Ok(()) => {
            eprintln!(
                "warning: config {} failed to parse ({parse_error}); renamed to {} and continuing with defaults",
                path.display(),
                bad_path.display()
            );
        }
        Err(error) => {
            eprintln!(
                "warning: config {} failed to parse ({parse_error}); could not quarantine it to {} ({error}); continuing with defaults",
                path.display(),
                bad_path.display()
            );
        }
    }
    AppConfig::default()
}

pub fn load_json_or_default<T>(path: &Path) -> Result<T>
where
    T: DeserializeOwned + Default,
{
    if !path.exists() {
        return Ok(T::default());
    }

    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read json {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("failed to parse json {}", path.display()))
}

/// X6: загрузка JSON-sidecar'а с карантином битого файла. Ошибка ПАРСИНГА
/// переименовывает файл в `<file name>.bad` (старый `.bad` заменяется;
/// данные остаются под рукой для разбора) и возвращает дефолт — битый
/// sidecar (learning/stats/модель/...) не должен держать демона в systemd
/// restart loop. Отсутствующий файл — тоже дефолт; ошибка ЧТЕНИЯ —
/// настоящая ошибка, как в строгой [`load_json_or_default`].
pub fn load_json_or_quarantined<T>(path: &Path) -> Result<T>
where
    T: DeserializeOwned + Default,
{
    if !path.exists() {
        return Ok(T::default());
    }

    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read json {}", path.display()))?;
    match serde_json::from_str::<T>(&raw) {
        Ok(value) => Ok(value),
        Err(error) => {
            let (bad_path, rename_result) = rename_to_bad(path);
            match rename_result {
                Ok(()) => {
                    eprintln!(
                        "warning: json {} failed to parse ({error}); renamed to {} and continuing with defaults",
                        path.display(),
                        bad_path.display()
                    );
                }
                Err(rename_error) => {
                    eprintln!(
                        "warning: json {} failed to parse ({error}); could not quarantine it to {} ({rename_error}); continuing with defaults",
                        path.display(),
                        bad_path.display()
                    );
                }
            }
            Ok(T::default())
        }
    }
}

/// Пути конфига (dot-нотация), которыми владеет ДЕМОН: единственное поле,
/// меняемое демоном в рантайме (`SetAutoSwitch`/хоткей/crash-restore).
/// GUI при merge-save эти пути не трогает; демон при flush пишет только их.
pub const DAEMON_OWNED_CONFIG_PATHS: &[&str] = &["general.auto_switch"];

fn toml_value_of(config: &AppConfig) -> Result<toml::Value> {
    let text = toml::to_string_pretty(config).context("failed to serialize config")?;
    text.parse::<toml::Value>()
        .context("failed to re-parse serialized config")
}

fn is_owned_path_child(path: &str, owned_paths: &[&str]) -> bool {
    owned_paths.contains(&path)
}

/// Рекурсивное наложение `edits` на `disk` на уровне TOML-дерева:
/// таблицы сливаются по ключам, скаляры/массивы заменяются целиком.
/// Пути из `owned_paths` (dot-нотация, напр. `general.auto_switch`) из
/// `edits` НЕ берутся — ими владеет другой писатель, дисковое значение
/// побеждает. Data-driven: никаких списков полей, только дерево и пути.
pub fn merge_toml_edits(
    disk: &mut toml::Value,
    edits: &toml::Value,
    owned_paths: &[&str],
) {
    merge_toml_into(disk, edits, String::new(), owned_paths);
}

fn merge_toml_into(
    disk: &mut toml::Value,
    edits: &toml::Value,
    path: String,
    owned_paths: &[&str],
) {
    match (disk, edits) {
        (toml::Value::Table(disk_table), toml::Value::Table(edits_table)) => {
            for (key, edit_value) in edits_table {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if is_owned_path_child(&child_path, owned_paths) {
                    continue;
                }
                match disk_table.get_mut(key) {
                    Some(disk_value) => {
                        merge_toml_into(disk_value, edit_value, child_path, owned_paths)
                    }
                    None => {
                        // Поддерево вставляется ПРОФИЛЬТРОВАННЫМ: owned-пути,
                        // лежащие глубже отсутствующего ключа, из edits
                        // тоже не берутся.
                        let mut fresh = toml::Value::Table(toml::map::Map::new());
                        merge_toml_into(&mut fresh, edit_value, child_path, owned_paths);
                        let entirely_owned = matches!(&fresh, toml::Value::Table(t) if t.is_empty())
                            && !matches!(edit_value, toml::Value::Table(t) if t.is_empty());
                        if !entirely_owned {
                            disk_table.insert(key.clone(), fresh);
                        }
                    }
                }
            }
        }
        (disk_slot, edit_value) => {
            *disk_slot = edit_value.clone();
        }
    }
}

/// Дерево только из перечисленных путей (dot-нотация) исходного значения:
/// отсутствующие пути пропускаются. Компонование писателя, которому
/// принадлежат лишь эти пути (демон: `DAEMON_OWNED_CONFIG_PATHS`).
pub fn toml_at_paths(source: &toml::Value, paths: &[&str]) -> toml::Value {
    let mut extracted = toml::Value::Table(toml::map::Map::new());
    for path in paths {
        if let Some(value) = toml_value_at_path(source, path) {
            insert_at_path(&mut extracted, path, value.clone());
        }
    }
    extracted
}

fn toml_value_at_path<'a>(source: &'a toml::Value, path: &str) -> Option<&'a toml::Value> {
    path.split('.').try_fold(source, |current, key| {
        current.as_table().and_then(|table| table.get(key))
    })
}

fn insert_at_path(target: &mut toml::Value, path: &str, value: toml::Value) {
    let Some((head, rest)) = path.split_once('.') else {
        if let toml::Value::Table(table) = target {
            table.insert(path.to_string(), value);
        }
        return;
    };
    if let toml::Value::Table(table) = target {
        let child = table
            .entry(head.to_string())
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
        insert_at_path(child, rest, value);
    }
}

/// Трёхсторонний data-driven merge для GUI: `current` против `snapshot`
/// (что GUI реально изменил) накладывается на свежий `disk`; неизменённые
/// GUI пути остаются дисковыми, owned-пути — всегда дисковые (владелец —
/// демон). Отсутствие ключа в `current` при наличии в `snapshot` —
/// удаление (Option-оверрайд сброшен тумблером).
pub fn merge_toml_three_way(
    disk: &mut toml::Value,
    snapshot: &toml::Value,
    current: &toml::Value,
    owned_paths: &[&str],
) {
    merge_three_way_into(
        disk,
        Some(snapshot),
        Some(current),
        String::new(),
        owned_paths,
    );
}

fn merge_three_way_into(
    disk: &mut toml::Value,
    snapshot: Option<&toml::Value>,
    current: Option<&toml::Value>,
    path: String,
    owned_paths: &[&str],
) {
    if !path.is_empty() && is_owned_path_child(&path, owned_paths) {
        return;
    }
    if snapshot == current {
        return; // GUI не менял — побеждает диск (включая оба None).
    }
    match (&mut *disk, snapshot, current) {
        (
            toml::Value::Table(disk_table),
            Some(toml::Value::Table(snapshot_table)),
            Some(toml::Value::Table(current_table)),
        ) => {
            // Owned-строки ключей: ссылки на таблицы заняли бы disk_table
            // на всё время цикла, а нам нужны мутации внутри него.
            let keys: std::collections::BTreeSet<String> = disk_table
                .keys()
                .chain(snapshot_table.keys())
                .chain(current_table.keys())
                .cloned()
                .collect();
            for key in keys {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if is_owned_path_child(&child_path, owned_paths) {
                    continue;
                }
                match current_table.get(key.as_str()) {
                    Some(current_value) => {
                        let snapshot_value = snapshot_table.get(key.as_str());
                        match disk_table.get_mut(key.as_str()) {
                            Some(disk_value) => merge_three_way_into(
                                disk_value,
                                snapshot_value,
                                Some(current_value),
                                child_path,
                                owned_paths,
                            ),
                            None => {
                                // Диск ключ не знает: вставляем только новую
                                // GUI-правку; неизменённый с снимка ключ,
                                // удалённый с диска пользователем, не воскресает.
                                // Вставка фильтруется merge-проходом: owned-пути
                                // глубже отсутствующего ключа не переносятся.
                                if snapshot_value != Some(current_value) {
                                    let mut fresh =
                                        toml::Value::Table(toml::map::Map::new());
                                    merge_toml_into(
                                        &mut fresh,
                                        current_value,
                                        child_path,
                                        owned_paths,
                                    );
                                    let entirely_owned = matches!(&fresh, toml::Value::Table(t) if t.is_empty())
                                        && !matches!(current_value, toml::Value::Table(t) if t.is_empty());
                                    if !entirely_owned {
                                        disk_table.insert(key.clone(), fresh);
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        // GUI удалил ключ (был в снимке, нет в current) —
                        // удаление доезжает до диска. Ключ только с диска
                        // (чужая правка) не трогаем.
                        if snapshot_table.contains_key(key.as_str()) {
                            disk_table.remove(key.as_str());
                        }
                    }
                }
            }
        }
        (disk_slot, _, Some(current_value)) => {
            *disk_slot = current_value.clone();
        }
        (_, _, None) => {
            // Удаление на этом уровне обрабатывает родительская таблица;
            // в корне current всегда присутствует.
        }
    }
}

/// AppConfig-обёртка над [`merge_toml_three_way`] (GUI merge-save):
/// снимок/текущий/диск — типизированные конфиги, owned-пути не берутся
/// из `current` никогда.
pub fn merge_config_three_way(
    snapshot: &AppConfig,
    current: &AppConfig,
    disk: &AppConfig,
    owned_paths: &[&str],
) -> Result<AppConfig> {
    let mut disk_value = toml_value_of(disk)?;
    merge_toml_three_way(
        &mut disk_value,
        &toml_value_of(snapshot)?,
        &toml_value_of(current)?,
        owned_paths,
    );
    let merged_text =
        toml::to_string_pretty(&disk_value).context("failed to serialize merged config")?;
    toml::from_str::<AppConfig>(&merged_text).context("failed to parse merged config")
}

/// Ограниченное ожидание лока записи конфига: дальше — ошибка, а не
/// молчаливая перезапись.
const CONFIG_LOCK_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Шаг опроса при ожидании лока (`try_lock` без блокировки).
const CONFIG_LOCK_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// Guard эксклюзивной блокировки записи конфига (sidecar `<path>.lock`).
/// Живёт до конца read-merge-write окна писателя. Реализация — advisory
/// flock на открытом дескрипторе: ядро освобождает лок само, когда
/// процесс-держатель умирает (в том числе по крашу/сигналу), — никаких
/// эвристик «файл старше 30 с = брошен» и никаких снятий чужого лока.
pub struct ConfigWriteLock {
    /// Держит fd открытым: закрытие (Drop) освобождает flock. Файл лока
    /// сознательно НЕ удаляется — удаление создавало гонку, где завершающийся
    /// старый держатель стирал лок нового; оставшийся пустой файл безвреден,
    /// следующий писатель открывает и захватывает его заново.
    _file: std::fs::File,
}

impl Drop for ConfigWriteLock {
    fn drop(&mut self) {
        // Явный unlock до закрытия: закрытие fd и так снимает flock, но
        // явный вызов делает порядок освобождения наблюдаемым и синхронным.
        let _ = self._file.unlock();
    }
}

/// Эксклюзивный лок записи конфига: демон (`save_owned_only`) и GUI
/// (`save_config_merged`) берут его на всё окно read-merge-write, чтобы
/// конкурентная запись не могла вклиниться между чтением диска и rename
/// писателя. Ожидание ограничено [`CONFIG_LOCK_WAIT_TIMEOUT`] — дальше
/// ошибка, а не молчаливая перезапись; живость держателя отслеживает ядро
/// (flock умирает вместе с процессом). Редакторы, не берущие лок, от гонки
/// не защищены.
pub fn lock_config_writes(path: &Path) -> Result<ConfigWriteLock> {
    let mut lock_os = path.as_os_str().to_owned();
    lock_os.push(".lock");
    let lock_path = PathBuf::from(lock_os);
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    // SEC-CONFIG-LOCK-PERMS: sidecar лока не должен быть symlink'ом или
    // не-regular файлом (иначе лок можно подменить/подсунуть чужой inode),
    // а его права обязаны быть 0600 — иначе другой локальный пользователь
    // может открыть файл read-only и держать flock, блокируя запись.
    #[cfg(unix)]
    let pre_open_identity = {
        use std::os::unix::fs::MetadataExt;
        match fs::symlink_metadata(&lock_path) {
            Ok(metadata) => {
                let file_type = metadata.file_type();
                if file_type.is_symlink() || !file_type.is_file() {
                    anyhow::bail!(
                        "refusing config write lock {}: not a regular file",
                        lock_path.display()
                    );
                }
                Some((metadata.dev(), metadata.ino()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect config write lock {}", lock_path.display())
                });
            }
        }
    };

    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        // Linux O_NOFOLLOW (asm-generic 0400000): без зависимости от libc.
        #[cfg(target_os = "linux")]
        options.custom_flags(0o400_000);
    }
    let file = options
        .open(&lock_path)
        .with_context(|| format!("failed to open config write lock {}", lock_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let metadata = file.metadata().with_context(|| {
            format!("failed to inspect config write lock {}", lock_path.display())
        })?;
        if !metadata.file_type().is_file() {
            anyhow::bail!(
                "refusing config write lock {}: not a regular file",
                lock_path.display()
            );
        }
        if pre_open_identity
            .is_some_and(|(dev, ino)| (metadata.dev(), metadata.ino()) != (dev, ino))
        {
            anyhow::bail!(
                "refusing config write lock {}: file changed while opening",
                lock_path.display()
            );
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!("failed to restrict config write lock {}", lock_path.display())
            })?;
    }

    let deadline = std::time::Instant::now() + CONFIG_LOCK_WAIT_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(ConfigWriteLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "timed out waiting for config write lock {} (holder is still alive)",
                        lock_path.display()
                    );
                }
                std::thread::sleep(CONFIG_LOCK_POLL_INTERVAL);
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error)
                    .with_context(|| format!("failed to lock {}", lock_path.display()));
            }
        }
    }
}

/// Атомарная запись файла (паттерн `CrashRecoveryManager::save_state`,
/// myswitcher-daemon/src/crash_recovery.rs:168): payload пишется во
/// временный файл в каталоге цели, fsync, затем rename поверх цели.
/// Читатель видит либо старый, либо полностью новый файл; обрыв процесса
/// не оставляет обрезанного конфига, а максимум — файл-сироту `.*.tmp-*`.
/// rename атомарен только в пределах одной файловой системы, поэтому
/// временный файл обязан лежать в том же каталоге, что и цель.
pub fn write_atomic(path: &Path, payload: &str) -> Result<()> {
    let write_dir = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(write_dir)
        .with_context(|| format!("failed to create {}", write_dir.display()))?;

    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let temp_path = write_dir.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        unix_time_nanos()
    ));

    {
        // M15: temp создаётся с явным mode 0600 (а не umask-дефолтом), а при
        // существующей цели её права переносятся на temp до rename'а:
        // атомарная перезапись не должна ни расширять, ни сужать доступ.
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp_path)
            .with_context(|| format!("failed to create temp file {}", temp_path.display()))?;
        #[cfg(unix)]
        if let Ok(metadata) = fs::metadata(path) {
            file.set_permissions(metadata.permissions())
                .with_context(|| format!("failed to preserve permissions of {}", path.display()))?;
        }
        file.write_all(payload.as_bytes())
            .with_context(|| format!("failed to write temp file {}", temp_path.display()))?;
        file.flush().context("failed to flush temp file")?;
        file.sync_all()
            .context("failed to sync temp file to disk")?;
    }

    fs::rename(&temp_path, path).with_context(|| {
        format!(
            "failed to rename {} -> {}",
            temp_path.display(),
            path.display()
        )
    })?;

    // M15: rename сам по себе не долговечен — fsync каталога фиксирует новое
    // имя на диске, иначе после краха возможен откат к старому файлу.
    #[cfg(unix)]
    {
        let dir_path = if write_dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            write_dir
        };
        let dir = fs::File::open(dir_path)
            .with_context(|| format!("failed to open directory {}", dir_path.display()))?;
        dir.sync_all()
            .with_context(|| format!("failed to sync directory {}", dir_path.display()))?;
    }
    Ok(())
}

fn unix_time_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0)
}

pub fn save_json<T>(path: &Path, value: &T) -> Result<()>
where
    T: Serialize,
{
    let payload = serde_json::to_string_pretty(value).context("failed to serialize json")?;
    write_atomic(path, &payload)
}

pub fn load_learning(path: &Path) -> Result<LearningStore> {
    // X6: непарсируемый learning.json карантинится в learning.json.bad
    // и заменяется пустым хранилищем — битый sidecar не должен держать
    // демон в restart loop. Валидация отдельных записей (валидный JSON,
    // невалидные данные) остаётся на десериализации LearningStore.
    load_json_or_quarantined(path)
}

fn portable_root_from_env() -> Option<PathBuf> {
    std::env::var_os("MYSWITCHER_PORTABLE_ROOT").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::{
        lock_config_writes, merge_config_three_way, merge_toml_edits, merge_toml_three_way,
        toml_at_paths, AppConfig, AppPaths, DictionaryConfig, DAEMON_OWNED_CONFIG_PATHS,
    };
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};

    // --- Атомарный save (temp + fsync + rename) -----------------------------

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-config-{}-{}-{label}",
            std::process::id(),
            super::unix_time_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn assert_no_leftover_files(dir: &Path, expected: &str) {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read_dir")
            .map(|entry| entry.expect("dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![expected.to_string()],
            "directory must contain only {expected} (temp files must be renamed away)"
        );
    }

    #[test]
    fn save_is_atomic_temp_then_rename() {
        // Паттерн CrashRecoveryManager::save_state: цель обновляется rename'ом
        // временного файла — в каталоге не остаётся ничего, кроме цели.
        let dir = temp_dir("atomic-save");
        let path = dir.join("config.toml");
        std::fs::write(&path, "# stale\n").expect("pre-create target");

        let mut config = AppConfig::default();
        config.exceptions.words = vec!["git".to_string()];
        config.save(&path).expect("save config");

        let loaded = AppConfig::load_or_default(&path).expect("reload saved config");
        assert_eq!(loaded.exceptions.words, vec!["git".to_string()]);
        assert_no_leftover_files(&dir, "config.toml");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_creates_missing_parent_dirs_and_leaves_no_temp_files() {
        let dir = temp_dir("atomic-save-nested");
        let path = dir.join("a/b/config.toml");
        AppConfig::default().save(&path).expect("save config");
        assert!(path.exists());
        assert_no_leftover_files(&dir.join("a/b"), "config.toml");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// M15: перезапись не меняет права существующей цели (ни строгие 0600
    /// не расширяет umask-дефолтом temp, ни 0640 не сужает до 0600).
    #[cfg(unix)]
    #[test]
    fn save_preserves_existing_target_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("atomic-save-perms");
        let path = dir.join("config.toml");
        for mode in [0o600, 0o640] {
            std::fs::write(&path, "# stale\n").expect("pre-create target");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .expect("set target mode");

            AppConfig::default().save(&path).expect("save config");

            let actual = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(actual, mode, "atomic replace must keep the target's mode");
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    /// M15: новый файл создаётся приватно (0600), а не с umask-дефолтом.
    #[cfg(unix)]
    #[test]
    fn save_new_file_is_private_not_umask_wide() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("atomic-save-private");
        let path = dir.join("config.toml");

        AppConfig::default().save(&path).expect("save config");

        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o077,
            0,
            "new config must not be group/other accessible (got {mode:o})"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    fn test_app_paths(root: &Path) -> AppPaths {
        let portable_dir = root.join(".myswitcher-portable");
        let config_dir = portable_dir.join("config");
        let data_dir = portable_dir.join("data");
        let state_dir = portable_dir.join("state");
        let log_dir = state_dir.join("logs");
        AppPaths {
            portable_mode: true,
            portable_root: Some(root.to_path_buf()),
            socket_path: state_dir.join("myswitcherd.sock"),
            config_path: config_dir.join("config.toml"),
            learning_path: data_dir.join("learning.json"),
            stats_path: state_dir.join("stats.json"),
            ml_model_path: data_dir.join("tiny_model.json"),
            ml_feedback_path: data_dir.join("ml_feedback.json"),
            crash_state_path: state_dir.join("crash_state.json"),
            config_dir,
            data_dir,
            state_dir,
            log_dir,
        }
    }

    /// SEC-APPPATHS-DIRS: ensure() создаёт state/log/data/config с 0700
    /// (не umask-дефолтом) и сужает уже существующие каталоги до 0700.
    #[cfg(unix)]
    #[test]
    fn app_paths_ensure_creates_and_tightens_private_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("app-paths-0700");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
            .expect("set root mode");
        let paths = test_app_paths(&root);

        // Pre-existing state dir with umask-default 0755 must be tightened.
        std::fs::create_dir_all(&paths.state_dir).expect("pre-create state dir");
        std::fs::set_permissions(&paths.state_dir, std::fs::Permissions::from_mode(0o755))
            .expect("widen state dir");

        paths.ensure().expect("ensure app paths");

        for dir in [
            &paths.config_dir,
            &paths.data_dir,
            &paths.state_dir,
            &paths.log_dir,
        ] {
            let mode = std::fs::metadata(dir)
                .expect("dir metadata")
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o777,
                0o700,
                "{} must be 0700 (got {:o})",
                dir.display(),
                mode & 0o777
            );
        }

        std::fs::remove_dir_all(&root).ok();
    }

    // --- Владельцы путей: data-driven merge двух писателей ------------------

    fn parse_toml(text: &str) -> toml::Value {
        text.parse::<toml::Value>().expect("test TOML must parse")
    }

    /// Сценарий гонки (req): на диске правка пользователя X и
    /// auto_switch=true; снимок демона старше (auto_switch=false).
    /// Merge с owned=[general.auto_switch]: X и auto_switch с диска
    /// выживают, прочие edits применяются.
    #[test]
    fn two_writer_owned_path_stays_on_disk() {
        let mut disk = parse_toml(
            "[general]\nauto_switch = true\nmin_auto_len = 2\n[hotkeys]\ntoggle_auto = \"F9\"\n",
        );
        let edits = parse_toml(
            "[general]\nauto_switch = false\nmin_auto_len = 5\n[hotkeys]\ntoggle_auto = \"F2\"\n",
        );

        merge_toml_edits(&mut disk, &edits, DAEMON_OWNED_CONFIG_PATHS);

        let general = disk.get("general").and_then(toml::Value::as_table).expect("general");
        assert_eq!(
            general.get("auto_switch").and_then(toml::Value::as_bool),
            Some(true),
            "owned path must stay on disk"
        );
        assert_eq!(
            general.get("min_auto_len").and_then(toml::Value::as_integer),
            Some(5),
            "non-owned edits must be applied"
        );
        assert_eq!(
            disk.get("hotkeys")
                .and_then(|t| t.get("toggle_auto"))
                .and_then(toml::Value::as_str),
            Some("F2")
        );
    }

    /// Owned-путь НЕ берётся из edits даже когда на диске нет целой
    /// родительской таблицы: отсутствующий ключ вставляется
    /// отфильтрованным поддеревом, а не целиком.
    #[test]
    fn owned_path_skipped_even_when_parent_table_missing_on_disk() {
        let mut disk = parse_toml("[hotkeys]\ntoggle_auto = \"F9\"\n");
        let edits =
            parse_toml("[general]\nauto_switch = false\nmin_auto_len = 5\n");

        merge_toml_edits(&mut disk, &edits, DAEMON_OWNED_CONFIG_PATHS);

        let general = disk
            .get("general")
            .and_then(toml::Value::as_table)
            .expect("non-owned sibling must still create the table");
        assert!(
            general.get("auto_switch").is_none(),
            "owned path must not be taken from edits at any depth"
        );
        assert_eq!(
            general.get("min_auto_len").and_then(toml::Value::as_integer),
            Some(5)
        );
    }

    /// Та же гарантия для GUI-трёхстороннего merge: диска без [general],
    /// GUI «меняет» auto_switch (owned) и min_auto_len — вставляется только
    /// min_auto_len.
    #[test]
    fn three_way_owned_path_skipped_when_parent_table_missing_on_disk() {
        let snapshot =
            parse_toml("[general]\nauto_switch = true\nmin_auto_len = 3\n");
        let current =
            parse_toml("[general]\nauto_switch = false\nmin_auto_len = 9\n");
        let mut disk = parse_toml("[hotkeys]\ntoggle_auto = \"F9\"\n");

        merge_toml_three_way(&mut disk, &snapshot, &current, DAEMON_OWNED_CONFIG_PATHS);

        let general = disk
            .get("general")
            .and_then(toml::Value::as_table)
            .expect("GUI-changed non-owned key must create the table");
        assert!(
            general.get("auto_switch").is_none(),
            "owned path stays with its owner even on insert"
        );
        assert_eq!(
            general.get("min_auto_len").and_then(toml::Value::as_integer),
            Some(9)
        );
    }

    /// Обратное направление owned: демон компонует edits ТОЛЬКО из своих
    /// путей (toml_at_paths) — намеренная смена auto_switch доезжает до
    /// диска, а чужая правка X на диске выживает (flush_dirty демона).
    #[test]
    fn daemon_owned_only_merge_preserves_disk_edit_and_applies_owned() {
        let mut disk = parse_toml(
            "[general]\nauto_switch = true\n[hotkeys]\ntoggle_auto = \"F9\"\n",
        );
        let daemon_snapshot = parse_toml("[general]\nauto_switch = false\n");
        let edits = toml_at_paths(&daemon_snapshot, DAEMON_OWNED_CONFIG_PATHS);

        merge_toml_edits(&mut disk, &edits, &[]);

        assert_eq!(
            disk.get("general")
                .and_then(|t| t.get("auto_switch"))
                .and_then(toml::Value::as_bool),
            Some(false),
            "daemon-owned value must be applied"
        );
        assert_eq!(
            disk.get("hotkeys")
                .and_then(|t| t.get("toggle_auto"))
                .and_then(toml::Value::as_str),
            Some("F9"),
            "disk edit X must survive the daemon merge"
        );
    }

    /// Симметричный GUI-случай (трёхсторонний merge): изменённое GUI
    /// доезжает, неизменённое берётся с диска, owned (auto_switch) —
    /// всегда дисковый, сброс Option-оверрайда GUI — удаление ключа.
    #[test]
    fn gui_three_way_merge_symmetric_case() {
        let snapshot: AppConfig = {
            let mut config = AppConfig::default();
            config.engine.enable_typo_fix = Some(false);
            config
        };
        let mut current = snapshot.clone();
        current.exceptions.apps = vec!["code".to_string()]; // GUI-поле
        current.general.auto_switch = false; // GUI-зеркало (не владелец)
        current.engine.enable_typo_fix = None; // GUI сбросил оверрайд

        let mut disk = snapshot.clone();
        disk.general.auto_switch = true; // демон выключил/включил сам
        disk.hotkeys.toggle_auto = "F9".to_string(); // ручная правка X
        disk.exceptions.words = vec!["custom".to_string()]; // диск, не GUI

        let merged = merge_config_three_way(
            &snapshot,
            &current,
            &disk,
            DAEMON_OWNED_CONFIG_PATHS,
        )
        .expect("three-way merge must succeed");

        assert_eq!(merged.exceptions.apps, vec!["code".to_string()]);
        assert!(merged.general.auto_switch, "owned path: disk (daemon) wins");
        assert_eq!(merged.hotkeys.toggle_auto, "F9", "disk edit X survives");
        assert_eq!(merged.exceptions.words, vec!["custom".to_string()]);
        assert_eq!(
            merged.engine.enable_typo_fix, None,
            "GUI reset of the override must delete the key"
        );
    }

    /// save_owned_only на реальном файле: чужая правка, внесённая после
    /// загрузки снимка, не теряется при flush демона.
    #[test]
    fn save_owned_only_preserves_disk_edits_made_after_load() {
        let dir = temp_dir("save-owned-only");
        let path = dir.join("config.toml");

        let mut daemon_config = AppConfig::default();

        // Полный валидный конфиг на диске (так пишут и демон, и GUI), в
        // котором после загрузки снимка демоном пользователь/GUI уже
        // оставили правку X: toggle_auto = "F9". Частичный файл на диск
        // не попадает никогда — оба писца пишут полную структуру.
        let mut disk_config = AppConfig::default();
        disk_config.hotkeys.toggle_auto = "F9".to_string();
        disk_config.save(&path).expect("disk config must save");

        daemon_config.general.auto_switch = false;
        daemon_config
            .save_owned_only(&path, DAEMON_OWNED_CONFIG_PATHS)
            .expect("owned-only save must succeed");

        let saved = AppConfig::load_or_default(&path).expect("saved config must load");
        assert!(!saved.general.auto_switch, "daemon-owned change must land");
        assert_eq!(saved.hotkeys.toggle_auto, "F9", "disk edit X must survive");
    }

    /// Лок записи: второй писатель ждёт освобождения sidecar-лока вместо
    /// того чтобы вклиниться в read-merge-write окно первого.
    #[test]
    fn config_write_lock_blocks_second_writer_until_released() {
        let dir = temp_dir("config-write-lock");
        let path = dir.join("config.toml");
        let holder_path = path.clone();
        // Канал синхронизирует старт: второй писатель замеряет ожидание только
        // после того, как держатель реально захватил лок (иначе гонка
        // планировщика делает тест недетерминированным).
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _lock = lock_config_writes(&holder_path).expect("holder takes the lock");
            held_tx
                .send(())
                .expect("holder signals lock acquisition");
            std::thread::sleep(std::time::Duration::from_millis(300));
        });

        held_rx
            .recv()
            .expect("holder must signal lock acquisition");
        let started = std::time::Instant::now();
        let lock = lock_config_writes(&path).expect("second writer eventually takes the lock");
        let waited = started.elapsed();
        assert!(
            waited >= std::time::Duration::from_millis(200),
            "second writer must wait for the holder, waited only {waited:?}"
        );
        drop(lock);
        holder.join().expect("holder thread must finish");
        // flock-семантика: файл лока сознательно переживает писателей
        // (удаление создавало гонку double-steal), освобождение — только
        // снятием advisory-блока. Проверяем именно это: третий писатель
        // захватывает лок сразу после drop() первого.
        let _relock = lock_config_writes(&path)
            .expect("lock must be reacquirable immediately after release");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// SEC-CONFIG-LOCK-PERMS: sidecar лока создаётся приватно (0600), а
    /// ранее созданный широкий (0644) файл сужается до 0600.
    #[cfg(unix)]
    #[test]
    fn config_write_lock_sidecar_is_private_and_tightened() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("config-write-lock-perms");
        let path = dir.join("config.toml");
        let lock_path = dir.join("config.toml.lock");

        // Новый sidecar не должен появляться с umask-дефолтом 0644.
        let lock = lock_config_writes(&path).expect("fresh lock must be acquired");
        let fresh_mode = std::fs::metadata(&lock_path)
            .expect("lock metadata")
            .permissions()
            .mode()
            & 0o777;
        drop(lock);
        assert_eq!(
            fresh_mode, 0o600,
            "config write lock must be created 0600 (got {fresh_mode:o})"
        );

        // Уже существующий широкий sidecar (от старой версии/другого umask)
        // сужается до 0600 при следующем захвате.
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o644))
            .expect("widen lock file");
        let lock = lock_config_writes(&path).expect("existing lock must be reacquirable");
        let tightened = std::fs::metadata(&lock_path)
            .expect("lock metadata")
            .permissions()
            .mode()
            & 0o777;
        drop(lock);
        assert_eq!(
            tightened, 0o600,
            "existing wide config write lock must be tightened to 0600 (got {tightened:o})"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// SEC-CONFIG-LOCK-PERMS: symlink/не-regular в пути sidecar отвергаются
    /// без открытия цели и без следования symlink.
    #[cfg(unix)]
    #[test]
    fn config_write_lock_rejects_symlink_and_non_regular_paths() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("config-write-lock-nofollow");
        let path = dir.join("config.toml");
        let lock_path = dir.join("config.toml.lock");

        let target = dir.join("target.txt");
        std::fs::write(&target, b"unchanged").expect("create symlink target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
            .expect("set target mode");
        std::os::unix::fs::symlink(&target, &lock_path).expect("create symlink lock path");
        assert!(
            lock_config_writes(&path).is_err(),
            "symlink at lock path must be rejected"
        );
        assert!(
            std::fs::symlink_metadata(&lock_path)
                .expect("symlink metadata")
                .file_type()
                .is_symlink(),
            "rejected symlink must not be replaced"
        );
        assert_eq!(
            std::fs::read_to_string(&target).expect("read target"),
            "unchanged",
            "symlink target must not be opened/modified"
        );
        std::fs::remove_file(&lock_path).expect("remove symlink");

        std::fs::create_dir(&lock_path).expect("create directory at lock path");
        assert!(
            lock_config_writes(&path).is_err(),
            "non-regular lock path must be rejected"
        );
        assert!(
            std::fs::symlink_metadata(&lock_path)
                .expect("dir metadata")
                .file_type()
                .is_dir(),
            "rejected directory must remain untouched"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Дочерний процесс для config_write_lock_is_released_when_holder_process_dies:
    /// берёт лок, сигналит маркер-файлом и умирает через process::exit (без
    /// деструкторов, без unlock). В обычном прогона тестов (env нет) — no-op.
    #[test]
    fn config_write_lock_holder_child_process() {
        let Some(holder_path) = std::env::var_os("MSW_CONFIG_LOCK_HOLDER_PATH") else {
            return;
        };
        let held_marker =
            std::env::var_os("MSW_CONFIG_LOCK_HELD_MARKER").expect("marker path must be set");
        let _lock = lock_config_writes(Path::new(&holder_path))
            .expect("holder child must take the lock");
        std::fs::write(std::path::PathBuf::from(held_marker), b"held")
            .expect("holder child must signal lock acquisition");
        // Смерть с захваченным локом: process::exit не запускает деструкторы.
        std::process::exit(0);
    }

    /// flock освобождается смертью держателя ядром — эмуляция настоящего
    /// краша требует настоящего процесса (fd принадлежит процессу, поток
    /// внутри тест-процесса лок бы не освободил). Дочерний процесс берёт лок
    /// и умирает; следующий писатель обязан захватить лок без всяких
    /// stale-эвристик и мгновенно.
    #[test]
    fn config_write_lock_is_released_when_holder_process_dies() {
        if std::env::var_os("MSW_CONFIG_LOCK_HOLDER_PATH").is_some() {
            return; // дочерний прогон выполняет config_write_lock_holder_child_process
        }
        let dir = temp_dir("config-write-lock-crash");
        let path = dir.join("config.toml");
        let held_marker = dir.join("held.marker");

        let exe = std::env::current_exe().expect("current test executable");
        let status = std::process::Command::new(exe)
            .arg("tests::config_write_lock_holder_child_process")
            .arg("--exact")
            .env("MSW_CONFIG_LOCK_HOLDER_PATH", &path)
            .env("MSW_CONFIG_LOCK_HELD_MARKER", &held_marker)
            .status()
            .expect("spawn holder child process");
        assert!(status.success(), "holder child must exit cleanly");
        assert!(
            held_marker.exists(),
            "child must have held the lock before dying"
        );

        let start = std::time::Instant::now();
        let _relock = lock_config_writes(&path)
            .expect("kernel must release flock when the holder process dies");
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "reacquisition after holder death must be immediate, not a stale-timeout wait"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_json_is_atomic_and_round_trips() {
        let dir = temp_dir("atomic-json");
        let path = dir.join("learning.json");

        let mut store = myswitcher_core::LearningStore::default();
        store.observe("превет", "привет", myswitcher_core::Layout::Ru);
        super::save_json(&path, &store).expect("save json");

        let loaded: myswitcher_core::LearningStore =
            super::load_json_or_default(&path).expect("load json");
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].corrected, "привет");
        assert_no_leftover_files(&dir, "learning.json");

        std::fs::remove_dir_all(&dir).ok();
    }

    // --- X6: карантин битых JSON-sidecar'ов ---------------------------------

    #[test]
    fn quarantined_json_missing_file_returns_default() {
        let dir = temp_dir("quarantine-json-missing");
        let path = dir.join("learning.json");

        let loaded: myswitcher_core::LearningStore =
            super::load_json_or_quarantined(&path).expect("missing file must yield default");
        assert!(loaded.entries.is_empty(), "missing file must yield the default store");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn quarantined_json_valid_file_returns_parsed_values() {
        let dir = temp_dir("quarantine-json-valid");
        let path = dir.join("learning.json");

        let mut store = myswitcher_core::LearningStore::default();
        store.observe("превет", "привет", myswitcher_core::Layout::Ru);
        super::save_json(&path, &store).expect("save json");

        let loaded: myswitcher_core::LearningStore =
            super::load_json_or_quarantined(&path).expect("valid file must parse");
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].corrected, "привет");
        assert!(path.exists(), "valid file must stay in place");
        assert!(
            !dir.join("learning.json.bad").exists(),
            "valid file must not be quarantined"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn quarantined_json_unparsable_file_is_renamed_to_bad_and_returns_default() {
        let dir = temp_dir("quarantine-json-broken");
        let path = dir.join("stats.json");
        let broken = "{\"entries\": [";
        std::fs::write(&path, broken).expect("write broken json");
        // Старый карантин заменяется новым, а не блокирует rename.
        std::fs::write(dir.join("stats.json.bad"), "old bad\n").expect("write stale .bad");

        let loaded: myswitcher_core::LearningStore =
            super::load_json_or_quarantined(&path).expect("broken json must not fail loading");
        assert!(loaded.entries.is_empty(), "broken json must yield the default");
        assert!(!path.exists(), "original broken path must be renamed away");
        let quarantined =
            std::fs::read_to_string(dir.join("stats.json.bad")).expect(".bad must exist");
        assert_eq!(quarantined, broken, ".bad must hold the original broken text");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn quarantined_json_read_error_stays_an_error() {
        let dir = temp_dir("quarantine-json-read-error");
        // Каталог вместо файла: чтение падает — это настоящая ошибка,
        // а не повод для карантина и дефолта.
        let path = dir.join("learning.json");
        std::fs::create_dir(&path).expect("create directory in place of the file");

        let result = super::load_json_or_quarantined::<myswitcher_core::LearningStore>(&path);
        assert!(result.is_err(), "read error must stay an error");
        assert!(path.is_dir(), "read error must not rename the path away");
        assert!(
            !dir.join("learning.json.bad").exists(),
            "read error must not create a .bad file"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_learning_quarantines_unparsable_learning_json() {
        let dir = temp_dir("quarantine-learning");
        let path = dir.join("learning.json");
        let broken = "{\"entries\": [";
        std::fs::write(&path, broken).expect("write broken learning.json");

        let store = super::load_learning(&path).expect("broken learning must not fail loading");
        assert!(store.entries.is_empty(), "broken learning.json must yield an empty store");
        assert!(!path.exists(), "original broken path must be renamed away");
        let quarantined =
            std::fs::read_to_string(dir.join("learning.json.bad")).expect(".bad must exist");
        assert_eq!(quarantined, broken, ".bad must hold the original broken text");

        std::fs::remove_dir_all(&dir).ok();
    }

    // --- Единый резолв флагов ------------------------------------------------

    #[test]
    fn general_engine_defaults_and_single_source() {
        // engine.enable_*: Some(..) переопределяет general.enable_*; None —
        // наследует. Остальные секции — прямой источник.
        let mut config = AppConfig::default();
        config.engine.enable_typo_fix = Some(false);
        config.engine.enable_case_fix = Some(false);
        config.engine.enable_yofication = Some(false);
        config.engine.allow_manual_in_terminal = Some(false);
        config.general.auto_switch = false;
        config.features.singleshift = true;

        let flags = config.effective_flags();
        assert!(!flags.typo_fix);
        assert!(!flags.case_fix);
        assert!(!flags.yofication);
        assert!(!flags.allow_manual_in_terminal);
        assert!(!flags.auto_switch);
        assert!(flags.singleshift);
        assert!(flags.noise_gate);
        assert!(flags.pair_dictionary);
        assert!(!flags.pair_dictionary_strict);

        let none = AppConfig::default().effective_flags();
        assert!(none.typo_fix && none.case_fix && none.yofication);
        assert!(none.allow_manual_in_terminal);

        // Дефолты [general]/[engine] сведены к одной таблице
        // GENERAL_ENGINE_DEFAULTS; тест закрепляет рукописные значения обоих
        // путей (Default и effective-резолв), чтобы single-source не изменил
        // ни одного дефолта (FULL compatibility).
        let defaults = AppConfig::default();

        // [general]: значения дефолта.
        assert!(defaults.general.auto_switch);
        assert_eq!(defaults.general.min_auto_len, 3);
        assert_eq!(defaults.general.correction_threshold, 1.4);
        assert_eq!(defaults.general.confidence_margin, 1.0);
        assert!(defaults.general.enable_typo_fix);
        assert!(defaults.general.enable_case_fix);
        assert!(defaults.general.enable_yofication);
        assert!(defaults.general.allow_manual_in_terminal);

        // [engine]: опциональные оверрайды пусты (наследуют [general]),
        // булевы дефолты и подсекции — из той же таблицы.
        let engine = &defaults.engine;
        assert_eq!(engine.min_auto_len, None);
        assert_eq!(engine.correction_threshold, None);
        assert_eq!(engine.confidence_margin, None);
        assert_eq!(engine.enable_typo_fix, None);
        assert_eq!(engine.enable_case_fix, None);
        assert_eq!(engine.enable_yofication, None);
        assert_eq!(engine.allow_manual_in_terminal, None);
        assert!(engine.replace_on_enter);
        assert!(engine.auto_requires_dict_output);
        assert_eq!(engine.auto_long_mapped_min_len, 8);
        assert!(engine.pair_dictionary.enabled);
        assert!(!engine.pair_dictionary.strict);
        assert!(engine.noise_gate.enabled);

        // Effective-резолв читает оба пути и даёт те же дефолты.
        let flags = defaults.effective_flags();
        assert!(flags.auto_switch);
        assert!(flags.typo_fix);
        assert!(flags.case_fix);
        assert!(flags.yofication);
        assert!(flags.allow_manual_in_terminal);
        assert!(flags.noise_gate);
        assert!(flags.pair_dictionary);
        assert!(!flags.pair_dictionary_strict);

        let engine_config = defaults.engine_config();
        assert_eq!(engine_config.min_auto_len, 3);
        assert_eq!(engine_config.correction_threshold, 1.4);
        assert_eq!(engine_config.confidence_margin, 1.0);
        assert!(engine_config.enable_typo_fix);
        assert!(engine_config.enable_case_fix);
        assert!(engine_config.enable_yofication);
        assert!(engine_config.allow_manual_in_terminal);
        assert!(engine_config.auto_requires_dict_output);
        assert_eq!(engine_config.auto_long_mapped_min_len, 8);
        assert!(engine_config.pair_dictionary.enabled);
        assert!(!engine_config.pair_dictionary.strict);
        assert!(engine_config.noise_gate.enabled);

        // Таблица-источник совпадает с обоими путями.
        let table = super::GENERAL_ENGINE_DEFAULTS;
        assert_eq!(table.auto_switch, defaults.general.auto_switch);
        assert_eq!(table.min_auto_len, defaults.general.min_auto_len);
        assert_eq!(table.correction_threshold, defaults.general.correction_threshold);
        assert_eq!(table.confidence_margin, defaults.general.confidence_margin);
        assert_eq!(table.enable_typo_fix, defaults.general.enable_typo_fix);
        assert_eq!(table.enable_case_fix, defaults.general.enable_case_fix);
        assert_eq!(table.enable_yofication, defaults.general.enable_yofication);
        assert_eq!(
            table.allow_manual_in_terminal,
            defaults.general.allow_manual_in_terminal
        );
        assert_eq!(table.replace_on_enter, engine.replace_on_enter);
        assert_eq!(
            table.auto_requires_dict_output,
            engine.auto_requires_dict_output
        );
        assert_eq!(
            table.auto_long_mapped_min_len,
            engine.auto_long_mapped_min_len
        );
        assert_eq!(table.pair_dictionary_enabled, engine.pair_dictionary.enabled);
        assert_eq!(table.pair_dictionary_strict, engine.pair_dictionary.strict);
        assert_eq!(table.noise_gate_enabled, engine.noise_gate.enabled);

        // learning.enabled=false обязан доехать до движка: при off
        // learning-компонента скоринга не применяется.
        let mut config = AppConfig::default();
        assert!(config.engine_config().learning_enabled);

        config.learning.enabled = false;
        assert!(!config.engine_config().learning_enabled);
    }


    /// T5.2: листовые ключи TOML-таблицы в виде `section.sub.key`
    /// (рекурсивно; массивы скаляров — листья). Отдельно возвращаются ключи,
    /// чьё дефолтное значение — пустой массив (`monitored_devices = []`,
    /// `app_profiles = []`): toml 0.8 сериализует пустые `Vec` в `[]`, и такой
    /// ключ шаблон волен документировать только комментарием.
    fn collect_leaf_keys(table: &toml::Table) -> (BTreeSet<String>, BTreeSet<String>) {
        fn walk(prefix: &str, table: &toml::Table, all: &mut BTreeSet<String>, empty: &mut BTreeSet<String>) {
            for (key, value) in table {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                match value {
                    toml::Value::Table(inner) => walk(&path, inner, all, empty),
                    toml::Value::Array(items) if items.is_empty() => {
                        all.insert(path.clone());
                        empty.insert(path);
                    }
                    _ => {
                        all.insert(path);
                    }
                }
            }
        }

        let mut all = BTreeSet::new();
        let mut empty = BTreeSet::new();
        walk("", table, &mut all, &mut empty);
        (all, empty)
    }

    #[test]
    fn default_config_keys_match_default_struct() {
        // T5.2: assets/default-config.toml должен документировать структуру
        // AppConfig::default() — каждый ключ дефолта (кроме опциональных
        // пустых коллекций, см. ниже) и ни одного мёртвого ключа.
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/default-config.toml");
        let raw = std::fs::read_to_string(&path).expect("assets/default-config.toml must exist");
        let documented: toml::Table =
            toml::from_str(&raw).expect("assets/default-config.toml must be valid TOML");

        // Шаблон конфига: Default плюс engine-оверрайды, продублированные из
        // [general] (в поставляемом файле они задокументированы явно).
        let mut template = AppConfig::default();
        template.engine.min_auto_len = Some(template.general.min_auto_len);
        template.engine.correction_threshold = Some(template.general.correction_threshold);
        template.engine.confidence_margin = Some(template.general.confidence_margin);
        template.engine.enable_typo_fix = Some(template.general.enable_typo_fix);
        template.engine.enable_case_fix = Some(template.general.enable_case_fix);
        template.engine.enable_yofication = Some(template.general.enable_yofication);
        template.engine.allow_manual_in_terminal = Some(template.general.allow_manual_in_terminal);

        let serialized = toml::to_string_pretty(&template).expect("serialize AppConfig::default");
        let generated: toml::Table =
            toml::from_str(&serialized).expect("serialized default must re-parse");

        let (documented_keys, _) = collect_leaf_keys(&documented);
        let (generated_keys, empty_collection_keys) = collect_leaf_keys(&generated);

        // 1) Каждый ключ дефолта задокументирован. Исключение — ключи с
        //    пустой коллекцией в дефолте (app_profiles): активная строка
        //    `key = []` конфликтовала бы с закомментированным примером
        //    `[[app_profiles]]`, поэтому достаточно упоминания в тексте.
        let missing: Vec<&String> = generated_keys
            .iter()
            .filter(|key| !documented_keys.contains(*key) && !empty_collection_keys.contains(*key))
            .collect();
        assert!(
            missing.is_empty(),
            "keys of AppConfig::default() not documented in assets/default-config.toml: {missing:?}"
        );
        for key in &empty_collection_keys {
            let name = key.rsplit('.').next().expect("key path is not empty");
            assert!(
                raw.contains(name),
                "assets/default-config.toml must mention the empty-collection key {key} (at least as a comment)"
            );
        }

        // 2) Обратное направление строго: ни одного мёртвого ключа в шаблоне.
        let stale: Vec<&String> = documented_keys.difference(&generated_keys).collect();
        assert!(
            stale.is_empty(),
            "keys documented in assets/default-config.toml but absent from AppConfig::default(): {stale:?}"
        );
    }

    #[test]
    fn exception_set_merges_backend_blacklist() {
        let mut config = AppConfig::default();
        config.exceptions.apps = vec!["code".to_string()];
        config.backend.excluded_window_classes = vec!["gamescope".to_string(), "Code".to_string()];

        let exceptions = config.exception_set();
        assert!(exceptions.apps.iter().any(|item| item == "code"));
        assert!(exceptions.apps.iter().any(|item| item == "gamescope"));
        assert_eq!(
            exceptions
                .apps
                .iter()
                .filter(|item| item.eq_ignore_ascii_case("code"))
                .count(),
            1
        );
    }

    #[test]
    fn engine_section_defaults_and_flags() {
        // Секция [engine] отсутствует в TOML — дефолты T2.1/T2.2/K14 и
        // переопределения из TOML доезжают до engine_config.
        let config = AppConfig::default();
        assert!(config.engine.replace_on_enter);

        fn replace_defaults(c: &AppConfig) {
            assert!(c.engine.replace_on_enter);
        }
        fn replace_off(c: &AppConfig) {
            assert!(!c.engine.replace_on_enter);
        }
        fn pair_defaults(c: &AppConfig) {
            assert!(c.engine.pair_dictionary.enabled);
            assert!(!c.engine.pair_dictionary.strict);
            assert!(!c.engine_config().pair_dictionary.strict);
        }
        fn pair_strict(c: &AppConfig) {
            c.validate().expect("pair_dictionary config must validate");
            let engine = c.engine_config();
            assert!(engine.pair_dictionary.enabled);
            assert!(engine.pair_dictionary.strict);
        }
        fn auto_dict_default(c: &AppConfig) {
            assert!(c.engine.auto_requires_dict_output);
            assert!(c.engine_config().auto_requires_dict_output);
        }
        fn auto_dict_off(c: &AppConfig) {
            c.validate()
                .expect("auto_requires_dict_output config must validate");
            assert!(!c.engine_config().auto_requires_dict_output);
        }
        fn noise_gate_default(c: &AppConfig) {
            assert!(c.engine.noise_gate.enabled);
            assert!(c.engine_config().noise_gate.enabled);
        }
        fn noise_gate_off(c: &AppConfig) {
            assert!(!c.engine_config().noise_gate.enabled);
        }
        fn noise_gate_on(c: &AppConfig) {
            c.validate().expect("noise_gate config must validate");
            assert!(c.engine_config().noise_gate.enabled);
        }

        type ConfigCase = (&'static str, fn(&AppConfig));
        let cases: &[ConfigCase] = &[
            ("", replace_defaults),
            ("[engine]\nreplace_on_enter = false\n", replace_off),
            ("", pair_defaults),
            (
                "[engine.pair_dictionary]\nenabled = true\nstrict = true\n",
                pair_strict,
            ),
            ("", auto_dict_default),
            (
                "[engine]\nauto_requires_dict_output = false\n",
                auto_dict_off,
            ),
            ("", noise_gate_default),
            ("[engine.noise_gate]\nenabled = false\n", noise_gate_off),
            ("[engine.noise_gate]\nenabled = true\n", noise_gate_on),
        ];
        for (raw, check) in cases {
            let parsed: AppConfig =
                toml::from_str(raw).expect("engine section config must parse");
            check(&parsed);
        }
    }

    #[test]
    fn engine_and_hotkey_timings_defaults_parse_and_partial() {
        // Дефолты T1.4 (parity Caramba Feats).
        let timings = super::EngineTimings::default();
        for (field, actual, expected) in [
            (
                "layout_activation_to_backspaces_ms",
                timings.layout_activation_to_backspaces_ms,
                10,
            ),
            ("backspaces_to_retyping_ms", timings.backspaces_to_retyping_ms, 5),
            ("per_char_delay_ms", timings.per_char_delay_ms, 5),
            (
                "layout_switch_verify_timeout_ms",
                timings.layout_switch_verify_timeout_ms,
                80,
            ),
            (
                "layout_switch_retry_delay_ms",
                timings.layout_switch_retry_delay_ms,
                50,
            ),
        ] {
            assert_eq!(actual, expected, "EngineTimings::{field} default");
        }
        assert_eq!(timings.layout_switch_num_retries, 2);

        // Секция [engine.timings] отсутствует в конфиге — применяются дефолты.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert_eq!(parsed.engine.timings, timings);

        // Дефолты T1.5 (дребезг 30 мс, окно 300 мс, удержание 750 мс).
        let hotkey_timings = super::HotkeyTimings::default();
        for (field, actual, expected) in [
            ("splitshift_window_ms", hotkey_timings.splitshift_window_ms, 300),
            ("splitshift_min_gap_ms", hotkey_timings.splitshift_min_gap_ms, 30),
            (
                "splitshift_hold_cancel_ms",
                hotkey_timings.splitshift_hold_cancel_ms,
                750,
            ),
        ] {
            assert_eq!(actual, expected, "HotkeyTimings::{field} default");
        }

        // Секция [hotkeys.timings] отсутствует в конфиге — применяются дефолты.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert_eq!(parsed.hotkeys.timings, hotkey_timings);

        // Полная секция [engine.timings] из TOML.
        let raw = r#"
[engine.timings]
layout_activation_to_backspaces_ms = 12
backspaces_to_retyping_ms = 7
per_char_delay_ms = 2
layout_switch_verify_timeout_ms = 400
layout_switch_num_retries = 5
layout_switch_retry_delay_ms = 25
"#;
        let config: AppConfig = toml::from_str(raw).expect("timings config must parse");
        assert_eq!(
            config.engine.timings,
            super::EngineTimings {
                layout_activation_to_backspaces_ms: 12,
                backspaces_to_retyping_ms: 7,
                per_char_delay_ms: 2,
                layout_switch_verify_timeout_ms: 400,
                layout_switch_num_retries: 5,
                layout_switch_retry_delay_ms: 25,
            }
        );
        config.validate().expect("timings config must validate");

        // Полная секция [hotkeys.timings] из TOML.
        let raw = r#"
[hotkeys.timings]
splitshift_window_ms = 400
splitshift_min_gap_ms = 80
splitshift_hold_cancel_ms = 900
"#;
        let config: AppConfig = toml::from_str(raw).expect("hotkey timings config must parse");
        assert_eq!(
            config.hotkeys.timings,
            super::HotkeyTimings {
                splitshift_window_ms: 400,
                splitshift_min_gap_ms: 80,
                splitshift_hold_cancel_ms: 900,
            }
        );
        config.validate().expect("hotkey timings config must validate");

        // Частичная секция [engine.timings] заполняется дефолтами.
        let raw = "[engine.timings]\nper_char_delay_ms = 9\n";
        let config: AppConfig = toml::from_str(raw).expect("partial timings must parse");
        assert_eq!(config.engine.timings.per_char_delay_ms, 9);
        assert_eq!(
            config.engine.timings.layout_switch_verify_timeout_ms,
            super::EngineTimings::default().layout_switch_verify_timeout_ms
        );

        // Частичная секция [hotkeys.timings] заполняется дефолтами.
        let raw = "[hotkeys.timings]\nsplitshift_window_ms = 450\n";
        let config: AppConfig = toml::from_str(raw).expect("partial timings must parse");
        assert_eq!(config.hotkeys.timings.splitshift_window_ms, 450);
        assert_eq!(
            config.hotkeys.timings.splitshift_min_gap_ms,
            super::HotkeyTimings::default().splitshift_min_gap_ms
        );
        assert_eq!(
            config.hotkeys.timings.splitshift_hold_cancel_ms,
            super::HotkeyTimings::default().splitshift_hold_cancel_ms
        );
    }

    #[test]
    fn default_splitshift_min_gap_is_30ms() {
        assert_eq!(super::HotkeyTimings::default().splitshift_min_gap_ms, 30);
        assert_eq!(super::HotkeyTimings::default().splitshift_window_ms, 300);
        assert_eq!(super::HotkeyTimings::default().splitshift_hold_cancel_ms, 750);

        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/default-config.toml");
        let raw = std::fs::read_to_string(&path).expect("assets/default-config.toml must exist");
        assert!(
            raw.contains("splitshift_min_gap_ms = 30"),
            "assets/default-config.toml must ship splitshift_min_gap_ms = 30"
        );
    }

    // --- T4.2: профили приложений (персональные задержки) -------------------

    #[test]
    fn app_profiles_default_parse_and_round_trip() {
        // Секция app_profiles отсутствует в TOML — дефолт: пустой список,
        // подходящих профилей нет.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(parsed.app_profiles.is_empty());
        assert_eq!(
            parsed.matching_app_profile(Some("kitty"), Some("kitty")),
            None
        );
        let defaults = AppConfig::default();
        assert!(defaults.app_profiles.is_empty());

        let kitty = super::AppProfile {
            r#match: "kitty".to_string(),
            injection_delay_ms: 20,
            layout_switch_delay_ms: 15,
        };
        let idea = super::AppProfile {
            r#match: "jetbrains-idea".to_string(),
            injection_delay_ms: 30,
            layout_switch_delay_ms: 45,
        };
        let tables_raw = r#"
[[app_profiles]]
match = "kitty"
injection_delay_ms = 20
layout_switch_delay_ms = 15

[[app_profiles]]
match = "jetbrains-idea"
injection_delay_ms = 30
layout_switch_delay_ms = 45
"#;
        let inline_raw =
            r#"app_profiles = [{ match = "kitty", injection_delay_ms = 20, layout_switch_delay_ms = 15 }]"#;
        let cases: [(&str, Vec<super::AppProfile>); 2] = [
            (tables_raw, vec![kitty.clone(), idea]),
            (inline_raw, vec![kitty.clone()]),
        ];
        for (raw, expected) in cases {
            let config: AppConfig = toml::from_str(raw).expect("app_profiles config must parse");
            assert_eq!(config.app_profiles, expected);
            config.validate().expect("app_profiles config must validate");
        }

        let config = AppConfig {
            app_profiles: vec![kitty],
            ..AppConfig::default()
        };

        let payload = toml::to_string_pretty(&config).expect("serialize config");
        assert!(
            payload.contains("[[app_profiles]]"),
            "serialized config must contain the app_profiles array: {payload}"
        );
        assert!(payload.contains("match = \"kitty\""));

        let parsed: AppConfig = toml::from_str(&payload).expect("parse round-tripped config");
        assert_eq!(parsed.app_profiles, config.app_profiles);
        parsed.validate().expect("round-tripped config must validate");
    }

    #[test]
    fn app_profile_matches_window_class_and_precedence() {
        // Матч — подстрока window_class/app_name, сравнение без регистра.
        let profile = super::AppProfile {
            r#match: "kitty".to_string(),
            injection_delay_ms: 20,
            layout_switch_delay_ms: 15,
        };
        for (window_class, app_name) in [
            (Some("kitty"), None),
            (Some("Kitty"), None),
            (Some("org.kitty.kitty"), None),
            (None, Some("kitty-term")),
            (Some("Alacritty"), Some("kitty")),
        ] {
            assert!(
                profile.matches_window(window_class, app_name),
                "profile must match ({window_class:?}, {app_name:?})"
            );
        }
        // Совпадения нет — профиль не применяется.
        for (window_class, app_name) in [
            (Some("alacritty"), Some("Alacritty")),
            (None, None),
        ] {
            assert!(
                !profile.matches_window(window_class, app_name),
                "profile must not match ({window_class:?}, {app_name:?})"
            );
        }
        // Пустой (и из одних пробелов) матч не матчится ни с чем.
        for empty in ["", "   "] {
            let profile = super::AppProfile {
                r#match: empty.to_string(),
                injection_delay_ms: 20,
                layout_switch_delay_ms: 15,
            };
            assert!(!profile.matches_window(Some("anything"), Some("anything")));
        }

        // Первый объявленный профиль побеждает.
        let config = AppConfig {
            app_profiles: vec![
                super::AppProfile {
                    r#match: "kit".to_string(),
                    injection_delay_ms: 11,
                    layout_switch_delay_ms: 12,
                },
                super::AppProfile {
                    r#match: "kitty".to_string(),
                    injection_delay_ms: 21,
                    layout_switch_delay_ms: 22,
                },
            ],
            ..AppConfig::default()
        };

        let profile = config
            .matching_app_profile(Some("kitty"), None)
            .expect("kitty must match");
        assert_eq!(profile.r#match, "kit");
        assert_eq!(profile.injection_delay_ms, 11);

        // Окно вне обоих профилей — None.
        assert_eq!(config.matching_app_profile(Some("alacritty"), None), None);
    }

    #[test]
    fn validate_rejects_invalid_configurations() {
        type ConfigMutCase = (&'static str, fn(&mut AppConfig));
        let cases: &[ConfigMutCase] = &[
            (
                "zero layout_switch_verify_timeout_ms",
                |c| c.engine.timings.layout_switch_verify_timeout_ms = 0,
            ),
            (
                "zero splitshift_window_ms",
                |c| c.hotkeys.timings.splitshift_window_ms = 0,
            ),
            (
                "zero splitshift_min_gap_ms",
                |c| c.hotkeys.timings.splitshift_min_gap_ms = 0,
            ),
            (
                "zero splitshift_hold_cancel_ms",
                |c| c.hotkeys.timings.splitshift_hold_cancel_ms = 0,
            ),
            // min_gap > window делает жест невозможным: пауза не может быть
            // одновременно >= min_gap и <= window.
            ("min_gap above splitshift window", |c| {
                c.hotkeys.timings.splitshift_min_gap_ms = 301;
                c.hotkeys.timings.splitshift_window_ms = 300;
            }),
            (
                "zero engine correction_threshold override",
                |c| c.engine.correction_threshold = Some(0.0),
            ),
            ("telemetry enabled", |c| c.privacy.telemetry_enabled = true),
            ("unknown debug level", |c| {
                c.debug.level = "verbose".to_string();
            }),
            ("unknown wayland method", |c| {
                c.backend.wayland_method = "vmware".to_string();
            }),
            ("sounds volume above 100", |c| c.sounds.volume = 101),
            ("zero notification timeout", |c| {
                c.notifications.timeout_ms = 0;
            }),
            ("overflowing notification timeout", |c| {
                c.notifications.timeout_ms = i32::MAX as u64 + 1;
            }),
        ];
        for (label, mutate) in cases {
            let mut config = AppConfig::default();
            mutate(&mut config);
            assert!(config.validate().is_err(), "validate must reject {label}");
        }
    }

    #[test]
    fn validate_accepts_documented_configurations() {
        for level in ["trace", "debug", "info", "warn", "error", "off"] {
            let mut config = AppConfig::default();
            config.debug.level = level.to_string();
            assert!(config.validate().is_ok(), "level {level} must be accepted");
        }

        // gnome / gnome-gsettings are consumed by the platform layer
        // (create_wayland_controller) and must pass validation.
        for method in ["auto", "kde-dbus", "gnome", "gnome-gsettings", "evdev"] {
            let mut config = AppConfig::default();
            config.backend.wayland_method = method.to_string();
            assert!(
                config.validate().is_ok(),
                "wayland_method {method} must be accepted"
            );
        }

        for volume in [0, 100] {
            let mut config = AppConfig::default();
            config.sounds.volume = volume;
            assert!(config.validate().is_ok(), "volume {volume} must be accepted");
        }

        let mut config = AppConfig::default();
        config.notifications.timeout_ms = i32::MAX as u64;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn dictionaries_section_parse_and_path_resolution() {
        let raw = r#"
[dictionaries]
enable_external_dicts = false
max_dict_words = 5000
dict_path = "/opt/dicts"
"#;
        let config: AppConfig = toml::from_str(raw).unwrap();
        assert!(!config.dictionaries.enable_external_dicts);
        assert_eq!(config.dictionaries.max_dict_words, 5000);
        assert_eq!(config.dictionaries.dict_path, "/opt/dicts");

        let data_dir = Path::new("/home/user/.local/share/MySwitcher");

        let mut config = DictionaryConfig::default();
        assert_eq!(
            config.resolved_dict_path(data_dir),
            Some(PathBuf::from("/home/user/.local/share/MySwitcher/dictionaries"))
        );

        config.dict_path = "/opt/myswitcher/dictionaries".to_string();
        assert_eq!(
            config.resolved_dict_path(data_dir),
            Some(PathBuf::from("/opt/myswitcher/dictionaries"))
        );

        config.dict_path = "  ".to_string();
        assert_eq!(config.resolved_dict_path(data_dir), None);
    }

    #[test]
    fn lexicon_settings_map_zero_word_limit_to_unlimited() {
        let data_dir = Path::new("/tmp/data");

        let mut config = DictionaryConfig::default();
        let settings = config.lexicon_settings(data_dir);
        assert!(settings.external_enabled);
        assert_eq!(settings.max_dict_words, None);
        assert_eq!(
            settings.configured_path,
            Some(PathBuf::from("/tmp/data/dictionaries"))
        );

        config.max_dict_words = 2500;
        config.dict_path = String::new();
        let settings = config.lexicon_settings(data_dir);
        assert_eq!(settings.max_dict_words, Some(2500));
        assert_eq!(settings.configured_path, None);

        config.enable_external_dicts = false;
        assert!(!config.lexicon_settings(data_dir).external_enabled);
    }

    #[test]
    fn sounds_and_notifications_defaults_parse_and_toggle() {
        // Секции [sounds]/[notifications] отсутствуют в TOML — T2.6/K4:
        // выключены по умолчанию, громкость 70, таймаут 4000 мс (паритет
        // Caramba SwitchingNotification).
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(!parsed.sounds.enabled);
        assert_eq!(parsed.sounds.volume, 70);
        assert_eq!(parsed.sounds.sound_path, None);
        assert!(!parsed.notifications.enabled);
        assert_eq!(parsed.notifications.timeout_ms, 4000);

        let raw = "[sounds]\nenabled = true\nvolume = 35\nsound_path = \"/tmp/click.wav\"\n";
        let config: AppConfig = toml::from_str(raw).expect("sounds config must parse");
        assert!(config.sounds.enabled);
        assert_eq!(config.sounds.volume, 35);
        assert_eq!(
            config.sounds.sound_path,
            Some(PathBuf::from("/tmp/click.wav"))
        );
        config.validate().expect("sounds config must validate");

        for (raw, expected_enabled) in [
            ("[sounds]\nenabled = false\n", false),
            // Флаг по умолчанию выключен: секция без enabled тоже даёт false.
            ("[sounds]\nvolume = 70\n", false),
        ] {
            let off: AppConfig = toml::from_str(raw).expect("sounds config must parse");
            assert_eq!(
                off.sounds.enabled, expected_enabled,
                "unexpected enabled flag for {raw:?}"
            );
        }

        let raw = "[notifications]\nenabled = true\ntimeout_ms = 2500\n";
        let config: AppConfig = toml::from_str(raw).expect("notifications config must parse");
        assert!(config.notifications.enabled);
        assert_eq!(config.notifications.timeout_ms, 2500);
        config
            .validate()
            .expect("notifications config must validate");

        let off: AppConfig = toml::from_str("[notifications]\nenabled = false\n")
            .expect("disabled notifications config must parse");
        assert!(!off.notifications.enabled);
        // Таймаут наследует дефолт, даже если enabled выключен.
        assert_eq!(off.notifications.timeout_ms, 4000);
    }

    #[test]
    fn features_defaults_toggles_and_round_trip() {
        // Секция [features] отсутствует в TOML — дефолты Д4/T4.1/K10/K15:
        // singleshift и switch_to_en_on_focus выключены, doubleshift_* включены.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(!parsed.features.singleshift);
        assert_eq!(parsed.features.singleshift_window_ms, 350);
        assert!(!parsed.features.switch_to_en_on_focus);
        assert!(parsed.features.doubleshift_selection);
        assert!(parsed.features.double_shift_enabled);
        assert!(parsed.features.selection_pure_relayout);

        fn singleshift_on(c: &AppConfig) {
            assert!(c.features.singleshift);
            assert_eq!(c.features.singleshift_window_ms, 350);
            c.validate().expect("features config must validate");
        }
        fn singleshift_window_custom(c: &AppConfig) {
            assert_eq!(c.features.singleshift_window_ms, 500);
            c.validate().expect("features config must validate");
        }
        fn switch_to_en_on_focus_on(c: &AppConfig) {
            assert!(c.features.switch_to_en_on_focus);
            c.validate().expect("features config must validate");
        }
        fn doubleshift_selection_on(c: &AppConfig) {
            assert!(c.features.doubleshift_selection);
            c.validate().expect("features config must validate");
        }
        fn doubleshift_selection_off(c: &AppConfig) {
            assert!(!c.features.doubleshift_selection);
            c.validate().expect("features config must validate");
        }
        fn double_shift_enabled_on(c: &AppConfig) {
            assert!(c.features.double_shift_enabled);
            c.validate().expect("features config must validate");
        }
        fn double_shift_enabled_off(c: &AppConfig) {
            assert!(!c.features.double_shift_enabled);
            c.validate().expect("features config must validate");
        }
        fn selection_pure_relayout_on(c: &AppConfig) {
            assert!(c.features.selection_pure_relayout);
            c.validate().expect("features config must validate");
        }
        fn selection_pure_relayout_off(c: &AppConfig) {
            assert!(!c.features.selection_pure_relayout);
            c.validate().expect("features config must validate");
        }

        type ConfigFeatureCase = (&'static str, fn(&AppConfig));
        let cases: &[ConfigFeatureCase] = &[
            ("[features]\nsingleshift = true\n", singleshift_on),
            (
                "[features]\nsingleshift_window_ms = 500\n",
                singleshift_window_custom,
            ),
            (
                "[features]\nswitch_to_en_on_focus = true\n",
                switch_to_en_on_focus_on,
            ),
            (
                "[features]\ndoubleshift_selection = true\n",
                doubleshift_selection_on,
            ),
            (
                "[features]\ndoubleshift_selection = false\n",
                doubleshift_selection_off,
            ),
            (
                "[features]\ndouble_shift_enabled = true\n",
                double_shift_enabled_on,
            ),
            (
                "[features]\ndouble_shift_enabled = false\n",
                double_shift_enabled_off,
            ),
            (
                "[features]\nselection_pure_relayout = true\n",
                selection_pure_relayout_on,
            ),
            (
                "[features]\nselection_pure_relayout = false\n",
                selection_pure_relayout_off,
            ),
        ];
        for (raw, check) in cases {
            let parsed: AppConfig = toml::from_str(raw).expect("features config must parse");
            check(&parsed);
        }

        let mut config = AppConfig::default();
        assert!(!config.features.singleshift);
        config.features.singleshift = true;

        let payload = toml::to_string_pretty(&config).expect("serialize config");
        assert!(
            payload.contains("[features]"),
            "serialized config must contain the [features] section: {payload}"
        );
        assert!(payload.contains("singleshift = true"));

        let parsed: AppConfig = toml::from_str(&payload).expect("parse round-tripped config");
        assert!(parsed.features.singleshift);
        parsed.validate().expect("round-tripped config must validate");
    }

    #[test]
    fn midword_feature_flags_default_off_and_round_trip() {
        // T5: оба флага mid-word выключены по умолчанию (passive-режим не
        // меняется; логика включается только в grab-режиме и только из
        // явного конфига).
        let defaults = super::FeaturesConfig::default();
        assert!(!defaults.midword_enabled);
        assert!(!defaults.midword_shadow);

        // Отсутствующие в TOML флаги парсятся как false.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(!parsed.features.midword_enabled);
        assert!(!parsed.features.midword_shadow);

        // Явные true/false (и любая их комбинация) доезжают как записаны.
        for (raw, expected_enabled, expected_shadow) in [
            ("[features]\nmidword_enabled = true\n", true, false),
            ("[features]\nmidword_shadow = true\n", false, true),
            (
                "[features]\nmidword_enabled = true\nmidword_shadow = true\n",
                true,
                true,
            ),
            (
                "[features]\nmidword_enabled = false\nmidword_shadow = false\n",
                false,
                false,
            ),
        ] {
            let parsed: AppConfig = toml::from_str(raw).expect("midword config must parse");
            assert_eq!(
                parsed.features.midword_enabled, expected_enabled,
                "midword_enabled for {raw:?}"
            );
            assert_eq!(
                parsed.features.midword_shadow, expected_shadow,
                "midword_shadow for {raw:?}"
            );
            parsed.validate().expect("midword config must validate");
        }

        // Serialize → parse round-trip сохраняет явные значения.
        let mut config = AppConfig::default();
        config.features.midword_enabled = true;
        config.features.midword_shadow = true;
        let payload = toml::to_string_pretty(&config).expect("serialize config");
        let parsed: AppConfig = toml::from_str(&payload).expect("parse round-tripped config");
        assert!(parsed.features.midword_enabled);
        assert!(parsed.features.midword_shadow);

        // Поставляемый шаблон документирует оба ключа со значением false.
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/default-config.toml");
        let raw = std::fs::read_to_string(&path).expect("assets/default-config.toml must exist");
        for key in ["midword_enabled", "midword_shadow"] {
            assert!(
                raw.contains(&format!("{key} = false")),
                "assets/default-config.toml must document {key} = false"
            );
        }
        let documented: AppConfig =
            toml::from_str(&raw).expect("assets/default-config.toml must parse");
        assert!(!documented.features.midword_enabled);
        assert!(!documented.features.midword_shadow);
        assert_eq!(
            documented.features, defaults,
            "assets/default-config.toml must keep [features] at its defaults"
        );
    }

    #[test]
    fn gui_theme_defaults_to_system_and_parses_all_variants() {
        // Секция [gui] отсутствует в TOML — T3.4: тема следует системе.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert_eq!(parsed.gui.theme, super::GuiTheme::System);
        assert_eq!(parsed.gui.theme, super::GuiTheme::default());

        for (raw, expected) in [
            ("[gui]\ntheme = \"system\"", super::GuiTheme::System),
            ("[gui]\ntheme = \"dark\"", super::GuiTheme::Dark),
            ("[gui]\ntheme = \"light\"", super::GuiTheme::Light),
        ] {
            let parsed: AppConfig = toml::from_str(raw).expect("gui theme config must parse");
            assert_eq!(parsed.gui.theme, expected, "theme for {raw:?}");
            parsed.validate().expect("gui theme config must validate");
        }

        // Неизвестная тема должна отклоняться, а не молча превращаться в system.
        assert!(toml::from_str::<AppConfig>("[gui]\ntheme = \"solarized\"\n").is_err());
    }

    #[test]
    fn gui_theme_round_trips_through_toml() {
        let mut config = AppConfig::default();
        config.gui.theme = super::GuiTheme::Dark;

        let payload = toml::to_string_pretty(&config).expect("serialize config");
        let parsed: AppConfig = toml::from_str(&payload).expect("parse round-tripped config");
        assert_eq!(parsed.gui.theme, super::GuiTheme::Dark);
        parsed.validate().expect("round-tripped config must validate");
    }

    // --- Частичные секции и карантин битого TOML --------------------

    #[test]
    fn partial_and_legacy_sections_use_defaults() {
        // Configs written before T0.3 must keep parsing: unknown sections
        // are skipped instead of failing the daemon start.
        let raw = r#"
[x11]
prefer_xkb = true
query_active_window = true

[wayland]
prefer_kde_dbus = true
allow_generic_manual_mode = false
"#;
        let config: AppConfig = toml::from_str(raw).expect("legacy sections must be ignored");
        config.validate().expect("legacy config must validate");

        let defaults = AppConfig::default();
        let parsed: AppConfig =
            toml::from_str("[general]\nauto_switch = false\n").expect("partial [general] must parse");
        assert!(!parsed.general.auto_switch);
        assert_eq!(parsed.general.min_auto_len, defaults.general.min_auto_len);
        assert_eq!(
            parsed.general.correction_threshold,
            defaults.general.correction_threshold
        );
        assert_eq!(
            parsed.general.confidence_margin,
            defaults.general.confidence_margin
        );
        assert_eq!(parsed.general.enable_typo_fix, defaults.general.enable_typo_fix);
        assert_eq!(parsed.general.enable_case_fix, defaults.general.enable_case_fix);
        assert_eq!(
            parsed.general.enable_yofication,
            defaults.general.enable_yofication
        );
        assert_eq!(
            parsed.general.allow_manual_in_terminal,
            defaults.general.allow_manual_in_terminal
        );
        parsed.validate().expect("partial [general] must validate");

        let defaults = DictionaryConfig::default();
        let parsed: AppConfig = toml::from_str("[dictionaries]\nmax_dict_words = 10\n")
            .expect("partial [dictionaries] must parse");
        assert_eq!(parsed.dictionaries.max_dict_words, 10);
        assert_eq!(
            parsed.dictionaries.enable_external_dicts,
            defaults.enable_external_dicts
        );
        assert_eq!(parsed.dictionaries.dict_path, defaults.dict_path);
        parsed.validate().expect("partial [dictionaries] must validate");

        let defaults = AppConfig::default();
        let parsed: AppConfig =
            toml::from_str("[exceptions]\nwords = [\"git\"]\n").expect("partial [exceptions] must parse");
        assert_eq!(parsed.exceptions.words, vec!["git".to_string()]);
        assert_eq!(parsed.exceptions.apps, defaults.exceptions.apps);
        assert_eq!(
            parsed.exceptions.abbreviations,
            defaults.exceptions.abbreviations
        );
        parsed.validate().expect("partial [exceptions] must validate");

        let defaults = AppConfig::default();
        let parsed: AppConfig =
            toml::from_str("[debug]\nlevel = \"warn\"\n").expect("partial [debug] must parse");
        assert_eq!(parsed.debug.level, "warn");
        assert_eq!(parsed.debug.log_to_file, defaults.debug.log_to_file);
        parsed.validate().expect("partial [debug] must validate");
    }

    #[test]
    fn partial_backend_uses_defaults_and_validates() {
        let defaults = super::BackendConfig::default();
        let parsed: AppConfig =
            toml::from_str("[backend]\ncapture_mode = \"grab\"\n").expect("partial [backend] must parse");
        assert_eq!(parsed.backend.capture_mode, super::CaptureMode::Grab);
        assert_eq!(parsed.backend.mode, super::BackendMode::Evdev);
        assert_eq!(parsed.backend.mode, defaults.mode);
        assert!(parsed.backend.enable_evdev);
        assert!(parsed.backend.enable_x11);
        assert!(parsed.backend.enable_wayland);
        assert_eq!(parsed.backend.enable_evdev, defaults.enable_evdev);
        assert_eq!(parsed.backend.enable_x11, defaults.enable_x11);
        assert_eq!(parsed.backend.enable_wayland, defaults.enable_wayland);
        assert_eq!(parsed.backend.wayland_method, "auto");
        assert_eq!(parsed.backend.kde_dbus_service, "org.kde.keyboard");
        assert_eq!(
            parsed.backend.excluded_window_classes,
            vec![
                "steam_app".to_string(),
                "gamescope".to_string(),
                "virt-manager".to_string(),
            ]
        );
        assert_eq!(
            parsed.backend.excluded_window_classes,
            defaults.excluded_window_classes
        );
        assert!(parsed.backend.monitored_devices.is_empty());
        assert!(parsed.backend.socket_path.is_none());
        parsed.validate().expect("partial [backend] must validate");

        // A partial table with another invalid field still fails validation.
        let invalid: AppConfig = toml::from_str("[backend]\nwayland_method = \"vmware\"\n")
            .expect("partial [backend] with invalid value must still parse");
        assert!(invalid.validate().is_err(), "invalid partial [backend] must fail validation");
    }

    #[test]
    fn partial_backend_is_not_quarantined_by_load_or_default() {
        let dir = temp_dir("partial-backend-not-quarantined");
        let path = dir.join("config.toml");
        let raw = "[backend]\ncapture_mode = \"grab\"\n";
        std::fs::write(&path, raw).expect("write partial backend config");

        let loaded =
            AppConfig::load_or_default(&path).expect("partial [backend] must not fail loading");
        assert_eq!(loaded.backend.capture_mode, super::CaptureMode::Grab);
        assert_eq!(loaded.backend.mode, super::BackendMode::Evdev);
        assert_eq!(loaded.backend.wayland_method, "auto");
        assert!(loaded.backend.monitored_devices.is_empty());
        assert!(loaded.backend.socket_path.is_none());
        assert!(path.exists(), "valid partial config must not be quarantined");
        assert!(
            !dir.join("config.toml.bad").exists(),
            "valid partial config must not create a .bad quarantine file"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read original config"),
            raw,
            "valid partial config must stay untouched"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unparsable_config_is_quarantined_and_defaults_are_returned() {
        let dir = temp_dir("quarantine-bad-config");
        let path = dir.join("config.toml");
        let broken = "[general\nauto_switch = \n";
        std::fs::write(&path, broken).expect("write broken config");
        // Старый карантин заменяется новым, а не блокирует rename.
        std::fs::write(dir.join("config.toml.bad"), "old bad\n").expect("write stale .bad");

        let loaded =
            AppConfig::load_or_default(&path).expect("broken config must not fail loading");
        assert_eq!(
            toml::to_string_pretty(&loaded).expect("serialize loaded"),
            toml::to_string_pretty(&AppConfig::default()).expect("serialize defaults"),
            "quarantined load must yield the defaults"
        );
        assert!(!path.exists(), "original broken path must be renamed away");
        let quarantined =
            std::fs::read_to_string(dir.join("config.toml.bad")).expect(".bad must exist");
        assert_eq!(quarantined, broken, ".bad must hold the original broken text");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn validate_failure_is_not_quarantined_and_still_errors() {
        let dir = temp_dir("validate-failure-not-quarantined");
        let path = dir.join("config.toml");
        std::fs::write(&path, "[privacy]\ntelemetry_enabled = true\n")
            .expect("write invalid config");

        let result = AppConfig::load_or_default(&path);
        assert!(result.is_err(), "validate() failure must stay an error");
        assert!(path.exists(), "validate failure must not quarantine the file");
        assert!(
            !dir.join("config.toml.bad").exists(),
            "validate failure must not create a .bad file"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bundled_default_config_matches_defaults_and_validates() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/default-config.toml");
        let raw = std::fs::read_to_string(&path).expect("assets/default-config.toml must exist");

        let config: AppConfig =
            toml::from_str(&raw).expect("assets/default-config.toml must parse");
        config
            .validate()
            .expect("assets/default-config.toml must validate");

        let defaults = AppConfig::default();
        assert_eq!(config.dictionaries.enable_external_dicts, defaults.dictionaries.enable_external_dicts);
        assert_eq!(config.dictionaries.max_dict_words, defaults.dictionaries.max_dict_words);
        assert_eq!(config.dictionaries.dict_path, defaults.dictionaries.dict_path);
        assert_eq!(config.debug.level, defaults.debug.level);
        assert_eq!(config.debug.log_to_file, defaults.debug.log_to_file);
        assert_eq!(config.sounds.enabled, defaults.sounds.enabled);
        assert_eq!(config.sounds.volume, defaults.sounds.volume);
        assert_eq!(config.sounds.sound_path, defaults.sounds.sound_path);

        // T3.1: [notifications] в поставляемом шаблоне — дефолтные.
        assert_eq!(config.notifications, defaults.notifications);
        assert!(
            raw.contains("[notifications]"),
            "assets/default-config.toml must document the [notifications] section"
        );

        // T3.2/Д4: [features] в поставляемом шаблоне — дефолтные (singleshift off).
        assert_eq!(
            config.features, defaults.features,
            "assets/default-config.toml must keep [features] at its defaults"
        );
        assert!(
            raw.contains("[features]"),
            "assets/default-config.toml must document the [features] section"
        );
        assert!(
            raw.contains("singleshift_window_ms"),
            "assets/default-config.toml must document features.singleshift_window_ms"
        );

        // Sections removed in T0.3 must not reappear in the shipped template.
        assert!(!raw.contains("[x11]"));
        assert!(!raw.contains("[wayland]"));

        // Новые флаги движка должны совпадать с дефолтом AppConfig.
        assert_eq!(
            config.engine.replace_on_enter, defaults.engine.replace_on_enter,
            "assets/default-config.toml must keep engine.replace_on_enter at its default"
        );
        assert!(defaults.engine.replace_on_enter);

        // T3: короткая точная пара обходит ShortToken-гейт — дефолт true.
        assert_eq!(
            config.engine.allow_short_pair_conversions,
            defaults.engine.allow_short_pair_conversions,
            "assets/default-config.toml must keep engine.allow_short_pair_conversions at its default"
        );
        assert!(defaults.engine.allow_short_pair_conversions);

        // K14: порог обхода словарного output длинным mapped-словом — дефолт 8.
        assert_eq!(
            config.engine.auto_long_mapped_min_len,
            defaults.engine.auto_long_mapped_min_len,
            "assets/default-config.toml must keep engine.auto_long_mapped_min_len at its default"
        );
        assert_eq!(config.engine_config().auto_long_mapped_min_len, 8);
        assert!(
            raw.contains("auto_long_mapped_min_len"),
            "assets/default-config.toml must document engine.auto_long_mapped_min_len"
        );

        // Тайминги T1.4 в поставляемом шаблоне — дефолтные.
        assert_eq!(
            config.engine.timings, defaults.engine.timings,
            "assets/default-config.toml must keep engine.timings at its defaults"
        );
        assert!(
            raw.contains("[engine.timings]"),
            "assets/default-config.toml must document the [engine.timings] section"
        );

        // Тайминги T1.5 (splitshift) в поставляемом шаблоне — дефолтные.
        assert_eq!(
            config.hotkeys.timings, defaults.hotkeys.timings,
            "assets/default-config.toml must keep hotkeys.timings at its defaults"
        );
        assert!(
            raw.contains("[hotkeys.timings]"),
            "assets/default-config.toml must document the [hotkeys.timings] section"
        );

        // T3.4: [gui] в поставляемом шаблоне — тема по умолчанию system.
        assert_eq!(
            config.gui.theme, defaults.gui.theme,
            "assets/default-config.toml must keep gui.theme at its default"
        );
        assert_eq!(config.gui.theme, super::GuiTheme::System);
        assert!(
            raw.contains("theme = \"system\""),
            "assets/default-config.toml must document gui.theme"
        );

        // T4.2: app_profiles в поставляемом шаблоне — пусто, пример для
        // kitty приведён закомментированным.
        assert!(
            config.app_profiles.is_empty(),
            "assets/default-config.toml must ship with no active app_profiles"
        );
        assert!(
            raw.contains("[[app_profiles]]"),
            "assets/default-config.toml must document the app_profiles example"
        );
        assert!(
            raw.contains("injection_delay_ms") && raw.contains("layout_switch_delay_ms"),
            "assets/default-config.toml must document app_profiles fields"
        );
    }
}
