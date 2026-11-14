//! Clipboard backend module for selected text conversion.
//!
//! The code is intentionally conservative: MySwitcher must start cleanly even
//! on systems without `wl-copy` / `wl-paste` / `xclip` / `xsel`, and diagnostics
//! must clearly report that selected-text conversion is unavailable.
//!
//! Primary selection is read only through tools that really access it
//! (`xclip`, `xsel`, `wl-paste`). `arboard` always talks to the CLIPBOARD
//! selection, so it is never used for `get_selection` and survives only as
//! the write fallback inside [`ClipboardBackend::set_clipboard`].

use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

/// Default timeout for clipboard selection operations in milliseconds.
pub const DEFAULT_SELECTION_TIMEOUT_MS: u64 = 500;

/// Result type for clipboard operations.
pub type ClipboardResult<T> = Result<T, ClipboardError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardTarget {
    Primary,
    Clipboard,
}

/// Clipboard backend selection.
///
/// В enum попадают только бэкенды с настоящим primary selection; `arboard`
/// (читает только CLIPBOARD) вариантом не является и используется как
/// запасной способ записи в [`ClipboardBackend::set_clipboard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardBackend {
    Xclip,
    Xsel,
    WlClipboard,
}

/// Clipboard error types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardError {
    NotAvailable,
    Timeout,
    CommandFailed(String),
}

impl std::fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClipboardError::NotAvailable => write!(f, "no clipboard backend available"),
            ClipboardError::Timeout => write!(f, "clipboard operation timed out"),
            ClipboardError::CommandFailed(msg) => write!(f, "clipboard command failed: {msg}"),
        }
    }
}

impl std::error::Error for ClipboardError {}

impl ClipboardBackend {
    pub fn get_selection(self, timeout_ms: u64) -> ClipboardResult<String> {
        self.read_target(ClipboardTarget::Primary, timeout_ms)
    }

    /// Читает CLIPBOARD (не primary) — paste-путь замены выделения (K12a):
    /// сохранить старый текст перед записью replacement.
    pub fn get_clipboard(self, timeout_ms: u64) -> ClipboardResult<String> {
        self.read_target(ClipboardTarget::Clipboard, timeout_ms)
    }

    pub fn set_selection(self, text: &str) -> ClipboardResult<()> {
        self.write_target(ClipboardTarget::Primary, text)
    }

    /// Пишет в CLIPBOARD утилитой бэкенда; при неудаче пробует запасной путь
    /// через arboard, который пишет CLIPBOARD напрямую, без внешних утилит.
    pub fn set_clipboard(self, text: &str) -> ClipboardResult<()> {
        self.write_target(ClipboardTarget::Clipboard, text)
            .or_else(|command_error| set_arboard_text(text).map_err(|_| command_error))
    }

    /// Есть ли у бэкенда настоящий доступ к primary selection.
    pub fn supports_primary_selection(self) -> bool {
        matches!(
            self,
            ClipboardBackend::Xclip | ClipboardBackend::Xsel | ClipboardBackend::WlClipboard
        )
    }

    fn read_target(self, target: ClipboardTarget, timeout_ms: u64) -> ClipboardResult<String> {
        let (command, args) = self.read_command(target);
        run_read_command(command, &args, timeout_ms)
    }

    fn write_target(self, target: ClipboardTarget, text: &str) -> ClipboardResult<()> {
        let (command, args) = self.write_command(target);
        run_write_command(command, &args, text)
    }

    fn read_command(self, target: ClipboardTarget) -> (&'static str, Vec<&'static str>) {
        match (self, target) {
            (ClipboardBackend::Xclip, ClipboardTarget::Primary) => {
                ("xclip", vec!["-o", "-selection", "primary"])
            }
            (ClipboardBackend::Xclip, ClipboardTarget::Clipboard) => {
                ("xclip", vec!["-o", "-selection", "clipboard"])
            }
            (ClipboardBackend::Xsel, ClipboardTarget::Primary) => {
                ("xsel", vec!["--output", "--primary"])
            }
            (ClipboardBackend::Xsel, ClipboardTarget::Clipboard) => {
                ("xsel", vec!["--output", "--clipboard"])
            }
            (ClipboardBackend::WlClipboard, ClipboardTarget::Primary) => {
                ("wl-paste", vec!["--no-newline", "--primary"])
            }
            (ClipboardBackend::WlClipboard, ClipboardTarget::Clipboard) => {
                ("wl-paste", vec!["--no-newline"])
            }
        }
    }

