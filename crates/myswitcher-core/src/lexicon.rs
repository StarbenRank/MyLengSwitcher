use crate::models::Layout;

const EN_WORDS: &[(&str, f32)] = &[
    ("hello", 7.0),
    ("world", 6.5),
    ("the", 8.5),
    ("and", 8.2),
    ("this", 7.0),
    ("that", 6.8),
    ("project", 7.2),
    ("service", 7.0),
    ("keyboard", 7.3),
    ("switcher", 7.0),
    ("switch", 6.8),
    ("layout", 7.3),
    ("linux", 7.6),
    ("rust", 7.6),
    ("daemon", 6.8),
    ("input", 6.6),
    ("output", 6.0),
    ("config", 6.3),
    ("settings", 6.0),
    ("editor", 5.7),
    ("terminal", 6.1),
    ("window", 5.8),
    ("correct", 5.8),
    ("correction", 5.5),
    ("language", 6.2),
    ("learning", 5.5),
    ("manual", 5.2),
    ("automatic", 5.5),
    ("statistics", 5.0),
    ("debug", 4.8),
    ("user", 5.8),
    ("please", 6.0),
    ("thanks", 5.7),
    ("example", 5.6),
    ("status", 5.4),
    ("buffer", 5.0),
    ("driver", 4.8),
    ("native", 5.1),
    ("offline", 5.0),
];

const RU_WORDS: &[(&str, f32)] = &[
    ("привет", 7.6),
    ("мир", 6.4),
    ("спасибо", 7.4),
    ("пожалуйста", 7.0),
    ("проект", 7.2),
    ("сервис", 7.0),
    ("клавиатура", 7.5),
    ("переключатель", 7.4),
    ("переключение", 7.1),
    ("раскладка", 7.5),
    ("язык", 6.8),
    ("ввод", 6.9),
    ("исправление", 7.0),
    ("ошибка", 6.4),
    ("пользователь", 6.7),
    ("настройка", 6.7),
    ("настройки", 6.8),
    ("исключение", 6.3),
    ("терминал", 6.2),
    ("редактор", 6.1),
    ("окно", 5.8),
    ("приложение", 6.8),
    ("пример", 6.1),
    ("обучение", 6.2),
    ("статистика", 6.1),
    ("режим", 6.0),
    ("слово", 6.0),
    ("программа", 6.2),
    ("система", 6.0),
    ("служба", 5.6),
    ("локальный", 5.5),
    ("офлайн", 5.2),
    ("русский", 5.6),
    ("английский", 5.4),
    ("документация", 5.4),
    ("елка", 4.8),
    ("ёлка", 5.6),
];

const EN_NGRAMS: &[(&str, f32)] = &[
    ("th", 0.7),
    ("he", 0.7),
    ("in", 0.5),
    ("er", 0.5),
    ("ing", 1.0),
    ("ion", 0.9),
    ("ent", 0.7),
    ("ter", 0.6),
    ("lay", 0.9),
    ("key", 0.9),
    ("lin", 0.9),
    ("rus", 0.7),
];

const RU_NGRAMS: &[(&str, f32)] = &[
    ("ст", 0.7),
    ("но", 0.6),
    ("ра", 0.6),
    ("ов", 0.5),
    ("ени", 0.9),
    ("про", 1.0),
    ("пер", 0.9),
    ("ово", 0.7),
    ("лад", 0.8),
    ("кла", 0.8),
    ("иво", 0.5),
    ("при", 0.9),
];

pub fn word_weight(layout: Layout, token: &str) -> f32 {
    let table = match layout {
        Layout::EnUs => EN_WORDS,
        Layout::Ru => RU_WORDS,
    };

    table
        .iter()
        .find_map(|(word, weight)| (*word == token).then_some(*weight))
        .unwrap_or(0.0)
}

pub fn ngram_weight(layout: Layout, token: &str) -> f32 {
    let table = match layout {
        Layout::EnUs => EN_NGRAMS,
        Layout::Ru => RU_NGRAMS,
    };
    let len = token.chars().count().max(1) as f32;

    table
        .iter()
        .filter(|(ngram, _)| token.contains(ngram))
        .map(|(_, weight)| *weight)
        .sum::<f32>()
        / len
}
