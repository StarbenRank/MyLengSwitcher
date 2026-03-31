use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use myswitcher_core::{EngineConfig, ExceptionSet, LearningStore};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub hotkeys: HotkeyConfig,
    pub backend: BackendConfig,
    pub exceptions: ExceptionsConfig,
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
        toml::from_str(&content)
            .with_context(|| format!("failed to parse config {}", path.display()))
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
            min_auto_len: self.general.min_auto_len,
            correction_threshold: self.general.correction_threshold,
            confidence_margin: self.general.confidence_margin,
            enable_typo_fix: self.general.enable_typo_fix,
            enable_case_fix: self.general.enable_case_fix,
            enable_yofication: self.general.enable_yofication,
        }
    }

    pub fn exception_set(&self) -> ExceptionSet {
        ExceptionSet {
            words: self.exceptions.words.clone(),
            apps: self.exceptions.apps.clone(),
            abbreviations: self.exceptions.abbreviations.clone(),
        }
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
            convert_last_word: "Pause".to_string(),
            convert_selection: "Ctrl+Pause".to_string(),
            switch_layout: "Alt+Shift".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackendConfig {
    pub mode: BackendMode,
    pub enable_evdev: bool,
    pub enable_x11: bool,
    pub enable_wayland: bool,
    pub monitored_devices: Vec<String>,
    pub excluded_window_classes: Vec<String>,
    pub socket_path: Option<PathBuf>,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            mode: BackendMode::Evdev,
            enable_evdev: true,
            enable_x11: true,
            enable_wayland: true,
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
    Wayland,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExceptionsConfig {
    pub words: Vec<String>,
    pub apps: Vec<String>,
    pub abbreviations: Vec<String>,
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
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub log_dir: PathBuf,
    pub socket_path: PathBuf,
    pub config_path: PathBuf,
    pub learning_path: PathBuf,
    pub stats_path: PathBuf,
}

impl AppPaths {
    pub fn resolve() -> Result<Self> {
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
            socket_path: state_dir.join("myswitcherd.sock"),
            config_path: config_dir.join("config.toml"),
            learning_path: data_dir.join("learning.json"),
            stats_path: state_dir.join("stats.json"),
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
