//! Spawn-with-deadline helper: run a command without a shell, drain its
//! stdout/stderr concurrently, and kill it when the deadline passes.
//!
//! The drain threads are the load-bearing piece: if a child fills the
//! stderr pipe (64 KiB buffer) while nobody reads it, the child blocks in
//! `write` and a plain "wait for exit, then read" deadlocks forever.

use std::fmt;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

/// Per-call deadline for layout-backend subprocesses (gsettings, qdbus,
/// swaymsg/hyprctl, setxkbmap): a fraction of the default layout verify
/// budget (`layout_switch_verify_timeout_ms = 250` in myswitcher-config's
/// `EngineTimings::default`). GNOME's `current_layout` spawns two sequential
/// calls, so one verify-poll iteration is bounded by ~2×100 ms < 250 ms, and
/// `poll_layout_until` checks its deadline before issuing the next call —
/// a hung tool therefore cannot stretch one verify poll to seconds.
pub(crate) const LAYOUT_COMMAND_TIMEOUT: Duration = Duration::from_millis(100);

/// Grace period for drain/stdin threads after the child exits or is killed:
/// pipes normally hit EOF at once, but a grandchild inheriting stdout/stderr
/// (wl-copy/xclip fork a background server by default) keeps them open long
/// past the deadline. Threads still running after the grace are detached
/// and whatever was drained so far is snapshotted.
const DRAIN_JOIN_GRACE: Duration = Duration::from_millis(50);

/// Cap per drained stream: beyond this, output is discarded (but still
/// drained, so the child never blocks on a full pipe).
const MAX_DRAINED_BYTES: usize = 1 << 20;

/// Captured output of a finished child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcOutput {
    pub stdout: String,
    pub stderr: String,
    /// Exit code, or `None` when the child was killed by a signal.
    pub exit: Option<i32>,
    /// True when at least one stream exceeded [`MAX_DRAINED_BYTES`] and its
    /// overflow was discarded. The child still drained to completion, but the
    /// captured output is an incomplete prefix and must not be treated as
    /// exact (e.g. as a clipboard snapshot).
    pub truncated: bool,
}

/// Failure to produce a [`ProcOutput`].
#[derive(Debug)]
pub enum ProcError {
    /// The child was still running when the deadline expired (and was
    /// killed). Distinct variant so callers can classify timeouts.
    Timeout { deadline: Duration },
    /// The child could not be spawned (or `try_wait` failed while polling).
    Spawn(io::Error),
}

impl fmt::Display for ProcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProcError::Timeout { deadline } => {
                write!(f, "command timed out after {deadline:?}")
            }
            ProcError::Spawn(err) => write!(f, "failed to spawn command: {err}"),
        }
    }
}

impl std::error::Error for ProcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ProcError::Timeout { .. } => None,
            ProcError::Spawn(err) => Some(err),
        }
    }
}

