//! Герметичность фикстуры лексикона.
//!
//! Процесс ставит фикстуру ПЕРВЫМ действием и отключает внешние словари
//! конфигом (`external_enabled = false`): цепочка кандидатов поиска
//! словарей пуста, поэтому ни `en_dict.json`/`ru_dict.json`, ни
//! `yofikator.json`, ни парный словарь из каталога `dictionaries/` не
//! читаются. Проверяются только решения движка, не зависящие от парного
//! словаря, и прямые запросы к фикстуре — с теми же исходами, что
//! закреплены в тестах движка на полных словарях.
//!
//! Герметичные тесты запускаются под
//! `cargo test --workspace --features myswitcher-core/test-lexicon`.

#![cfg(feature = "test-lexicon")]

use myswitcher_core::engine::{DecisionEngine, EngineConfig};
use myswitcher_core::lexicon::{self, LexiconSettings};
use myswitcher_core::models::{DecisionContext, ExceptionSet, Layout};
use myswitcher_core::LearningStore;

fn install_fixture() {
    lexicon::configure(LexiconSettings {
        external_enabled: false,
        ..LexiconSettings::default()
    });
    lexicon::install_test_lexicon();
}

fn engine() -> DecisionEngine {
    install_fixture();
    DecisionEngine::new(
        EngineConfig::default(),
        ExceptionSet::default(),
        LearningStore::default(),
    )
}

#[test]
fn fixture_weights_are_exact_pinned_values() {
    install_fixture();
    // Точные веса фикстуры (копии значений поставленных словарей):
    // «would» во встроенном fallback равен 7.8 — 8.99 возможен только
    // из слота фикстуры.
    assert_eq!(lexicon::word_weight(Layout::EnUs, "hello"), 8.99);
    assert_eq!(lexicon::word_weight(Layout::EnUs, "would"), 8.99);
    assert_eq!(lexicon::word_weight(Layout::Ru, "привет"), 8.88);
    assert_eq!(lexicon::word_weight(Layout::Ru, "слово"), 8.99);
    // Словоформы лемматизированного словаря в фикстуре отсутствуют —
    // тесты движка закрепляют именно нулевой вес.
    assert_eq!(lexicon::word_weight(Layout::Ru, "слова"), 0.0);
    assert_eq!(lexicon::word_weight(Layout::Ru, "дабл"), 0.0);
    assert_eq!(lexicon::word_weight(Layout::Ru, "оукл"), 0.0);
}

#[test]
fn fixture_is_single_word_checks() {
    install_fixture();
    assert!(lexicon::fixture_lexicon::is_single_word("hello"));
    assert!(lexicon::fixture_lexicon::is_single_word("привет"));
    assert!(!lexicon::fixture_lexicon::is_single_word("lf,k"));
    assert!(!lexicon::fixture_lexicon::is_single_word("hello,world"));
}

#[test]
fn manual_mode_autocorrects_hellp_without_dictionaries() {
    // Ручной режим, дистанция 1: hellp → hello (p→o — qwerty-соседи).
    let decision = engine().decide(
        "hellp",
        &DecisionContext {
            manual: true,
            ..DecisionContext::default()
        },
    );
    assert_eq!(decision.action, myswitcher_core::DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("hello"));
    assert_eq!(decision.target_layout, Some(Layout::EnUs));
    assert!(decision
        .reasons
        .contains(&myswitcher_core::DecisionReason::TypoFixed));
}

#[test]
fn fixture_ru_ngram_weight_matches_real_table() {
    // Пин на точную копию таблиц n-грамм из ru_dict.json: у «зеленый»
    // ненулевые окна — биграммы «ен» (4.8), «ны» (4.93), «ый» (5.62) и
    // триграмма «ный» (7.78); segment_ngram_weight делит сумму на длину
    // токена (7). Опечатка в ключе триграммы («нный» вместо «ный»)
    // обнуляет её вклад — суммарно 15.35/7 вместо 23.13/7 — и тест падает.
    install_fixture();
    let expected = (4.8_f32 + 4.93 + 5.62 + 7.78) / 7.0;
    let actual = lexicon::ngram_weight(Layout::Ru, "зеленый");
    assert!(
        (actual - expected).abs() < 1e-4,
        "ngram_weight(зеленый) = {actual}, expected {expected} from the real ru_dict table"
    );
}

#[test]
fn yofication_works_without_dictionaries() {
    // «еще» — встроенный fallback ёфикатора; без каталога словарей
    // ёфикация по-прежнему даёт «ещё» с причиной Yofied.
    let decision = engine().decide("еще", &DecisionContext::default());
    assert_eq!(decision.action, myswitcher_core::DecisionAction::Replace);
    assert_eq!(decision.replacement.as_deref(), Some("ещё"));
    assert!(decision
        .reasons
        .contains(&myswitcher_core::DecisionReason::Yofied));
}
