//! XDG autostart entry management for the GUI
//! (`$XDG_CONFIG_HOME/autostart/myswitcher-gui.desktop`, `--minimized`).
//!
//! The entry starts the GUI minimized in the tray on login. All file-system
//! helpers are parameterized by the XDG config base directory (`*_in`) so
//! they can be tested hermetically in temporary directories.


use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

/// File name of the GUI autostart desktop entry.
pub const AUTOSTART_FILE_NAME: &str = "myswitcher-gui.desktop";

/// Current user's XDG config home (`$XDG_CONFIG_HOME` or `$HOME/.config`).
pub fn config_home_dir() -> Option<PathBuf> {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg));
        }
    }
    env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".config"))
}

/// Autostart entry path inside an explicit XDG config base directory.
pub fn autostart_path_in(base_config_dir: &Path) -> PathBuf {
    base_config_dir
        .join("autostart")
        .join(AUTOSTART_FILE_NAME)
}

/// Autostart entry path for the current user.
pub fn autostart_path() -> Option<PathBuf> {
    config_home_dir().map(|base| autostart_path_in(&base))
}

/// Quotes one `Exec` argument according to the freedesktop Desktop Entry
/// specification: quote with double quotes when the value contains spaces or
/// reserved characters; inside quotes escape `"`, `` ` ``, `$` and `\`;
/// literal `%` is doubled to avoid field-code expansion.
fn quote_exec_arg(arg: &str) -> String {
    let needs_quote = arg.is_empty()
        || arg.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '\'' | '\\' | '$' | '`' | ';' | '&' | '|' | '<' | '>' | '(' | ')'
                        | '*' | '?' | '#' | '~' | '%'
                )
        });
    let escaped = if needs_quote {
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        for ch in arg.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '`' => out.push_str("\\`"),
                '$' => out.push_str("\\$"),
                '%' => out.push_str("%%"),
                other => out.push(other),
            }
        }
        out.push('"');
        out
    } else {
        arg.replace('%', "%%")
    };
    escaped
}

/// Builds the contents of the GUI autostart `.desktop` entry.
pub fn autostart_desktop_entry(exec_path: &Path) -> String {
    let exec = quote_exec_arg(&exec_path.to_string_lossy());
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Name=MySwitcher\n\
Comment=Keyboard layout auto-switcher\n\
Exec={exec} --minimized\n\
Icon=myswitcher\n\
Terminal=false\n\
X-GNOME-Autostart-enabled=true\n"
    )
}

/// Returns whether an autostart entry at `path` exists and is enabled.
pub fn is_enabled_at(path: &Path) -> bool {
    match fs::read_to_string(path) {
        Ok(content) => {
            let has_section = content
                .lines()
                .any(|line| line.trim() == "[Desktop Entry]");
            let enabled = content
                .lines()
                .any(|line| line.trim() == "X-GNOME-Autostart-enabled=true");
            let hidden = content
                .lines()
                .any(|line| line.trim() == "Hidden=true");
            has_section && enabled && !hidden
        }
        Err(_) => false,
    }
}

/// Atomically writes `payload` to `path` (temp file in the same directory,
/// fsync, rename over target), creating parent directories as needed.
fn write_atomic(path: &Path, payload: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create {}", parent.display()))?;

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

/// Enables autostart by writing the desktop entry at `path`.
pub fn enable_at(path: &Path, exec_path: &Path) -> Result<()> {
    let mut entry = autostart_desktop_entry(exec_path);
    if !entry.ends_with('\n') {
        entry.push('\n');
    }
    write_atomic(path, &entry)
}

/// Disables autostart by removing the desktop entry at `path` if present.
pub fn disable_at(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .with_context(|| format!("failed to remove autostart entry {}", path.display())),
    }
}

/// Returns whether the current user's GUI autostart entry is enabled.
pub fn is_enabled() -> bool {
    autostart_path().map(|path| is_enabled_at(&path)).unwrap_or(false)
}

/// Enables autostart for the current user with an explicit executable path.
pub fn enable_with_exec(exec_path: &Path) -> Result<()> {
    let path = autostart_path()
        .ok_or_else(|| anyhow::anyhow!("neither XDG_CONFIG_HOME nor HOME is set"))?;
    enable_at(&path, exec_path)
}

/// Enables autostart for the current user, using the running executable.
pub fn enable() -> Result<()> {
    let exe = env::current_exe().context("failed to resolve current executable")?;
    enable_with_exec(&exe)
}

