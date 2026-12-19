//! Strict-режим парного
//! словаря — политика над решениями движка, а не над механическими жестами
//! пользователя. Запрос с force_relayout (DoubleShift, hotkey-путь, CLI
//! `--manual`) обходит strict: без пары на токене он раньше возвращал
//! `Keep(PairDictionaryMiss)` — жест молча ничего не делал (все словоформы
//! и обратная перекладка леммы «привет» → ghbdtn), ломая контракты чистой
//! перекладки (toggle-back). ConvertSelection (manual без force)
//! — «умный» запрос и остаётся под strict: поведение закреплено как
//! согласованное «interim» до отдельного согласования.

use myswitcher_core::engine::{DecisionEngine, EngineConfig};
use myswitcher_core::models::{DecisionContext, ExceptionSet, Layout};
use myswitcher_core::{keyboard, LearningStore};

fn strict_engine() -> DecisionEngine {
    // Фикстура лексикона до первого вызова движка;
    // парный словарь здесь не фикстурируется.
    myswitcher_core::lexicon::install_test_lexicon();
    let mut config = EngineConfig::default();
    config.pair_dictionary.strict = true;
    DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default())
}

fn force_context(active: Layout) -> DecisionContext {
    DecisionContext {
        active_layout: active,
        manual: true,
        force_relayout: true,
        ..DecisionContext::default()
    }
}

fn select_context(active: Layout) -> DecisionContext {
    DecisionContext {
        active_layout: active,
        manual: true,
        ..DecisionContext::default()
    }
}

#[test]
fn force_gesture_bypasses_strict_on_pair_miss() {
    // «слова» набрано в US: точной пары нет (словарь пар — лемматизированный),
    // но DoubleShift обязан переложить словоформу чисто.
    let engine = strict_engine();
    let typed = keyboard::remap_token("слова", Layout::EnUs);
    let decision = engine.decide(&typed, &force_context(Layout::EnUs));
    assert_eq!(decision.action, myswitcher_core::DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("слова"));
    assert_eq!(decision.target_layout, Some(Layout::Ru));
}

#[test]
fn strict_force_round_trips_lemma_reverse() {
    // Обратная перекладка леммы С точной парой: «привет» набрано в RU,
    // DoubleShift → ghbdtn. Раньше strict глушил и это: свой-layout guard
    // парного словаря возвращал None → Keep — нарушение контракта X2.
    let engine = strict_engine();
    let decision = engine.decide("привет", &force_context(Layout::Ru));
    assert_eq!(decision.action, myswitcher_core::DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("ghbdtn"));
    assert_eq!(decision.target_layout, Some(Layout::EnUs));
}

#[test]
fn strict_force_still_replaces_exact_pairs_forward() {
    // Прямое направление не пострадало от обхода: ghbdtn в US под strict
    // по-прежнему Replace по точной паре.
    let engine = strict_engine();
    let decision = engine.decide("ghbdtn", &force_context(Layout::EnUs));
    assert_eq!(decision.action, myswitcher_core::DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("привет"));
    assert_eq!(decision.target_layout, Some(Layout::Ru));
}

#[test]
fn strict_selection_still_keeps_pair_miss_interim() {
    // ConvertSelection (manual без force) остаётся под strict: словарные
    // запросы подчиняются политике strict.
    // Закреплено, чтобы изменение семантики было осознанным.
    let engine = strict_engine();
    let typed = keyboard::remap_token("слова", Layout::EnUs);
    let decision = engine.decide(&typed, &select_context(Layout::EnUs));
    assert_eq!(decision.action, myswitcher_core::DecisionAction::Keep);
}
