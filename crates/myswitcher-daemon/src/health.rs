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
    /// This method should be called when the backend is detected as unhealthy.
    /// It performs recovery actions and returns `true` if recovery was attempted.
    ///
    /// # Recovery Actions
    ///
    /// - Log the unhealthy state
    /// - Reset consecutive failures (allowing fresh start)
    /// - Update last event time
    ///
    /// # Returns
    ///
    /// `true` if recovery was attempted (backend was unhealthy),
    /// `false` if backend was already healthy.
    pub fn attempt_recovery(&self) -> bool {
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

        // Reset failure counters to allow fresh start
        inner.consecutive_failures = 0;
        inner.last_event_time = Some(Instant::now());

        info!("backend recovery completed");
        true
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
    }
}
