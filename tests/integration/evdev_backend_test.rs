//! Integration tests for evdev backend with typing session fixtures.
//!
//! These tests verify that the DecisionEngine correctly processes typing sessions
//! loaded from JSON fixtures and produces expected corrections.

use myswitcher_core::{DecisionAction, DecisionContext, DecisionEngine, Layout};
use serde::Deserialize;
use std::fs;
use std::path::PathBuf;

/// Fixture for expected correction result
#[derive(Debug, Deserialize)]
struct ExpectedCorrection {
    action: String,
    replacement: String,
    target_layout: String,
}

/// Typing session fixture loaded from JSON
#[derive(Debug, Deserialize)]
struct TypingSessionFixture {
    description: String,
    initial_layout: String,
    #[allow(dead_code)]
    events: Vec<KeyEvent>,
    input_token: String,
    expected_correction: ExpectedCorrection,
}

/// Key event in the typing session
#[derive(Debug, Deserialize)]
struct KeyEvent {
    keycode: u16,
    action: String,
}

/// Get the path to the fixtures directory
fn fixtures_dir() -> PathBuf {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    PathBuf::from(manifest_dir).join("fixtures")
}

/// Load a typing session fixture from JSON file
fn load_fixture(name: &str) -> TypingSessionFixture {
    let fixture_path = fixtures_dir().join(format!("{}.json", name));
    let content = fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("Failed to read fixture {}: {}", fixture_path.display(), e));

    serde_json::from_str(&content)
        .unwrap_or_else(|e| panic!("Failed to parse fixture {}: {}", fixture_path.display(), e))
}

/// Parse layout string to Layout enum
fn parse_layout(layout_str: &str) -> Layout {
    match layout_str {
        "en_US" | "en-US" | "EnUs" => Layout::EnUs,
        "ru_RU" | "ru-RU" | "Ru" => Layout::Ru,
        _ => panic!("Unknown layout: {}", layout_str),
    }
}

/// Parse action string to DecisionAction
fn parse_action(action_str: &str) -> DecisionAction {
    match action_str {
        "replace" => DecisionAction::Replace,
        "keep" => DecisionAction::Keep,
        "bypass" => DecisionAction::Bypass,
        _ => panic!("Unknown action: {}", action_str),
    }
}

/// Test: ghbdtn → привет conversion
///
/// This test loads the typing_session_1 fixture and verifies that
/// the DecisionEngine correctly converts "ghbdtn" (typed in English layout)
/// to "привет" (Russian word).
#[test]
fn test_ghbdtn_to_privet_conversion() {
    let fixture = load_fixture("typing_session_1");
    let engine = DecisionEngine::default();

    let context = DecisionContext {
        active_layout: parse_layout(&fixture.initial_layout),
        ..DecisionContext::default()
    };

    let decision = engine.decide(&fixture.input_token, &context);

    assert_eq!(
        decision.action,
        parse_action(&fixture.expected_correction.action),
        "Action mismatch for fixture: {}",
        fixture.description
    );

    assert_eq!(
        decision.replacement,
        Some(fixture.expected_correction.replacement),
        "Replacement mismatch for fixture: {}",
        fixture.description
    );

    assert_eq!(
        decision.target_layout,
        Some(parse_layout(&fixture.expected_correction.target_layout)),
        "Target layout mismatch for fixture: {}",
        fixture.description
    );
}

/// Test: руддщ → hello conversion
///
/// This test loads the typing_session_2 fixture and verifies that
/// the DecisionEngine correctly converts "руддщ" (typed in Russian layout)
/// to "hello" (English word).
#[test]
fn test_russian_layout_hello_conversion() {
    let fixture = load_fixture("typing_session_2");
    let engine = DecisionEngine::default();

    let context = DecisionContext {
        active_layout: parse_layout(&fixture.initial_layout),
        ..DecisionContext::default()
    };

    let decision = engine.decide(&fixture.input_token, &context);

    assert_eq!(
        decision.action,
        parse_action(&fixture.expected_correction.action),
        "Action mismatch for fixture: {}",
        fixture.description
    );

    assert_eq!(
        decision.replacement,
        Some(fixture.expected_correction.replacement),
        "Replacement mismatch for fixture: {}",
        fixture.description
    );

    assert_eq!(
        decision.target_layout,
        Some(parse_layout(&fixture.expected_correction.target_layout)),
        "Target layout mismatch for fixture: {}",
        fixture.description
    );
}

