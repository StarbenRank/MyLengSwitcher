use myswitcher_core::{DecisionAction, DecisionContext, DecisionEngine, FieldKind, Layout};

#[test]
fn converts_ghbdtn_into_privet() {
    let engine = DecisionEngine::default();
    let decision = engine.decide(
        "ghbdtn",
        &DecisionContext {
            active_layout: Layout::EnUs,
            ..DecisionContext::default()
        },
    );

    assert_eq!(decision.action, DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("привет"));
    assert_eq!(decision.target_layout, Some(Layout::Ru));
}

#[test]
fn converts_russian_layout_hello() {
    let engine = DecisionEngine::default();
    let decision = engine.decide(
        "руддщ",
        &DecisionContext {
            active_layout: Layout::Ru,
            ..DecisionContext::default()
        },
    );

    assert_eq!(decision.action, DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("hello"));
    assert_eq!(decision.target_layout, Some(Layout::EnUs));
}

#[test]
fn skips_terminal_auto_mode() {
    let engine = DecisionEngine::default();
    let decision = engine.decide(
        "ghbdtn",
        &DecisionContext {
            field_kind: FieldKind::Terminal,
            ..DecisionContext::default()
        },
    );

    assert_eq!(decision.action, DecisionAction::Bypass);
}

#[test]
fn manual_mode_allows_terminal_fix() {
    let engine = DecisionEngine::default();
    let decision = engine.decide(
        "ghbdtn",
        &DecisionContext {
            field_kind: FieldKind::Terminal,
            manual: true,
            ..DecisionContext::default()
        },
    );

    assert_eq!(decision.action, DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("привет"));
}

#[test]
fn fixes_double_caps() {
    let engine = DecisionEngine::default();
    let decision = engine.decide("ПРивет", &DecisionContext::default());

    assert_eq!(decision.action, DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("Привет"));
}

#[test]
fn yoficates_known_words() {
    let engine = DecisionEngine::default();
    let decision = engine.decide("елка", &DecisionContext::default());

    assert_eq!(decision.action, DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("ёлка"));
}

#[test]
fn skips_technical_tokens() {
    let engine = DecisionEngine::default();
    let decision = engine.decide("cargo_build", &DecisionContext::default());

    assert_eq!(decision.action, DecisionAction::Keep);
}
