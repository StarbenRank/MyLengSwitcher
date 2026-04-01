use myswitcher_core::{
    DecisionAction, DecisionContext, DecisionEngine, DecisionReason, EngineConfig, ExceptionSet,
    FieldKind, Layout, LearningStore,
};

fn engine() -> DecisionEngine {
    DecisionEngine::new(
        EngineConfig::default(),
        ExceptionSet {
            words: vec!["git".to_string(), "cargo".to_string(), "sudo".to_string()],
            apps: vec!["code".to_string(), "gamescope".to_string()],
            abbreviations: vec!["api".to_string(), "ui".to_string(), "url".to_string()],
        },
        LearningStore::default(),
    )
}

#[test]
fn converts_ru_and_en_layout_mistakes() {
    let engine = engine();
    let privet = engine.decide("ghbdtn", &DecisionContext::default());
    let hello = engine.decide(
        "руддщ",
        &DecisionContext {
            active_layout: Layout::Ru,
            ..DecisionContext::default()
        },
    );

    assert_eq!(privet.action, DecisionAction::Replace);
    assert_eq!(privet.replacement.as_deref(), Some("привет"));
    assert_eq!(hello.action, DecisionAction::Replace);
    assert_eq!(hello.replacement.as_deref(), Some("hello"));
}

#[test]
fn respects_terminal_password_and_app_safety_rules() {
    let engine = engine();

    let terminal_auto = engine.decide(
        "ghbdtn",
        &DecisionContext {
            field_kind: FieldKind::Terminal,
            ..DecisionContext::default()
        },
    );
    let password_manual = engine.decide(
        "ghbdtn",
        &DecisionContext {
            field_kind: FieldKind::Password,
            manual: true,
            ..DecisionContext::default()
        },
    );
    let excluded_app = engine.decide(
        "ghbdtn",
        &DecisionContext {
            app_name: Some("code".to_string()),
            ..DecisionContext::default()
        },
    );

    assert_eq!(terminal_auto.action, DecisionAction::Bypass);
    assert_eq!(password_manual.action, DecisionAction::Bypass);
    assert_eq!(excluded_app.action, DecisionAction::Bypass);
}

#[test]
fn keeps_technical_inputs_untouched() {
    let engine = engine();

    for token in ["https://example.com", "cargo", "--release", "foo_bar42"] {
        let decision = engine.decide(token, &DecisionContext::default());
        assert_ne!(decision.action, DecisionAction::Replace, "{token}");
    }

    let url = engine.decide("https://example.com", &DecisionContext::default());
    assert!(url
        .reasons
        .iter()
        .any(|reason| matches!(reason, DecisionReason::UrlLike)));
}
