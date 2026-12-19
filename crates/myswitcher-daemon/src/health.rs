//! Backend health monitoring with automatic recovery support.
//!
//! This module provides health tracking for the input backend,
//! detecting unhealthy states and supporting automatic recovery.

use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};

/// Backend health tracker with automatic failure detection.
///
/// Tracks backend health based on:
/// - Consecutive failure count
/// - Time since last successful event
///
/// Uses `parking_lot::Mutex` for thread-safe state management.
#[derive(Debug)]
pub struct BackendHealth {
    inner: Arc<Mutex<HealthInner>>,
}

#[derive(Debug)]
struct HealthInner {
    last_event_time: Option<Instant>,
    error_count: u32,
    consecutive_failures: u32,
    max_failures: u32,
    timeout: Duration,
}

impl BackendHealth {
    /// Create a new health tracker.
    ///
    /// # Arguments
    ///
    /// * `max_failures` - Maximum consecutive failures before unhealthy.
    /// * `timeout_ms` - Timeout in milliseconds without events before unhealthy.
    ///
    /// # Example
    ///
    /// ```
    /// use myswitcher_daemon::health::BackendHealth;
    ///
    /// let health = BackendHealth::new(3, 1000); // 3 failures, 1 second timeout
    /// assert!(health.is_healthy());
    /// ```
    pub fn new(max_failures: u32, timeout_ms: u64) -> Self {
        // Validate timeout_ms - 0 is not allowed
        let timeout_ms = if timeout_ms == 0 {
            eprintln!("warning: timeout_ms=0 is not allowed, using default 1000ms");
            1000
        } else {
            timeout_ms
        };

        // Validate max_failures - 0 is not allowed, use default 3
        let max_failures = if max_failures == 0 {
            eprintln!("warning: max_failures=0 is not allowed, using default 3");
            3
        } else {
            max_failures
        };

        Self {
            inner: Arc::new(Mutex::new(HealthInner {
                last_event_time: None,
                error_count: 0,
                consecutive_failures: 0,
                max_failures,
                timeout: Duration::from_millis(timeout_ms),
            })),
        }
    }

    /// Mark a successful event.
    ///
    /// Updates the last event time and resets consecutive failure counter.
    /// This method is thread-safe.
    pub fn mark_success(&self) {
        let mut inner = self.inner.lock();
        inner.last_event_time = Some(Instant::now());
        inner.consecutive_failures = 0;
    }

    /// Mark a failure event.
    ///
    /// Increments both error_count and consecutive_failures.
    /// This method is thread-safe.
    pub fn mark_failure(&self) {
        let mut inner = self.inner.lock();
        // F18: saturating_add — патологический цикл отказов не должен
        // переполнять u32 (в debug-сборках это panic на живом бэкенде).
        inner.error_count = inner.error_count.saturating_add(1);
        inner.consecutive_failures = inner.consecutive_failures.saturating_add(1);
    }

    /// Check if the backend is currently healthy.
    ///
    /// Returns `false` if:
    /// - Consecutive failures >= max_failures
    /// - Time since last event > timeout
    ///
    /// This method is thread-safe.
    pub fn is_healthy(&self) -> bool {
        let inner = self.inner.lock();
        self.is_healthy_inner(&inner)
    }

    /// Internal health check without locking.
    fn is_healthy_inner(&self, inner: &HealthInner) -> bool {
        // Check consecutive failures
        if inner.consecutive_failures >= inner.max_failures {
            return false;
        }

        // Check timeout
        if let Some(last_time) = inner.last_event_time {
            if last_time.elapsed() > inner.timeout {
                return false;
            }
        }

        true
    }

