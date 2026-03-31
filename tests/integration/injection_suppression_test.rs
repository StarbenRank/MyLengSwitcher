//! Integration tests for injection suppression functionality.
//!
//! These tests verify that the injection suppression mechanism works correctly
//! in scenarios that simulate real injection loops.

use myswitcher_platform::{safe_inject_text, InjectionSuppressor};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Test that simulates a realistic injection scenario where multiple
/// characters are injected and suppression prevents re-capture.
#[test]
fn test_injection_suppression_prevents_recursive_injection() {
    let suppressor = InjectionSuppressor::new();
    let mut injection_count = 0;

    // First injection should succeed
    let result1 = safe_inject_text(&suppressor, "test", || {
        injection_count += 1;
        Ok(())
    });

    assert!(result1.is_ok());
    assert!(result1.unwrap());
    assert_eq!(injection_count, 1);

    // While suppressed, subsequent injections should be blocked
    let result2 = safe_inject_text(&suppressor, "recursive", || {
        injection_count += 1;
        Ok(())
    });

    assert!(result2.is_ok());
    assert!(!result2.unwrap());
    assert_eq!(
        injection_count, 1,
        "recursive injection should be suppressed"
    );
}

/// Test that suppression window expires and allows new injections.
#[test]
fn test_suppression_window_expires_allowing_new_injection() {
    let suppressor = InjectionSuppressor::with_window(Duration::from_millis(50));
    let mut injection_count = 0;

    // First injection
    safe_inject_text(&suppressor, "first", || {
        injection_count += 1;
        Ok(())
    })
    .unwrap();

    assert_eq!(injection_count, 1);
    assert!(suppressor.is_suppressed());

    // Wait for window to expire
    std::thread::sleep(Duration::from_millis(60));

    assert!(!suppressor.is_suppressed());

    // Second injection should succeed after window expires
    safe_inject_text(&suppressor, "second", || {
        injection_count += 1;
        Ok(())
    })
    .unwrap();

    assert_eq!(injection_count, 2);
}

/// Test that injected count tracks multiple characters correctly.
#[test]
fn test_injected_count_tracks_multiple_characters() {
    let suppressor = InjectionSuppressor::new();

    // Simulate injecting a multi-character string
    let text = "hello";
    suppressor.mark_injection_start();

    for _ch in text.chars() {
        suppressor.increment_injected();
    }

    assert_eq!(suppressor.get_injected_count(), text.chars().count() as u64);
}

/// Test that reset allows fresh injection cycle.
#[test]
fn test_reset_allows_fresh_injection_cycle() {
    let suppressor = InjectionSuppressor::new();
    let mut injection_count = 0;

    // First injection cycle
    safe_inject_text(&suppressor, "first", || {
        injection_count += 1;
        Ok(())
    })
    .unwrap();

    assert!(suppressor.is_suppressed());
    assert_eq!(injection_count, 1);

    // Reset
    suppressor.reset();

    assert!(!suppressor.is_suppressed());
    assert_eq!(suppressor.get_injected_count(), 0);

    // Second injection cycle should work
    safe_inject_text(&suppressor, "second", || {
        injection_count += 1;
        Ok(())
    })
    .unwrap();

    assert_eq!(injection_count, 2);
}

/// Test concurrent access to suppressor from multiple threads.
#[test]
fn test_concurrent_suppressor_access() {
    use std::sync::Arc;
    use std::thread;

    let suppressor = Arc::new(InjectionSuppressor::new());
    let mut handles = vec![];

    // Spawn multiple threads that check suppression state
    for i in 0..10 {
        let sup = Arc::clone(&suppressor);
        let handle = thread::spawn(move || {
            // All threads should see consistent state
            let is_suppressed = sup.is_suppressed();
            (i, is_suppressed)
        });
        handles.push(handle);
    }

    // All threads should complete without panic
    for handle in handles {
        let (_id, _suppressed) = handle.join().expect("thread panicked");
    }

    // Mark injection start and verify thread safety
    suppressor.mark_injection_start();
    assert!(suppressor.is_suppressed());
}

/// Test that injection delay constant is reasonable for stability.
#[test]
fn test_injection_delay_is_reasonable() {
    let delay = InjectionSuppressor::injection_delay();

    // Delay should be between 1ms and 20ms for stability
    assert!(delay >= Duration::from_millis(1));
    assert!(delay <= Duration::from_millis(20));

    // Should be exactly 5ms as per spec
    assert_eq!(delay, Duration::from_millis(5));
}

/// Test suppression with custom window sizes.
#[test]
fn test_custom_suppression_windows() {
    // Very short window
    let short_sup = InjectionSuppressor::with_window(Duration::from_millis(10));
    short_sup.mark_injection_start();
    assert!(short_sup.is_suppressed());
    std::thread::sleep(Duration::from_millis(15));
    assert!(!short_sup.is_suppressed());

    // Longer window
    let long_sup = InjectionSuppressor::with_window(Duration::from_millis(200));
    long_sup.mark_injection_start();
    assert!(long_sup.is_suppressed());
    std::thread::sleep(Duration::from_millis(50));
    assert!(long_sup.is_suppressed());
}

/// Test that concurrent injection attempts are properly serialized
/// and only one succeeds when within the suppression window.
/// This verifies the atomic check-and-mark behavior prevents TOCTOU races.
#[test]
fn test_concurrent_injection_only_one_succeeds() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let suppressor = Arc::new(InjectionSuppressor::new());
    let success_count = Arc::new(AtomicUsize::new(0));
    let mut handles = vec![];

    // Spawn 10 threads that all try to inject simultaneously
    for _ in 0..10 {
        let sup = Arc::clone(&suppressor);
        let count = Arc::clone(&success_count);
        handles.push(thread::spawn(move || {
            if safe_inject_text(&sup, "test", || Ok(())).unwrap() {
                count.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }

    // Wait for all threads to complete
    for h in handles {
        h.join().unwrap();
    }

    // Only one injection should have succeeded due to atomic check-and-mark
    assert_eq!(
        success_count.load(Ordering::SeqCst),
        1,
        "only one concurrent injection should succeed"
    );
}
