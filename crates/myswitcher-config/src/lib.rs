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
        let config = toml::from_str::<Self>(&content)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let payload = toml::to_string_pretty(self).context("failed to serialize config")?;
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
            pair_dictionary: myswitcher_core::PairDictionaryConfig {
                enabled: flags.pair_dictionary,
                strict: flags.pair_dictionary_strict,
            },
            noise_gate: myswitcher_core::NoiseGateConfig {
                enabled: flags.noise_gate,
            },
            learning_enabled: self.learning.enabled,
            auto_requires_dict_output: self.engine.auto_requires_dict_output,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
            replace_on_enter: true,
            auto_requires_dict_output: true,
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
            enabled: true,
            strict: false,
        }
    }
}

/// `[engine.noise_gate]`: regex-гейт шума Caramba (T2.2, реверс §3.3):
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
        Self { enabled: true }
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
            layout_switch_verify_timeout_ms: 250,
            layout_switch_num_retries: 3,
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
            auto_switch: true,
            min_auto_len: 3,
            correction_threshold: 1.4,
            confidence_margin: 1.0,
            enable_typo_fix: true,
            enable_case_fix: true,
            enable_yofication: true,
            allow_manual_in_terminal: true,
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
/// паритет Caramba — автомат с таймингами 100/300/750 мс).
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
            splitshift_min_gap_ms: 100,
            splitshift_hold_cancel_ms: 750,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Wayland method preference: auto, kde-dbus, sway-ipc, hyprland-ipc, evdev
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

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExceptionsConfig {
    pub words: Vec<String>,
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
    /// Singleshift (Д4): одиночный тап Shift (нажатие+отпускание без других
    /// клавиш в окне N мс) переключает раскладку последнего слова. Default
    /// off — семантика оригинала реверсом не восстановлена (см.
    /// docs/myswitcher-refactor-plan.md, Д4).
    pub singleshift: bool,
    /// Окно (мс), в течение которого после завершённого одиночного тапа
    /// ждём второй тап (конфликт с DoubleShift решается в его пользу — см.
    /// `SingleShiftDetector`): второй тап в окне отменяет одиночный, окно
    /// без второго тапа и других клавиш — конвертация последнего слова.
    pub singleshift_window_ms: u64,
    /// Переключение на EN при смене активного окна (T4.1, паритет Caramba
    /// `Feats.switch_to_en_on_focus`): при событии смены фокуса активная
    /// раскладка принудительно устанавливается в EnUs. Default off. Доступно
    /// только там, где событие фокуса существует — X11 (Wayland активное
    /// окно не отдаёт, см. `capabilities::wayland_capabilities`).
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
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            singleshift: false,
            singleshift_window_ms: 350,
            switch_to_en_on_focus: false,
            doubleshift_selection: true,
            double_shift_enabled: true,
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
            fs::create_dir_all(path)
                .with_context(|| format!("failed to create {}", path.display()))?;
        }
        Ok(())
    }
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

/// Атомарная запись файла (паттерн `CrashRecoveryManager::save_state`,
/// myswitcher-daemon/src/crash_recovery.rs:146-167): payload пишется во
/// временный файл в каталоге цели, fsync, затем rename поверх цели.
/// Читатель видит либо старый, либо полностью новый файл; обрыв процесса
/// не оставляет обрезанного конфига, а максимум — файл-сироту `.*.tmp-*`.
///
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
        let mut file = fs::File::create(&temp_path)
            .with_context(|| format!("failed to create temp file {}", temp_path.display()))?;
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
    load_json_or_default(path)
}

