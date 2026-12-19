//! GUI-only persisted state (`<state_dir>/gui_state.toml`: close_to_tray,
//! start_minimized, onboarding_done, last_screen, window size), separate from
//! the protected `assets/default-config.toml` schema.
//!
//! Note: `myswitcher-gui` has no direct `serde`/`toml` dependencies in its
//! `Cargo.toml`, so the small flat TOML document is (de)serialized manually
//! with the standard library. The on-disk format is plain TOML and remains
//! compatible with a future serde/toml rewrite.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

/// File name of the GUI-only state file inside the state directory.
pub const GUI_STATE_FILE_NAME: &str = "gui_state.toml";

/// GUI-only persisted state. Never part of `AppConfig`.
#[derive(Debug, Clone, PartialEq)]
pub struct GuiState {
    /// Closing the window hides it to the tray instead of quitting.
    pub close_to_tray: bool,
    /// Start minimized in the tray when launched at login.
    pub start_minimized: bool,
    /// Whether the first-run onboarding wizard has been completed/skipped.
    pub onboarding_done: bool,
    /// Last visible screen identifier.
    pub last_screen: String,
    /// Last window width in logical pixels.
    pub window_width: Option<f32>,
    /// Last window height in logical pixels.
    pub window_height: Option<f32>,
}

impl Default for GuiState {
    fn default() -> Self {
        Self {
            close_to_tray: true,
            start_minimized: true,
            onboarding_done: false,
            last_screen: "home".to_string(),
            window_width: None,
            window_height: None,
        }
    }
}

/// Path of the GUI state file inside an explicit state directory.
pub fn state_path_in(state_dir: &Path) -> PathBuf {
    state_dir.join(GUI_STATE_FILE_NAME)
}

/// Loads GUI state from `path`. A missing, unreadable or corrupt file yields
/// [`GuiState::default`] without touching the file on disk.
pub fn load(path: &Path) -> GuiState {
    match fs::read_to_string(path) {
        Ok(content) => parse_state(&content).unwrap_or_default(),
        Err(_) => GuiState::default(),
    }
}

impl GuiState {
    /// Atomically saves this state to `path`, creating parent directories.
    pub fn save(&self, path: &Path) -> Result<()> {
        let payload = serialize_state(self);
        write_atomic(path, &payload)
    }
}

fn escape_toml_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn serialize_f32(value: f32) -> String {
    // Always include a decimal point so TOML parses it as a float.
    let text = format!("{value}");
    if text.contains('.') || text.contains('e') || text.contains('E') {
        text
    } else {
        format!("{text}.0")
    }
}

fn serialize_state(state: &GuiState) -> String {
    let mut out = String::new();
    out.push_str(&format!("close_to_tray = {}\n", state.close_to_tray));
    out.push_str(&format!("start_minimized = {}\n", state.start_minimized));
    out.push_str(&format!("onboarding_done = {}\n", state.onboarding_done));
    out.push_str(&format!(
        "last_screen = \"{}\"\n",
        escape_toml_string(&state.last_screen)
    ));
    if let Some(width) = state.window_width {
        if width.is_finite() {
            out.push_str(&format!("window_width = {}\n", serialize_f32(width)));
        }
    }
    if let Some(height) = state.window_height {
        if height.is_finite() {
            out.push_str(&format!("window_height = {}\n", serialize_f32(height)));
        }
    }
    out
}

/// Removes an unquoted `#` comment from a TOML value.
fn strip_inline_comment(value: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in value.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
        } else if ch == '"' {
            in_string = true;
        } else if ch == '#' {
            return value[..idx].trim_end();
        }
    }
    value.trim_end()
}

fn parse_toml_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
        return None;
    }
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            if ch == '"' {
                return None;
            }
            out.push(ch);
            continue;
        }
        let escape = chars.next()?;
        match escape {
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'u' | 'U' => {
                let digits = if escape == 'u' { 4 } else { 8 };
                let mut hex = String::new();
                for _ in 0..digits {
                    hex.push(chars.next()?);
                }
                let code = u32::from_str_radix(&hex, 16).ok()?;
                out.push(char::from_u32(code)?);
            }
            _ => return None,
        }
    }
    Some(out)
}

fn parse_toml_f32(raw: &str) -> Option<f32> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let value: f32 = raw.parse().ok()?;
    if value.is_finite() {
        Some(value)
    } else {
        None
    }
}

/// Parses the flat TOML state document. Returns `None` on any syntax or type
/// error so the caller falls back to defaults; unknown keys are ignored.
fn parse_state(content: &str) -> Option<GuiState> {
    let mut state = GuiState::default();
    let mut saw_key = false;
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            // Tables are not part of the schema: reject as corrupt.
            return None;
        }
        let (key, value) = line.split_once('=')?;
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        let value = strip_inline_comment(value).trim();
        saw_key = true;
        match key {
            "close_to_tray" => state.close_to_tray = parse_toml_bool(value)?,
            "start_minimized" => state.start_minimized = parse_toml_bool(value)?,
            "onboarding_done" => state.onboarding_done = parse_toml_bool(value)?,
            "last_screen" => state.last_screen = parse_toml_string(value)?,
            "window_width" => state.window_width = Some(parse_toml_f32(value)?),
            "window_height" => state.window_height = Some(parse_toml_f32(value)?),
            _ => {}
        }
    }
    if !saw_key && !content.trim().is_empty() {
        return None;
    }
    Some(state)
}

