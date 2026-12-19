//! Background tray-only process (Telegram-style "close window, stay in tray").
//!
//! On Wayland winit cannot hide a window (`set_visible` is a documented
//! no-op), so closing the GUI window hands the tray icon over to this
//! lightweight process: the window (and its taskbar entry) disappears, while
//! the tray icon stays visible and its menu can reopen the GUI, control the
//! daemon power/auto-switch, convert the selection or quit the GUI.
//!
//! It is spawned by `main` as `myswitcher-gui --tray-only` after the GUI
//! window closes with close-to-tray enabled, and `--minimized` (GUI autostart)
//! starts directly in this mode. Only one tray-only instance runs at a time
//! (`tray.lock`); a normal GUI startup asks it to quit through
//! `tray-quit.sock` before creating its own tray icon.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use myswitcher_config::{AppConfig, AppPaths};
use myswitcher_ipc::{request, ClientRequest, DaemonResponse, DaemonStatus};
use tokio::runtime::Runtime;

use crate::tray::{tray_action_for, TrayAction};
use crate::viewmodel::ScreenPage;

/// Lock file for the single tray-only background process.
const TRAY_LOCK_NAME: &str = "tray.lock";
/// Datagram socket used by a starting GUI to ask the tray-only process to exit.
const TRAY_QUIT_SOCKET_NAME: &str = "tray-quit.sock";
/// IPC deadline for tray actions (kept short so the GTK loop stays responsive).
const IPC_TIMEOUT: Duration = Duration::from_millis(600);
/// How long a GUI waits for an old tray-only process to release its icon.
const QUIT_WAIT: Duration = Duration::from_millis(500);

pub(crate) fn tray_lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join(TRAY_LOCK_NAME)
}

pub(crate) fn tray_quit_socket_path(state_dir: &Path) -> PathBuf {
    state_dir.join(TRAY_QUIT_SOCKET_NAME)
}

fn ensure_private_state_dir(state_dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_dir)
        .with_context(|| format!("failed to create {}", state_dir.display()))?;
    fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to restrict state directory {}", state_dir.display()))?;
    Ok(())
}

fn open_tray_lock(lock_path: &Path) -> Result<File> {
    crate::single_instance::open_private_lock(lock_path)
}

