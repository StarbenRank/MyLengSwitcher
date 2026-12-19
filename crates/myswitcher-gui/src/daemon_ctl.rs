//! Systemd/daemon lifecycle controller for the GUI.
//!
//! Central place for:
//! - the user unit template matching the shipped `systemd/myswitcherd.service`
//!   (graphical session target, systemd watchdog, no `RUST_LOG` override);
//! - unit path discovery, legacy user-unit repair and atomic unit writes;
//! - `systemctl --user` command construction/execution with injectable runner
//!   so tests never invoke a real systemctl;
//! - best-effort daemon shutdown used by the master power toggle, disable and
//!   remove-traces flows (Shutdown IPC + GUI-spawned child cleanup).
//!
//! The module is intentionally self-contained and only uses std + existing
//! crate dependencies (`anyhow`, `tokio`, `myswitcher-ipc`).

use std::{
    env, fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context, Result};
use myswitcher_ipc::{request, ClientRequest};
use tokio::runtime::Runtime;

/// systemd user service base name (without the `.service` suffix).
#[cfg(test)]
pub const SERVICE_NAME: &str = "myswitcherd";
/// Installable unit file name for the user service.
pub const SERVICE_UNIT: &str = "myswitcherd.service";
/// Watchdog interval expected by the shipped unit and the daemon's sd_notify
/// implementation.
pub const WATCHDOG_SEC: &str = "2";
/// Restart back-off expected by the shipped unit.
pub const RESTART_SEC: &str = "2";
/// Conservative sandbox hardening shared by the shipped unit and the generated
/// user unit. Compatible with evdev/uinput access, Wayland/X11 sockets,
/// D-Bus, clipboard helpers and sound-player subprocesses.
const SERVICE_HARDENING: [&str; 13] = [
    "NoNewPrivileges=yes",
    "UMask=0077",
    "ProtectSystem=full",
    "ProtectKernelTunables=yes",
    "ProtectKernelModules=yes",
    "ProtectKernelLogs=yes",
    "ProtectClock=yes",
    "ProtectHostname=yes",
    "LockPersonality=yes",
    "RestrictRealtime=yes",
    "RestrictSUIDSGID=yes",
    "RestrictNamespaces=yes",
    "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6",
];
/// Shared (installer/system-packaged) user unit directories in lookup order.
pub const SHARED_UNIT_DIRS: [&str; 3] = [
    "/usr/local/share/systemd/user",
    "/usr/share/systemd/user",
    "/usr/lib/systemd/user",
];

/// Type of the injectable systemctl runner: receives full argument list
/// including `--user`, returns `(stdout, stderr)` or a formatted error.
pub type SystemctlRunner<'a> = dyn FnMut(&[String]) -> Result<(String, String)> + 'a;

/// Pure `systemctl --user` argument builder (includes the leading `--user`).
pub fn systemctl_user_args(args: &[&str]) -> Vec<String> {
    let mut full = Vec::with_capacity(args.len() + 1);
    full.push("--user".to_string());
    full.extend(args.iter().map(|arg| (*arg).to_string()));
    full
}

/// Command arguments for starting the unit.
#[cfg(test)]
pub fn start_command_args() -> Vec<String> {
    systemctl_user_args(&["start", SERVICE_UNIT])
}

/// Command arguments for stopping the unit.
#[cfg(test)]
pub fn stop_command_args() -> Vec<String> {
    systemctl_user_args(&["stop", SERVICE_UNIT])
}

/// Command arguments for restarting the unit.
#[cfg(test)]
pub fn restart_command_args() -> Vec<String> {
    systemctl_user_args(&["restart", SERVICE_UNIT])
}

/// Command arguments for enabling the unit; `start_now` adds `--now`.
#[cfg(test)]
pub fn enable_command_args(start_now: bool) -> Vec<String> {
    if start_now {
        systemctl_user_args(&["enable", "--now", SERVICE_UNIT])
    } else {
        systemctl_user_args(&["enable", SERVICE_UNIT])
    }
}

/// Command arguments for disabling and stopping the unit.
#[cfg(test)]
pub fn disable_command_args() -> Vec<String> {
    systemctl_user_args(&["disable", "--now", SERVICE_UNIT])
}

/// Command arguments for clearing a failed unit state.
#[cfg(test)]
pub fn reset_failed_command_args() -> Vec<String> {
    systemctl_user_args(&["reset-failed", SERVICE_UNIT])
}

/// Command arguments for reloading the user manager configuration.
#[cfg(test)]
pub fn daemon_reload_command_args() -> Vec<String> {
    systemctl_user_args(&["daemon-reload"])
}

/// Hermetic/systemd-message helper: does the error text mean that the user
/// unit is simply not installed?
pub fn is_missing_unit_error(message: &str) -> bool {
    let normalized = message.to_ascii_lowercase();
    normalized.contains("could not be found")
        || normalized.contains("unit not found")
        || normalized.contains("not loaded")
        || normalized.contains("no such file")
        || normalized.contains("not-found")
        || normalized.contains("does not exist")
}

/// Interpret one finished systemctl invocation. Pure helper shared by the
/// real runner and tests; keeps stdout/stderr in the error text.
fn interpret_systemctl_output(
    args: &[String],
    success: bool,
    stdout: String,
    stderr: String,
    status_display: &str,
) -> Result<(String, String)> {
    if success {
        return Ok((stdout, stderr));
    }

    let mut details = Vec::new();
    if !stderr.is_empty() {
        details.push(format!("stderr: {stderr}"));
    }
    if !stdout.is_empty() {
        details.push(format!("stdout: {stdout}"));
    }
    if details.is_empty() {
        details.push(format!("exit status: {status_display}"));
    }
    bail!(
        "systemctl {} failed: {}",
        args.join(" "),
        details.join(" | ")
    )
}