/// Disables autostart for the current user.
pub fn disable() -> Result<()> {
    let path = autostart_path()
        .ok_or_else(|| anyhow::anyhow!("neither XDG_CONFIG_HOME nor HOME is set"))?;
    disable_at(&path)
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
        let dir = env::temp_dir().join(format!(
            "myswitcher-gui-autostart-{tag}-{}-{nonce}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn autostart_path_in_resolves_under_config_base() {
        let base = Path::new("/tmp/xdg-config-example");
        assert_eq!(
            autostart_path_in(base),
            PathBuf::from("/tmp/xdg-config-example/autostart/myswitcher-gui.desktop")
        );
    }

    #[test]
    fn desktop_entry_contains_required_keys_and_minimized_flag() {
        let entry = autostart_desktop_entry(Path::new("/usr/bin/myswitcher-gui"));
        assert!(entry.starts_with("[Desktop Entry]\n"));
        assert!(entry.ends_with('\n'));
        assert!(entry.contains("Type=Application\n"));
        assert!(entry.contains("Name=MySwitcher\n"));
        assert!(entry.contains("Exec=/usr/bin/myswitcher-gui --minimized\n"));
        assert!(entry.contains("Icon=myswitcher\n"));
        assert!(entry.contains("Terminal=false\n"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true\n"));
    }

    #[test]
    fn desktop_entry_quotes_exec_path_with_spaces() {
        let entry =
            autostart_desktop_entry(Path::new("/home/user/My Apps/My Switcher/myswitcher-gui"));
        assert!(
            entry.contains("Exec=\"/home/user/My Apps/My Switcher/myswitcher-gui\" --minimized\n"),
            "entry was: {entry}"
        );
    }

    #[test]
    fn desktop_entry_escapes_quotes_and_reserved_chars() {
        let entry = autostart_desktop_entry(Path::new("/tmp/a\"b$c%20d/myswitcher"));
        assert!(
            entry.contains("Exec=\"/tmp/a\\\"b\\$c%%20d/myswitcher\" --minimized\n"),
            "entry was: {entry}"
        );
    }

    #[test]
    fn enable_creates_file_and_is_enabled() {
        let base = temp_dir("enable");
        let path = autostart_path_in(&base);
        assert!(!path.exists());
        assert!(!is_enabled_at(&path));

        enable_at(&path, Path::new("/opt/myswitcher/myswitcher-gui")).expect("enable");
        assert!(path.is_file());
        assert!(is_enabled_at(&path));
        let content = fs::read_to_string(&path).expect("read entry");
        assert!(content.contains("--minimized"));
        assert!(content.ends_with('\n'));

        // No temp files left behind.
        let leftovers: Vec<_> = fs::read_dir(base.join("autostart"))
            .expect("read autostart dir")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn disable_removes_file_and_is_idempotent() {
        let base = temp_dir("disable");
        let path = autostart_path_in(&base);
        enable_at(&path, Path::new("/opt/myswitcher/myswitcher-gui")).expect("enable");
        assert!(is_enabled_at(&path));

        disable_at(&path).expect("disable");
        assert!(!path.exists());
        assert!(!is_enabled_at(&path));

        // Disabling a missing entry is a no-op.
        disable_at(&path).expect("disable missing");
        assert!(!path.exists());

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn is_enabled_at_rejects_hidden_and_disabled_entries() {
        let base = temp_dir("disabled");
        let path = autostart_path_in(&base);
        fs::create_dir_all(path.parent().expect("autostart parent")).expect("create autostart dir");

        // X-GNOME-Autostart-enabled=false: entry present but disabled.
        fs::write(
            &path,
            "[Desktop Entry]\nType=Application\nExec=/opt/myswitcher-gui --minimized\nX-GNOME-Autostart-enabled=false\n",
        )
        .expect("write disabled entry");
        assert!(!is_enabled_at(&path), "explicitly disabled entry must not count as enabled");

        // Hidden=true overrides even an enabled entry (freedesktop semantics).
        fs::write(
            &path,
            "[Desktop Entry]\nType=Application\nExec=/opt/myswitcher-gui --minimized\nX-GNOME-Autostart-enabled=true\nHidden=true\n",
        )
        .expect("write hidden entry");
        assert!(!is_enabled_at(&path), "Hidden=true must disable the entry");

        // Missing [Desktop Entry] section: not a valid autostart entry.
        fs::write(
            &path,
            "Exec=/opt/myswitcher-gui --minimized\nX-GNOME-Autostart-enabled=true\n",
        )
        .expect("write sectionless entry");
        assert!(!is_enabled_at(&path), "entry without [Desktop Entry] must not count");

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn enable_is_idempotent_and_updates_exec_path() {
        let base = temp_dir("idempotent");
        let path = autostart_path_in(&base);
        enable_at(&path, Path::new("/old/path/myswitcher-gui")).expect("enable first");
        enable_at(&path, Path::new("/new/path/myswitcher-gui")).expect("enable second");

        let content = fs::read_to_string(&path).expect("read entry");
        assert!(content.contains("Exec=/new/path/myswitcher-gui --minimized\n"));
        assert!(!content.contains("/old/path/"));
        assert_eq!(content.matches("[Desktop Entry]").count(), 1);
        assert!(is_enabled_at(&path));

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn enable_creates_missing_parent_directories() {
        let base = temp_dir("mkdir");
        let nested_base = base.join("nested").join("xdg");
        let path = autostart_path_in(&nested_base);
        enable_at(&path, Path::new("/opt/myswitcher-gui")).expect("enable");
        assert!(is_enabled_at(&path));

        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn enable_writes_private_desktop_entry_and_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let base = temp_dir("perms");
        let path = autostart_path_in(&base);
        fs::create_dir_all(path.parent().expect("autostart parent")).expect("create autostart dir");
        fs::write(&path, "stale\n").expect("seed stale entry");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
            .expect("make stale entry permissive");

        enable_at(&path, Path::new("/opt/myswitcher-gui")).expect("enable");

        let mode = fs::metadata(&path)
            .expect("entry metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "autostart entry must be 0600");
        assert_eq!(
            fs::read_to_string(&path).expect("read entry"),
            autostart_desktop_entry(Path::new("/opt/myswitcher-gui"))
        );
        let leftover_tmp = fs::read_dir(path.parent().expect("autostart parent"))
            .expect("read autostart dir")
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains(".tmp-"));
        assert!(!leftover_tmp, "temp files left after atomic write");

        fs::remove_dir_all(&base).ok();
    }
}