/// Spawn `command[0]` with `command[1..]` as argv (no shell), pipe
/// stdout + stderr, optionally feed `stdin`, and wait at most `deadline`.
///
/// Polls `try_wait()` every 10 ms. On timeout the child is `kill()`ed and
/// reaped, and [`ProcError::Timeout`] is returned. This never blocks
/// indefinitely: both output pipes are drained by background threads, so a
/// child flooding stderr cannot wedge on a full pipe while we poll. After
/// exit/kill the drain threads get only a short grace period
/// ([`DRAIN_JOIN_GRACE`]): a grandchild inheriting the pipes (e.g. the
/// wl-copy/xclip background server) must not hold this call hostage — any
/// thread still blocked on a pipe after the grace is detached and the
/// output drained so far (capped at [`MAX_DRAINED_BYTES`] per stream) is
/// returned.
pub fn run_with_deadline(
    command: &[&str],
    stdin: Option<&str>,
    deadline: Duration,
) -> Result<ProcOutput, ProcError> {
    let (prog, args) = match command.split_first() {
        Some((prog, args)) => (*prog, args),
        None => {
            return Err(ProcError::Spawn(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty command",
            )));
        }
    };

    let stdin_cfg = if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = Command::new(prog)
        .args(args)
        .stdin(stdin_cfg)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(ProcError::Spawn)?;

    // Drain both pipes concurrently into shared buffers.
    let stdout_buf = Arc::new(Mutex::new(DrainedBuf::default()));
    let stderr_buf = Arc::new(Mutex::new(DrainedBuf::default()));
    let mut stdout_thread = child.stdout.take().map(|mut pipe| {
        let buf = Arc::clone(&stdout_buf);
        spawn_tracked(move || drain_stream(&mut pipe, &buf))
    });
    let mut stderr_thread = child.stderr.take().map(|mut pipe| {
        let buf = Arc::clone(&stderr_buf);
        spawn_tracked(move || drain_stream(&mut pipe, &buf))
    });

    // Feed stdin from a side thread so a large payload cannot block the
    // poll loop if the child is not reading.
    let mut stdin_thread = stdin.and_then(|data| {
        child.stdin.take().map(|mut pipe| {
            let data = data.to_owned();
            spawn_tracked(move || {
                let _ = pipe.write_all(data.as_bytes());
                let _ = pipe.flush();
            })
        })
    });
    // `take_threads` at each exit path takes the tracked threads exactly
    // once (the paths are mutually exclusive and all return).

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if start.elapsed() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    join_bounded(
                        take_threads(
                            &mut stdout_thread,
                            &mut stderr_thread,
                            &mut stdin_thread,
                        ),
                        DRAIN_JOIN_GRACE,
                    );
                    return Err(ProcError::Timeout { deadline });
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                join_bounded(
                    take_threads(&mut stdout_thread, &mut stderr_thread, &mut stdin_thread),
                    DRAIN_JOIN_GRACE,
                );
                return Err(ProcError::Spawn(err));
            }
        }
    };

    // Child exited: pipes normally hit EOF at once, but a grandchild may
    // hold them open — bounded grace, then detach and snapshot what drained.
    join_bounded(
        take_threads(&mut stdout_thread, &mut stderr_thread, &mut stdin_thread),
        DRAIN_JOIN_GRACE,
    );

    let stdout_drained = snapshot(&stdout_buf);
    let stderr_drained = snapshot(&stderr_buf);
    let truncated = stdout_drained.truncated || stderr_drained.truncated;
    let stdout = String::from_utf8_lossy(&stdout_drained.bytes).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_drained.bytes).into_owned();
    Ok(ProcOutput {
        stdout,
        stderr,
        exit: status.code(),
        truncated,
    })
}

#[derive(Debug, Default, Clone)]
struct DrainedBuf {
    bytes: Vec<u8>,
    truncated: bool,
}

fn drain_stream<R: Read>(reader: &mut R, buf: &Arc<Mutex<DrainedBuf>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if let Ok(mut guard) = buf.lock() {
                    // Cap the buffer, but keep draining past the cap so the
                    // child never blocks on a full pipe. Any byte past the cap
                    // marks the stream as truncated.
                    if guard.bytes.len() < MAX_DRAINED_BYTES {
                        let room = MAX_DRAINED_BYTES - guard.bytes.len();
                        let keep = n.min(room);
                        guard.bytes.extend_from_slice(&chunk[..keep]);
                        if keep < n {
                            guard.truncated = true;
                        }
                    } else {
                        guard.truncated = true;
                    }
                }
            }
            Err(_) => break,
        }
    }
}

fn snapshot(buf: &Arc<Mutex<DrainedBuf>>) -> DrainedBuf {
    buf.lock().map(|guard| guard.clone()).unwrap_or_default()
}

/// A spawned aux thread plus its completion flag (for bounded joining).
struct TrackedThread {
    handle: Option<thread::JoinHandle<()>>,
    done: Arc<AtomicBool>,
}

fn spawn_tracked<F>(work: F) -> TrackedThread
where
    F: FnOnce() + Send + 'static,
{
    let done = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&done);
    let handle = thread::spawn(move || {
        work();
        flag.store(true, Ordering::Release);
    });
    TrackedThread {
        handle: Some(handle),
        done,
    }
}

