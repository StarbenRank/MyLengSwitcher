//! T5a: heartbeat / dead-man watchdog for grab-mode capture.
//!
//! The daemon's backend loop ticks a global heartbeat counter. If the loop
//! stalls while the process still holds an `EVIOCGRAB` on input devices, the
//! supervisor thread force-ungrabs every registered device fd and requests
//! passive (non-grab) mode so the system regains keyboard input.
//!
//! Implemented by the mid-word mode (shadow-first; features default off).

use std::cell::Cell;
use std::collections::HashSet;
use std::ffi::c_ulong;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How long the daemon heartbeat may stay unchanged before it is considered
/// stalled.
pub const GRAB_STALL_TIMEOUT: Duration = Duration::from_millis(500);

/// Default interval between heartbeat checks by the grab supervisor.
pub const WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Granularity for advancing the heartbeat from inside long synchronous
/// handler phases (bounded waits/sleeps/polling) so they do not look like a
/// stalled backend loop to the 500 ms dead-man watchdog.
pub const PROGRESS_PULSE_INTERVAL: Duration = Duration::from_millis(100);

/// Linux `ioctl` request used to toggle an exclusive grab on an evdev fd.
const EVIOCGRAB: c_ulong = 0x4004_4590;

/// Maximum slice for interruptible sleeping inside the supervisor loop.
const SLEEP_SLICE: Duration = Duration::from_millis(10);

unsafe extern "C" {
    fn ioctl(fd: i32, request: c_ulong, ...) -> i32;
}

/// Production ungrab: release the exclusive grab on `fd`.
fn ioctl_ungrab(fd: i32) -> bool {
    // SAFETY: `ioctl(fd, EVIOCGRAB, 0)` only issues the evdev release request
    // on a file descriptor registered by the capture layer. Failure is
    // reported as `false` and never panics.
    unsafe { ioctl(fd, EVIOCGRAB, 0) == 0 }
}

static GLOBAL_HEARTBEAT: LazyLock<Arc<AtomicU64>> =
    LazyLock::new(|| Arc::new(AtomicU64::new(0)));

/// The daemon-wide heartbeat counter shared with backend loops and the grab
/// supervisor.
pub fn global_heartbeat() -> Arc<AtomicU64> {
    Arc::clone(&GLOBAL_HEARTBEAT)
}