    /// Attempt to recover the backend from an unhealthy state.
    ///
    /// The caller performs the backend-specific recovery actions (for the
    /// evdev backend: re-enumeration and re-grab of keyboard devices, see
    /// `interactive::DeviceRecovery`) and reports whether they succeeded via
    /// `recovery_succeeded`. This method records the attempt and resets the
    /// failure counters only when the recovery succeeded, so a failed
    /// recovery keeps the backend flagged unhealthy (the caller paces
    /// retries with a backoff).
    ///
    /// # Returns
    ///
    /// `true` if a recovery attempt was recorded (backend was unhealthy),
    /// `false` if the backend was already healthy.
    pub fn attempt_recovery(&self, recovery_succeeded: bool) -> bool {
        let mut inner = self.inner.lock();

        // Check health inside lock to avoid race condition
        let is_healthy = self.is_healthy_inner(&inner);

        if is_healthy {
            return false;
        }

        warn!(
            "attempting backend recovery: consecutive_failures={}, error_count={}",
            inner.consecutive_failures, inner.error_count
        );

        if recovery_succeeded {
            // Reset failure counters to allow fresh start
            inner.consecutive_failures = 0;
            inner.last_event_time = Some(Instant::now());
            info!("backend recovery completed");
        } else {
            warn!("backend recovery attempt failed; will retry with backoff");
        }

        true
    }

    /// Whether consecutive failures have reached the configured threshold.
    ///
    /// Unlike [`is_healthy`](Self::is_healthy), this ignores the idle timeout:
    /// a backend that simply has not produced events for a while does not
    /// warrant device-level recovery.
    pub fn failure_threshold_reached(&self) -> bool {
        let inner = self.inner.lock();
        inner.consecutive_failures >= inner.max_failures
    }
}

impl Default for BackendHealth {
    /// Create a default health tracker.
    ///
    /// Uses default values:
    /// - max_failures: 3
    /// - timeout: 1000ms (1 second)
    fn default() -> Self {
        Self::new(3, 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_health_is_healthy_until_failure_threshold() {
        let health = BackendHealth::default();
        assert!(health.is_healthy());
        assert!(!health.failure_threshold_reached());

        for _ in 0..3 {
            health.mark_failure();
        }
        assert!(health.failure_threshold_reached());
        assert!(!health.is_healthy());
    }

    #[test]
    fn test_initial_state() {
        let health = BackendHealth::new(3, 1000);
        assert!(health.is_healthy());
    }

    #[test]
    fn attempt_recovery_resets_failure_state_only_on_success() {
        let health = BackendHealth::new(2, 60_000);
        health.mark_failure();
        health.mark_failure();
        assert!(!health.is_healthy());
        assert!(health.failure_threshold_reached());

        // A failed recovery keeps the backend unhealthy.
        assert!(health.attempt_recovery(false));
        assert!(!health.is_healthy());
        assert!(health.failure_threshold_reached());

        // A successful recovery clears the failure state.
        assert!(health.attempt_recovery(true));
        assert!(health.is_healthy());
        assert!(!health.failure_threshold_reached());
    }

    #[test]
    fn attempt_recovery_is_noop_when_healthy() {
        let health = BackendHealth::default();
        assert!(!health.attempt_recovery(true));
        assert!(!health.attempt_recovery(false));
        assert!(health.is_healthy());
    }

    #[test]
    fn failure_threshold_reached_ignores_idle_timeout() {
        // 1ms timeout: the backend goes unhealthy on the idle timeout alone.
        let health = BackendHealth::new(5, 1);
        health.mark_success();
        std::thread::sleep(Duration::from_millis(5));
        assert!(
            !health.is_healthy(),
            "idle backend must be timeout-unhealthy"
        );
        // One failure is below the threshold: no device-level recovery is due.
        health.mark_failure();
        assert!(!health.failure_threshold_reached());
    }

    // F18: счётчики упираются в u32::MAX вместо переполнения.
    #[test]
    fn mark_failure_saturates_counters_at_max() {
        let health = BackendHealth::default();
        {
            let mut inner = health.inner.lock();
            inner.error_count = u32::MAX;
            inner.consecutive_failures = u32::MAX;
        }
        health.mark_failure();
        let inner = health.inner.lock();
        assert_eq!(inner.error_count, u32::MAX);
        assert_eq!(inner.consecutive_failures, u32::MAX);
    }
}
