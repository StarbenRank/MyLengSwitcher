//! Integration tests for backend health checks and automatic recovery.
//!
//! These tests verify that the health monitoring system correctly tracks
//! backend health status, detects unhealthy states, and supports recovery.

use std::time::Duration;

use myswitcher_daemon::health::BackendHealth;

/// Test that BackendHealth can be created with default parameters.
#[test]
fn test_backend_health_creation() {
    let health = BackendHealth::new(3, 1000);
    assert!(health.is_healthy());
}

/// Test that default timeout is 1000ms.
#[test]
fn test_default_timeout() {
    let health = BackendHealth::new(3, 1000);
    let stats = health.get_stats();
    assert_eq!(stats.timeout, Duration::from_millis(1000));
}

/// Test that default max_failures is 3.
#[test]
fn test_default_max_failures() {
    let health = BackendHealth::new(3, 1000);
    let stats = health.get_stats();
    assert_eq!(stats.max_failures, 3);
}

/// Test that mark_success updates last_event_time.
#[test]
fn test_mark_success_updates_event_time() {
    let health = BackendHealth::new(3, 1000);

    std::thread::sleep(Duration::from_millis(10));
    health.mark_success();

    let stats = health.get_stats();
    assert!(stats.last_event_time.is_some());
}

/// Test that mark_success resets consecutive_failures.
#[test]
fn test_mark_success_resets_failures() {
    let health = BackendHealth::new(3, 1000);

    health.mark_failure();
    health.mark_failure();
    assert_eq!(health.get_stats().consecutive_failures, 2);

    health.mark_success();
    assert_eq!(health.get_stats().consecutive_failures, 0);
}

/// Test that mark_failure increments consecutive_failures.
#[test]
fn test_mark_failure_increments_counter() {
    let health = BackendHealth::new(3, 1000);

    health.mark_failure();
    assert_eq!(health.get_stats().consecutive_failures, 1);

    health.mark_failure();
    assert_eq!(health.get_stats().consecutive_failures, 2);

    health.mark_failure();
    assert_eq!(health.get_stats().consecutive_failures, 3);
}

/// Test that mark_failure increments error_count.
#[test]
fn test_mark_failure_increments_error_count() {
    let health = BackendHealth::new(3, 1000);

    health.mark_failure();
    health.mark_success();
    health.mark_failure();

    let stats = health.get_stats();
    assert_eq!(stats.error_count, 2);
}

/// Test that backend becomes unhealthy after max_failures.
#[test]
fn test_becomes_unhealthy_after_max_failures() {
    let health = BackendHealth::new(3, 1000);

    health.mark_failure();
    assert!(health.is_healthy());

    health.mark_failure();
    assert!(health.is_healthy());

    health.mark_failure();
    assert!(!health.is_healthy(), "should be unhealthy after 3 failures");
}

/// Test that backend stays unhealthy until success.
#[test]
fn test_stays_unhealthy_until_success() {
    let health = BackendHealth::new(3, 1000);

    health.mark_failure();
    health.mark_failure();
    health.mark_failure();
    assert!(!health.is_healthy());

    // Additional failures don't change unhealthy state
    health.mark_failure();
    assert!(!health.is_healthy());

    // Success restores healthy state
    health.mark_success();
    assert!(health.is_healthy());
}

/// Test that backend becomes unhealthy after timeout.
#[test]
fn test_becomes_unhealthy_after_timeout() {
    let health = BackendHealth::new(3, 100); // 100ms timeout

    health.mark_success();
    assert!(health.is_healthy());

    std::thread::sleep(Duration::from_millis(150));
    assert!(!health.is_healthy(), "should be unhealthy after timeout");
}

/// Test that success after timeout restores healthy state.
#[test]
fn test_success_after_timeout_restores_health() {
    let health = BackendHealth::new(3, 100);

    health.mark_success();
    std::thread::sleep(Duration::from_millis(150));
    assert!(!health.is_healthy());

    health.mark_success();
    assert!(health.is_healthy());
}

/// Test HealthStats contains all required fields.
#[test]
fn test_health_stats_fields() {
    let health = BackendHealth::new(3, 1000);
    health.mark_success();
    health.mark_failure();
    health.mark_failure();

    let stats = health.get_stats();

    assert!(stats.last_event_time.is_some());
    assert_eq!(stats.error_count, 2); // 2 failures
    assert_eq!(stats.consecutive_failures, 2);
    assert!(stats.is_healthy);
    assert_eq!(stats.max_failures, 3);
    assert_eq!(stats.timeout, Duration::from_millis(1000));
}

