//! D3 v2 acceptance на РЕАЛЬНЫХ словарях (без install_test_lexicon):
//! 1000 русских именных словоформ (существительные и прилагательные) из
//! golden-фикстуры перекладываются в EnUs -> движок должен вернуть исходную
//! форму целиком (auto + force), не «портить» их и не заменять валидный
//! RU-ввод на другой текст.
//!
//! Плюс явные D3 v2-регрессии: именные словоформы разных классов находятся
//! целиком, а v1-поведение («пробую») сохранено.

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

/// Golden-фикстура D3 v2: каждая именная словоформа, набранная в EnUs,
/// должна вернуться в RU целиком в авто-контексте (>=90% из 1000) и без
/// единого искажения в force-контексте; валидный RU-ввод не должен
/// заменяться на другой текст.
#[test]
fn d3_v2_gold_acceptance_on_real_dictionaries() {
    let engine = real_dictionary_engine();

    let raw = include_str!("fixtures/d3_gold_v2_1000.json");
    let fixture: serde_json::Value =
        serde_json::from_str(raw).expect("d3_gold_v2_1000.json must be valid JSON");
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
        "D3_V2_ACCEPTANCE faithful={faithful}/1000 auto_wrong={auto_wrong} \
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

/// Явные D3 v2-регрессии на реальных словарях: существительные и
/// прилагательные разных родов/чисел/падежей (включая нерегулярные
/// «люди»/«детей»/«времени») находятся целиком, а v1-пара «пробую»
/// сохранена. EN-токены выведены из таблицы `keyboard.rs`.
#[test]
fn d3_v2_explicit_nominal_regressions() {
    let engine = real_dictionary_engine();

    // Существительные: m/f, единственное/множественное, падежи, нерегулярные.
    expect_replace(&engine, "xtkjdtr", &auto(), "человек");
    expect_replace(&engine, "k.lb", &auto(), "люди");
    expect_replace(&engine, "ltntq", &auto(), "детей");
    expect_replace(&engine, "dhtvtyb", &auto(), "времени");
    expect_replace(&engine, "vfvf", &auto(), "мама");
    expect_replace(&engine, ";tyobys", &auto(), "женщины");

    // Прилагательные: полные формы, m/f, единственное/множественное, степени.
    expect_replace(&engine, "yjdsq", &auto(), "новый");
    expect_replace(&engine, ",jkmijq", &auto(), "большой");
    expect_replace(&engine, "cbybq", &auto(), "синий");
    expect_replace(&engine, "heccrbq", &auto(), "русский");
    expect_replace(&engine, "rhfcbdfz", &auto(), "красивая");
    expect_replace(&engine, "cnfhst", &auto(), "старые");
    expect_replace(&engine, "kexituj", &auto(), "лучшего");

    // v1-регрессия: глагольная словоформа по-прежнему целая.
    expect_replace(&engine, "ghj,e.", &auto(), "пробую");

    // force: целая именная словоформа не обрезается.
    expect_replace(&engine, "xtkjdtr", &force(), "человек");
    expect_replace(&engine, "yjdsq", &force(), "новый");

    // Ревью D3 v2: исправленные классы (шипящие/ц, -ец, -ень, 3-е склонение,
    // омонимы с глагольными формами).
    expect_replace(&engine, "gkj[bv", &auto(), "плохим");
    expect_replace(&engine, "xe;bv", &auto(), "чужим");
    expect_replace(&engine, "repytwf", &auto(), "кузнеца");
    expect_replace(&engine, "gfhyz", &auto(), "парня");
    expect_replace(&engine, "yjxfv", &auto(), "ночам");
    expect_replace(&engine, "njdfhbotv", &auto(), "товарищем");
    expect_replace(&engine, "bvtyb", &auto(), "имени");
    expect_replace(&engine, "uthjz", &auto(), "героя");
    expect_replace(&engine, "rhskmz", &auto(), "крылья");
    expect_replace(&engine, "cxfcnbq", &auto(), "счастий");
    expect_replace(&engine, "rhsitq", &auto(), "крышей");
    expect_replace(&engine, "vtczwtv", &auto(), "месяцем");
}

/// Качество словаря после ревью D3 v2: исправленные формы присутствуют, а
/// ошибочные формы от прежних правил (-ой/-ец/-ень/шипящие) отсутствуют.
#[test]
fn d3_v2_review_fixes_present_and_junk_absent_on_real_dictionaries() {
    let good = [
        "плохим", "плохие", "плохих", "плохими", "чужим", "чужие", "чужих",
        "большим", "большие", "городским", "городские", "морским", "морские",
        "крышей", "кашей", "рощей", "пищей", "лужей", "тушей", "ношей",
        "чашей", "баржей", "биржей", "кожей", "стужей", "чащей", "гущей",
        "парня", "парнем", "ремня", "ремнем", "ливня", "уровня", "кремня",
        "кузнеца", "мудреца", "храбреца", "кузнецов", "мудрецов", "храбрецов",
        "жрецов", "ночам", "ночами", "ночах", "мышам", "мышами", "мышах",
        "вещам", "вещами", "вещах", "речам", "речами", "речах",
        "товарищем", "месяцем", "врачом", "плащом", "счастий", "ненастий",
        "свечей", "свечой", "степи", "степью", "степей", "степям", "степями",
        "степях", "крылья", "крыльев", "дня", "дни", "делу", "делом", "деле",
        "простого", "простому", "простым", "простом", "простая", "простую",
        "простые", "простых", "простыми", "имени", "именем", "имена", "героя",
        "героем", "герои", "героев", "песни", "песен", "поля", "полям",
        "полями", "полях", "зайца", "зайцем", "зайцев",
    ];
    for form in good {
        assert!(
            myswitcher_core::lexicon::word_weight(Layout::Ru, form) > 0.0,
            "expected corrected nominal form in ru_dict: {form}"
        );
    }

    let junk = [
        "плохым", "плохые", "плохых", "чужым", "чужые", "чужых", "большым",
        "городскым", "морскым", "крышой", "кашой", "рощой", "пищой", "лужой",
        "тушой", "ношой", "чашой", "баржой", "биржой", "кожой", "стужой",
        "чащой", "гущой", "пареня", "паренем", "ременя", "ливеня", "уровеня",
        "кременя", "кузнца", "мудрца", "храбрца", "мудрцев", "кузнцев",
        "жрецев", "ночям", "ночями", "ночях", "мышям", "вещям", "речям",
        "товарищом", "месяцом", "счастьев", "ненастьев", "свеч",
    ];
    for form in junk {
        assert_eq!(
            myswitcher_core::lexicon::word_weight(Layout::Ru, form),
            0.0,
            "invalid form from old rules must be absent from ru_dict: {form}"
        );
    }
}
