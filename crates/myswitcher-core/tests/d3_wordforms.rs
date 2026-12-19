//! D3 acceptance на РЕАЛЬНЫХ словарях (без install_test_lexicon):
//! 1000 русских глагольных словоформ из golden-фикстуры перекладываются в
//! EnUs -> движок должен вернуть исходную форму целиком (auto + force), не
//! «портить» их и не заменять валидный RU-ввод на другой текст.
//!
//! Плюс явные D3-регрессии: целые словоформы («пробую», «люблю», «баобаб»,
//! «работаю») теперь известны словарю, а «бабоаб» по-прежнему нет.

use std::collections::HashSet;

use myswitcher_core::keyboard::remap_token;
use myswitcher_core::{
    DecisionAction, DecisionContext, DecisionEngine, EngineConfig, ExceptionSet, Layout,
    LearningStore,
};

fn real_dictionary_engine() -> DecisionEngine {
    DecisionEngine::new(
        EngineConfig::default(),
        ExceptionSet::default(),
        LearningStore::default(),
    )
}

fn auto() -> DecisionContext {
    DecisionContext {
        active_layout: Layout::EnUs,
        ..Default::default()
    }
}

fn force() -> DecisionContext {
    DecisionContext {
        active_layout: Layout::EnUs,
        manual: true,
        force_relayout: true,
        ..Default::default()
    }
}

fn expect_replace(
    engine: &DecisionEngine,
    typed: &str,
    context: &DecisionContext,
    expected: &str,
) {
    let decision = engine.decide(typed, context);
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

/// Golden-фикстура D3: каждая словоформа, набранная в EnUs, должна вернуться
/// в RU целиком в авто-контексте (>=90% из 1000) и без единого искажения в
/// force-контексте; валидный RU-ввод не должен заменяться на другой текст.
#[test]
fn d3_gold_acceptance_on_real_dictionaries() {
    let engine = real_dictionary_engine();

    let raw = include_str!("fixtures/d3_gold_1000.json");
    let fixture: serde_json::Value =
        serde_json::from_str(raw).expect("d3_gold_1000.json must be valid JSON");
    let metadata_count = fixture["metadata"]["count"]
        .as_u64()
        .expect("metadata.count must be a number") as usize;
    let entries = fixture["forms"]
        .as_array()
        .expect("forms must be an array");
    let forms: Vec<&str> = entries
        .iter()
        .map(|entry| entry["form"].as_str().expect("form must be a string"))
        .collect();

    assert_eq!(metadata_count, 1000, "fixture metadata.count");
    assert_eq!(forms.len(), 1000, "fixture forms length");
    let unique: HashSet<&str> = forms.iter().copied().collect();
    assert_eq!(unique.len(), 1000, "fixture forms must be unique");

    let ru_source = DecisionContext {
        active_layout: Layout::Ru,
        ..Default::default()
    };

    let mut faithful = 0usize;
    let mut auto_wrong = 0usize;
    let mut valid_source_wrong = 0usize;
    let mut force_corruption = 0usize;
    let mut keep = 0usize;
    let mut other = 0usize;
    let mut auto_wrong_examples = Vec::new();
    let mut valid_source_examples = Vec::new();
    let mut force_examples = Vec::new();

    for form in &forms {
        let typed = remap_token(form, Layout::EnUs);

        // Auto-контекст: ожидаем Replace ровно в исходную форму.
        let decision = engine.decide(&typed, &auto());
        if decision.action == DecisionAction::Replace
            && decision.replacement.as_deref() == Some(*form)
            && decision.target_layout == Some(Layout::Ru)
        {
            faithful += 1;
        } else if decision.action == DecisionAction::Replace
            && decision.replacement.as_deref() != Some(*form)
        {
            auto_wrong += 1;
            if auto_wrong_examples.len() < 20 {
                auto_wrong_examples.push(format!("{form} -> {decision:?}"));
            }
        } else if decision.action == DecisionAction::Keep {
            keep += 1;
        } else {
            other += 1;
        }

        // Валидный источник: RU-текст в RU-раскладке не должен
        // перекладываться в другой текст.
        let decision = engine.decide(form, &ru_source);
        if decision.action == DecisionAction::Replace
            && decision.replacement.as_deref() != Some(*form)
        {
            valid_source_wrong += 1;
            if valid_source_examples.len() < 20 {
                valid_source_examples.push(format!(
                    "{form} -> action={:?} replacement={:?} target={:?}",
                    decision.action, decision.replacement, decision.target_layout
                ));
            }
        }

        // DoubleShift/force: целая известная словоформа перекладывается
        // целиком, без обрезки и без потери символов.
        let decision = engine.decide(&typed, &force());
        if !(decision.action == DecisionAction::Replace
            && decision.replacement.as_deref() == Some(*form)
            && decision.target_layout == Some(Layout::Ru))
        {
            force_corruption += 1;
            if force_examples.len() < 20 {
                force_examples.push(format!("{form} -> {decision:?}"));
            }
        }
    }

    println!(
        "D3_ACCEPTANCE faithful={faithful}/1000 auto_wrong={auto_wrong} \
         valid_source_wrong={valid_source_wrong} force_corruption={force_corruption} \
         keep={keep} other={other}"
    );

    assert!(
        faithful >= 900,
        "auto faithful {faithful}/1000 < 900: {auto_wrong_examples:#?}"
    );
    assert_eq!(
        auto_wrong, 0,
        "auto replaced to a different text: {auto_wrong_examples:#?}"
    );
    assert_eq!(
        valid_source_wrong, 0,
        "valid RU source replaced to a different text: {valid_source_examples:#?}"
    );
    assert_eq!(
        force_corruption, 0,
        "force corrupted wordforms: {force_examples:#?}"
    );
}

/// Явные D3-регрессии на реальных словарях: целые словоформы находятся,
/// осколок «бабоаб» нет, а ранее работавшие пары сохранены.
#[test]
fn d3_explicit_wordform_regressions() {
    let engine = real_dictionary_engine();

    // D3: «пробую», «люблю», «баобаб», «работаю» теперь целые известные слова.
    expect_replace(&engine, "ghj,e.", &auto(), "пробую");
    expect_replace(&engine, "k.,k.", &auto(), "люблю");
    expect_replace(&engine, ",fj,f,", &auto(), "баобаб");
    expect_replace(&engine, "hf,jnf.", &auto(), "работаю");

    // «бабоаб» не слово: это не Replace в «баобаб» (фактически Keep/None).
    let shard = engine.decide(",f,j,f,", &auto());
    assert!(
        !(shard.action == DecisionAction::Replace
            && shard.replacement.as_deref() == Some("баобаб")),
        ",f,j,f. must not be replaced by баобаб: {shard:?}"
    );

    // F2 в force видит «работаю» целиком: точка — это буква «ю».
    expect_replace(&engine, "hf,jnf.", &force(), "работаю");

    // Сохранённое поведение: приклеенная запятая остаётся daemon-пилингу,
    // а пары «чтоб»/«меню» по-прежнему заменяются.
    let privet_comma = engine.decide("ghbdtn,", &auto());
    assert_eq!(
        privet_comma.action,
        DecisionAction::Keep,
        "{privet_comma:?}"
    );
    expect_replace(&engine, "xnj,", &auto(), "чтоб");
    expect_replace(&engine, "vty.", &auto(), "меню");
}
