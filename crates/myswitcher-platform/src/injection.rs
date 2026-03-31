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

/// Safe text injection function that checks suppression before injecting.
///
/// This function performs an atomic check-and-mark operation to prevent
/// TOCTOU (time-of-check-time-of-use) race conditions. The suppression
/// check and injection start mark are performed under a single lock.
///
/// The lock is held during the entire injection to prevent concurrent
/// injection attempts and avoid race conditions.
///
/// # Arguments
/// * `suppressor` - The injection suppressor to check
/// * `_text` - The text to inject (for logging/context purposes)
/// * `inject_fn` - The actual injection function to call if not suppressed
///
/// # Returns
/// * `Ok(true)` if injection was performed
/// * `Ok(false)` if injection was suppressed
/// * `Err(_)` if injection failed
pub fn safe_inject_text<F>(
    suppressor: &InjectionSuppressor,
    _text: &str,
    inject_fn: F,
) -> Result<bool, anyhow::Error>
where
    F: FnOnce() -> Result<(), anyhow::Error>,
{
    let mut inner = suppressor.inner.lock();

    // Atomic check: is injection currently suppressed?
    if let Some(start) = inner.injection_start {
        if start.elapsed() < inner.suppression_window {
            return Ok(false);
        }
    }

    // Atomic mark: start new injection session
    inner.injection_start = Some(Instant::now());
    inner.injected_count = 0;

    // Hold the lock during injection to prevent concurrent injection attempts
    // This prevents race conditions where multiple threads could inject simultaneously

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
}