/// Advance the heartbeat and return the new value (wrapping on overflow).
pub fn bump_heartbeat(hb: &AtomicU64) -> u64 {
    hb.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

// T5a granularity: only code running inside a backend loop thread may
// advance the loop-liveness heartbeat from bounded sub-steps. Blocking
// helpers called from other threads (e.g. IPC selection conversion on a
// tokio blocking thread) must never mask a genuinely stalled backend loop.
thread_local! {
    static BACKEND_PROGRESS_SCOPE: Cell<bool> = const { Cell::new(false) };
}

/// Marks the current thread as a backend loop thread for the lifetime of the
/// guard. Nested scopes restore the previous state on drop.
pub struct BackendProgressScope {
    previous: bool,
}

impl BackendProgressScope {
    pub fn enter() -> Self {
        let previous = BACKEND_PROGRESS_SCOPE.with(|scope| scope.replace(true));
        Self { previous }
    }
}

impl Drop for BackendProgressScope {
    fn drop(&mut self) {
        BACKEND_PROGRESS_SCOPE.with(|scope| scope.set(self.previous));
    }
}

/// Runs `f` with backend-loop progress scoping on the current thread.
pub fn with_backend_progress<T>(f: impl FnOnce() -> T) -> T {
    let _scope = BackendProgressScope::enter();
    f()
}

/// Whether the current thread belongs to a backend loop.
pub fn in_backend_progress_scope() -> bool {
    BACKEND_PROGRESS_SCOPE.with(Cell::get)
}

/// T5a granularity: advance the daemon-wide heartbeat from inside a long
/// synchronous backend-loop phase (a bounded I/O/poll step) instead of only
/// at event-loop boundaries. Returns true only when the current thread is in
/// a backend loop scope; other callers are a no-op.
pub fn progress_tick() -> bool {
    if !in_backend_progress_scope() {
        return false;
    }
    let heartbeat = global_heartbeat();
    bump_heartbeat(&heartbeat);
    true
}

/// Sleep for `total` in bounded slices, advancing the heartbeat at entry and
/// after each slice while in a backend loop scope. Used for configured handler
/// delays that may legitimately sum above `GRAB_STALL_TIMEOUT`. Outside a
/// backend scope this is a plain sleep without heartbeat ticks.
pub fn sleep_with_progress(total: Duration) {
    if total.is_zero() {
        return;
    }
    if !in_backend_progress_scope() {
        thread::sleep(total);
        return;
    }
    let heartbeat = global_heartbeat();
    bump_heartbeat(&heartbeat);
    let mut remaining = total;
    while !remaining.is_zero() {
        let slice = remaining.min(PROGRESS_PULSE_INTERVAL);
        thread::sleep(slice);
        bump_heartbeat(&heartbeat);
        remaining = remaining.saturating_sub(slice);
    }
}

/// Run a synchronous call that has an external upper bound `max_wait` while a
/// helper thread advances the heartbeat at `PROGRESS_PULSE_INTERVAL`. If the
/// call hangs beyond its budget, ticks stop and the supervisor can still fire.
/// Only backend-loop threads spawn progress ticks; elsewhere the call simply
/// runs unwrapped. If the helper thread cannot be spawned the call also runs
/// unwrapped.
pub fn run_with_bounded_progress<T>(max_wait: Duration, f: impl FnOnce() -> T) -> T {
    if max_wait.is_zero() || !in_backend_progress_scope() {
        return f();
    }
    let heartbeat = global_heartbeat();
    bump_heartbeat(&heartbeat);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    let heartbeat_for_thread = Arc::clone(&heartbeat);
    let handle = thread::Builder::new()
        .name("hb-progress".to_string())
        .spawn(move || {
            let deadline = Instant::now() + max_wait;
            while !stop_for_thread.load(Ordering::Acquire) {
                if Instant::now() >= deadline {
                    break;
                }
                bump_heartbeat(&heartbeat_for_thread);
                sleep_interruptible(&stop_for_thread, PROGRESS_PULSE_INTERVAL);
            }
        })
        .ok();
    let output = f();
    stop.store(true, Ordering::Release);
    if let Some(handle) = handle {
        let _ = handle.join();
    }
    bump_heartbeat(&heartbeat);
    output
}

/// Result of a single heartbeat poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatTick {
    Healthy,
    Stalled,
}

/// Pure, testable heartbeat stall detector.
#[derive(Debug)]
pub struct HeartbeatMonitor {
    last_value: u64,
    last_change: Instant,
}

impl HeartbeatMonitor {
    pub fn new(initial_value: u64, now: Instant) -> Self {
        Self {
            last_value: initial_value,
            last_change: now,
        }
    }

    /// Observe `value` at `now` and classify the heartbeat against `timeout`.
    pub fn poll(&mut self, value: u64, now: Instant, timeout: Duration) -> HeartbeatTick {
        if value != self.last_value {
            self.last_value = value;
            self.last_change = now;
            return HeartbeatTick::Healthy;
        }
        if now.saturating_duration_since(self.last_change) >= timeout {
            HeartbeatTick::Stalled
        } else {
            HeartbeatTick::Healthy
        }
    }
}

/// Thread-safe registry of grabbed evdev raw fds.
pub struct GrabRegistry {
    fds: Mutex<HashSet<i32>>,
    ungrab: Box<dyn Fn(i32) -> bool + Send + Sync>,
    passive_requested: AtomicBool,
}

impl GrabRegistry {
    pub fn new() -> Self {
        Self::with_ungrab_fn(Box::new(ioctl_ungrab))
    }

    pub fn with_ungrab_fn(ungrab: Box<dyn Fn(i32) -> bool + Send + Sync>) -> Self {
        Self {
            fds: Mutex::new(HashSet::new()),
            ungrab,
            passive_requested: AtomicBool::new(false),
        }
    }

    pub fn register_fd(&self, fd: i32) {
        let mut fds = self.fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.insert(fd);
    }

    pub fn unregister_fd(&self, fd: i32) {
        let mut fds = self.fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.remove(&fd);
    }