/// Test that is_healthy returns correct value initially.
#[test]
fn test_is_healthy_initial_state() {
    let health = BackendHealth::new(3, 1000);
    assert!(health.is_healthy(), "should be healthy on creation");
}

/// Test recovery scenario: unhealthy to healthy transition.
#[test]
fn test_recovery_scenario() {
    let health = BackendHealth::new(3, 100);

    // Make unhealthy via failures
    for _ in 0..3 {
        health.mark_failure();
    }
    assert!(!health.is_healthy());

    // Simulate recovery
    health.mark_success();
    assert!(health.is_healthy(), "should be healthy after recovery");
}

/// Test that zero max_failures uses default value of 3.
#[test]
fn test_zero_max_failures_uses_default() {
    // max_failures=0 is not allowed, should use default value of 3
    let health = BackendHealth::new(0, 1000);
    let stats = health.get_stats();

    // Should use default max_failures=3
    assert_eq!(stats.max_failures, 3);

    // Should be healthy initially
    assert!(health.is_healthy());

    // Should become unhealthy after 3 failures (not immediately)
    health.mark_failure();
    health.mark_failure();
    assert!(health.is_healthy());

    health.mark_failure();
    assert!(
        !health.is_healthy(),
        "should be unhealthy after 3 failures with default max_failures"
    );
}

/// Test that zero timeout_ms uses default value of 1000ms.
#[test]
fn test_zero_timeout_uses_default() {
    // timeout_ms=0 is not allowed, should use default value of 1000ms
    let health = BackendHealth::new(3, 0);
    let stats = health.get_stats();

    // Should use default timeout=1000ms
    assert_eq!(stats.timeout, Duration::from_millis(1000));
}

/// Test thread-safety: multiple threads marking success/failure.
#[test]
fn test_thread_safety() {
    use std::sync::Arc;
    use std::thread;

    let health = Arc::new(BackendHealth::new(100, 1000));
    let mut handles = vec![];

    for i in 0..10 {
        let health_clone = Arc::clone(&health);
        handles.push(thread::spawn(move || {
            for _ in 0..10 {
                if i % 2 == 0 {
                    health_clone.mark_success();
                } else {
                    health_clone.mark_failure();
                }
            }
        }));
    }

    for handle in handles {
        handle.join().unwrap();
    }

    let stats = health.get_stats();
    assert_eq!(stats.error_count, 50); // 5 threads * 10 failures each
}

/// Test that get_stats returns consistent snapshot.
#[test]
fn test_get_stats_snapshot() {
    let health = BackendHealth::new(5, 500);

    health.mark_success();
    health.mark_failure();
    health.mark_failure();

    let stats1 = health.get_stats();
    let stats2 = health.get_stats();

    // Both snapshots should be identical
    assert_eq!(stats1.error_count, stats2.error_count);
    assert_eq!(stats1.consecutive_failures, stats2.consecutive_failures);
    assert_eq!(stats1.is_healthy, stats2.is_healthy);
}

/// Test that attempt_recovery returns true when backend is unhealthy.
#[test]
fn test_attempt_recovery_returns_true_when_unhealthy() {
    let health = BackendHealth::new(2, 1000);

    // Make backend unhealthy
    health.mark_failure();
    health.mark_failure();
    assert!(!health.is_healthy());

    // Recovery should return true
    assert!(health.attempt_recovery());
    assert!(health.is_healthy());
}

/// Test that attempt_recovery returns false when backend is healthy.
#[test]
fn test_attempt_recovery_returns_false_when_healthy() {
    let health = BackendHealth::new(3, 1000);

    // Backend is healthy
    assert!(health.is_healthy());

    // Recovery should return false
    assert!(!health.attempt_recovery());
}

/// Test that attempt_recovery resets consecutive_failures.
#[test]
fn test_attempt_recovery_resets_consecutive_failures() {
    let health = BackendHealth::new(2, 1000);

    health.mark_failure();
    health.mark_failure();

    let stats_before = health.get_stats();
    assert_eq!(stats_before.consecutive_failures, 2);

    health.attempt_recovery();

    let stats_after = health.get_stats();
    assert_eq!(stats_after.consecutive_failures, 0);
}