fn bind_tray_quit_socket(quit_socket_path: &Path) -> Result<UnixDatagram> {
    let quit_socket = UnixDatagram::bind(quit_socket_path)
        .with_context(|| format!("failed to bind {}", quit_socket_path.display()))?;
    fs::set_permissions(quit_socket_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to restrict tray quit socket {}", quit_socket_path.display()))?;
    quit_socket
        .set_nonblocking(true)
        .context("failed to set tray quit socket non-blocking")?;
    Ok(quit_socket)
}

/// Signals an existing tray-only process to exit and waits briefly for its
/// socket to disappear (so a newly started GUI does not create a second tray
/// icon next to it). No-op when no tray-only process is running.
pub(crate) fn request_existing_quit(state_dir: &Path) {
    let socket_path = tray_quit_socket_path(state_dir);
    if !socket_path.exists() {
        return;
    }
    if let Ok(sender) = UnixDatagram::unbound() {
        let _ = sender.send_to(b"quit\n", &socket_path);
    }
    let deadline = Instant::now() + QUIT_WAIT;
    while socket_path.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Spawns `myswitcher-gui --tray-only` detached from the closing GUI process.
/// Waits briefly for the GUI single-instance lock to be released so the
/// background process does not mistake the closing window for a live one.
pub(crate) fn spawn_background() -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    let state_dir = AppPaths::resolve()?.state_dir;
    let deadline = Instant::now() + Duration::from_millis(800);
    while gui_window_running(&state_dir) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    Command::new(exe)
        .arg("--tray-only")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to spawn background tray process")?;
    Ok(())
}

/// True when another GUI process currently holds `<state_dir>/gui.lock`.
fn gui_window_running(state_dir: &Path) -> bool {
    let lock_path = state_dir.join(crate::single_instance::LOCK_FILE_NAME);
    let Ok(file) = OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .open(&lock_path)
    else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

fn signal_gui_show(state_dir: &Path) {
    let socket_path = state_dir.join(crate::single_instance::SHOW_SOCKET_NAME);
    if let Ok(sender) = UnixDatagram::unbound() {
        let _ = sender.send_to(b"show\n", &socket_path);
    }
}

fn spawn_gui(settings: bool) -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current executable")?;
    let mut command = Command::new(exe);
    if settings {
        command.arg("--settings");
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to open MySwitcher GUI window")?;
    Ok(())
}

fn spawn_daemon() {
    if let Ok(daemon) = crate::app::detect_daemon_executable() {
        let _ = Command::new(daemon)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

fn daemon_alive(runtime: &Runtime, socket_path: &Path) -> bool {
    matches!(
        runtime.block_on(async {
            tokio::time::timeout(
                IPC_TIMEOUT,
                request(socket_path, &ClientRequest::Ping),
            )
            .await
        }),
        Ok(Ok(DaemonResponse::Pong))
    )
}

fn poll_status(runtime: &Runtime, socket_path: &Path) -> Option<DaemonStatus> {
    match runtime.block_on(async {
        tokio::time::timeout(
            IPC_TIMEOUT,
            request(socket_path, &ClientRequest::Status),
        )
        .await
    }) {
        Ok(Ok(DaemonResponse::Status(status))) => Some(status),
        _ => None,
    }
}

fn wait_daemon(runtime: &Runtime, socket_path: &Path, want_running: bool) -> bool {
    let deadline = Instant::now() + Duration::from_millis(1200);
    loop {
        if daemon_alive(runtime, socket_path) == want_running {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn toggle_power(runtime: &Runtime, socket_path: &Path, wants_off: bool) {
    let use_systemd = crate::daemon_ctl::existing_service_unit_path().is_some();
    if wants_off {
        if use_systemd {
            let _ = crate::daemon_ctl::stop_service();
        } else {
            let mut no_child: Option<std::process::Child> = None;
            let _ = crate::daemon_ctl::stop_daemons(runtime, socket_path, &mut no_child);
        }
        let _ = wait_daemon(runtime, socket_path, false);
    } else {
        if use_systemd {
            if crate::daemon_ctl::start_service().is_err() {
                spawn_daemon();
            }
        } else {
            spawn_daemon();
        }
        let _ = wait_daemon(runtime, socket_path, true);
    }
}

fn toggle_auto_switch(
    runtime: &Runtime,
    socket_path: &Path,
    config: &mut AppConfig,
    config_path: &Path,
) {
    let enabled = !config.general.auto_switch;
    let response = runtime.block_on(async {
        tokio::time::timeout(
            IPC_TIMEOUT,
            request(socket_path, &ClientRequest::SetAutoSwitch { enabled }),
        )
        .await
    });
    match response {
        Ok(Ok(DaemonResponse::Ack { .. })) => {
            config.general.auto_switch = enabled;
        }
        _ if !daemon_alive(runtime, socket_path) => {
            // Daemon is off: GUI owns the offline fallback to the owned key.
            config.general.auto_switch = enabled;
            let _ = config.save_owned_only(config_path, &["general.auto_switch"]);
        }
        _ => {}
    }
}

/// Removes the quit socket and releases the tray lock on all exit paths.
struct TrayGuard {
    _lock: File,
    socket: UnixDatagram,
    socket_path: PathBuf,
}

impl Drop for TrayGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
        let _ = self._lock.unlock();
    }
}

/// Runs the tray-only background process until Quit, a GUI Open/Settings
/// action spawns a window, or a starting GUI asks it to exit.
pub(crate) fn run() -> Result<()> {
    let paths = AppPaths::resolve()?;
    paths.ensure()?;
    ensure_private_state_dir(&paths.state_dir)?;
    // If a GUI window already exists, just raise it and exit.
    if gui_window_running(&paths.state_dir) {
        signal_gui_show(&paths.state_dir);
        return Ok(());
    }

    let lock_path = tray_lock_path(&paths.state_dir);
    let lock = open_tray_lock(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(error)) => {
            return Err(error)
                .with_context(|| format!("failed to lock tray {}", lock_path.display()));
        }
    }

    let quit_socket_path = tray_quit_socket_path(&paths.state_dir);
    let _ = fs::remove_file(&quit_socket_path);
    let quit_socket = bind_tray_quit_socket(&quit_socket_path)?;
    let guard = TrayGuard {
        _lock: lock,
        socket: quit_socket,
        socket_path: quit_socket_path,
    };

    // tray-icon builds its GTK menu; gtk::init must have run first.
    #[cfg(target_os = "linux")]
    gtk::init().map_err(|error| anyhow::anyhow!("GTK init failed: {error}"))?;

    let config_path = paths.config_path.clone();
    let mut config = AppConfig::load_or_default(&config_path)?;
    let socket_path = config
        .backend
        .socket_path
        .clone()
        .unwrap_or_else(|| paths.socket_path.clone());
    let runtime = Runtime::new().context("failed to create tray runtime")?;

    let (_icon, handles) = crate::app::init_tray(config.gui.language, &config)?;
    let mut daemon_running = daemon_alive(&runtime, &socket_path);
    let mut last_poll = Instant::now();
    handles.power.set_checked(daemon_running);
    handles.auto.set_checked(config.general.auto_switch);

    loop {
        #[cfg(target_os = "linux")]
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }

        // A starting GUI asks the background tray to exit (single tray icon).
        let mut quit_buffer = [0u8; 32];
        let mut quit_requested = false;
        loop {
            match guard.socket.recv(&mut quit_buffer) {
                Ok(_) => {
                    quit_requested = true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if quit_requested {
            break;
        }

        // Tray menu events (GTK signals are pumped above).
        while let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
            let Some(action) = tray_action_for(&event.id.0) else {
                continue;
            };
            match action {
                TrayAction::OpenWindow | TrayAction::OpenSettings => {
                    let settings = action.target_page() == Some(ScreenPage::Features);
                    if let Err(error) = spawn_gui(settings) {
                        eprintln!("myswitcher-gui: {error:#}");
                        continue;
                    }
                    return Ok(());
                }
                TrayAction::TogglePower => {
                    let wants_off = action.power_off_intent(daemon_running).unwrap_or(false);
                    toggle_power(&runtime, &socket_path, wants_off);
                    daemon_running = daemon_alive(&runtime, &socket_path);
                }
                TrayAction::ToggleAutoSwitch => {
                    toggle_auto_switch(&runtime, &socket_path, &mut config, &config_path);
                }
                TrayAction::ConvertSelection => {
                    let _ = runtime.block_on(async {
                        tokio::time::timeout(
                            Duration::from_secs(2),
                            request(&socket_path, &ClientRequest::ConvertSelection),
                        )
                        .await
                    });
                }
                TrayAction::Quit => return Ok(()),
            }
            handles.power.set_checked(daemon_running);
            handles.auto.set_checked(config.general.auto_switch);
        }

        if last_poll.elapsed() >= Duration::from_secs(1) {
            if let Some(status) = poll_status(&runtime, &socket_path) {
                daemon_running = true;
                config.general.auto_switch = status.auto_switch;
            } else {
                daemon_running = false;
            }
            if let Ok(disk) = AppConfig::load_or_default(&config_path) {
                config.gui = disk.gui.clone();
            }
            handles.power.set_checked(daemon_running);
            handles.auto.set_checked(config.general.auto_switch);
            last_poll = Instant::now();
        }

        std::thread::sleep(Duration::from_millis(50));
    }
    drop(_icon);
    drop(guard);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{request_existing_quit, tray_lock_path, tray_quit_socket_path};
    use std::os::unix::net::UnixDatagram;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-tray-only-{tag}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn tray_paths_are_under_state_dir() {
        let base = Path::new("/tmp/state-example");
        assert_eq!(tray_lock_path(base), base.join("tray.lock"));
        assert_eq!(tray_quit_socket_path(base), base.join("tray-quit.sock"));
    }

    #[test]
    fn request_existing_quit_does_nothing_without_socket() {
        let dir = temp_dir("missing");
        request_existing_quit(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_existing_quit_sends_quit_datagram() {
        let dir = temp_dir("signal");
        let socket_path = tray_quit_socket_path(&dir);
        let listener = UnixDatagram::bind(&socket_path).expect("bind test socket");
        listener
            .set_nonblocking(true)
            .expect("nonblocking test socket");

        // Remove the path shortly after the signal to emulate the tray process
        // exiting and cleaning up; request_existing_quit waits for exactly this.
        let path_for_thread = socket_path.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let _ = std::fs::remove_file(&path_for_thread);
        });
        request_existing_quit(&dir);
        handle.join().expect("cleanup thread");

        let mut buffer = [0u8; 32];
        let received = listener.recv(&mut buffer).expect("quit datagram queued");
        assert_eq!(&buffer[..received], b"quit\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_mode_helpers_restrict_state_dir_lock_and_socket() {
        use super::{bind_tray_quit_socket, ensure_private_state_dir, open_tray_lock};
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("perms");
        let dir = root.join("state");
        ensure_private_state_dir(&dir).expect("create private state dir");
        let lock_path = tray_lock_path(&dir);
        let _lock = open_tray_lock(&lock_path).expect("open lock");
        let socket_path = tray_quit_socket_path(&dir);
        let _socket = bind_tray_quit_socket(&socket_path).expect("bind socket");

        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&dir), 0o700, "state dir must be 0700");
        assert_eq!(mode(&lock_path), 0o600, "tray lock must be 0600");
        assert_eq!(mode(&socket_path), 0o600, "tray socket must be 0600");
        let _ = std::fs::remove_dir_all(&root);
    }
}
