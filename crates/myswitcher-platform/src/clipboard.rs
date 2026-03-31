//! Clipboard backend module for selected text conversion.
//!
//! This module provides a unified interface for clipboard operations across
//! different Linux clipboard tools (xclip, xsel, wl-clipboard).

use std::process::{Command, Stdio};
use std::time::Duration;

/// Default timeout for clipboard selection operations in milliseconds.
pub const DEFAULT_SELECTION_TIMEOUT_MS: u64 = 500;

/// Result type for clipboard operations.
pub type ClipboardResult<T> = Result<T, ClipboardError>;

/// Clipboard backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardBackend {
    /// xclip backend (X11)
    Xclip,
    /// xsel backend (X11)
    Xsel,
    /// wl-clipboard backend (Wayland)
    WlClipboard,
}

/// Clipboard error types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardError {
    /// No clipboard backend is available.
    NotAvailable,
    /// Operation timed out.
    Timeout,
    /// Command execution failed.
    CommandFailed(String),
}

impl std::fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClipboardError::NotAvailable => write!(f, "no clipboard backend available"),
            ClipboardError::Timeout => write!(f, "clipboard operation timed out"),
            ClipboardError::CommandFailed(msg) => write!(f, "clipboard command failed: {}", msg),
        }
    }
}

impl std::error::Error for ClipboardError {}

impl ClipboardBackend {
    /// Get the selection (primary clipboard) content.
    ///
    /// # Arguments
    /// * `timeout_ms` - Timeout in milliseconds
    pub fn get_selection(self, timeout_ms: u64) -> ClipboardResult<String> {
        let output = self.run_command(&["-o", "-selection", "primary"], timeout_ms)?;
        Ok(output)
    }

    /// Set the selection (primary clipboard) content.
    ///
    /// # Arguments
    /// * `text` - Text to set
    pub fn set_selection(self, text: &str) -> ClipboardResult<()> {
        self.run_command_with_input(&["-i", "-selection", "primary"], text)?;
        Ok(())
    }

    /// Clear the selection.
    pub fn clear_selection(self) -> ClipboardResult<()> {
        // For xclip/xsel, we can clear by setting empty content
        self.set_selection("")
    }

    /// Get the clipboard (secondary clipboard) content.
    ///
    /// # Arguments
    /// * `timeout_ms` - Timeout in milliseconds
    pub fn get_clipboard(self, timeout_ms: u64) -> ClipboardResult<String> {
        let output = self.run_command(&["-o", "-selection", "clipboard"], timeout_ms)?;
        Ok(output)
    }

    /// Set the clipboard (secondary clipboard) content.
    ///
    /// # Arguments
    /// * `text` - Text to set
    pub fn set_clipboard(self, text: &str) -> ClipboardResult<()> {
        self.run_command_with_input(&["-i", "-selection", "clipboard"], text)?;
        Ok(())
    }

    /// Run a command with the backend and return output.
    fn run_command(self, args: &[&str], timeout_ms: u64) -> ClipboardResult<String> {
        let cmd_name = self.command_name();
        let mut cmd = Command::new(cmd_name);
        cmd.args(args);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| {
            ClipboardError::CommandFailed(format!("failed to spawn {}: {}", cmd_name, e))
        })?;

        // Wait for the process with timeout
        let start = std::time::Instant::now();
        let timeout = Duration::from_millis(timeout_ms);

        loop {
            if start.elapsed() > timeout {
                // Kill the process on timeout
                let _ = child.kill();
                let _ = child.wait();  // Wait for cleanup to prevent zombie processes
                return Err(ClipboardError::Timeout);
            }

            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        let stderr = std::io::read_to_string(child.stderr.take().unwrap())
                            .unwrap_or_default();
                        return Err(ClipboardError::CommandFailed(format!(
                            "{} exited with status {}: {}",
                            cmd_name, status, stderr
                        )));
                    }

                    let output =
                        std::io::read_to_string(child.stdout.take().unwrap()).map_err(|e| {
                            ClipboardError::CommandFailed(format!("failed to read output: {}", e))
                        })?;

