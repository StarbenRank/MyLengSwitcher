//! Single-instance GUI lock plus local "show window" notification socket
//! (std-only).
//!
//! The lock is an advisory `flock` on `<state_dir>/gui.lock` via
//! [`std::fs::File::try_lock`], so it is released automatically by the kernel
//! if the process dies. A second instance sends a `show\n` datagram to the
//! primary's non-blocking [`std::os::unix::net::UnixDatagram`] at
//! `<state_dir>/gui-show.sock` and exits.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// File name of the single-instance lock inside the state directory.
pub const LOCK_FILE_NAME: &str = "gui.lock";
/// File name of the "show window" Unix datagram socket.
pub const SHOW_SOCKET_NAME: &str = "gui-show.sock";

/// Result of trying to acquire the GUI single-instance lock.
pub enum AcquireOutcome {
    /// This process owns the lock and should run the GUI.
    Primary(SingleInstance),
    /// Another instance already owns the lock; it was asked to show its window.
    AlreadyRunning,
}

/// Held by the primary GUI instance. Dropping it removes the socket file and
/// releases the lock.
pub struct SingleInstance {
    lock_file: File,
    socket: UnixDatagram,
    socket_path: PathBuf,
}

/// Opens a GUI lock file owner-only and refuses symlinks/non-regular files
/// (same O_NOFOLLOW + dev/ino identity pattern as config lock writes). Without
/// this, a pre-planted symlink in an old world-writable state dir would make
/// `set_permissions(0o600)` chmod a file outside the GUI state.
pub(crate) fn open_private_lock(lock_path: &Path) -> Result<File> {
    #[cfg(unix)]
    let pre_open_identity = {
        use std::os::unix::fs::MetadataExt;
        match fs::symlink_metadata(lock_path) {
            Ok(metadata) => {
                let file_type = metadata.file_type();
                if file_type.is_symlink() || !file_type.is_file() {
                    anyhow::bail!(
                        "refusing GUI lock {}: not a regular file",
                        lock_path.display()
                    );
                }
                Some((metadata.dev(), metadata.ino()))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to inspect GUI lock {}", lock_path.display())
                });
            }
        }
    };

    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false);
    #[cfg(unix)]
    {
        options.mode(0o600);
        #[cfg(target_os = "linux")]
        {
            // Linux O_NOFOLLOW (asm-generic 0400000): no libc dependency.
            options.custom_flags(0o400_000);
        }
    }
    let lock_file = options
        .open(lock_path)
        .with_context(|| format!("failed to open GUI lock {}", lock_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = lock_file
            .metadata()
            .with_context(|| format!("failed to inspect GUI lock {}", lock_path.display()))?;
        if !metadata.file_type().is_file() {
            anyhow::bail!(
                "refusing GUI lock {}: not a regular file",
                lock_path.display()
            );
        }
        if pre_open_identity.is_some_and(|(dev, ino)| (metadata.dev(), metadata.ino()) != (dev, ino))
        {
            anyhow::bail!(
                "refusing GUI lock {}: file changed while opening",
                lock_path.display()
            );
        }
        lock_file
            .set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to restrict GUI lock {}", lock_path.display()))?;
    }
    Ok(lock_file)
}

