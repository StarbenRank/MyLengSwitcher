use crate::models::Layout;

const EN_TYPO_FIXES: &[(&str, &str)] = &[
    ("teh", "the"),
    ("adn", "and"),
    ("langauge", "language"),
    ("swticher", "switcher"),
    ("recieve", "receive"),
];

const RU_TYPO_FIXES: &[(&str, &str)] = &[
    ("превет", "привет"),
    ("пожалуста", "пожалуйста"),
    ("раскалдка", "раскладка"),
    ("переключатлеь", "переключатель"),
];

pub fn fix_typo(token: &str, layout: Layout) -> Option<&'static str> {
    let table = match layout {
        Layout::EnUs => EN_TYPO_FIXES,
        Layout::Ru => RU_TYPO_FIXES,
    };

    table
        .iter()
        .find_map(|(from, to)| (*from == token).then_some(*to))
}