                    return Ok(output.trim().to_string());
                }
                Ok(None) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(ClipboardError::CommandFailed(format!(
                        "failed to wait for {}: {}",
                        cmd_name, e
                    )));
                }
            }
        }
    }

    /// Run a command with stdin input.
    fn run_command_with_input(self, args: &[&str], input: &str) -> ClipboardResult<()> {
        let cmd_name = self.command_name();
        let mut cmd = Command::new(cmd_name);
        cmd.args(args);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = cmd.spawn().map_err(|e| {
            ClipboardError::CommandFailed(format!("failed to spawn {}: {}", cmd_name, e))
        })?;

        // Write input to stdin
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            stdin.write_all(input.as_bytes()).map_err(|e| {
                ClipboardError::CommandFailed(format!("failed to write to stdin: {}", e))
            })?;
        }

        // Wait for the process
        let status = child.wait().map_err(|e| {
            ClipboardError::CommandFailed(format!("failed to wait for {}: {}", cmd_name, e))
        })?;

        if !status.success() {
            let stderr = std::io::read_to_string(child.stderr.take().unwrap()).unwrap_or_default();
            return Err(ClipboardError::CommandFailed(format!(
                "{} exited with status {}: {}",
                cmd_name, status, stderr
            )));
        }

        Ok(())
    }

    /// Get the command name for this backend.
    fn command_name(self) -> &'static str {
        match self {
            ClipboardBackend::Xclip => "xclip",
            ClipboardBackend::Xsel => "xsel",
            ClipboardBackend::WlClipboard => "wl-paste",
        }
    }

    /// Check if this backend is available on the system.
    fn is_available(self) -> bool {
        Command::new(self.command_name())
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// Get the best available clipboard backend.
///
/// Detection order: xclip → xsel → wl-clipboard
/// Returns None if no backend is available.
pub fn get_clipboard_backend() -> Option<ClipboardBackend> {
    // Try xclip first (most common on X11)
    if ClipboardBackend::Xclip.is_available() {
        return Some(ClipboardBackend::Xclip);
    }

    // Try xsel (alternative for X11)
    if ClipboardBackend::Xsel.is_available() {
        return Some(ClipboardBackend::Xsel);
    }

    // Try wl-clipboard (Wayland)
    if ClipboardBackend::WlClipboard.is_available() {
        return Some(ClipboardBackend::WlClipboard);
    }

    None
}

/// Get the current selection content with default timeout.
///
/// Returns None if no backend is available or operation fails.
pub fn get_selection() -> Option<String> {
    let backend = get_clipboard_backend()?;
    backend.get_selection(DEFAULT_SELECTION_TIMEOUT_MS).ok()
}

/// Set the selection content.
///
/// Returns false if no backend is available or operation fails.
pub fn set_selection(text: &str) -> bool {
    if let Some(backend) = get_clipboard_backend() {
        backend.set_selection(text).is_ok()
    } else {
        false
    }
}

/// Clear the selection.
///
/// Returns false if no backend is available or operation fails.
pub fn clear_selection() -> bool {
    if let Some(backend) = get_clipboard_backend() {
        backend.clear_selection().is_ok()
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clipboard_backend_variants() {
        let _xclip = ClipboardBackend::Xclip;
        let _xsel = ClipboardBackend::Xsel;
        let _wl = ClipboardBackend::WlClipboard;
    }

    #[test]
    fn test_clipboard_backend_debug() {
        let backend = ClipboardBackend::Xclip;
        let debug_str = format!("{:?}", backend);
        assert!(debug_str.contains("Xclip"));
    }

    #[test]
    fn test_clipboard_backend_clone() {
        let backend = ClipboardBackend::Xsel;
        let cloned = backend.clone();
        assert!(matches!(cloned, ClipboardBackend::Xsel));
    }

    #[test]
    fn test_clipboard_backend_copy() {
        let backend = ClipboardBackend::WlClipboard;
        let copied = backend;
        assert!(matches!(copied, ClipboardBackend::WlClipboard));
        assert!(matches!(backend, ClipboardBackend::WlClipboard));
    }

    #[test]
    fn test_clipboard_error_display() {
        let err = ClipboardError::NotAvailable;
        let display_str = format!("{}", err);
        assert!(display_str.contains("no clipboard backend available"));

        let err = ClipboardError::Timeout;
        let display_str = format!("{}", err);
        assert!(display_str.contains("timed out"));

        let err = ClipboardError::CommandFailed("test error".to_string());
        let display_str = format!("{}", err);
        assert!(display_str.contains("test error"));
    }

    #[test]
    fn test_clipboard_error_is_error() {
        let err: ClipboardError = ClipboardError::Timeout;
        let _as_error: &dyn std::error::Error = &err;
    }

    #[test]
    fn test_command_name() {
        assert_eq!(ClipboardBackend::Xclip.command_name(), "xclip");
        assert_eq!(ClipboardBackend::Xsel.command_name(), "xsel");
        assert_eq!(ClipboardBackend::WlClipboard.command_name(), "wl-paste");
    }

    #[test]
    fn test_default_timeout_constant() {
        assert_eq!(DEFAULT_SELECTION_TIMEOUT_MS, 500);
    }

    #[test]
    fn test_get_clipboard_backend_returns_option() {
        let backend = get_clipboard_backend();
        match backend {
            Some(b) => {
                assert!(matches!(
                    b,
                    ClipboardBackend::Xclip
                        | ClipboardBackend::Xsel
                        | ClipboardBackend::WlClipboard
                ));
            }
            None => {
                // No backend available - acceptable in test environment
            }
        }
    }
}