    fn write_command(self, target: ClipboardTarget) -> (&'static str, Vec<&'static str>) {
        match (self, target) {
            (ClipboardBackend::Xclip, ClipboardTarget::Primary) => {
                ("xclip", vec!["-i", "-selection", "primary"])
            }
            (ClipboardBackend::Xclip, ClipboardTarget::Clipboard) => {
                ("xclip", vec!["-i", "-selection", "clipboard"])
            }
            (ClipboardBackend::Xsel, ClipboardTarget::Primary) => {
                ("xsel", vec!["--input", "--primary"])
            }
            (ClipboardBackend::Xsel, ClipboardTarget::Clipboard) => {
                ("xsel", vec!["--input", "--clipboard"])
            }
            (ClipboardBackend::WlClipboard, ClipboardTarget::Primary) => {
                ("wl-copy", vec!["--primary"])
            }
            (ClipboardBackend::WlClipboard, ClipboardTarget::Clipboard) => ("wl-copy", vec![]),
        }
    }

    fn is_available(self) -> bool {
        match self {
            ClipboardBackend::Xclip => crate::command_exists("xclip"),
            ClipboardBackend::Xsel => crate::command_exists("xsel"),
            ClipboardBackend::WlClipboard => {
                crate::command_exists("wl-copy") && crate::command_exists("wl-paste")
            }
        }
    }
}

fn set_arboard_text(text: &str) -> ClipboardResult<()> {
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|error| ClipboardError::CommandFailed(format!("arboard: {error}")))?;
    clipboard
        .set_text(text)
        .map_err(|error| ClipboardError::CommandFailed(format!("arboard set_text: {error}")))
}

static CLIPBOARD_BACKEND: OnceLock<Option<ClipboardBackend>> = OnceLock::new();

/// Возвращает бэкенд с настоящим primary selection или `None`, если не
/// установлены ни xclip, ни xsel, ни wl-clipboard. Выбор кэшируется на жизнь
/// процесса: набор утилит в PATH у запущенного демона не меняется.
pub fn get_clipboard_backend() -> Option<ClipboardBackend> {
    *CLIPBOARD_BACKEND.get_or_init(|| {
        let backend = [
            ClipboardBackend::Xclip,
            ClipboardBackend::Xsel,
            ClipboardBackend::WlClipboard,
        ]
        .into_iter()
        .find(|backend| backend.is_available());
        tracing::debug!(
            backend = ?backend,
            "clipboard backend resolved once for process lifetime"
        );
        backend
    })
}

fn run_read_command(command: &str, args: &[&str], timeout_ms: u64) -> ClipboardResult<String> {
    let mut child = Command::new(command)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            ClipboardError::CommandFailed(format!("failed to spawn {command}: {error}"))
        })?;

    let start = std::time::Instant::now();
    let timeout = Duration::from_millis(timeout_ms);

    loop {
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ClipboardError::Timeout);
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let stderr = child
                        .stderr
                        .take()
                        .and_then(|stream| std::io::read_to_string(stream).ok())
                        .unwrap_or_default();
                    return Err(ClipboardError::CommandFailed(format!(
                        "{command} exited with status {status}: {stderr}"
                    )));
                }

                let output = child
                    .stdout
                    .take()
                    .and_then(|stream| std::io::read_to_string(stream).ok())
                    .unwrap_or_default();
                return Ok(output.trim().to_string());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                return Err(ClipboardError::CommandFailed(format!(
                    "failed to wait for {command}: {error}"
                )));
            }
        }
    }
}

