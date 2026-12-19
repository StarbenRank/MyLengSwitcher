//! Закрепление поведения переложения для
//! словоформ, отсутствующих в лемматизированном словаре (например,
//! «слова»). Тесты (2)–(4) — временные («interim») до словаря словоформ
//! (D3): mapped-сид в авто-режиме и ConvertSelection — только чистое
//! переложение; остатки правок исходных сидов закреплены явно в тесте (3).

use std::collections::{BTreeMap, BTreeSet};

use myswitcher_core::engine::{DecisionEngine, EngineConfig};
use myswitcher_core::models::{DecisionContext, ExceptionSet, Layout};
use myswitcher_core::{keyboard, LearningStore};

fn engine() -> DecisionEngine {
    // Каждый интеграционный процесс ставит фикстуру
    // лексикона до первого вызова движка (глобальный лексикон — Lazy).
    myswitcher_core::lexicon::install_test_lexicon();
    DecisionEngine::new(
        EngineConfig::default(),
        ExceptionSet::default(),
        LearningStore::default(),
    )
}

fn auto_context() -> DecisionContext {
    DecisionContext {
        active_layout: Layout::EnUs,
        ..DecisionContext::default()
    }
}

fn force_context() -> DecisionContext {
    DecisionContext {
        active_layout: Layout::EnUs,
        manual: true,
        force_relayout: true,
        ..DecisionContext::default()
    }
}

fn select_context() -> DecisionContext {
    DecisionContext {
        active_layout: Layout::EnUs,
        manual: true,
        ..DecisionContext::default()
    }
}

/// Словоформы, набранные в US-раскладке: (словоформа, набранный токен).
/// Дубли в списке ниже допустимы исходно, здесь убираются; формы, где
/// переложение тождественно самой форме (T == F), пропускаются.
fn typed_forms() -> Vec<(&'static str, String)> {
    const FORMS: &[&str] = &[
        "слова", "годе", "доме", "городе", "отца", "матери", "руке", "пути", "внука", "века",
        "сыне", "ртом", "моря", "столе", "недели", "плане", "начальника", "человека", "году",
        "горы", "стену", "дому", "сына", "внуку", "веком", "сыном", "столом", "неделю", "плану",
        "морем", "глазами", "детьми", "людьми", "время", "имя", "двери", "дверь", "лошади",
        "матери", "дочери", "сыновей", "дочерей", "окне", "окном", "окна", "окну", "книги",
        "книге", "книгу", "книгой", "письма", "письме", "письмом", "дела", "деле", "делу",
        "делом", "дома", "доме", "домом", "школы", "школе", "школу", "школой", "страны",
        "стране", "страну", "страной", "земли", "земле", "землю", "землёй", "воды", "воде",
        "воду", "водой", "огня", "огне", "огню", "огнём", "ночи", "ночь", "дня", "дне", "дню",
        "днём", "года", "году", "годом", "часа", "часе", "часу", "часом", "минуты", "минуте",
        "минуту", "недели", "неделю", "месяца", "месяце", "месяцу", "слово", "слова", "слове",
        "слову", "жизни", "жизнь", "жизням",
    ];
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut result = Vec::new();
    for form in FORMS {
        if !seen.insert(form) {
            continue;
        }
        let typed = keyboard::remap_token(form, Layout::EnUs);
        if typed == *form {
            continue;
        }
        result.push((*form, typed));
    }
    result
}

#[test]
fn double_shift_relayout_is_faithful_for_word_forms() {
    let engine = engine();
    let context = force_context();
    let mut failures: Vec<String> = Vec::new();
    for (form, typed) in typed_forms() {
        let decision = engine.decide(&typed, &context);
        if decision.action != myswitcher_core::DecisionAction::Replace
            || decision.replacement.as_deref() != Some(form)
            || decision.target_layout != Some(Layout::Ru)
        {
            failures.push(format!(
                "{form} ({typed}): action={:?} replacement={:?} target={:?}",
                decision.action, decision.replacement, decision.target_layout
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "force relayout must be faithful for every word form; failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn auto_never_rewrites_mapped_word_forms_until_d3() {
    let engine = engine();
    let context = auto_context();
    let mut failures: Vec<String> = Vec::new();
    for (form, typed) in typed_forms() {
        let decision = engine.decide(&typed, &context);
        if decision.action == myswitcher_core::DecisionAction::Replace
            && decision.target_layout == Some(Layout::Ru)
            && decision.replacement.as_deref() != Some(form)
        {
            failures.push(format!(
                "{form} ({typed}): replacement={:?}",
                decision.replacement
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "auto mode must not rewrite mapped word forms (interim, until D3); failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn auto_source_seed_residuals_are_gone_since_l1() {
    // Дистанция-1 в авто выключена — остатки правок
    // исходных сидов («руке»→herr, «пути»→gen, «внука»/«внуку»→dyer),
    // закреплённые прежним interim-пином «until_d3», исчезли: авто
    // Keep-ит валидные словоформы до D3 (словарь словоформ).
    let engine = engine();
    let context = auto_context();
    let mut residuals: BTreeMap<&str, String> = BTreeMap::new();
    for (form, typed) in typed_forms() {
        let decision = engine.decide(&typed, &context);
        if decision.action == myswitcher_core::DecisionAction::Replace
            && decision.replacement.as_deref() != Some(form)
        {
            residuals.insert(
                form,
                decision.replacement.unwrap_or_default(),
            );
        }
    }
    assert!(
        residuals.is_empty(),
        "auto must not rewrite source-seed word forms since L1; residuals:\n{}",
        residuals
            .iter()
            .map(|(k, v)| format!("{k} -> {v}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn selection_never_emits_a_ru_layout_corruption() {
    let engine = engine();
    let context = select_context();
    let mut failures: Vec<String> = Vec::new();
    for (form, typed) in typed_forms() {
        let decision = engine.decide(&typed, &context);
        if decision.action == myswitcher_core::DecisionAction::Replace
            && decision.target_layout == Some(Layout::Ru)
            && decision.replacement.as_deref() != Some(form)
        {
            failures.push(format!(
                "{form} ({typed}): replacement={:?}",
                decision.replacement
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "selection must not emit a Ru-layout corruption (interim, until D3); failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn selection_converts_word_forms_positive() {
    // ConvertSelection не только «не портит»,
    // но и положительно конвертирует словоформу с mapped-сида: «слова»
    // (вес 0 в лемматизированном словаре) — Replace, а не Keep.
    let engine = engine();
    let typed = keyboard::remap_token("слова", Layout::EnUs);
    let decision = engine.decide(&typed, &select_context());
    assert_eq!(decision.action, myswitcher_core::DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("слова"));
    assert_eq!(decision.target_layout, Some(Layout::Ru));
}

#[test]
fn selection_keeps_low_confidence_zero_weight_remaps() {
    // Граница из той же пробы: remap без словарного веса и со слабым
    // скором («vjyn» = «монт», набранное в US) — Keep(LowConfidence):
    // ручной порог применяется и до D3, верность выделения частична.
    // Поведение по согласованному дизайну A2; «hert»→"herr" сознательно
    // НЕ закрепляется — это открытый проектный вопрос.
    let engine = engine();
    let decision = engine.decide("vjyn", &select_context());
    assert_eq!(decision.action, myswitcher_core::DecisionAction::Keep);
}
