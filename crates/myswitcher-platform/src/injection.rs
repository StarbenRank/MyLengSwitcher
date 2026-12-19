//! Safe injection module with suppression windows to prevent injection loops.
//!
//! This module provides mechanisms to suppress keyboard injection during
//! active injection periods, preventing zalgo-like recursion when the
//! virtual keyboard emits characters that would be re-captured by the
//! physical keyboard reader.

use parking_lot::Mutex;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Default suppression window duration in milliseconds.
const DEFAULT_SUPPRESSION_WINDOW_MS: u64 = 100;

/// Thread-safe injection suppressor that tracks injection state
/// and provides suppression window functionality.
///
/// Cheaply cloneable: every clone shares the same state, so the injector,
/// the capture thread and the backend loop all observe the same injection
/// activity (own-vs-user event filtering on X11 RECORD).
#[derive(Debug, Clone)]
pub struct InjectionSuppressor {
    inner: Arc<Mutex<SuppressorInner>>,
}

#[derive(Debug)]
struct SuppressorInner {
    /// When the current injection started
    injection_start: Option<Instant>,
    /// Suppression window duration
    suppression_window: Duration,
    /// Number of injected protocol events currently being emitted
    /// (RAII markers from [`InjectionSuppressor::begin_injection`]).
    active_injections: usize,
    /// When the last injected event finished; captured events within
    /// `suppression_window` after it are still our own.
    last_injection_end: Option<Instant>,
}

impl InjectionSuppressor {
    /// Creates a new InjectionSuppressor with default suppression window (100ms).
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SuppressorInner {
                injection_start: None,
                suppression_window: Duration::from_millis(DEFAULT_SUPPRESSION_WINDOW_MS),
                active_injections: 0,
                last_injection_end: None,
            })),
        }
    }

    /// Marks one injected protocol event as in progress.
    ///
    /// The returned guard keeps the marker for its whole lifetime (including
    /// error paths, since it is dropped on early return) and opens the
    /// post-injection suppression window when dropped.
    #[must_use = "dropping the guard immediately ends the injection marker"]
    pub fn begin_injection(&self) -> InjectionGuard<'_> {
        self.inner.lock().active_injections += 1;
        InjectionGuard { suppressor: self }
    }

    /// True while captured input may be produced by our own injection: an
    /// injected event is in progress or the suppression window after the last
    /// one has not elapsed. Such events are not user input and must not feed
    /// the token buffer or the physical press counters.
    pub fn should_ignore_captured_event(&self) -> bool {
        let inner = self.inner.lock();
        should_ignore_captured(
            inner.active_injections,
            inner.last_injection_end,
            inner.suppression_window,
            Instant::now(),
        )
    }
}

/// Pure own-vs-user decision for one captured event: injected events (and the
/// events still in flight right after them) are ours, everything outside the
/// window is user input.
fn should_ignore_captured(
    active_injections: usize,
    last_injection_end: Option<Instant>,
    suppression_window: Duration,
    now: Instant,
) -> bool {
    if active_injections > 0 {
        return true;
    }
    last_injection_end
        .is_some_and(|end| now.saturating_duration_since(end) < suppression_window)
}

/// RAII marker for one in-progress injected event; see
/// [`InjectionSuppressor::begin_injection`].
#[derive(Debug)]
pub struct InjectionGuard<'a> {
    suppressor: &'a InjectionSuppressor,
}

impl Drop for InjectionGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.suppressor.inner.lock();
        inner.active_injections = inner.active_injections.saturating_sub(1);
        inner.last_injection_end = Some(Instant::now());
    }
}

impl Default for InjectionSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

/// Check if injection is currently suppressed and mark the start if not.
///
/// This function performs an atomic check-and-mark operation to prevent
/// TOCTOU (time-of-check-time-of-use) race conditions. The suppression
/// check and injection start mark are performed under a single lock.
///
/// # Returns
/// * `true` if injection should proceed (was not suppressed, now marked)
/// * `false` if injection is currently suppressed
///
/// # Important
/// This function ONLY checks and marks - it does NOT perform injection.
pub fn should_inject(suppressor: &InjectionSuppressor) -> bool {
    let mut inner = suppressor.inner.lock();

    // Check: is injection currently suppressed?
    if let Some(start) = inner.injection_start {
        if start.elapsed() < inner.suppression_window {
            false // Suppressed - return false and release lock
        } else {
            // Mark: start new injection session
            inner.injection_start = Some(Instant::now());
            true // Not suppressed - proceed and release lock
        }
    } else {
        // First injection - mark as started
        inner.injection_start = Some(Instant::now());
        true
    }
}