/// Real systemctl runner (only used by the non-test wrappers).
fn real_systemctl_runner(args: &[String]) -> Result<(String, String)> {
    let output = Command::new("systemctl")
        .args(args)
        .output()
        .with_context(|| format!("failed to run systemctl {}", args.join(" ")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    interpret_systemctl_output(
        args,
        output.status.success(),
        stdout,
        stderr,
        &output.status.to_string(),
    )
}

/// Execute `systemctl --user <args>` with an injected runner (tests pass a
/// fake recorder; the runner sees the full args including `--user`).
pub fn systemctl_user_with(args: &[&str], runner: &mut SystemctlRunner<'_>) -> Result<(String, String)> {
    let full_args = systemctl_user_args(args);
    runner(&full_args)
}

/// Execute `systemctl --user <args>` via the real binary.
pub fn systemctl_user(args: &[&str]) -> Result<(String, String)> {
    systemctl_user_with(args, &mut real_systemctl_runner)
}

/// Execute `systemctl --user <args>`, treating a missing unit as success.
pub fn systemctl_user_ignore_missing_with(
    args: &[&str],
    runner: &mut SystemctlRunner<'_>,
) -> Result<()> {
    match systemctl_user_with(args, runner) {
        Ok(_) => Ok(()),
        Err(error) => {
            if is_missing_unit_error(&error.to_string()) {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

/// Execute `systemctl --user <args>`, treating a missing unit as success.
pub fn systemctl_user_ignore_missing(args: &[&str]) -> Result<()> {
    systemctl_user_ignore_missing_with(args, &mut real_systemctl_runner)
}

/// Start the user service (strict; surfaces stderr on failure).
pub fn start_service_with_runner(runner: &mut SystemctlRunner<'_>) -> Result<()> {
    systemctl_user_with(&["start", SERVICE_UNIT], runner).map(|_| ())
}

/// Start the user service via the real systemctl.
pub fn start_service() -> Result<()> {
    start_service_with_runner(&mut real_systemctl_runner)
}

/// Stop the user service (strict; surfaces stderr on failure).
pub fn stop_service_with_runner(runner: &mut SystemctlRunner<'_>) -> Result<()> {
    systemctl_user_with(&["stop", SERVICE_UNIT], runner).map(|_| ())
}

/// Stop the user service via the real systemctl.
pub fn stop_service() -> Result<()> {
    stop_service_with_runner(&mut real_systemctl_runner)
}

/// Restart the user service (strict; surfaces stderr on failure).
pub fn restart_service_with_runner(runner: &mut SystemctlRunner<'_>) -> Result<()> {
    systemctl_user_with(&["restart", SERVICE_UNIT], runner).map(|_| ())
}

/// Restart the user service via the real systemctl.
pub fn restart_service() -> Result<()> {
    restart_service_with_runner(&mut real_systemctl_runner)
}

/// Enable the user service, optionally starting it now (`enable --now`).
pub fn enable_service_with_runner(
    start_now: bool,
    runner: &mut SystemctlRunner<'_>,
) -> Result<()> {
    let args: &[&str] = if start_now {
        &["enable", "--now", SERVICE_UNIT]
    } else {
        &["enable", SERVICE_UNIT]
    };
    systemctl_user_with(args, runner).map(|_| ())
}

/// Enable the user service via the real systemctl.
pub fn enable_service(start_now: bool) -> Result<()> {
    enable_service_with_runner(start_now, &mut real_systemctl_runner)
}

/// Disable and stop the user service (`disable --now`), tolerating a missing
/// unit like the legacy GUI helper.
pub fn disable_service_with_runner(runner: &mut SystemctlRunner<'_>) -> Result<()> {
    systemctl_user_ignore_missing_with(&["disable", "--now", SERVICE_UNIT], runner)
}

/// Disable and stop the user service via the real systemctl.
pub fn disable_service() -> Result<()> {
    disable_service_with_runner(&mut real_systemctl_runner)
}

/// Clear the user service's failed state, tolerating a missing unit.
pub fn reset_failed_with_runner(runner: &mut SystemctlRunner<'_>) -> Result<()> {
    systemctl_user_ignore_missing_with(&["reset-failed", SERVICE_UNIT], runner)
}

/// Clear the user service's failed state via the real systemctl.
pub fn reset_failed() -> Result<()> {
    reset_failed_with_runner(&mut real_systemctl_runner)
}

/// Reload the user systemd manager configuration.
pub fn daemon_reload_with_runner(runner: &mut SystemctlRunner<'_>) -> Result<()> {
    systemctl_user_with(&["daemon-reload"], runner).map(|_| ())
}

/// Reload the user systemd manager configuration via the real systemctl.
pub fn daemon_reload() -> Result<()> {
    daemon_reload_with_runner(&mut real_systemctl_runner)
}

/// `$HOME/.config/systemd/user`.
pub fn user_unit_dir(home: &Path) -> PathBuf {
    home.join(".config/systemd/user")
}

/// `$HOME/.config/systemd/user/myswitcherd.service`.
pub fn user_unit_path(home: &Path) -> PathBuf {
    user_unit_dir(home).join(SERVICE_UNIT)
}

/// Shared (packaged/installer) user unit candidate paths in lookup order.
pub fn shared_unit_candidates() -> Vec<PathBuf> {
    SHARED_UNIT_DIRS
        .iter()
        .map(|dir| PathBuf::from(dir).join(SERVICE_UNIT))
        .collect()
}

/// First existing shared unit in the given directories.
pub fn find_shared_unit_in(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(SERVICE_UNIT))
        .find(|candidate| candidate.exists())
}

/// First existing shared unit on this system.
pub fn find_shared_unit() -> Option<PathBuf> {
    shared_unit_candidates()
        .into_iter()
        .find(|candidate| candidate.exists())
}

/// Existing user unit (preferred) or shared unit, if any.
pub fn existing_service_unit_path() -> Option<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from)?;
    let local = user_unit_path(&home);
    if local.exists() {
        return Some(local);
    }
    find_shared_unit()
}

/// Quote a value for a systemd unit file double-quoted argument. Escapes
/// backslashes and double quotes so spaces/quotes/backslashes round-trip.
pub fn systemd_quote(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Build the correct user unit template.
///
/// Matches the capabilities of `systemd/myswitcherd.service`: graphical
/// session target integration, watchdog (`WatchdogSec=2`, `NotifyAccess=main`),
/// on-failure restart, the conservative hardening subset and NO
/// `Environment=RUST_LOG` (which would override `debug.level` from config).
/// For a portable installation adds `WorkingDirectory=` and
/// `MYSWITCHER_PORTABLE_ROOT=`.
pub fn build_user_service(daemon_path: &Path, portable_root: Option<&Path>) -> String {
    let mut unit = vec![
        "[Unit]".to_string(),
        "Description=MySwitcher keyboard layout daemon".to_string(),
        "After=graphical-session.target".to_string(),
        "PartOf=graphical-session.target".to_string(),
        String::new(),
        "[Service]".to_string(),
        "Type=simple".to_string(),
        format!(
            "ExecStart={} --mode configured",
            systemd_quote(&daemon_path.to_string_lossy())
        ),
        "Restart=on-failure".to_string(),
        format!("RestartSec={RESTART_SEC}"),
        "NotifyAccess=main".to_string(),
        format!("WatchdogSec={WATCHDOG_SEC}"),
    ];
    unit.extend(SERVICE_HARDENING.iter().map(|line| (*line).to_string()));

    if let Some(root) = portable_root {
        let root_str = root.to_string_lossy();
        // WorkingDirectory takes the remainder of the line, so spaces are
        // literal and no quoting is applied there.
        unit.push(format!("WorkingDirectory={root_str}"));
        unit.push(format!(
            "Environment={}",
            systemd_quote(&format!("MYSWITCHER_PORTABLE_ROOT={root_str}"))
        ));
    }

    unit.extend([
        String::new(),
        "[Install]".to_string(),
        "WantedBy=graphical-session.target".to_string(),
    ]);

    format!("{}\n", unit.join("\n"))
}

/// Is the unit content current/capable according to the required markers?
///
/// Rejects units with an active `RUST_LOG` setting, `WantedBy=default.target`,
/// or missing `WatchdogSec=2` / `NotifyAccess=main` / conservative hardening
/// directives. Comments and blank lines are ignored. `WatchdogSec=` values
/// other than `2` count as stale.
pub fn unit_is_current(unit: &str) -> bool {
    let mut has_watchdog = false;
    let mut has_notify = false;
    let mut has_rust_log = false;
    let mut uses_default_target = false;
    let mut hardening_seen = [false; SERVICE_HARDENING.len()];

    for raw in unit.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line == format!("WatchdogSec={WATCHDOG_SEC}") {
            has_watchdog = true;
        }
        if line == "NotifyAccess=main" {
            has_notify = true;
        }
        if line == "WantedBy=default.target" {
            uses_default_target = true;
        }
        if line.contains("RUST_LOG") {
            has_rust_log = true;
        }
        for (index, directive) in SERVICE_HARDENING.iter().enumerate() {
            if line == *directive {
                hardening_seen[index] = true;
            }
        }
    }

    has_watchdog
        && has_notify
        && hardening_seen.iter().all(|&seen| seen)
        && !has_rust_log
        && !uses_default_target
}

/// Legacy/stale user unit predicate (negation of [`unit_is_current`]).
#[cfg(test)]
pub fn unit_is_stale(unit: &str) -> bool {
    !unit_is_current(unit)
}

/// Pure unit-install decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitAction {
    /// No write needed.
    Unchanged,
    /// Write the generated correct template to the user unit path.
    WriteUserUnit,
}

/// Decide whether `ensure_service_unit_in` should write a user unit.
///
/// - shared unit present + no user unit: unchanged (never shadow a valid
///   shared unit with a user unit);
/// - stale legacy user unit: write (even if a shared unit exists, because the
///   stale user unit shadows it);
/// - no shared unit + no user unit: write;
/// - valid user unit: unchanged (shared unit presence irrelevant).
pub fn decide_unit_action(user_unit_content: Option<&str>, shared_unit_exists: bool) -> UnitAction {
    match user_unit_content {
        Some(content) => {
            if unit_is_current(content) {
                UnitAction::Unchanged
            } else {
                UnitAction::WriteUserUnit
            }
        }
        None => {
            if shared_unit_exists {
                UnitAction::Unchanged
            } else {
                UnitAction::WriteUserUnit
            }
        }
    }
}

/// Atomic write: temp file in the destination directory, then rename.
fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("unit path has no parent directory: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory {}", parent.display()))?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(SERVICE_UNIT);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(
        ".{file_name}.tmp.{}.{stamp}",
        std::process::id()
    ));

    let result = (|| -> Result<()> {
        {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp_path)
                .with_context(|| {
                    format!("failed to write temporary unit {}", tmp_path.display())
                })?;
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .with_context(|| {
                    format!("failed to write temporary unit {}", tmp_path.display())
                })?;
            file.write_all(content.as_bytes())
                .with_context(|| {
                    format!("failed to write temporary unit {}", tmp_path.display())
                })?;
        }
        fs::rename(&tmp_path, path)
            .with_context(|| format!("failed to replace unit {}", path.display()))?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    result
}