fn portable_root_from_env() -> Option<PathBuf> {
    std::env::var_os("MYSWITCHER_PORTABLE_ROOT").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::{AppConfig, DictionaryConfig};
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

    // --- Единый резолв флагов ------------------------------------------------

    #[test]
    fn effective_flags_resolve_engine_overrides() {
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
    }

    #[test]
    fn engine_config_carries_learning_flag() {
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
    fn engine_replace_on_enter_defaults_to_true() {
        let config = AppConfig::default();
        assert!(config.engine.replace_on_enter);

        // Поля нет в TOML — автозамена по Enter остаётся включённой.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(parsed.engine.replace_on_enter);

        let parsed: AppConfig = toml::from_str("[engine]\nreplace_on_enter = false\n")
            .expect("engine-only config must parse");
        assert!(!parsed.engine.replace_on_enter);
    }

    #[test]
    fn engine_pair_dictionary_defaults_to_enabled_non_strict() {
        // Секция отсутствует в TOML — T2.1: включено, не strict.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(parsed.engine.pair_dictionary.enabled);
        assert!(!parsed.engine.pair_dictionary.strict);
        assert!(!parsed.engine_config().pair_dictionary.strict);

        let parsed: AppConfig =
            toml::from_str("[engine.pair_dictionary]\nenabled = true\nstrict = true\n")
                .expect("pair_dictionary config must parse");
        parsed
            .validate()
            .expect("pair_dictionary config must validate");
        let engine = parsed.engine_config();
        assert!(engine.pair_dictionary.enabled);
        assert!(engine.pair_dictionary.strict);
    }

    #[test]
    fn engine_auto_requires_dict_output_defaults_true_and_reaches_engine() {
        // Секция отсутствует в TOML — K14: гейт словарного output включён.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(parsed.engine.auto_requires_dict_output);
        assert!(parsed.engine_config().auto_requires_dict_output);

        let off: AppConfig =
            toml::from_str("[engine]\nauto_requires_dict_output = false\n")
                .expect("auto_requires_dict_output config must parse");
        off.validate().expect("auto_requires_dict_output config must validate");
        assert!(!off.engine_config().auto_requires_dict_output);
    }

    #[test]
    fn engine_noise_gate_defaults_to_enabled() {
        // Секция отсутствует в TOML — T2.2: гейт шума включён.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(parsed.engine.noise_gate.enabled);
        assert!(parsed.engine_config().noise_gate.enabled);

        let parsed: AppConfig = toml::from_str("[engine.noise_gate]\nenabled = false\n")
            .expect("noise_gate config must parse");
        assert!(!parsed.engine_config().noise_gate.enabled);

        let parsed: AppConfig = toml::from_str("[engine.noise_gate]\nenabled = true\n")
            .expect("noise_gate config must parse");
        parsed.validate().expect("noise_gate config must validate");
        assert!(parsed.engine_config().noise_gate.enabled);
    }

    #[test]
    fn engine_timings_have_documented_defaults() {
        // Дефолты T1.4 (parity Caramba Feats).
        let timings = super::EngineTimings::default();
        assert_eq!(timings.layout_activation_to_backspaces_ms, 10);
        assert_eq!(timings.backspaces_to_retyping_ms, 5);
        assert_eq!(timings.per_char_delay_ms, 5);
        assert_eq!(timings.layout_switch_verify_timeout_ms, 250);
        assert_eq!(timings.layout_switch_num_retries, 3);
        assert_eq!(timings.layout_switch_retry_delay_ms, 50);

        // Секция [engine.timings] отсутствует в конфиге — применяются дефолты.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert_eq!(parsed.engine.timings, timings);
    }

    #[test]
    fn engine_timings_parse_from_toml() {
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
        assert_eq!(config.engine.timings.layout_activation_to_backspaces_ms, 12);
        assert_eq!(config.engine.timings.backspaces_to_retyping_ms, 7);
        assert_eq!(config.engine.timings.per_char_delay_ms, 2);
        assert_eq!(config.engine.timings.layout_switch_verify_timeout_ms, 400);
        assert_eq!(config.engine.timings.layout_switch_num_retries, 5);
        assert_eq!(config.engine.timings.layout_switch_retry_delay_ms, 25);
        config.validate().expect("timings config must validate");
    }

    #[test]
    fn engine_timings_partial_section_fills_defaults() {
        let raw = "[engine.timings]\nper_char_delay_ms = 9\n";
        let config: AppConfig = toml::from_str(raw).expect("partial timings must parse");
        assert_eq!(config.engine.timings.per_char_delay_ms, 9);
        assert_eq!(
            config.engine.timings.layout_switch_verify_timeout_ms,
            super::EngineTimings::default().layout_switch_verify_timeout_ms
        );
    }

    // --- T4.2: профили приложений (персональные задержки) -------------------

    #[test]
    fn app_profiles_default_to_empty_list() {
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
    }

    #[test]
    fn app_profiles_parse_from_toml_tables() {
        let raw = r#"
[[app_profiles]]
match = "kitty"
injection_delay_ms = 20
layout_switch_delay_ms = 15

[[app_profiles]]
match = "jetbrains-idea"
injection_delay_ms = 30
layout_switch_delay_ms = 45
"#;
        let config: AppConfig = toml::from_str(raw).expect("app_profiles config must parse");
        assert_eq!(config.app_profiles.len(), 2);
        assert_eq!(config.app_profiles[0].r#match, "kitty");
        assert_eq!(config.app_profiles[0].injection_delay_ms, 20);
        assert_eq!(config.app_profiles[0].layout_switch_delay_ms, 15);
        assert_eq!(config.app_profiles[1].r#match, "jetbrains-idea");
        assert_eq!(config.app_profiles[1].injection_delay_ms, 30);
        assert_eq!(config.app_profiles[1].layout_switch_delay_ms, 45);
        config.validate().expect("app_profiles config must validate");
    }

    #[test]
    fn app_profiles_parse_inline_array_of_tables() {
        let raw = r#"app_profiles = [{ match = "kitty", injection_delay_ms = 20, layout_switch_delay_ms = 15 }]"#;
        let config: AppConfig = toml::from_str(raw).expect("inline app_profiles must parse");
        assert_eq!(config.app_profiles.len(), 1);
        assert_eq!(config.app_profiles[0].r#match, "kitty");
        assert_eq!(config.app_profiles[0].injection_delay_ms, 20);
        assert_eq!(config.app_profiles[0].layout_switch_delay_ms, 15);
    }

    #[test]
    fn app_profile_round_trips_through_toml() {
        let config = AppConfig {
            app_profiles: vec![super::AppProfile {
                r#match: "kitty".to_string(),
                injection_delay_ms: 20,
                layout_switch_delay_ms: 15,
            }],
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
    fn app_profile_matches_window_class_and_app_name_substrings() {
        // Матч — подстрока window_class/app_name, сравнение без регистра.
        let profile = super::AppProfile {
            r#match: "kitty".to_string(),
            injection_delay_ms: 20,
            layout_switch_delay_ms: 15,
        };
        assert!(profile.matches_window(Some("kitty"), None));
        assert!(profile.matches_window(Some("Kitty"), None));
        assert!(profile.matches_window(Some("org.kitty.kitty"), None));
        assert!(profile.matches_window(None, Some("kitty-term")));
        assert!(profile.matches_window(Some("Alacritty"), Some("kitty")));
        // Совпадения нет — профиль не применяется.
        assert!(!profile.matches_window(Some("alacritty"), Some("Alacritty")));
        assert!(!profile.matches_window(None, None));
        // Пустой (и из одних пробелов) матч не матчится ни с чем.
        for empty in ["", "   "] {
            let profile = super::AppProfile {
                r#match: empty.to_string(),
                injection_delay_ms: 20,
                layout_switch_delay_ms: 15,
            };
            assert!(!profile.matches_window(Some("anything"), Some("anything")));
        }
    }

    #[test]
    fn matching_app_profile_prefers_first_declared_match() {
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
    fn validate_rejects_zero_layout_switch_verify_timeout() {
        let mut config = AppConfig::default();
        config.engine.timings.layout_switch_verify_timeout_ms = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn hotkey_timings_have_documented_defaults() {
        // Дефолты T1.5 (паритет Caramba 100/300/750 мс).
        let timings = super::HotkeyTimings::default();
        assert_eq!(timings.splitshift_window_ms, 300);
        assert_eq!(timings.splitshift_min_gap_ms, 100);
        assert_eq!(timings.splitshift_hold_cancel_ms, 750);

        // Секция [hotkeys.timings] отсутствует в конфиге — применяются дефолты.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert_eq!(parsed.hotkeys.timings, timings);
    }

    #[test]
    fn hotkey_timings_parse_from_toml() {
        let raw = r#"
[hotkeys.timings]
splitshift_window_ms = 400
splitshift_min_gap_ms = 80
splitshift_hold_cancel_ms = 900
"#;
        let config: AppConfig = toml::from_str(raw).expect("hotkey timings config must parse");
        assert_eq!(config.hotkeys.timings.splitshift_window_ms, 400);
        assert_eq!(config.hotkeys.timings.splitshift_min_gap_ms, 80);
        assert_eq!(config.hotkeys.timings.splitshift_hold_cancel_ms, 900);
        config.validate().expect("hotkey timings config must validate");
    }

    #[test]
    fn hotkey_timings_partial_section_fills_defaults() {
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
    fn validate_rejects_zero_splitshift_timings() {
        let mut config = AppConfig::default();
        config.hotkeys.timings.splitshift_window_ms = 0;
        assert!(config.validate().is_err());

        let mut config = AppConfig::default();
        config.hotkeys.timings.splitshift_min_gap_ms = 0;
        assert!(config.validate().is_err());

        let mut config = AppConfig::default();
        config.hotkeys.timings.splitshift_hold_cancel_ms = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_min_gap_above_splitshift_window() {
        // min_gap > window делает жест невозможным: пауза не может быть
        // одновременно >= min_gap и <= window.
        let mut config = AppConfig::default();
        config.hotkeys.timings.splitshift_min_gap_ms = 301;
        config.hotkeys.timings.splitshift_window_ms = 300;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_invalid_engine_override_threshold() {
        let mut config = AppConfig::default();
        config.engine.correction_threshold = Some(0.0);
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_rejects_telemetry_enablement() {
        let mut config = AppConfig::default();
        config.privacy.telemetry_enabled = true;
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_accepts_documented_debug_levels() {
        for level in ["trace", "debug", "info", "warn", "error", "off"] {
            let mut config = AppConfig::default();
            config.debug.level = level.to_string();
            assert!(config.validate().is_ok(), "level {level} must be accepted");
        }
    }

    #[test]
    fn validate_rejects_unknown_debug_level() {
        let mut config = AppConfig::default();
        config.debug.level = "verbose".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn validate_accepts_wayland_methods_supported_by_platform() {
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
        let mut config = AppConfig::default();
        config.backend.wayland_method = "vmware".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn legacy_x11_wayland_sections_are_ignored() {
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
    }

    #[test]
    fn dictionaries_section_parses() {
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
    }

    #[test]
    fn resolved_dict_path_anchors_relative_paths_to_data_dir() {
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
    fn sounds_default_is_disabled_with_volume_70() {
        // Секция [sounds] отсутствует в TOML — T2.6: выключено, громкость 70.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(!parsed.sounds.enabled);
        assert_eq!(parsed.sounds.volume, 70);
        assert_eq!(parsed.sounds.sound_path, None);
    }

    #[test]
    fn sounds_section_parses_and_flag_toggles() {
        let raw = "[sounds]\nenabled = true\nvolume = 35\nsound_path = \"/tmp/click.wav\"\n";
        let config: AppConfig = toml::from_str(raw).expect("sounds config must parse");
        assert!(config.sounds.enabled);
        assert_eq!(config.sounds.volume, 35);
        assert_eq!(
            config.sounds.sound_path,
            Some(PathBuf::from("/tmp/click.wav"))
        );
        config.validate().expect("sounds config must validate");

        let off: AppConfig = toml::from_str("[sounds]\nenabled = false\n")
            .expect("disabled sounds config must parse");
        assert!(!off.sounds.enabled);
        // Флаг по умолчанию выключен: секция без enabled тоже даёт false.
        let implicit: AppConfig =
            toml::from_str("[sounds]\nvolume = 70\n").expect("implicit sounds config must parse");
        assert!(!implicit.sounds.enabled);
    }

    #[test]
    fn validate_rejects_volume_above_100() {
        let mut config = AppConfig::default();
        config.sounds.volume = 101;
        assert!(config.validate().is_err());
        config.sounds.volume = 100;
        assert!(config.validate().is_ok());
        config.sounds.volume = 0;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn notifications_default_is_disabled_with_4000_ms_timeout() {
        // Секция [notifications] отсутствует в TOML — K4: выключено по
        // умолчанию (попап сопровождает только ручные конвертации), 4000 мс
        // (паритет Caramba SwitchingNotification).
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(!parsed.notifications.enabled);
        assert_eq!(parsed.notifications.timeout_ms, 4000);
    }

    #[test]
    fn notifications_section_parses_and_flag_toggles() {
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
    fn validate_rejects_zero_and_overflowing_notification_timeout() {
        let mut config = AppConfig::default();
        config.notifications.timeout_ms = 0;
        assert!(config.validate().is_err());

        let mut config = AppConfig::default();
        config.notifications.timeout_ms = i32::MAX as u64 + 1;
        assert!(config.validate().is_err());
        config.notifications.timeout_ms = i32::MAX as u64;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn features_singleshift_defaults_to_off() {
        // Секция [features] отсутствует в TOML — Д4: singleshift выключен,
        // окно ожидания второго тапа — 350 мс.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(!parsed.features.singleshift);
        assert_eq!(parsed.features.singleshift_window_ms, 350);

        let on: AppConfig = toml::from_str("[features]\nsingleshift = true\n")
            .expect("features config must parse");
        assert!(on.features.singleshift);
        assert_eq!(on.features.singleshift_window_ms, 350);
        on.validate().expect("features config must validate");

        let custom: AppConfig =
            toml::from_str("[features]\nsingleshift_window_ms = 500\n")
                .expect("features window config must parse");
        assert_eq!(custom.features.singleshift_window_ms, 500);
        custom.validate().expect("features config must validate");
    }

    #[test]
    fn features_switch_to_en_on_focus_defaults_to_off() {
        // Секция [features] отсутствует в TOML — паритет Caramba: флаг
        // выключен, смена фокуса только сбрасывает слово (T4.1).
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(!parsed.features.switch_to_en_on_focus);

        let on: AppConfig =
            toml::from_str("[features]\nswitch_to_en_on_focus = true\n")
                .expect("features config must parse");
        assert!(on.features.switch_to_en_on_focus);
        on.validate().expect("features config must validate");
    }

    #[test]
    fn features_doubleshift_selection_defaults_to_on() {
        // Секция [features] отсутствует в TOML — K10: DoubleShift над
        // выделением конвертирует выделение (паритет Caramba), флаг включён.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(parsed.features.doubleshift_selection);

        let on: AppConfig =
            toml::from_str("[features]\ndoubleshift_selection = true\n")
                .expect("features config must parse");
        assert!(on.features.doubleshift_selection);
        on.validate().expect("features config must validate");

        // Выключенный флаг возвращает жесту классическое поведение: всегда
        // конвертация последнего слова.
        let off: AppConfig =
            toml::from_str("[features]\ndoubleshift_selection = false\n")
                .expect("features config must parse");
        assert!(!off.features.doubleshift_selection);
        off.validate().expect("features config must validate");
    }

    #[test]
    fn features_double_shift_enabled_defaults_to_on() {
        // Секция [features] отсутствует в TOML — K15: жест DoubleShift
        // включён, тапы Shift обслуживаются стейт-машиной.
        let parsed: AppConfig = toml::from_str("").expect("empty config must parse");
        assert!(parsed.features.double_shift_enabled);

        let on: AppConfig =
            toml::from_str("[features]\ndouble_shift_enabled = true\n")
                .expect("features config must parse");
        assert!(on.features.double_shift_enabled);
        on.validate().expect("features config must validate");

        // Выключенный флаг (K15): жест не трекается вовсе, Shift — обычный
        // модификатор.
        let off: AppConfig =
            toml::from_str("[features]\ndouble_shift_enabled = false\n")
                .expect("features config must parse");
        assert!(!off.features.double_shift_enabled);
        off.validate().expect("features config must validate");
    }

    #[test]
    fn features_section_round_trips_through_toml() {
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
