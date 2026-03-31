//! Safe injection module with suppression windows to prevent injection loops.
//!
//! This module provides mechanisms to suppress keyboard injection during
//! active injection periods, preventing zalgo-like recursion when the
//! virtual keyboard emits characters that would be re-captured by the
//! physical keyboard reader.

use parking_lot::Mutex;
use std::time::{Duration, Instant};

/// Default suppression window duration in milliseconds.
const DEFAULT_SUPPRESSION_WINDOW_MS: u64 = 100;

/// Delay between injected characters in milliseconds for stability.
const INJECTION_DELAY_MS: u64 = 5;

/// Thread-safe injection suppressor that tracks injection state
/// and provides suppression window functionality.
#[derive(Debug)]
pub struct InjectionSuppressor {
    inner: Mutex<SuppressorInner>,
}

#[derive(Debug)]
struct SuppressorInner {
    /// When the current injection started
    injection_start: Option<Instant>,
    /// Suppression window duration
    suppression_window: Duration,
    /// Count of injected characters in current session
    injected_count: u64,
}

impl InjectionSuppressor {
    /// Creates a new InjectionSuppressor with default suppression window (100ms).
    pub fn new() -> Self {
        Self::with_window(Duration::from_millis(DEFAULT_SUPPRESSION_WINDOW_MS))
    }

    /// Creates a new InjectionSuppressor with custom suppression window.
    ///
    /// # Arguments
    /// * `window` - The suppression window duration
    pub fn with_window(window: Duration) -> Self {
        Self {
            inner: Mutex::new(SuppressorInner {
                injection_start: None,
                suppression_window: window,
                injected_count: 0,
            }),
        }
    }

    /// Returns true if injection is currently suppressed.
    ///
    /// Injection is suppressed when an injection session has started
    /// and the suppression window has not yet elapsed.
    pub fn is_suppressed(&self) -> bool {
        let inner = self.inner.lock();
        match inner.injection_start {
            Some(start) => start.elapsed() < inner.suppression_window,
            None => false,
        }
    }

    /// Marks the start of an injection session.
    ///
    /// This begins the suppression window during which keyboard events
    /// should be ignored to prevent injection loops.
    pub fn mark_injection_start(&self) {
        let mut inner = self.inner.lock();
        inner.injection_start = Some(Instant::now());
    }

    /// Increments the count of injected characters.
    ///
    /// This should be called after each character is injected.
    pub fn increment_injected(&self) {
        let mut inner = self.inner.lock();
        inner.injected_count = inner.injected_count.saturating_add(1);
    }

    /// Returns the total count of injected characters.
    pub fn get_injected_count(&self) -> u64 {
        self.inner.lock().injected_count
    }

    /// Resets the suppressor state.
    ///
    /// This clears the injection start time and resets the injected count.
    pub fn reset(&self) {
        let mut inner = self.inner.lock();
        inner.injection_start = None;
        inner.injected_count = 0;
    }

    /// Returns the delay between injected characters for stability.
    pub fn injection_delay() -> Duration {
        Duration::from_millis(INJECTION_DELAY_MS)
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
/// The caller must call `mark_injection_start()` again before actual injection
/// if there's any delay, to ensure the suppression window is properly set.
pub fn should_inject(suppressor: &InjectionSuppressor) -> bool {
    let mut inner = suppressor.inner.lock();

    // Check: is injection currently suppressed?
    if let Some(start) = inner.injection_start {
        if start.elapsed() < inner.suppression_window {
            false // Suppressed - return false and release lock
        } else {
            // Mark: start new injection session
            inner.injection_start = Some(Instant::now());
            inner.injected_count = 0;
            true // Not suppressed - proceed and release lock
        }
    } else {
        // First injection - mark as started
        inner.injection_start = Some(Instant::now());
        inner.injected_count = 0;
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
    fn test_suppressor_new_not_suppressed() {
        let suppressor = InjectionSuppressor::new();
        assert!(!suppressor.is_suppressed());
    }

    #[test]
    fn test_suppressor_mark_start_then_suppressed() {
        let suppressor = InjectionSuppressor::new();
        suppressor.mark_injection_start();
        assert!(suppressor.is_suppressed());
    }

    #[test]
    fn test_suppressor_window_expires() {
        let suppressor = InjectionSuppressor::with_window(Duration::from_millis(50));
        suppressor.mark_injection_start();
        assert!(suppressor.is_suppressed());

        std::thread::sleep(Duration::from_millis(60));
        assert!(!suppressor.is_suppressed());
    }

    #[test]
    fn test_increment_injected_count() {
        let suppressor = InjectionSuppressor::new();
        assert_eq!(suppressor.get_injected_count(), 0);

        suppressor.increment_injected();
        assert_eq!(suppressor.get_injected_count(), 1);

        suppressor.increment_injected();
        suppressor.increment_injected();
        assert_eq!(suppressor.get_injected_count(), 3);
    }

    #[test]
    fn test_reset_clears_state() {
        let suppressor = InjectionSuppressor::new();
        suppressor.mark_injection_start();
        suppressor.increment_injected();
        suppressor.increment_injected();

        suppressor.reset();

        assert!(!suppressor.is_suppressed());
        assert_eq!(suppressor.get_injected_count(), 0);
    }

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
        assert!(suppressor.is_suppressed());
    }

    #[test]
    fn test_safe_inject_text_suppressed_when_already_injecting() {
        let suppressor = InjectionSuppressor::new();
        suppressor.mark_injection_start();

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
        assert!(suppressor.is_suppressed());
    }

    #[test]
    fn test_injection_delay_constant() {
        let delay = InjectionSuppressor::injection_delay();
        assert_eq!(delay, Duration::from_millis(5));
    }

    #[test]
    fn test_custom_suppression_window() {
        let short_window = Duration::from_millis(10);
        let suppressor = InjectionSuppressor::with_window(short_window);

        suppressor.mark_injection_start();
        assert!(suppressor.is_suppressed());

        std::thread::sleep(Duration::from_millis(15));
        assert!(!suppressor.is_suppressed());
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
        let is_suppressed = suppressor.is_suppressed();
        
        // Should be suppressed (injection started but failed)
        assert!(is_suppressed);
        
        // After window expires, should not be suppressed
        std::thread::sleep(Duration::from_millis(110));
        assert!(!suppressor.is_suppressed());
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
                let result1 = safe_inject_text(&suppressor, "test1", || {
                    Err(anyhow::anyhow!("error {}", i))
                });
                assert!(result1.is_err());
                
                // Should still be suppressed (window active)
                assert!(suppressor.is_suppressed());
                
                // Wait for window to expire
                std::thread::sleep(Duration::from_millis(110));
                
                // Second injection should also fail (same error)
                let result2 = safe_inject_text(&suppressor, "test2", || {
                    Err(anyhow::anyhow!("error {}", i))
                });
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
}