/// Testable `ensure_service_unit` with explicit home/shared directories.
///
/// Returns `true` when the user unit file was created/replaced and `false`
/// when nothing changed. Does not call `daemon-reload`; callers can invoke
/// [`daemon_reload`] (or use [`ensure_service_unit_and_reload`]) when `true`.
pub fn ensure_service_unit_in(
    home: &Path,
    shared_dirs: &[PathBuf],
    daemon_path: &Path,
    portable_root: Option<&Path>,
) -> Result<bool> {
    let unit_path = user_unit_path(home);
    let user_content = match fs::read_to_string(&unit_path) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| {
                format!("failed to read existing user unit {}", unit_path.display())
            });
        }
    };
    let shared_exists = find_shared_unit_in(shared_dirs).is_some();

    match decide_unit_action(user_content.as_deref(), shared_exists) {
        UnitAction::Unchanged => Ok(false),
        UnitAction::WriteUserUnit => {
            let template = build_user_service(daemon_path, portable_root);
            atomic_write(&unit_path, &template)?;
            Ok(true)
        }
    }
}

/// Ensure the user service unit on this system is present/current.
///
/// See [`ensure_service_unit_in`]. Does not run `daemon-reload`.
pub fn ensure_service_unit(daemon_path: &Path, portable_root: Option<&Path>) -> Result<bool> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME is not set"))?;
    let shared_dirs: Vec<PathBuf> = SHARED_UNIT_DIRS.iter().map(PathBuf::from).collect();
    ensure_service_unit_in(&home, &shared_dirs, daemon_path, portable_root)
}