impl SingleInstance {
    /// Acquires the single-instance lock in `state_dir`.
    ///
    /// If the lock is already held, sends a best-effort `show\n` datagram to
    /// the primary instance and returns [`AcquireOutcome::AlreadyRunning`].
    /// Otherwise binds a fresh non-blocking notification socket and returns
    /// [`AcquireOutcome::Primary`].
    pub fn acquire(state_dir: &Path) -> Result<AcquireOutcome> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state_dir)
            .with_context(|| format!("failed to create {}", state_dir.display()))?;
        fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to restrict state directory {}", state_dir.display()))?;

        let lock_path = state_dir.join(LOCK_FILE_NAME);
        let lock_file = open_private_lock(&lock_path)?;

        match lock_file.try_lock() {
            Ok(()) => {
                let socket_path = state_dir.join(SHOW_SOCKET_NAME);
                // Remove a stale socket left by a crashed primary instance.
                match fs::remove_file(&socket_path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("failed to remove stale socket {}", socket_path.display())
                        });
                    }
                }
                let socket = UnixDatagram::bind(&socket_path).with_context(|| {
                    format!("failed to bind show-window socket {}", socket_path.display())
                })?;
                fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
                    .with_context(|| {
                        format!(
                            "failed to restrict show-window socket {}",
                            socket_path.display()
                        )
                    })?;
                socket
                    .set_nonblocking(true)
                    .context("failed to set show-window socket non-blocking")?;
                Ok(AcquireOutcome::Primary(SingleInstance {
                    lock_file,
                    socket,
                    socket_path,
                }))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                drop(lock_file);
                let socket_path = state_dir.join(SHOW_SOCKET_NAME);
                if let Ok(sender) = UnixDatagram::unbound() {
                    // Best-effort: the primary may still be starting up.
                    let _ = sender.send_to(b"show\n", &socket_path);
                }
                Ok(AcquireOutcome::AlreadyRunning)
            }
            Err(std::fs::TryLockError::Error(error)) => Err(error)
                .with_context(|| format!("failed to lock single-instance lock {}", lock_path.display())),
        }
    }

    /// Returns `true` if at least one "show window" request was received since
    /// the last call. Non-blocking; an empty socket yields `false`.
    pub fn take_show_request(&self) -> bool {
        let mut buffer = [0u8; 64];
        let mut received_any = false;
        loop {
            match self.socket.recv(&mut buffer) {
                Ok(0) => break,
                Ok(_) => {
                    received_any = true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        received_any
    }

    /// Path of the notification socket bound by this primary instance.
    #[cfg(test)]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
        // Explicit unlock before closing; closing the fd already releases the
        // flock, but this makes the order observable and deterministic.
        let _ = self.lock_file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "myswitcher-gui-single-{tag}-{}-{nonce}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn first_acquire_is_primary_and_binds_socket() {
        let dir = temp_dir("primary");
        let outcome = SingleInstance::acquire(&dir).expect("acquire");
        match outcome {
            AcquireOutcome::Primary(instance) => {
                assert!(dir.join(LOCK_FILE_NAME).is_file());
                assert!(dir.join(SHOW_SOCKET_NAME).exists());
                assert_eq!(instance.socket_path(), dir.join(SHOW_SOCKET_NAME));
                assert!(!instance.take_show_request());
            }
            AcquireOutcome::AlreadyRunning => panic!("first acquire must be primary"),
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn second_acquire_is_already_running_and_primary_sees_show_request() {
        let dir = temp_dir("second");
        let primary = match SingleInstance::acquire(&dir).expect("primary") {
            AcquireOutcome::Primary(instance) => instance,
            AcquireOutcome::AlreadyRunning => panic!("first acquire must be primary"),
        };
        assert!(!primary.take_show_request());

        let second = SingleInstance::acquire(&dir).expect("second");
        assert!(matches!(second, AcquireOutcome::AlreadyRunning));
        assert!(primary.take_show_request(), "primary must receive show request");

        // A second call with no new datagram reports false.
        assert!(!primary.take_show_request());

        // Another already-running attempt also delivers a show request.
        let third = SingleInstance::acquire(&dir).expect("third");
        assert!(matches!(third, AcquireOutcome::AlreadyRunning));
        assert!(primary.take_show_request());

        drop(primary);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn drop_removes_socket_and_allows_new_primary() {
        let dir = temp_dir("reacquire");
        let socket_path = dir.join(SHOW_SOCKET_NAME);
        {
            let primary = match SingleInstance::acquire(&dir).expect("primary") {
                AcquireOutcome::Primary(instance) => instance,
                AcquireOutcome::AlreadyRunning => panic!("first acquire must be primary"),
            };
            assert!(socket_path.exists());
            drop(primary);
        }
        assert!(!socket_path.exists(), "socket must be removed on drop");

        let next = SingleInstance::acquire(&dir).expect("reacquire");
        match next {
            AcquireOutcome::Primary(instance) => {
                assert!(socket_path.exists());
                drop(instance);
            }
            AcquireOutcome::AlreadyRunning => {
                panic!("lock must be released after primary dropped")
            }
        }
        assert!(!socket_path.exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn stale_socket_is_replaced_on_acquire() {
        let dir = temp_dir("stale");
        let socket_path = dir.join(SHOW_SOCKET_NAME);
        fs::write(&socket_path, b"stale").expect("seed stale socket file");
        let outcome = SingleInstance::acquire(&dir).expect("acquire");
        use std::os::unix::fs::FileTypeExt;
        match outcome {
            AcquireOutcome::Primary(instance) => {
                let meta = fs::symlink_metadata(&socket_path).expect("socket meta");
                assert!(
                    meta.file_type().is_socket(),
                    "stale file must be replaced by a real socket"
                );
                drop(instance);
            }
            AcquireOutcome::AlreadyRunning => panic!("must be primary"),
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn creates_missing_state_directory() {
        let dir = temp_dir("mkdir");
        let nested = dir.join("a").join("b");
        let outcome = SingleInstance::acquire(&nested).expect("acquire nested");
        assert!(matches!(outcome, AcquireOutcome::Primary(_)));
        assert!(nested.join(LOCK_FILE_NAME).is_file());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn acquire_uses_private_modes_for_state_dir_lock_and_socket() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("perms");
        let state_dir = dir.join("state");
        fs::create_dir_all(&state_dir).expect("create state dir");
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o755))
            .expect("make state dir permissive");
        let lock_path = state_dir.join(LOCK_FILE_NAME);
        fs::write(&lock_path, b"").expect("seed permissive lock");
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644))
            .expect("make lock permissive");

        let instance = match SingleInstance::acquire(&state_dir).expect("acquire") {
            AcquireOutcome::Primary(instance) => instance,
            AcquireOutcome::AlreadyRunning => panic!("first acquire must be primary"),
        };
        let mode = |path: &Path| {
            fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&state_dir), 0o700, "state dir must be 0700");
        assert_eq!(mode(&lock_path), 0o600, "lock file must be 0600");
        assert_eq!(
            mode(&state_dir.join(SHOW_SOCKET_NAME)),
            0o600,
            "show socket must be 0600"
        );
        drop(instance);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn private_lock_rejects_symlink_and_non_regular_paths() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("lock-symlink");
        let lock_path = dir.join(LOCK_FILE_NAME);
        let sentinel = dir.join("sentinel");
        fs::write(&sentinel, b"sentinel").expect("seed sentinel");
        fs::set_permissions(&sentinel, fs::Permissions::from_mode(0o644)).expect("sentinel mode");
        std::os::unix::fs::symlink(&sentinel, &lock_path).expect("symlink lock");

        assert!(
            open_private_lock(&lock_path).is_err(),
            "symlink lock must be rejected"
        );
        assert_eq!(fs::read(&sentinel).expect("sentinel intact"), b"sentinel");
        assert_eq!(
            fs::metadata(&sentinel)
                .expect("sentinel meta")
                .permissions()
                .mode()
                & 0o777,
            0o644,
            "sentinel permissions must not be changed through symlink"
        );

        fs::remove_file(&lock_path).expect("remove symlink");
        fs::create_dir(&lock_path).expect("directory at lock path");
        assert!(
            open_private_lock(&lock_path).is_err(),
            "non-regular lock path must be rejected"
        );
        fs::remove_dir(&lock_path).expect("remove lock dir");

        fs::write(&lock_path, b"").expect("seed regular lock");
        fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644)).expect("lock mode");
        let lock = open_private_lock(&lock_path).expect("regular 0644 lock must be tightened");
        assert_eq!(
            fs::metadata(&lock_path)
                .expect("lock meta")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        drop(lock);
        fs::remove_dir_all(&dir).ok();
    }
}