fn take_threads(
    stdout: &mut Option<TrackedThread>,
    stderr: &mut Option<TrackedThread>,
    stdin: &mut Option<TrackedThread>,
) -> Vec<TrackedThread> {
    [stdout.take(), stderr.take(), stdin.take()]
        .into_iter()
        .flatten()
        .collect()
}

/// Poll the completion flags until every thread finished or `grace` expires;
/// join the finished ones and detach the rest (dropping their handles) —
/// a thread blocked on a pipe held by a grandchild must not defeat the
/// caller's deadline.
fn join_bounded(threads: Vec<TrackedThread>, grace: Duration) {
    let deadline = Instant::now() + grace;
    while !threads.iter().all(|t| t.done.load(Ordering::Acquire)) {
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    for mut tracked in threads {
        if tracked.done.load(Ordering::Acquire) {
            if let Some(handle) = tracked.handle.take() {
                let _ = handle.join();
            }
        }
        // Unfinished: handle dropped here, thread detached.
    }
}

#[cfg(test)]
mod tests {
    use super::{run_with_deadline, ProcError};
    use std::time::{Duration, Instant};

    #[test]
    fn sleeping_child_times_out_within_deadline() {
        let start = Instant::now();
        let result = run_with_deadline(&["/bin/sleep", "5"], None, Duration::from_millis(200));
        let elapsed = start.elapsed();
        match result {
            Err(ProcError::Timeout { deadline }) => {
                assert_eq!(deadline, Duration::from_millis(200));
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout took too long: {elapsed:?}"
        );
    }

    #[test]
    fn child_flooding_stderr_past_pipe_buffer_is_killed_cleanly() {
        // 128 KiB to stderr (> 64 KiB pipe buffer) then sleep past the
        // deadline. Without concurrent draining the child would block in
        // write() forever and the deadline kill would never be clean.
        let start = Instant::now();
        let result = run_with_deadline(
            &[
                "/bin/sh",
                "-c",
                "head -c 131072 /dev/zero >&2; exec sleep 5",
            ],
            None,
            Duration::from_millis(500),
        );
        let elapsed = start.elapsed();
        assert!(
            matches!(result, Err(ProcError::Timeout { .. })),
            "expected Timeout, got {result:?}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "flooded child took too long to kill: {elapsed:?}"
        );
    }

    #[test]
    fn grandchild_holding_pipe_does_not_defeat_deadline() {
        // Regression: the shell exits at once but a backgrounded grandchild
        // (`sleep 4`) inherits stderr and holds the pipe open. Joining the
        // drain threads unconditionally would block ~4s (past the 300ms
        // deadline); bounded grace + detach must return promptly with the
        // output drained so far.
        let start = Instant::now();
        let out = run_with_deadline(
            &["/bin/sh", "-c", "sleep 4 >&2 & echo hi"],
            None,
            Duration::from_millis(300),
        )
        .expect("exited child with pipe-holding grandchild must still return Ok");
        let elapsed = start.elapsed();
        assert_eq!(out.stdout.trim(), "hi");
        assert!(
            elapsed < Duration::from_secs(2),
            "grandchild holding the pipe defeated the deadline: {elapsed:?}"
        );
    }

    #[test]
    fn drained_output_is_capped_but_child_is_never_blocked() {
        // 2 MiB of stdout with a 1 MiB cap: excess is discarded while
        // draining continues, so the child completes instead of wedging.
        let out = run_with_deadline(
            &["/bin/sh", "-c", "head -c 2097152 /dev/zero"],
            None,
            Duration::from_secs(5),
        )
        .expect("flooding child must complete under the cap");
        assert_eq!(out.exit, Some(0));
        assert_eq!(out.stdout.len(), 1 << 20, "drained buffer must stop at the cap");
        assert!(
            out.truncated,
            "2 MiB stdout exceeds the 1 MiB cap and must be flagged as truncated"
        );
    }

    #[test]
    fn echo_returns_stdout_and_zero_exit() {
        let out = run_with_deadline(&["/bin/echo", "hello"], None, Duration::from_secs(5))
            .expect("echo should succeed");
        assert_eq!(out.stdout.trim(), "hello");
        assert_eq!(out.exit, Some(0));
        assert!(!out.truncated, "small output must not be flagged as truncated");
    }
}