/// Test: concurrent injection only one succeeds
///
/// This test verifies that when multiple threads attempt to inject text
/// simultaneously, only one injection succeeds due to atomic check-and-mark.
/// This is already implemented in injection_suppression_test.rs but included
/// here for completeness of the evdev backend test suite.
#[test]
fn test_concurrent_injection_only_one_succeeds() {
    use myswitcher_platform::{safe_inject_text, InjectionSuppressor};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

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

/// Test: DecisionEngine with multiple fixtures
///
/// This test verifies that the DecisionEngine can process multiple
/// fixtures in sequence and produce consistent results.
#[test]
fn test_decision_engine_with_fixtures() {
    let fixtures = vec![
        (
            "typing_session_1",
            "ghbdtn",
            "привет",
            Layout::EnUs,
            Layout::Ru,
        ),
        (
            "typing_session_2",
            "руддщ",
            "hello",
            Layout::Ru,
            Layout::EnUs,
        ),
    ];

    let engine = DecisionEngine::default();

    for (fixture_name, input, expected_output, initial_layout, expected_target) in fixtures {
        let fixture = load_fixture(fixture_name);

        let context = DecisionContext {
            active_layout: initial_layout,
            ..DecisionContext::default()
        };

        let decision = engine.decide(&fixture.input_token, &context);

        // Verify input matches fixture
        assert_eq!(
            fixture.input_token, input,
            "Fixture {} input mismatch",
            fixture_name
        );

        // Verify decision is Replace
        assert_eq!(
            decision.action,
            DecisionAction::Replace,
            "Fixture {} should result in Replace action",
            fixture_name
        );

        // Verify replacement
        assert_eq!(
            decision.replacement,
            Some(expected_output.to_string()),
            "Fixture {} replacement mismatch",
            fixture_name
        );

        // Verify target layout
        assert_eq!(
            decision.target_layout,
            Some(expected_target),
            "Fixture {} target layout mismatch",
            fixture_name
        );
    }
}

/// Test: fixture file format validation
///
/// This test verifies that fixture files have the expected structure
/// and all required fields are present.
#[test]
fn test_fixture_file_format() {
    let fixture = load_fixture("typing_session_1");

    assert!(
        !fixture.description.is_empty(),
        "description should not be empty"
    );
    assert!(
        !fixture.initial_layout.is_empty(),
        "initial_layout should not be empty"
    );
    assert!(
        !fixture.input_token.is_empty(),
        "input_token should not be empty"
    );
    assert!(
        !fixture.expected_correction.action.is_empty(),
        "action should not be empty"
    );
    assert!(
        !fixture.expected_correction.replacement.is_empty(),
        "replacement should not be empty"
    );
    assert!(
        !fixture.expected_correction.target_layout.is_empty(),
        "target_layout should not be empty"
    );

    // Verify events array exists (can be empty but should be present)
    assert!(
        fixture.events.len() > 0,
        "events array should have at least one event"
    );
}

/// Test: keycode values in fixtures are valid evdev codes
///
/// This test verifies that keycodes in fixtures are within valid evdev range.
#[test]
fn test_fixture_keycodes_are_valid() {
    let fixtures = vec!["typing_session_1", "typing_session_2"];

    for fixture_name in fixtures {
        let fixture = load_fixture(fixture_name);

        for (index, event) in fixture.events.iter().enumerate() {
            // Evdev keycodes are typically in range 0-248
            assert!(
                event.keycode <= 248,
                "Fixture {} event {} has invalid keycode {}",
                fixture_name,
                index,
                event.keycode
            );

            // Action should be "press" or "release"
            assert!(
                event.action == "press" || event.action == "release",
                "Fixture {} event {} has invalid action: {}",
                fixture_name,
                index,
                event.action
            );
        }
    }
}