fn write_atomic(path: &Path, payload: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;
    if parent != Path::new(".") {
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to restrict state directory {}", parent.display()))?;
    }

    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp_path = parent.join(format!(
        ".{file_name}.tmp-{}-{nonce}",
        std::process::id()
    ));

    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp_path)
            .with_context(|| format!("failed to create temp file {}", temp_path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to restrict temp file {}", temp_path.display()))?;
        file.write_all(payload.as_bytes())
            .with_context(|| format!("failed to write temp file {}", temp_path.display()))?;
        if !payload.ends_with('\n') {
            file.write_all(b"\n")
                .with_context(|| format!("failed to write temp file {}", temp_path.display()))?;
        }
        file.flush().context("failed to flush temp file")?;
        file.sync_all().context("failed to sync temp file")?;
    }

    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error).with_context(|| {
            format!(
                "failed to rename {} -> {}",
                temp_path.display(),
                path.display()
            )
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-state-{tag}-{}-{nonce}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn state_path_in_uses_gui_state_toml() {
        assert_eq!(
            state_path_in(Path::new("/tmp/state-example")),
            PathBuf::from("/tmp/state-example/gui_state.toml")
        );
    }

    #[test]
    fn defaults_match_spec() {
        let state = GuiState::default();
        assert!(state.close_to_tray);
        assert!(state.start_minimized);
        assert!(!state.onboarding_done);
        assert_eq!(state.last_screen, "home");
        assert_eq!(state.window_width, None);
        assert_eq!(state.window_height, None);
    }

    #[test]
    fn missing_file_loads_defaults_without_creating_file() {
        let dir = temp_dir("missing");
        let path = state_path_in(&dir);
        assert_eq!(load(&path), GuiState::default());
        assert!(!path.exists(), "load must not create the state file");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn roundtrip_preserves_all_fields() {
        let dir = temp_dir("roundtrip");
        let path = state_path_in(&dir);
        let state = GuiState {
            close_to_tray: false,
            start_minimized: false,
            onboarding_done: true,
            last_screen: "advanced".to_string(),
            window_width: Some(812.5),
            window_height: Some(640.0),
        };
        state.save(&path).expect("save");
        assert_eq!(load(&path), state);

        // Minimal state with no window size also round-trips.
        let minimal = GuiState {
            close_to_tray: true,
            start_minimized: false,
            onboarding_done: true,
            last_screen: "diagnostics".to_string(),
            window_width: None,
            window_height: None,
        };
        minimal.save(&path).expect("save minimal");
        assert_eq!(load(&path), minimal);

        let content = fs::read_to_string(&path).expect("read state");
        assert!(content.ends_with('\n'));
        assert!(content.contains("last_screen = \"diagnostics\""));
        assert!(!content.contains("window_width"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_creates_parent_directories_atomically() {
        let dir = temp_dir("mkdir");
        let path = state_path_in(&dir.join("nested").join("state"));
        GuiState::default().save(&path).expect("save");
        assert!(path.is_file());
        let leftover_tmp = fs::read_dir(path.parent().unwrap())
            .expect("read state dir")
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".tmp-"));
        assert!(!leftover_tmp, "temp file left after atomic save");
        assert_eq!(load(&path), GuiState::default());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_or_wrong_type_file_falls_back_to_defaults_and_is_not_overwritten() {
        let dir = temp_dir("corrupt");
        let path = state_path_in(&dir);

        for corrupt in [
            "this is not toml",
            "close_to_tray = maybe\n",
            "last_screen = 42\n",
            "[table]\nclose_to_tray = false\n",
            "window_width = \"wide\"\n",
        ] {
            fs::write(&path, corrupt).expect("write corrupt");
            assert_eq!(load(&path), GuiState::default(), "corrupt: {corrupt:?}");
            assert_eq!(
                fs::read_to_string(&path).expect("read corrupt"),
                corrupt,
                "load must not overwrite the file"
            );
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn partial_file_uses_defaults_for_missing_fields_and_ignores_unknown_keys() {
        let dir = temp_dir("partial");
        let path = state_path_in(&dir);
        fs::write(
            &path,
            "# comment\nlast_screen = \"features\" # inline\nfuture_key = true\n",
        )
        .expect("write partial");
        let loaded = load(&path);
        assert_eq!(loaded.last_screen, "features");
        assert_eq!(loaded, GuiState {
            last_screen: "features".to_string(),
            ..GuiState::default()
        });
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn strings_with_special_characters_roundtrip() {
        let dir = temp_dir("escape");
        let path = state_path_in(&dir);
        let state = GuiState {
            last_screen: "weird # \"screen\" \\ path".to_string(),
            ..GuiState::default()
        };
        state.save(&path).expect("save");
        assert_eq!(load(&path), state);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_uses_private_modes_for_state_file_and_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("perms");
        let state_dir = dir.join("state");
        let path = state_path_in(&state_dir);
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o755))
            .expect("make state dir permissive");
        fs::write(&path, "stale = true\n").expect("seed stale state");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
            .expect("make stale state permissive");

        GuiState::default().save(&path).expect("save");

        let mode = |path: &Path| {
            fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&state_dir), 0o700, "state dir must be 0700");
        assert_eq!(mode(&path), 0o600, "state file must be 0600");
        assert_eq!(load(&path), GuiState::default());
        let leftover_tmp = fs::read_dir(&state_dir)
            .expect("read state dir")
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".tmp-"));
        assert!(!leftover_tmp, "temp file left after atomic save");
        fs::remove_dir_all(&dir).ok();
    }
}
