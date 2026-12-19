//! Wave A2 регрессии G1/G2 на РЕАЛЬНЫХ словарях (без install_test_lexicon):
//! парный гард не подавляет пунктуационные клавиши-буквы чужой раскладки
//! (`[kt,`→хлеб, `le,`→дуб, `pe,`→зуб, `,f,`→баб, `,j,`→боб, `f;`→аж),
//! ShortToken-гейт и short-pair обход считают длину по layout_letter_len, а
//! авто-режим по-прежнему не форсирует неизвестные словоформы.

use myswitcher_core::{
    DecisionAction, DecisionContext, DecisionEngine, DecisionReason, EngineConfig, ExceptionSet,
    Layout, LearningStore,
};

fn real_dictionary_engine() -> DecisionEngine {
    DecisionEngine::new(
        EngineConfig::default(),
        ExceptionSet::default(),
        LearningStore::default(),
    )
}

fn auto() -> DecisionContext {
    DecisionContext::default()
}

fn has_reason(decision: &myswitcher_core::Decision, reason: DecisionReason) -> bool {
    decision.reasons.iter().any(|item| item == &reason)
}

/// F2-проверки реального поведения движка на поставленных словарях:
/// пары с пунктуационными клавишами-буквами, short-pair обход и
/// dictionary gate для неизвестных словоформ.
#[test]
fn f2_real_dictionary_pair_and_gate_matrix() {
    let engine = real_dictionary_engine();

    let pairs = [
        ("[kt,", "хлеб"),
        ("le,", "дуб"),
        ("pe,", "зуб"),
        (",f,", "баб"),
        (",j,", "боб"),
        ("f;", "аж"),
    ];
    for (typed, expected) in pairs {
        let decision = engine.decide(typed, &auto());
        assert_eq!(
            decision.action,
            DecisionAction::Replace,
            "{typed}: {decision:?}"
        );
        assert_eq!(
            decision.replacement.as_deref(),
            Some(expected),
            "{typed}: {decision:?}"
        );
        assert_eq!(
            decision.target_layout,
            Some(Layout::Ru),
            "{typed}: {decision:?}"
        );
        assert!(
            has_reason(&decision, DecisionReason::PairDictionaryMatch),
            "{typed}: {decision:?}"
        );
    }

    // G2: «k.,k.» (люблю) — 5 букв по layout_letter_len, не ShortToken.
    // Неизвестная словоформа в авто не форсируется.
    let klyu = engine.decide("k.,k.", &auto());
    assert!(
        !has_reason(&klyu, DecisionReason::ShortToken),
        "k.,k. must not be cut by ShortToken: {klyu:?}"
    );

    // Пунктуационные пары, которые работали и раньше, остаются Replace.
    for (typed, expected) in [("xnj,", "чтоб"), ("vty.", "меню")] {
        let decision = engine.decide(typed, &auto());
        assert_eq!(
            decision.action,
            DecisionAction::Replace,
            "{typed}: {decision:?}"
        );
        assert_eq!(
            decision.replacement.as_deref(),
            Some(expected),
            "{typed}: {decision:?}"
        );
        assert_eq!(
            decision.target_layout,
            Some(Layout::Ru),
            "{typed}: {decision:?}"
        );
    }

    // D3: «пробую» теперь известная целая словоформа в ru-словаре, поэтому
    // dictionary gate пропускает авто-замену (interim-пин Keep снят).
    let probuyu = engine.decide("ghj,e.", &auto());
    assert_eq!(probuyu.action, DecisionAction::Replace, "{probuyu:?}");
    assert_eq!(
        probuyu.replacement.as_deref(),
        Some("пробую"),
        "{probuyu:?}"
    );

    // Многосегментный осколок без пары/словарного выхода остаётся Keep.
    let shard = engine.decide("h,jctfq.", &auto());
    assert_eq!(shard.action, DecisionAction::Keep, "{shard:?}");
    assert_eq!(shard.replacement.as_deref(), None, "{shard:?}");

    // «ghbdtn,» не превращается в «приветб» целиком: движок оставляет токен
    // как есть, а снятие приклеенной запятой — задача daemon-пилинга.
    let privet_comma = engine.decide("ghbdtn,", &auto());
    assert_eq!(
        privet_comma.action,
        DecisionAction::Keep,
        "{privet_comma:?}"
    );
    assert_ne!(
        privet_comma.replacement.as_deref(),
        Some("приветб"),
        "{privet_comma:?}"
    );

    // Токен из одной пунктуации не обходит ShortToken через remap-буквы.
    for typed in [",,,", "...", ";;;"] {
        let decision = engine.decide(typed, &auto());
        assert_eq!(decision.action, DecisionAction::Keep, "{typed}: {decision:?}");
        assert_eq!(decision.replacement.as_deref(), None, "{typed}: {decision:?}");
    }
}