/// Ensure the user unit and reload systemd only when the file changed.
pub fn ensure_service_unit_and_reload(
    daemon_path: &Path,
    portable_root: Option<&Path>,
) -> Result<bool> {
    let changed = ensure_service_unit(daemon_path, portable_root)?;
    if changed {
        daemon_reload()?;
    }
    Ok(changed)
}

/// Best-effort stop of all running daemon instances before disabling or
/// removing traces.
///
/// Sends a Shutdown IPC request (errors ignored — the daemon may already be
/// gone), waits up to 3 s for the socket file to disappear (warning if it
/// remains), then kills/waits the GUI-spawned child if present (warnings on
/// failure). Never panics. Returns warnings for caller messaging; the caller
/// is responsible for resetting its GUI-spawned flag.
pub fn stop_daemons(
    runtime: &Runtime,
    socket_path: &Path,
    child: &mut Option<Child>,
) -> Vec<String> {
    let mut warnings = Vec::new();

    if let Err(error) = runtime.block_on(request(socket_path, &ClientRequest::Shutdown)) {
        eprintln!("daemon shutdown request failed (no daemon?): {error:#}");
    }
    for _ in 0..30 {
        if !socket_path.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if socket_path.exists() {
        warnings.push(format!(
            "daemon socket still exists after shutdown: {}",
            socket_path.display()
        ));
    }

    if let Some(mut spawned) = child.take() {
        if let Err(error) = spawned.kill() {
            warnings.push(format!("failed to kill spawned daemon: {error}"));
        }
        if let Err(error) = spawned.wait() {
            warnings.push(format!("failed to wait for spawned daemon: {error}"));
        }
    }

    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn unique_temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = env::temp_dir().join(format!(
            "myswitcher-gui-daemon-ctl-{label}-{}-{stamp}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn non_comment_lines(unit: &str) -> Vec<&str> {
        unit.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with(';'))
            .collect()
    }

    #[test]
    fn build_user_service_contains_required_capability_markers() {
        let unit = build_user_service(Path::new("/usr/bin/myswitcherd"), None);

        for expected in [
            "[Unit]",
            "After=graphical-session.target",
            "PartOf=graphical-session.target",
            "[Service]",
            "Type=simple",
            "ExecStart=\"/usr/bin/myswitcherd\" --mode configured",
            "Restart=on-failure",
            "RestartSec=2",
            "NotifyAccess=main",
            "WatchdogSec=2",
            "[Install]",
            "WantedBy=graphical-session.target",
        ] {
            assert!(
                non_comment_lines(&unit).contains(&expected),
                "unit missing line {expected:?}:\n{unit}"
            );
        }
        assert!(
            !unit.contains("RUST_LOG"),
            "generated unit must not contain RUST_LOG:\n{unit}"
        );
        assert!(!unit.contains("WantedBy=default.target"));
        assert!(unit.ends_with('\n'));
    }

    #[test]
    fn build_user_service_and_shipped_unit_include_conservative_hardening() {
        let generated = build_user_service(Path::new("/usr/bin/myswitcherd"), None);
        let shipped = include_str!("../../../systemd/myswitcherd.service");
        let expected_hardening = [
            "NoNewPrivileges=yes",
            "UMask=0077",
            "ProtectSystem=full",
            "ProtectKernelTunables=yes",
            "ProtectKernelModules=yes",
            "ProtectKernelLogs=yes",
            "ProtectClock=yes",
            "ProtectHostname=yes",
            "LockPersonality=yes",
            "RestrictRealtime=yes",
            "RestrictSUIDSGID=yes",
            "RestrictNamespaces=yes",
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6",
        ];

        for (name, unit) in [("generated", generated.as_str()), ("shipped", shipped)] {
            let lines = non_comment_lines(unit);
            for directive in expected_hardening {
                assert!(
                    lines.contains(&directive),
                    "{name} unit missing hardening directive {directive:?}:\n{unit}"
                );
            }
            for forbidden in ["PrivateDevices=", "DevicePolicy=", "SystemCallFilter="] {
                assert!(
                    !lines.iter().any(|line| line.starts_with(forbidden)),
                    "{name} unit must not contain forbidden directive {forbidden:?}:\n{unit}"
                );
            }
        }

        let shipped_lines = non_comment_lines(shipped);
        for required in [
            "[Unit]",
            "After=graphical-session.target",
            "PartOf=graphical-session.target",
            "[Service]",
            "Type=simple",
            "ExecStart=/usr/bin/myswitcherd --mode configured",
            "Restart=on-failure",
            "RestartSec=2",
            "NotifyAccess=main",
            "WatchdogSec=2",
            "[Install]",
            "WantedBy=graphical-session.target",
        ] {
            assert!(
                shipped_lines.contains(&required),
                "shipped unit missing {required:?}:\n{shipped}"
            );
        }
        assert!(
            !shipped_lines.iter().any(|line| line.contains("RUST_LOG")),
            "shipped unit must not set RUST_LOG:\n{shipped}"
        );
    }

    #[test]
    fn build_user_service_omits_portable_lines_when_not_portable() {
        let unit = build_user_service(Path::new("/usr/bin/myswitcherd"), None);
        assert!(!unit.contains("WorkingDirectory="));
        assert!(!unit.contains("MYSWITCHER_PORTABLE_ROOT"));
    }

    #[test]
    fn build_user_service_includes_portable_root_and_working_directory() {
        let unit = build_user_service(
            Path::new("/tmp/MySwitcher bin/myswitcherd"),
            Some(Path::new("/tmp/MySwitcher bundle")),
        );

        assert!(unit.contains("ExecStart=\"/tmp/MySwitcher bin/myswitcherd\" --mode configured"));
        assert!(unit.contains("WorkingDirectory=/tmp/MySwitcher bundle"));
        assert!(unit.contains("Environment=\"MYSWITCHER_PORTABLE_ROOT=/tmp/MySwitcher bundle\""));
        assert!(!unit.contains("RUST_LOG"));
        assert!(unit.contains("WatchdogSec=2"));
        assert!(unit.contains("NotifyAccess=main"));
    }

    #[test]
    fn systemd_quote_escapes_spaces_quotes_and_backslashes() {
        assert_eq!(
            systemd_quote("/tmp/MySwitcher \"portable\"\\bundle"),
            "\"/tmp/MySwitcher \\\"portable\\\"\\\\bundle\""
        );
        let unit = build_user_service(Path::new("/tmp/a \"b\"\\c/myswitcherd"), None);
        assert!(unit.contains("ExecStart=\"/tmp/a \\\"b\\\"\\\\c/myswitcherd\" --mode configured"));
    }

    #[test]
    fn user_and_shared_unit_paths_are_correct() {
        let home = Path::new("/home/example");
        assert_eq!(
            user_unit_dir(home),
            PathBuf::from("/home/example/.config/systemd/user")
        );
        assert_eq!(
            user_unit_path(home),
            PathBuf::from("/home/example/.config/systemd/user/myswitcherd.service")
        );
        assert_eq!(SERVICE_NAME, "myswitcherd");
        assert_eq!(SERVICE_UNIT, "myswitcherd.service");
        assert_eq!(
            shared_unit_candidates(),
            vec![
                PathBuf::from("/usr/local/share/systemd/user/myswitcherd.service"),
                PathBuf::from("/usr/share/systemd/user/myswitcherd.service"),
                PathBuf::from("/usr/lib/systemd/user/myswitcherd.service"),
            ]
        );
    }

    #[test]
    fn find_shared_unit_in_uses_lookup_order_and_misses_when_absent() {
        let root = unique_temp_dir("shared");
        let dir_a = root.join("a");
        let dir_b = root.join("b");
        fs::create_dir_all(&dir_a).expect("create dir a");
        fs::create_dir_all(&dir_b).expect("create dir b");

        assert_eq!(find_shared_unit_in(&[dir_a.clone(), dir_b.clone()]), None);

        let unit_b = dir_b.join(SERVICE_UNIT);
        fs::write(&unit_b, "shared-b").expect("write shared unit b");
        assert_eq!(
            find_shared_unit_in(&[dir_a.clone(), dir_b.clone()]),
            Some(unit_b.clone())
        );

        let unit_a = dir_a.join(SERVICE_UNIT);
        fs::write(&unit_a, "shared-a").expect("write shared unit a");
        assert_eq!(
            find_shared_unit_in(&[dir_a, dir_b]),
            Some(unit_a),
            "first configured directory must win"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unit_is_current_accepts_generated_template_and_rejects_legacy_markers() {
        let template = build_user_service(Path::new("/usr/bin/myswitcherd"), None);
        assert!(unit_is_current(&template));
        assert!(!unit_is_stale(&template));

        let no_watchdog = template.replace("WatchdogSec=2\n", "");
        assert!(unit_is_stale(&no_watchdog));

        let no_notify = template.replace("NotifyAccess=main\n", "");
        assert!(unit_is_stale(&no_notify));

        for directive in SERVICE_HARDENING {
            let removed = template.replace(&format!("{directive}\n"), "");
            assert_ne!(removed, template, "directive {directive:?} not in template");
            assert!(
                unit_is_stale(&removed),
                "unit without {directive:?} must be stale:\n{removed}"
            );
        }

        let with_rust_log = template.replace(
            "[Service]",
            "[Service]\nEnvironment=\"RUST_LOG=info\"",
        );
        assert!(unit_is_stale(&with_rust_log));

        let default_target =
            template.replace("WantedBy=graphical-session.target", "WantedBy=default.target");
        assert!(unit_is_stale(&default_target));

        let legacy = "[Unit]\nAfter=graphical-session.target\n[Service]\nType=simple\nExecStart=/usr/bin/myswitcherd --mode configured\nEnvironment=\"RUST_LOG=info\"\n[Install]\nWantedBy=default.target\n";
        assert!(unit_is_stale(legacy));

        // Comments mentioning RUST_LOG or default.target do not make a unit stale.
        let commented = format!(
            "# RUST_LOG and WantedBy=default.target are only mentioned here\n{template}"
        );
        assert!(unit_is_current(&commented));
    }

    #[test]
    fn unit_is_current_requires_hardening_markers_and_rewrites_stale_user_unit() {
        let template = build_user_service(Path::new("/usr/bin/myswitcherd"), None);
        assert!(
            unit_is_current(&template),
            "hardened generated template must be current:\n{template}"
        );

        // Removing any required hardening directive makes the unit stale.
        for directive in SERVICE_HARDENING {
            let removed = template.replace(&format!("{directive}\n"), "");
            assert_ne!(removed, template, "directive {directive:?} not in template");
            assert!(
                !unit_is_current(&removed),
                "unit without hardening directive {directive:?} must not be current:\n{removed}"
            );
        }

        // Old-template unit: otherwise valid but has no hardening directives.
        let mut old_template = template.clone();
        for directive in SERVICE_HARDENING {
            old_template = old_template.replace(&format!("{directive}\n"), "");
        }
        assert!(!unit_is_current(&old_template));
        for directive in SERVICE_HARDENING {
            assert!(
                !old_template.lines().any(|line| line.trim() == directive),
                "old template must not contain active {directive:?}"
            );
        }

        // Comments mentioning hardening directives (or old markers) are ignored.
        let commented = format!(
            "# NoNewPrivileges=yes UMask=0077 LockPersonality=yes\n\
             # old markers: RUST_LOG WantedBy=default.target\n{template}"
        );
        assert!(unit_is_current(&commented));
        let stale_with_comments =
            format!("# NoNewPrivileges=yes UMask=0077 LockPersonality=yes\n{old_template}");
        assert!(
            !unit_is_current(&stale_with_comments),
            "hardening directives in comments must not satisfy required markers"
        );

        // A stale unhardened user unit is rewritten even when a hardened shared
        // unit exists (the user unit shadows the shared one).
        let root = unique_temp_dir("hardening-rewrite");
        let home = root.join("home");
        let shared_dir = root.join("shared");
        fs::create_dir_all(&shared_dir).expect("create shared dir");
        fs::write(shared_dir.join(SERVICE_UNIT), &template).expect("write shared hardened unit");
        let shared_dirs = vec![shared_dir];

        let unit_path = user_unit_path(&home);
        fs::create_dir_all(unit_path.parent().expect("user unit parent"))
            .expect("create user unit dir");
        fs::write(&unit_path, &old_template).expect("write old-template user unit");

        let daemon = Path::new("/usr/local/bin/myswitcherd");
        let changed = ensure_service_unit_in(&home, &shared_dirs, daemon, None)
            .expect("rewrite stale unhardened user unit");
        assert!(
            changed,
            "unhardened user unit must be replaced even with hardened shared unit"
        );
        let rewritten = fs::read_to_string(&unit_path).expect("read rewritten unit");
        assert_eq!(
            rewritten,
            build_user_service(daemon, None),
            "user unit must be rewritten to the hardened template"
        );
        for directive in SERVICE_HARDENING {
            assert!(
                rewritten.lines().any(|line| line.trim() == directive),
                "rewritten unit missing hardening directive {directive:?}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn decide_unit_action_matrix() {
        let valid = build_user_service(Path::new("/usr/bin/myswitcherd"), None);
        let stale = valid.replace("WatchdogSec=2\n", "");

        // Shared unit present: never create/shadow with a user unit.
        assert_eq!(decide_unit_action(None, true), UnitAction::Unchanged);
        assert_eq!(
            decide_unit_action(Some(&valid), true),
            UnitAction::Unchanged
        );
        // Stale user unit shadows the shared unit: replace it.
        assert_eq!(
            decide_unit_action(Some(&stale), true),
            UnitAction::WriteUserUnit
        );

        // No shared unit: install the correct template when absent or stale.
        assert_eq!(decide_unit_action(None, false), UnitAction::WriteUserUnit);
        assert_eq!(
            decide_unit_action(Some(&stale), false),
            UnitAction::WriteUserUnit
        );
        assert_eq!(
            decide_unit_action(Some(&valid), false),
            UnitAction::Unchanged
        );
    }

    #[test]
    fn ensure_service_unit_in_writes_template_when_no_shared_and_no_user_unit() {
        let root = unique_temp_dir("ensure-fresh");
        let home = root.join("home");
        let shared_dirs = vec![root.join("shared")];
        let daemon = Path::new("/opt/myswitcher/bin/myswitcherd");
        let portable_root = Path::new("/opt/myswitcher");

        let changed = ensure_service_unit_in(&home, &shared_dirs, daemon, Some(portable_root))
            .expect("ensure fresh unit");
        assert!(changed);

        let unit_path = user_unit_path(&home);
        let written = fs::read_to_string(&unit_path).expect("read written unit");
        assert_eq!(
            written,
            build_user_service(daemon, Some(portable_root)),
            "written unit must be the generated template"
        );

        // Second call is idempotent: no write, content unchanged.
        let changed_again = ensure_service_unit_in(&home, &shared_dirs, daemon, Some(portable_root))
            .expect("ensure idempotent");
        assert!(!changed_again);
        assert_eq!(
            fs::read_to_string(&unit_path).expect("re-read unit"),
            written
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_service_unit_in_does_not_shadow_valid_shared_unit() {
        let root = unique_temp_dir("ensure-shared");
        let home = root.join("home");
        let shared_dir = root.join("shared");
        fs::create_dir_all(&shared_dir).expect("create shared dir");
        let shared_unit = shared_dir.join(SERVICE_UNIT);
        fs::write(&shared_unit, build_user_service(Path::new("/usr/bin/myswitcherd"), None))
            .expect("write shared unit");
        let shared_dirs = vec![shared_dir];

        let changed = ensure_service_unit_in(
            &home,
            &shared_dirs,
            Path::new("/opt/myswitcher/bin/myswitcherd"),
            None,
        )
        .expect("ensure with shared unit");
        assert!(!changed, "valid shared unit must not be shadowed");
        assert!(
            !user_unit_path(&home).exists(),
            "no user unit should be created when shared unit exists"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_service_unit_in_replaces_stale_legacy_user_unit_even_with_shared_unit() {
        let root = unique_temp_dir("ensure-legacy");
        let home = root.join("home");
        let shared_dir = root.join("shared");
        fs::create_dir_all(&shared_dir).expect("create shared dir");
        fs::write(
            shared_dir.join(SERVICE_UNIT),
            build_user_service(Path::new("/usr/bin/myswitcherd"), None),
        )
        .expect("write shared unit");
        let shared_dirs = vec![shared_dir];

        let unit_path = user_unit_path(&home);
        fs::create_dir_all(unit_path.parent().expect("user unit parent"))
            .expect("create user unit dir");
        let legacy = "[Unit]\nAfter=graphical-session.target\n[Service]\nType=simple\nExecStart=/usr/bin/myswitcherd --mode configured\nEnvironment=\"RUST_LOG=info\"\n[Install]\nWantedBy=default.target\n";
        fs::write(&unit_path, legacy).expect("write legacy user unit");

        let daemon = Path::new("/usr/local/bin/myswitcherd");
        let changed = ensure_service_unit_in(&home, &shared_dirs, daemon, None)
            .expect("replace legacy user unit");
        assert!(changed, "stale legacy user unit must be replaced");

        let replaced = fs::read_to_string(&unit_path).expect("read replaced unit");
        assert_eq!(replaced, build_user_service(daemon, None));
        assert!(replaced.contains("WatchdogSec=2"));
        assert!(replaced.contains("NotifyAccess=main"));
        assert!(!replaced.contains("RUST_LOG"));
        assert!(!replaced.contains("WantedBy=default.target"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_service_unit_in_preserves_current_user_unit_without_shared() {
        let root = unique_temp_dir("ensure-current-user");
        let home = root.join("home");
        let shared_dirs = vec![root.join("absent-shared")];

        let unit_path = user_unit_path(&home);
        fs::create_dir_all(unit_path.parent().expect("user unit parent"))
            .expect("create user unit dir");
        let valid_custom = format!(
            "# custom valid user unit\n{}",
            build_user_service(Path::new("/custom/myswitcherd"), None)
        );
        fs::write(&unit_path, &valid_custom).expect("write valid user unit");

        let changed = ensure_service_unit_in(
            &home,
            &shared_dirs,
            Path::new("/usr/local/bin/myswitcherd"),
            None,
        )
        .expect("ensure current user unit");
        assert!(!changed);
        assert_eq!(
            fs::read_to_string(&unit_path).expect("read user unit"),
            valid_custom,
            "valid user unit must be preserved verbatim"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_service_unit_in_replaces_stale_user_unit_without_shared() {
        let root = unique_temp_dir("ensure-stale-user");
        let home = root.join("home");
        let shared_dirs = vec![root.join("absent-shared")];
        let unit_path = user_unit_path(&home);
        fs::create_dir_all(unit_path.parent().expect("user unit parent"))
            .expect("create user unit dir");
        fs::write(&unit_path, "[Unit]\nDescription=old\n").expect("write stale unit");

        let daemon = Path::new("/opt/myswitcher/bin/myswitcherd");
        let changed = ensure_service_unit_in(&home, &shared_dirs, daemon, None)
            .expect("replace stale user unit");
        assert!(changed);
        assert_eq!(
            fs::read_to_string(&unit_path).expect("read unit"),
            build_user_service(daemon, None)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ensure_service_unit_in_writes_private_unit_and_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let root = unique_temp_dir("ensure-perms");
        let home = root.join("home");
        let shared_dirs = vec![root.join("absent-shared")];
        let unit_path = user_unit_path(&home);
        fs::create_dir_all(unit_path.parent().expect("user unit parent"))
            .expect("create user unit dir");
        fs::write(&unit_path, "[Unit]\nDescription=old\n").expect("write stale unit");
        fs::set_permissions(&unit_path, fs::Permissions::from_mode(0o644))
            .expect("make stale unit permissive");

        let daemon = Path::new("/opt/myswitcher/bin/myswitcherd");
        let changed = ensure_service_unit_in(&home, &shared_dirs, daemon, None)
            .expect("replace stale user unit");
        assert!(changed);

        let mode = fs::metadata(&unit_path)
            .expect("unit metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "user unit file must be 0600");
        assert_eq!(
            fs::read_to_string(&unit_path).expect("read unit"),
            build_user_service(daemon, None)
        );
        let leftover_tmp = fs::read_dir(unit_path.parent().expect("user unit parent"))
            .expect("read user unit dir")
            .filter_map(|e| e.ok())
            .any(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.contains(".tmp.")
            });
        assert!(!leftover_tmp, "temp files left after atomic unit write");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn command_args_match_expected_systemctl_user_invocations() {
        assert_eq!(
            systemctl_user_args(&["is-active", SERVICE_UNIT]),
            vec!["--user", "is-active", "myswitcherd.service"]
        );
        assert_eq!(
            start_command_args(),
            vec!["--user", "start", "myswitcherd.service"]
        );
        assert_eq!(
            stop_command_args(),
            vec!["--user", "stop", "myswitcherd.service"]
        );
        assert_eq!(
            restart_command_args(),
            vec!["--user", "restart", "myswitcherd.service"]
        );
        assert_eq!(
            enable_command_args(false),
            vec!["--user", "enable", "myswitcherd.service"]
        );
        assert_eq!(
            enable_command_args(true),
            vec!["--user", "enable", "--now", "myswitcherd.service"]
        );
        assert_eq!(
            disable_command_args(),
            vec!["--user", "disable", "--now", "myswitcherd.service"]
        );
        assert_eq!(
            reset_failed_command_args(),
            vec!["--user", "reset-failed", "myswitcherd.service"]
        );
        assert_eq!(
            daemon_reload_command_args(),
            vec!["--user", "daemon-reload"]
        );
    }

    #[test]
    fn action_helpers_pass_expected_args_to_injected_runner() {
        let calls = Rc::new(RefCell::new(Vec::<Vec<String>>::new()));
        let calls_for_runner = Rc::clone(&calls);
        let mut runner = move |args: &[String]| -> Result<(String, String)> {
            calls_for_runner.borrow_mut().push(args.to_vec());
            Ok((String::new(), String::new()))
        };

        start_service_with_runner(&mut runner).expect("start");
        stop_service_with_runner(&mut runner).expect("stop");
        restart_service_with_runner(&mut runner).expect("restart");
        enable_service_with_runner(false, &mut runner).expect("enable");
        enable_service_with_runner(true, &mut runner).expect("enable now");
        disable_service_with_runner(&mut runner).expect("disable");
        reset_failed_with_runner(&mut runner).expect("reset-failed");
        daemon_reload_with_runner(&mut runner).expect("daemon-reload");

        assert_eq!(
            calls.borrow().as_slice(),
            &[
                start_command_args(),
                stop_command_args(),
                restart_command_args(),
                enable_command_args(false),
                enable_command_args(true),
                disable_command_args(),
                reset_failed_command_args(),
                daemon_reload_command_args(),
            ]
        );
    }

    #[test]
    fn action_helpers_surface_stderr_on_failure() {
        let mut runner = |args: &[String]| -> Result<(String, String)> {
            if args.iter().any(|arg| arg == "start") {
                bail!(
                    "systemctl {} failed: stderr: Access denied",
                    args.join(" ")
                );
            }
            Ok((String::new(), String::new()))
        };

        let error = start_service_with_runner(&mut runner).expect_err("start must fail");
        let message = error.to_string();
        assert!(message.contains("stderr: Access denied"), "got: {message}");
        assert!(
            message.contains("systemctl --user start myswitcherd.service failed"),
            "got: {message}"
        );
    }

    #[test]
    fn interpret_systemctl_output_formats_success_and_failure() {
        let args = start_command_args();

        let (stdout, stderr) =
            interpret_systemctl_output(&args, true, "out".into(), "err".into(), "exit 0")
                .expect("success passes through");
        assert_eq!(stdout, "out");
        assert_eq!(stderr, "err");

        let error = interpret_systemctl_output(
            &args,
            false,
            "some stdout".into(),
            "Failed to start: permission denied".into(),
            "exit 1",
        )
        .expect_err("failure must be an error");
        let message = error.to_string();
        assert!(message.contains("systemctl --user start myswitcherd.service failed"));
        assert!(message.contains("stderr: Failed to start: permission denied"));
        assert!(message.contains("stdout: some stdout"));

        let error =
            interpret_systemctl_output(&args, false, String::new(), String::new(), "exit 5")
                .expect_err("empty failure must mention status");
        assert!(error.to_string().contains("exit status: exit 5"));
    }

    #[test]
    fn disable_and_reset_failed_tolerate_missing_unit_but_surface_other_errors() {
        let mut missing_runner = |_args: &[String]| -> Result<(String, String)> {
            Err(anyhow!(
                "systemctl --user disable --now myswitcherd.service failed: stderr: Unit myswitcherd.service could not be found."
            ))
        };
        disable_service_with_runner(&mut missing_runner)
            .expect("missing unit must be tolerated by disable");
        reset_failed_with_runner(&mut missing_runner)
            .expect("missing unit must be tolerated by reset-failed");

        let mut failing_runner = |_args: &[String]| -> Result<(String, String)> {
            Err(anyhow!(
                "systemctl --user disable --now myswitcherd.service failed: stderr: Access denied"
            ))
        };
        let error = disable_service_with_runner(&mut failing_runner)
            .expect_err("non-missing error must surface");
        assert!(error.to_string().contains("Access denied"));
    }

    #[test]
    fn is_missing_unit_error_matches_known_systemd_wording() {
        for message in [
            "Unit myswitcherd.service could not be found.",
            "unit not found",
            "Unit is not loaded properly",
            "No such file or directory",
            "LoadState=not-found",
            "Unit file myswitcherd.service does not exist.",
        ] {
            assert!(is_missing_unit_error(message), "should match: {message}");
        }
        assert!(!is_missing_unit_error("Failed to start unit: Access denied"));
        assert!(!is_missing_unit_error("Connection timed out"));
    }

    #[test]
    fn stop_daemons_tolerates_missing_socket_and_no_child() {
        let root = unique_temp_dir("stop-missing");
        let socket_path = root.join("daemon.sock");

        let runtime = Runtime::new().expect("create tokio runtime");
        let mut child: Option<Child> = None;
        let warnings = stop_daemons(&runtime, &socket_path, &mut child);

        let _ = fs::remove_dir_all(&root);
        assert!(child.is_none());
        assert!(
            warnings.is_empty(),
            "no daemon/socket/child: no warnings expected, got {warnings:?}"
        );
    }

    /// `stop_daemons` (общий путь disable/remove-traces и
    /// master-power fallback) обязан убить и дождаться GUI-поднятый дочерний
    /// процесс демона и очистить слот, даже когда ни сокета, ни systemd нет.
    #[test]
    fn stop_daemons_kills_and_reaps_gui_spawned_child() {
        let root = unique_temp_dir("stop-child");
        let socket_path = root.join("daemon.sock");

        let runtime = Runtime::new().expect("create tokio runtime");
        let mut child = Some(
            Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep child"),
        );
        let warnings = stop_daemons(&runtime, &socket_path, &mut child);

        let _ = fs::remove_dir_all(&root);
        assert!(
            child.is_none(),
            "GUI-spawned child slot must be cleared after stop"
        );
        assert!(
            warnings.is_empty(),
            "kill of a live child without socket must not warn, got {warnings:?}"
        );
    }

    /// если файл сокета не исчез после Shutdown-запроса,
    /// `stop_daemons` возвращает предупреждение (для баннера вызывающего),
    /// но всё равно убивает GUI-поднятый дочерний процесс — best-effort,
    /// без паники и без потерянного слота.
    #[test]
    fn stop_daemons_warns_when_socket_file_remains_and_still_kills_child() {
        let root = unique_temp_dir("stop-stuck-socket");
        let socket_path = root.join("daemon.sock");
        fs::write(&socket_path, b"stale").expect("seed socket-like file");

        let runtime = Runtime::new().expect("create tokio runtime");
        let mut child = Some(
            Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep child"),
        );
        let warnings = stop_daemons(&runtime, &socket_path, &mut child);

        let _ = fs::remove_dir_all(&root);
        assert!(
            child.is_none(),
            "child slot must be cleared even when the socket lingers"
        );
        assert_eq!(
            warnings.len(),
            1,
            "expected exactly one lingering-socket warning, got {warnings:?}"
        );
        assert!(
            warnings[0].contains("daemon socket still exists after shutdown"),
            "warning must name the lingering socket, got: {}",
            warnings[0]
        );
    }
}
