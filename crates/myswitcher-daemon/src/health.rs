//! Backend health monitoring with automatic recovery support.
//!
//! This module provides health tracking for the input backend,
//! detecting unhealthy states and supporting automatic recovery.

use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tracing::{info, warn};

/// Statistics about backend health state.
#[derive(Debug, Clone)]
pub struct HealthStats {
    /// Time of the last successful event.
    pub last_event_time: Option<Instant>,
    /// Total number of errors since creation.
    pub error_count: u32,
    /// Number of consecutive failures.
    pub consecutive_failures: u32,
    /// Current health status.
    pub is_healthy: bool,
    /// Maximum allowed consecutive failures before unhealthy.
    pub max_failures: u32,
    /// Timeout duration for considering backend unhealthy.
    pub timeout: Duration,
    /// Total number of recovery attempts performed.
    pub recovery_attempts: u32,
    /// Number of recovery attempts that reported success.
    pub successful_recoveries: u32,
}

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
    recovery_attempts: u32,
    successful_recoveries: u32,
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
                recovery_attempts: 0,
                successful_recoveries: 0,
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
        inner.error_count += 1;
        inner.consecutive_failures += 1;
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

    /// Get current health statistics.
    ///
    /// Returns a snapshot of the current health state.
    /// This method is thread-safe.
    pub fn get_stats(&self) -> HealthStats {
        let inner = self.inner.lock();
        let is_healthy = self.is_healthy_inner(&inner);
        HealthStats {
            last_event_time: inner.last_event_time,
            error_count: inner.error_count,
            consecutive_failures: inner.consecutive_failures,
            is_healthy,
            max_failures: inner.max_failures,
            timeout: inner.timeout,
            recovery_attempts: inner.recovery_attempts,
            successful_recoveries: inner.successful_recoveries,
        }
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

        inner.recovery_attempts = inner.recovery_attempts.saturating_add(1);

        if recovery_succeeded {
            inner.successful_recoveries = inner.successful_recoveries.saturating_add(1);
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

    /// Get the error count.
    ///
    /// Returns the total number of errors since creation.
    pub fn error_count(&self) -> u32 {
        self.inner.lock().error_count
    }

    /// Get the consecutive failure count.
    ///
    /// Returns the number of consecutive failures without a success.
    pub fn consecutive_failures(&self) -> u32 {
        self.inner.lock().consecutive_failures
    }

    /// Get the total number of recovery attempts recorded.
    pub fn recovery_attempts(&self) -> u32 {
        self.inner.lock().recovery_attempts
    }

    /// Get the number of recovery attempts that reported success.
    pub fn successful_recoveries(&self) -> u32 {
        self.inner.lock().successful_recoveries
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
    fn test_default_values() {
        let health = BackendHealth::default();
        let stats = health.get_stats();
        assert_eq!(stats.max_failures, 3);
        assert_eq!(stats.timeout, Duration::from_millis(1000));
    }

    #[test]
    fn test_initial_state() {
        let health = BackendHealth::new(3, 1000);
        assert!(health.is_healthy());
        assert_eq!(health.error_count(), 0);
        assert_eq!(health.consecutive_failures(), 0);
        assert_eq!(health.recovery_attempts(), 0);
        assert_eq!(health.successful_recoveries(), 0);
    }

    #[test]
    fn attempt_recovery_records_attempts_and_resets_counters_on_success() {
        let health = BackendHealth::new(2, 60_000);
        health.mark_failure();
        health.mark_failure();
        assert!(!health.is_healthy());
        assert!(health.failure_threshold_reached());

        // A failed recovery keeps the backend unhealthy and counts the attempt.
        assert!(health.attempt_recovery(false));
        assert!(!health.is_healthy());
        assert_eq!(health.recovery_attempts(), 1);
        assert_eq!(health.successful_recoveries(), 0);
        assert_eq!(health.consecutive_failures(), 2);

        // A successful recovery clears the failure state.
        assert!(health.attempt_recovery(true));
        assert!(health.is_healthy());
        assert!(!health.failure_threshold_reached());
        assert_eq!(health.recovery_attempts(), 2);
        assert_eq!(health.successful_recoveries(), 1);
        assert_eq!(health.consecutive_failures(), 0);
    }

    #[test]
    fn attempt_recovery_is_noop_when_healthy() {
        let health = BackendHealth::default();
        assert!(!health.attempt_recovery(true));
        assert!(!health.attempt_recovery(false));
        assert_eq!(health.recovery_attempts(), 0);
        assert_eq!(health.successful_recoveries(), 0);
    }

    #[test]
    fn failure_threshold_reached_ignores_idle_timeout() {
        // 1ms timeout: the backend goes unhealthy on the idle timeout alone.
        let health = BackendHealth::new(5, 1);
        health.mark_success();
        std::thread::sleep(Duration::from_millis(5));
        assert!(!health.is_healthy(), "idle backend must be timeout-unhealthy");
        // One failure is below the threshold: no device-level recovery is due.
        health.mark_failure();
        assert!(!health.failure_threshold_reached());
    }
}