    /// Force-ungrab every registered fd, returning the number of successful
    /// ungrab calls. Each registered fd is attempted exactly once.
    pub fn force_ungrab_all(&self) -> usize {
        let snapshot: Vec<i32> = {
            let fds = self.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.iter().copied().collect()
        };
        let mut succeeded = 0usize;
        for fd in snapshot {
            if (self.ungrab)(fd) {
                succeeded += 1;
            }
        }
        if succeeded > 0 {
            tracing::warn!(
                ungrab_count = succeeded,
                "grab watchdog force-ungrabbed devices"
            );
        }
        succeeded
    }

    /// Request passive (non-grab) mode. Sticky: never reverts.
    pub fn request_passive(&self) {
        self.passive_requested.store(true, Ordering::Release);
    }

    pub fn passive_requested(&self) -> bool {
        self.passive_requested.load(Ordering::Acquire)
    }
}

impl Default for GrabRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Spawn the named `grab-watchdog` supervisor thread.
///
/// The thread polls `heartbeat` until `stop` is set or the heartbeat stalls.
/// On the first stall it force-ungrabs all registered fds, requests passive
/// mode, logs a warning with metadata only, and exits.
pub fn spawn_grab_supervisor(
    heartbeat: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    registry: Arc<GrabRegistry>,
    stall_timeout: Duration,
    poll_interval: Duration,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("grab-watchdog".to_string())
        .spawn(move || {
            let start = Instant::now();
            let mut monitor =
                HeartbeatMonitor::new(heartbeat.load(Ordering::Relaxed), start);
            loop {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let value = heartbeat.load(Ordering::Relaxed);
                match monitor.poll(value, Instant::now(), stall_timeout) {
                    HeartbeatTick::Healthy => {}
                    HeartbeatTick::Stalled => {
                        let ungrabbed = registry.force_ungrab_all();
                        registry.request_passive();
                        tracing::warn!(
                            ungrabbed,
                            timeout_ms = stall_timeout.as_millis() as u64,
                            "grab watchdog detected stalled heartbeat; requesting passive mode"
                        );
                        break;
                    }
                }
                sleep_interruptible(&stop, poll_interval);
            }
        })
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    let mut remaining = total;
    while !remaining.is_zero() {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let slice = remaining.min(SLEEP_SLICE);
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
}

/// Smallest ping period accepted from `WATCHDOG_USEC / 2`.
///
/// The derived systemd stall timeout is bounded by this period, and the
/// backend heartbeat only advances every [`PROGRESS_PULSE_INTERVAL`] (100 ms)
/// while idle or inside bounded synchronous phases. Keeping the minimum at two
/// heartbeat cadences avoids false stalls while staying strictly below half of
/// the configured systemd timeout.
pub const MIN_SYSTEMD_WATCHDOG_PERIOD: Duration = Duration::from_millis(200);

/// Parse systemd's `WATCHDOG_USEC` environment value into a recommended
/// watchdog keep-alive period (half the configured timeout).
///
/// Values whose half-timeout is below [`MIN_SYSTEMD_WATCHDOG_PERIOD`] are
/// disabled (`None`) instead of clamping the period above half of `WatchdogSec`
/// (which could even exceed the timeout itself and derive a stall timeout at
/// the 100 ms heartbeat cadence).
pub fn systemd_watchdog_period(env_usec: Option<&str>) -> Option<Duration> {
    let raw = env_usec?.trim();
    let usec: u64 = raw.parse().ok()?;
    if usec == 0 {
        return None;
    }
    let half = Duration::from_micros(usec / 2);
    if half < MIN_SYSTEMD_WATCHDOG_PERIOD {
        return None;
    }
    Some(half)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[test]
    fn constants_match_contract() {
        assert_eq!(GRAB_STALL_TIMEOUT, Duration::from_millis(500));
        assert_eq!(WATCHDOG_POLL_INTERVAL, Duration::from_millis(50));
        assert_eq!(EVIOCGRAB, 0x4004_4590);
    }

    #[test]
    fn bump_heartbeat_increments_and_wraps() {
        let hb = AtomicU64::new(0);
        assert_eq!(bump_heartbeat(&hb), 1);
        assert_eq!(bump_heartbeat(&hb), 2);
        assert_eq!(hb.load(Ordering::Relaxed), 2);

        let wrapped = AtomicU64::new(u64::MAX);
        assert_eq!(bump_heartbeat(&wrapped), 0);
    }

    #[test]
    fn global_heartbeat_is_shared_and_tickable() {
        let a = global_heartbeat();
        let b = global_heartbeat();
        assert!(Arc::ptr_eq(&a, &b));
        let before = a.load(Ordering::Relaxed);
        let after = bump_heartbeat(&a);
        assert_eq!(after, before.wrapping_add(1));
        assert_eq!(b.load(Ordering::Relaxed), after);
    }

    #[test]
    fn monitor_increment_resets_timer() {
        let t0 = Instant::now();
        let timeout = Duration::from_millis(500);
        let mut m = HeartbeatMonitor::new(0, t0);

        let t1 = t0 + Duration::from_millis(400);
        assert_eq!(m.poll(1, t1, timeout), HeartbeatTick::Healthy);

        let t2 = t0 + Duration::from_millis(800);
        assert_eq!(m.poll(1, t2, timeout), HeartbeatTick::Healthy);

        let t3 = t0 + Duration::from_millis(899);
        assert_eq!(m.poll(1, t3, timeout), HeartbeatTick::Healthy);

        let t4 = t0 + Duration::from_millis(900);
        assert_eq!(m.poll(1, t4, timeout), HeartbeatTick::Stalled);
    }

    #[test]
    fn monitor_just_below_timeout_is_healthy() {
        let t0 = Instant::now();
        let timeout = Duration::from_millis(500);
        let mut m = HeartbeatMonitor::new(7, t0);
        assert_eq!(
            m.poll(7, t0 + Duration::from_millis(499), timeout),
            HeartbeatTick::Healthy
        );
    }

    #[test]
    fn monitor_exactly_at_timeout_is_stalled() {
        let t0 = Instant::now();
        let timeout = Duration::from_millis(500);
        let mut m = HeartbeatMonitor::new(7, t0);
        assert_eq!(
            m.poll(7, t0 + Duration::from_millis(500), timeout),
            HeartbeatTick::Stalled
        );
        assert_eq!(
            m.poll(7, t0 + Duration::from_millis(501), timeout),
            HeartbeatTick::Stalled
        );
    }

    #[test]
    fn monitor_resumed_value_is_healthy_after_stall() {
        let t0 = Instant::now();
        let timeout = Duration::from_millis(500);
        let mut m = HeartbeatMonitor::new(3, t0);
        assert_eq!(
            m.poll(3, t0 + Duration::from_millis(600), timeout),
            HeartbeatTick::Stalled
        );
        assert_eq!(
            m.poll(4, t0 + Duration::from_millis(650), timeout),
            HeartbeatTick::Healthy
        );
        assert_eq!(
            m.poll(4, t0 + Duration::from_millis(700), timeout),
            HeartbeatTick::Healthy
        );
    }

    #[test]
    fn registry_force_ungrab_calls_each_fd_once_and_dedups() {
        let calls = Arc::new(StdMutex::new(Vec::<i32>::new()));
        let calls_clone = Arc::clone(&calls);
        let registry = GrabRegistry::with_ungrab_fn(Box::new(move |fd| {
            calls_clone.lock().unwrap().push(fd);
            true
        }));
        registry.register_fd(11);
        registry.register_fd(12);
        registry.register_fd(11);
        registry.register_fd(12);

        let count = registry.force_ungrab_all();
        assert_eq!(count, 2);
        let mut recorded = calls.lock().unwrap().clone();
        recorded.sort_unstable();
        assert_eq!(recorded, vec![11, 12]);
    }

    #[test]
    fn registry_force_ungrab_returns_success_count() {
        let calls = Arc::new(StdMutex::new(Vec::<i32>::new()));
        let calls_clone = Arc::clone(&calls);
        let registry = GrabRegistry::with_ungrab_fn(Box::new(move |fd| {
            calls_clone.lock().unwrap().push(fd);
            fd != 21
        }));
        registry.register_fd(20);
        registry.register_fd(21);
        registry.register_fd(22);

        assert_eq!(registry.force_ungrab_all(), 2);
        assert_eq!(calls.lock().unwrap().len(), 3);
        assert_eq!(registry.force_ungrab_all(), 2);
        assert_eq!(calls.lock().unwrap().len(), 6);
    }

    #[test]
    fn registry_unregister_removes_and_is_idempotent() {
        let calls = Arc::new(StdMutex::new(Vec::<i32>::new()));
        let calls_clone = Arc::clone(&calls);
        let registry = GrabRegistry::with_ungrab_fn(Box::new(move |fd| {
            calls_clone.lock().unwrap().push(fd);
            true
        }));
        registry.register_fd(31);
        registry.unregister_fd(31);
        registry.unregister_fd(31);
        assert_eq!(registry.force_ungrab_all(), 0);
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn registry_empty_is_noop() {
        let registry = GrabRegistry::with_ungrab_fn(Box::new(|_| true));
        assert_eq!(registry.force_ungrab_all(), 0);
        assert!(!registry.passive_requested());
    }

    #[test]
    fn registry_passive_request_is_sticky() {
        let registry = GrabRegistry::with_ungrab_fn(Box::new(|_| true));
        assert!(!registry.passive_requested());
        registry.request_passive();
        assert!(registry.passive_requested());
        registry.request_passive();
        assert!(registry.passive_requested());
        let _ = registry.force_ungrab_all();
        assert!(registry.passive_requested());
    }

    #[test]
    fn supervisor_detects_stall_and_ungrabs_all() {
        let heartbeat = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(StdMutex::new(Vec::<i32>::new()));
        let calls_clone = Arc::clone(&calls);
        let registry = Arc::new(GrabRegistry::with_ungrab_fn(Box::new(move |fd| {
            calls_clone.lock().unwrap().push(fd);
            true
        })));
        registry.register_fd(41);
        registry.register_fd(42);

        let handle = spawn_grab_supervisor(
            heartbeat,
            stop,
            Arc::clone(&registry),
            Duration::from_millis(40),
            Duration::from_millis(5),
        )
        .expect("spawn supervisor");
        handle.join().expect("supervisor thread panicked");

        assert!(registry.passive_requested());
        let mut recorded = calls.lock().unwrap().clone();
        recorded.sort_unstable();
        assert_eq!(recorded, vec![41, 42]);
    }

    #[test]
    fn supervisor_stops_when_heartbeat_alive_and_stop_set() {
        let heartbeat = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let registry = Arc::new(GrabRegistry::with_ungrab_fn(Box::new(|_| true)));
        let handle = spawn_grab_supervisor(
            Arc::clone(&heartbeat),
            Arc::clone(&stop),
            Arc::clone(&registry),
            Duration::from_millis(200),
            Duration::from_millis(5),
        )
        .expect("spawn supervisor");

        // Keep bumping the heartbeat for a few intervals, then stop.
        for _ in 0..4 {
            bump_heartbeat(&heartbeat);
            thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Release);
        handle.join().expect("supervisor thread panicked");
        assert!(!registry.passive_requested());
    }

    #[test]
    fn systemd_period_valid_values() {
        assert_eq!(
            systemd_watchdog_period(Some("6000000")),
            Some(Duration::from_millis(3000))
        );
        assert_eq!(
            systemd_watchdog_period(Some(" 400000 ")),
            Some(Duration::from_millis(200))
        );
    }

    #[test]
    fn systemd_period_below_minimum_is_disabled_without_clamping() {
        assert_eq!(systemd_watchdog_period(Some("1000")), None);
        assert_eq!(systemd_watchdog_period(Some("199999")), None);
        assert_eq!(systemd_watchdog_period(Some("200000")), None);
        assert_eq!(systemd_watchdog_period(Some("200001")), None);
        assert_eq!(systemd_watchdog_period(Some("399999")), None);
        assert_eq!(
            systemd_watchdog_period(Some("400000")),
            Some(Duration::from_millis(200))
        );
        assert_eq!(
            systemd_watchdog_period(Some("400001")),
            Some(Duration::from_millis(200))
        );
        assert_eq!(
            systemd_watchdog_period(Some("400002")),
            Some(Duration::from_micros(200_001))
        );
    }

    #[test]
    fn systemd_period_invalid_and_zero_are_none() {
        assert_eq!(systemd_watchdog_period(None), None);
        assert_eq!(systemd_watchdog_period(Some("")), None);
        assert_eq!(systemd_watchdog_period(Some("0")), None);
        assert_eq!(systemd_watchdog_period(Some("-5")), None);
        assert_eq!(systemd_watchdog_period(Some("abc")), None);
        assert_eq!(systemd_watchdog_period(Some("12.5")), None);
    }

    #[test]
    fn sleep_with_progress_advances_heartbeat_during_bounded_sleep() {
        let _scope = BackendProgressScope::enter();
        let heartbeat = global_heartbeat();
        let before = heartbeat.load(Ordering::Relaxed);
        let started = Instant::now();
        sleep_with_progress(Duration::from_millis(250));
        let elapsed = started.elapsed();
        let after = heartbeat.load(Ordering::Relaxed);
        assert!(
            elapsed >= Duration::from_millis(250),
            "sleep must still last the requested time: {elapsed:?}"
        );
        assert!(
            after.wrapping_sub(before) >= 3,
            "entry and each bounded slice must advance the heartbeat: {before} -> {after}"
        );

        let zero_started = Instant::now();
        sleep_with_progress(Duration::ZERO);
        assert!(
            zero_started.elapsed() < Duration::from_millis(50),
            "zero sleep must return immediately"
        );
    }

    #[test]
    fn run_with_bounded_progress_advances_heartbeat_while_call_blocks() {
        let _scope = BackendProgressScope::enter();
        let heartbeat = global_heartbeat();
        let before = heartbeat.load(Ordering::Relaxed);
        let started = Instant::now();
        let value = run_with_bounded_progress(Duration::from_millis(1000), || {
            thread::sleep(Duration::from_millis(350));
            7u32
        });
        let elapsed = started.elapsed();
        let after = heartbeat.load(Ordering::Relaxed);
        assert_eq!(value, 7, "the wrapped call result must pass through");
        assert!(
            elapsed >= Duration::from_millis(350),
            "the wrapped call must not be shortened: {elapsed:?}"
        );
        assert!(
            after.wrapping_sub(before) >= 4,
            "the helper thread must advance the heartbeat every pulse while blocked: \
             {before} -> {after}"
        );

        assert_eq!(
            run_with_bounded_progress(Duration::ZERO, || "unwrapped"),
            "unwrapped",
            "zero budget must run the call directly"
        );
    }

    #[test]
    fn progress_helpers_only_tick_inside_backend_scope() {
        assert!(
            !in_backend_progress_scope(),
            "fresh test thread must not be in backend progress scope"
        );
        assert!(
            !progress_tick(),
            "progress_tick outside backend scope must be a no-op"
        );
        with_backend_progress(|| {
            assert!(in_backend_progress_scope());
            assert!(
                progress_tick(),
                "progress_tick inside backend scope must advance the heartbeat"
            );
        });
        assert!(
            !in_backend_progress_scope(),
            "leaving backend scope must restore the previous state"
        );

        let mut ran = false;
        let value = run_with_bounded_progress(Duration::from_millis(500), || {
            ran = true;
            11u8
        });
        assert_eq!(value, 11);
        assert!(ran, "unscoped bounded helper must still run its closure");
    }

    #[test]
    fn systemd_period_large_value_does_not_panic() {
        let expected = Duration::from_micros(u64::MAX / 2);
        assert_eq!(
            systemd_watchdog_period(Some(&u64::MAX.to_string())),
            Some(expected)
        );
    }

    #[test]
    fn systemd_period_small_timeout_is_disabled_not_clamped_above_half() {
        for raw in ["100000", "150000", "199999", "200000", "399999"] {
            assert_eq!(
                systemd_watchdog_period(Some(raw)),
                None,
                "WATCHDOG_USEC={raw}us cannot keep a ping period above heartbeat cadence and below half the timeout"
            );
        }

        let period =
            systemd_watchdog_period(Some("400000")).expect("400ms WatchdogSec is supported");
        let timeout = Duration::from_micros(400_000);
        assert!(
            period <= timeout / 2,
            "period {period:?} must not be clamped above half of {timeout:?}"
        );
        assert!(
            period > PROGRESS_PULSE_INTERVAL,
            "period {period:?} must stay above the heartbeat cadence"
        );
    }
}
