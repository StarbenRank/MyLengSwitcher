use myswitcher_core::keyboard::pure_relayout_selection;
use myswitcher_core::Layout;

#[test]
fn pure_relayout_selection_maps_sentence_strictly_by_key_table() {
    let (replacement, target) = pure_relayout_selection(
        "ghbdtn [fq vfhr ghdbtn",
        &Layout::EnUs,
    );
    assert_eq!(target, Layout::Ru);
    assert_eq!(replacement, "привет хай марк првиет");
}

#[test]
fn pure_relayout_selection_maps_letter_key_punctuation() {
    // Строго по таблице клавиш: запятая/точка/точка с запятой — это б/ю/ж.
    assert_eq!(
        pure_relayout_selection("ghj,e.", &Layout::EnUs),
        ("пробую".to_string(), Layout::Ru)
    );
    assert_eq!(
        pure_relayout_selection("ghbdtn.", &Layout::EnUs),
        ("приветю".to_string(), Layout::Ru)
    );
    assert_eq!(
        pure_relayout_selection("[kt,", &Layout::EnUs),
        ("хлеб".to_string(), Layout::Ru)
    );
}

#[test]
fn pure_relayout_selection_preserves_case_spaces_newlines_and_non_table_chars() {
    let (replacement, target) = pure_relayout_selection(
        "Ghbdtn, [fq!\nVfhr 123\tghdbtn.",
        &Layout::EnUs,
    );
    assert_eq!(target, Layout::Ru);
    assert_eq!(replacement, "Приветб хай!\nМарк 123\tпрвиетю");
}

#[test]
fn pure_relayout_selection_maps_cyrillic_back_to_english_layout() {
    let (replacement, target) = pure_relayout_selection("Привет, пробую!", &Layout::EnUs);
    assert_eq!(target, Layout::EnUs);
    assert_eq!(replacement, "Ghbdtn, ghj,e.!");
}

#[test]
fn pure_relayout_selection_preserves_shifted_symbols_and_emoji() {
    // Shifted-символы не входят в unshifted-таблицу клавиш и остаются как есть.
    let (replacement, target) = pure_relayout_selection("ghbdtn?! :)", &Layout::EnUs);
    assert_eq!(target, Layout::Ru);
    assert_eq!(replacement, "привет?! :)");
}

#[test]
fn pure_relayout_selection_no_letters_is_noop_with_active_layout() {
    let (replacement, target) = pure_relayout_selection("123 !?...", &Layout::EnUs);
    assert_eq!(replacement, "123 !?...");
    assert_eq!(target, Layout::EnUs);

    let (replacement, target) = pure_relayout_selection("", &Layout::Ru);
    assert_eq!(replacement, "");
    assert_eq!(target, Layout::Ru);
}

#[test]
fn pure_relayout_selection_direction_prefers_dominant_script_and_active_on_tie() {
    // Латиницы больше — цель RU независимо от активной раскладки.
    let (replacement, target) =
        pure_relayout_selection("ghbdtn ghbdtn привет", &Layout::Ru);
    assert_eq!(target, Layout::Ru);
    assert_eq!(replacement, "привет привет привет");

    // Кириллицы больше — цель EN независимо от активной раскладки.
    let (replacement, target) =
        pure_relayout_selection("привет привет ghbdtn", &Layout::EnUs);
    assert_eq!(target, Layout::EnUs);
    assert_eq!(replacement, "ghbdtn ghbdtn ghbdtn");

    // Равенство — противоположная активной раскладке.
    let (replacement, target) = pure_relayout_selection("мама hell", &Layout::Ru);
    assert_eq!(target, Layout::EnUs);
    assert_eq!(replacement, "vfvf hell");
}

#[test]
fn pure_relayout_selection_maps_backtick_and_yo_in_both_directions() {
    assert_eq!(
        pure_relayout_selection("`q", &Layout::EnUs),
        ("ёй".to_string(), Layout::Ru)
    );
    assert_eq!(
        pure_relayout_selection("ё", &Layout::EnUs),
        ("`".to_string(), Layout::EnUs)
    );
}
