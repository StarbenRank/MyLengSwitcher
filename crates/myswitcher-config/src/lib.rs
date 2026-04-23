use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use directories::ProjectDirs;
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
    pub x11: X11Config,
    pub wayland: WaylandConfig,
    pub exceptions: ExceptionsConfig,
    pub learning: LearningConfig,
    pub privacy: PrivacyConfig,
    pub tiny_nn: TinyModelConfig,
    pub debug: DebugConfig,
    pub sounds: SoundConfig,
    pub gui: GuiConfig,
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
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }

        let payload = toml::to_string_pretty(self).context("failed to serialize config")?;
        fs::write(path, payload).with_context(|| format!("failed to write {}", path.display()))
    }

    pub fn engine_config(&self) -> EngineConfig {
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
            enable_typo_fix: self
                .engine
                .enable_typo_fix
                .unwrap_or(self.general.enable_typo_fix),
            enable_case_fix: self
                .engine
                .enable_case_fix
                .unwrap_or(self.general.enable_case_fix),
            enable_yofication: self
                .engine
                .enable_yofication
                .unwrap_or(self.general.enable_yofication),
            allow_manual_in_terminal: self
                .engine
                .allow_manual_in_terminal
                .unwrap_or(self.general.allow_manual_in_terminal),
            tiny_nn: self.tiny_nn.clone(),
        }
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
        let x11_method = self.backend.x11_method.trim().to_ascii_lowercase();
        let tiny_mode = self.tiny_nn.mode.trim().to_ascii_lowercase();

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
            matches!(tiny_mode.as_str(), "assist"),
            "tiny_nn.mode supports only \"assist\""
        );
        anyhow::ensure!(
            matches!(
                wayland_method.as_str(),
                "auto"
                    | "kde-dbus"
                    | "kde_dbus"
                    | "sway-ipc"
                    | "sway_ipc"
                    | "hyprland-ipc"
                    | "hyprland_ipc"
                    | "evdev"
            ),
            "backend.wayland_method must be one of: auto, kde-dbus, sway-ipc, hyprland-ipc, evdev"
        );
        anyhow::ensure!(
            matches!(x11_method.as_str(), "auto" | "xkb" | "xrecord"),
            "backend.x11_method must be one of: auto, xkb, xrecord"
        );
        anyhow::ensure!(
            self.backend.kde_dbus_service.is_empty()
                || self.backend.kde_dbus_service.starts_with("org.kde."),
            "backend.kde_dbus_service must point to KDE keyboard DBus service"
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

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct EngineSection {
    pub min_auto_len: Option<usize>,
    pub correction_threshold: Option<f32>,
    pub confidence_margin: Option<f32>,
    pub enable_typo_fix: Option<bool>,
    pub enable_case_fix: Option<bool>,
    pub enable_yofication: Option<bool>,
    pub allow_manual_in_terminal: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DictionaryConfig {
    pub enable_external_dicts: bool,
    pub max_dict_words: usize,
    pub dict_path: String,
}

impl Default for DictionaryConfig {
    fn default() -> Self {
        Self {
            enable_external_dicts: true,
            max_dict_words: 10000,
            dict_path: "dictionaries".to_string(),
        }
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
pub struct HotkeyConfig {
    pub toggle_auto: String,
    pub convert_last_word: String,
    pub convert_selection: String,
    pub switch_layout: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            toggle_auto: "Ctrl+Shift+Space".to_string(),
            convert_last_word: "DoubleShift".to_string(),
            convert_selection: "Ctrl+Pause".to_string(),
            switch_layout: "Alt+Shift".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendConfig {
    #[serde(default = "default_backend_mode")]
    pub mode: BackendMode,
    pub enable_evdev: bool,
    pub enable_x11: bool,
    pub enable_wayland: bool,
    /// Wayland method preference: auto, kde-dbus, sway-ipc, hyprland-ipc, evdev
    #[serde(default = "default_wayland_method")]
    pub wayland_method: String,
    /// X11 method preference: auto, xrecord, xkb
    #[serde(default = "default_x11_method")]
    pub x11_method: String,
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

fn default_x11_method() -> String {
    "auto".to_string()
}

fn default_kde_dbus_service() -> String {
    "org.kde.keyboard".to_string()
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            mode: BackendMode::Evdev,
            enable_evdev: true,
            enable_x11: true,
            enable_wayland: true,
            wayland_method: "auto".to_string(),
            x11_method: "auto".to_string(),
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct X11Config {
    pub prefer_xkb: bool,
    pub query_active_window: bool,
}

impl Default for X11Config {
    fn default() -> Self {
        Self {
            prefer_xkb: true,
            query_active_window: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WaylandConfig {
    pub prefer_kde_dbus: bool,
    pub prefer_sway_ipc: bool,
    pub prefer_hyprland_ipc: bool,
    pub allow_generic_manual_mode: bool,
}

impl Default for WaylandConfig {
    fn default() -> Self {
        Self {
            prefer_kde_dbus: true,
            prefer_sway_ipc: true,
            prefer_hyprland_ipc: true,
            allow_generic_manual_mode: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendMode {
    StdinDemo,
    Evdev,
    X11,
    Wayland,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebugConfig {
    pub level: String,
    pub log_to_file: bool,
}

impl Default for DebugConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            log_to_file: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SoundConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguage {
    #[default]
    English,
    Russian,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GuiConfig {
    pub language: UiLanguage,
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

pub fn save_json<T>(path: &Path, value: &T) -> Result<()>
where
    T: Serialize,
{
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }

    let payload = serde_json::to_string_pretty(value).context("failed to serialize json")?;
    fs::write(path, payload).with_context(|| format!("failed to write {}", path.display()))
}

pub fn load_learning(path: &Path) -> Result<LearningStore> {
    load_json_or_default(path)
}

fn portable_root_from_env() -> Option<PathBuf> {
    std::env::var_os("MYSWITCHER_PORTABLE_ROOT").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::AppConfig;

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
}