fn run_write_command(command: &str, args: &[&str], input: &str) -> ClipboardResult<()> {
    let mut child = Command::new(command)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            ClipboardError::CommandFailed(format!("failed to spawn {command}: {error}"))
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin.write_all(input.as_bytes()).map_err(|error| {
            ClipboardError::CommandFailed(format!("failed to write stdin: {error}"))
        })?;
    }

    let status = child.wait().map_err(|error| {
        ClipboardError::CommandFailed(format!("failed to wait for {command}: {error}"))
    })?;

    if !status.success() {
        let stderr = child
            .stderr
            .take()
            .and_then(|stream| std::io::read_to_string(stream).ok())
            .unwrap_or_default();
        return Err(ClipboardError::CommandFailed(format!(
            "{command} exited with status {status}: {stderr}"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_backend_variants_exist() {
        let _xclip = ClipboardBackend::Xclip;
        let _xsel = ClipboardBackend::Xsel;
        let _wl = ClipboardBackend::WlClipboard;
    }

    #[test]
    fn clipboard_error_display_is_human_readable() {
        assert_eq!(
            ClipboardError::NotAvailable.to_string(),
            "no clipboard backend available"
        );
        assert!(ClipboardError::Timeout.to_string().contains("timed out"));
    }

    #[test]
    fn xclip_commands_are_correct() {
        let backend = ClipboardBackend::Xclip;
        let (read_cmd, read_args) = backend.read_command(ClipboardTarget::Primary);
        let (write_cmd, write_args) = backend.write_command(ClipboardTarget::Clipboard);
        assert_eq!(read_cmd, "xclip");
        assert_eq!(read_args, vec!["-o", "-selection", "primary"]);
        assert_eq!(write_cmd, "xclip");
        assert_eq!(write_args, vec!["-i", "-selection", "clipboard"]);
    }

    #[test]
    fn get_clipboard_reads_clipboard_target() {
        // K12a: get_clipboard читает CLIPBOARD (а не primary), теми же
        // утилитами, что и set_clipboard пишет.
        let backend = ClipboardBackend::WlClipboard;
        let (read_cmd, read_args) = backend.read_command(ClipboardTarget::Clipboard);
        let (write_cmd, write_args) = backend.write_command(ClipboardTarget::Clipboard);
        assert_eq!(read_cmd, "wl-paste");
        assert_eq!(read_args, vec!["--no-newline"]);
        assert_eq!(write_cmd, "wl-copy");
        assert!(write_args.is_empty());
    }

    #[test]
    fn wl_clipboard_uses_copy_and_paste_binaries() {
        let backend = ClipboardBackend::WlClipboard;
        let (read_cmd, read_args) = backend.read_command(ClipboardTarget::Primary);
        let (write_cmd, write_args) = backend.write_command(ClipboardTarget::Primary);
        assert_eq!(read_cmd, "wl-paste");
        assert_eq!(read_args, vec!["--no-newline", "--primary"]);
        assert_eq!(write_cmd, "wl-copy");
        assert_eq!(write_args, vec!["--primary"]);
    }

    #[test]
    fn default_timeout_is_stable() {
        assert_eq!(DEFAULT_SELECTION_TIMEOUT_MS, 500);
    }

    #[test]
    fn backend_detection_returns_known_values() {
        let backend = get_clipboard_backend();
        assert!(
            backend.is_none()
                || matches!(
                    backend,
                    Some(
                        ClipboardBackend::Xclip
                            | ClipboardBackend::Xsel
                            | ClipboardBackend::WlClipboard
                    )
                )
        );
    }

    #[test]
    fn detected_backend_always_supports_primary_selection() {
        // Arboard (только CLIPBOARD) никогда не возвращается как бэкенд.
        if let Some(backend) = get_clipboard_backend() {
            assert!(backend.supports_primary_selection());
        }
    }

    #[test]
    fn every_variant_supports_primary_selection() {
        for backend in [
            ClipboardBackend::Xclip,
            ClipboardBackend::Xsel,
            ClipboardBackend::WlClipboard,
        ] {
            assert!(backend.supports_primary_selection());
        }
    }
}