/// Safe text injection function that checks suppression before injecting.
///
/// This function separates the check-and-mark phase from the injection phase
/// to prevent deadlocks. The check-and-mark is performed atomically under
/// a lock, but the lock is released before calling the injection function.
///
/// The injection function is called WITHOUT holding the suppressor lock.
/// This prevents deadlocks if the injection fails, ensuring that keyboard
/// events can continue to be processed and the suppressor can be accessed
/// by other threads.
///
/// # Arguments
/// * `suppressor` - The injection suppressor to check and mark
/// * `_text` - The text to inject (for logging/context purposes)
/// * `inject_fn` - The actual injection function to call if not suppressed
///
/// # Returns
/// * `Ok(true)` if injection was performed
/// * `Ok(false)` if injection was suppressed
/// * `Err(_)` if injection failed
///
/// # Important
/// If injection fails (inject_fn returns Err), the suppressor remains marked.
/// The suppression window will expire after the configured duration, allowing
/// subsequent injection attempts to proceed. This is intentional - it prevents
/// rapid retry loops from spamming failed injections.
pub fn safe_inject_text<F>(
    suppressor: &InjectionSuppressor,
    _text: &str,
    inject_fn: F,
) -> Result<bool, anyhow::Error>
where
    F: FnOnce() -> Result<(), anyhow::Error>,
{
    // Phase 1: Atomic check-and-mark (under lock)
    // The lock is released at the end of this block
    let should_inject = should_inject(suppressor);

    // Phase 2: Injection (WITHOUT lock)
    // This is critical - holding the lock during injection would cause deadlock
    // if inject_fn fails and the error handler tries to access the suppressor
    if !should_inject {
        return Ok(false);
    }

    // Perform injection WITHOUT holding the suppressor lock
    // If this fails, the suppressor remains marked but the window will expire
    inject_fn()?;

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_inject_text_performs_injection_when_not_suppressed() {
        let suppressor = InjectionSuppressor::new();
        let mut called = false;

        let result = safe_inject_text(&suppressor, "test", || {
            called = true;
            Ok(())
        });

        assert!(result.is_ok());
        assert!(result.unwrap());
        assert!(called);
    }

    #[test]
    fn test_safe_inject_text_suppressed_when_already_injecting() {
        let suppressor = InjectionSuppressor::new();

        // First successful injection opens the suppression window.
        let first = safe_inject_text(&suppressor, "test", || Ok(()));
        assert!(first.is_ok());
        assert!(first.unwrap());

        let mut called = false;
        let result = safe_inject_text(&suppressor, "test", || {
            called = true;
            Ok(())
        });

        assert!(result.is_ok());
        assert!(!result.unwrap());
        assert!(!called);
    }

    #[test]
    fn test_safe_inject_text_propagates_error() {
        let suppressor = InjectionSuppressor::new();

        let result = safe_inject_text(&suppressor, "test", || {
            Err(anyhow::anyhow!("injection failed"))
        });

        assert!(result.is_err());

        // The suppressor remains marked after the error: an immediate retry
        // within the suppression window is a no-op.
        let retry = safe_inject_text(&suppressor, "test", || Ok(()));
        assert!(retry.is_ok());
        assert!(!retry.unwrap());
    }

    #[test]
    fn test_injection_error_does_not_cause_deadlock() {
        // Regression test for keyboard hang bug (2026-03-31)
        // Previously, safe_inject_text held the mutex during injection,
        // causing a deadlock if inject_fn returned an error.

        let suppressor = InjectionSuppressor::new();

        // Simulate injection error
        let result = safe_inject_text(&suppressor, "test", || {
            Err(anyhow::anyhow!("injection failed"))
        });

        assert!(result.is_err());

        // CRITICAL: This must return immediately, not deadlock
        // If the mutex was held during injection, this would hang forever
        // Should be suppressed (injection started but failed): an immediate
        // retry returns Ok(false) without blocking.
        let retry = safe_inject_text(&suppressor, "test", || Ok(()));
        assert!(retry.is_ok());
        assert!(!retry.unwrap());

        // After window expires, injection proceeds again
        std::thread::sleep(Duration::from_millis(110));
        let result = safe_inject_text(&suppressor, "test", || Ok(()));
        assert!(result.is_ok());
        assert!(result.unwrap());
    }

    #[test]
    fn test_concurrent_access_after_error() {
        // Test that multiple threads can access suppressor after an error
        // Each thread gets its own suppressor to avoid contention
        let mut handles = vec![];

        // Spawn multiple threads, each with its own suppressor
        for i in 0..5 {
            let handle = std::thread::spawn(move || {
                let suppressor = InjectionSuppressor::new();

                // First injection fails
                let result1 =
                    safe_inject_text(&suppressor, "test1", || Err(anyhow::anyhow!("error {}", i)));
                assert!(result1.is_err());

                // Should still be suppressed (window active): an immediate
                // retry is a no-op
                let retry = safe_inject_text(&suppressor, "test1", || Ok(()));
                assert!(retry.is_ok());
                assert!(!retry.unwrap());

                // Wait for window to expire
                std::thread::sleep(Duration::from_millis(110));

                // Second injection should also fail (same error)
                let result2 =
                    safe_inject_text(&suppressor, "test2", || Err(anyhow::anyhow!("error {}", i)));
                assert!(result2.is_err());

                true
            });
            handles.push(handle);
        }

        // All threads should complete without deadlock
        for handle in handles {
            assert!(handle.join().unwrap());
        }
    }

    #[test]
    fn captured_event_decision_distinguishes_own_from_user_events() {
        let now = Instant::now();
        let window = Duration::from_millis(100);

        // No injection ever happened: user input.
        assert!(!should_ignore_captured(0, None, window, now));
        // Injection in progress: our own event.
        assert!(should_ignore_captured(1, None, window, now));
        // Injection just finished: events still in flight are ours.
        assert!(should_ignore_captured(0, Some(now), window, now));
        // Window elapsed: user input again.
        assert!(!should_ignore_captured(0, Some(now), window, now + window));
    }

    #[test]
    fn begin_injection_marks_activity_until_window_expires() {
        let suppressor = InjectionSuppressor::new();
        assert!(!suppressor.should_ignore_captured_event());

        {
            let _guard = suppressor.begin_injection();
            assert!(suppressor.should_ignore_captured_event());
        }

        // Grace window after the last injected event.
        assert!(suppressor.should_ignore_captured_event());

        std::thread::sleep(Duration::from_millis(110));
        assert!(!suppressor.should_ignore_captured_event());
    }

    #[test]
    fn cloned_suppressor_shares_injection_activity() {
        let suppressor = InjectionSuppressor::new();
        let clone = suppressor.clone();
        let guard = clone.begin_injection();
        assert!(suppressor.should_ignore_captured_event());
        drop(guard);
        assert!(suppressor.should_ignore_captured_event());
    }
}
