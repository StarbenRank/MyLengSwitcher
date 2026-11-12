//! Автокоррект (T2.5): таблицы частых опечаток + исправление на расстоянии
//! Левенштейна ≤1.
//!
//! Два механизма, оба включаются флагом `engine.enable_typo_fix` и
//! применяются в [`crate::engine::DecisionEngine::build_candidate`] до
//! ёфикации и переноса регистра:
//!
//! 1. [`fix_typo`] — точные пары «описка → слово» из курированных таблиц
//!    ([`EN_TYPO_FIXES`], [`RU_TYPO_FIXES`], ~150 пар на язык). Таблица —
//!    для описок, которые расстоянием 1 не ловятся (перестановки букв,
//!    вроде «teh → the»), и для частотных ошибок без словарного контекста.
//!    Каждая «левая» часть проверена на отсутствие в словарях: реальные
//!    слова таблица не трогает.
//!
//! 2. [`autocorrect_suggestion`] — если токен не найден ни в одном словаре
//!    (en, ru, парном), ищем среди слов словаря соответствующей раскладки
//!    с весом ≥ 6.0 кандидата на расстоянии Левенштейна ≤1, с приоритетом
//!    замен соседних клавиш (qwerty/йцукен, см. [`crate::keyboard`]).
//!    Поиск ограничен по длине токена и не сканирует словарь целиком
//!    (см. [`crate::lexicon::LevenshteinIndex`]).

use crate::keyboard;
use crate::lexicon::{self, NeighborCandidate, AUTOCORRECT_MAX_TOKEN_CHARS};
use crate::models::Layout;
use crate::pair_dictionary;

const EN_TYPO_FIXES: &[(&str, &str)] = &[
    // Перестановки и «промахи» по соседним клавишам.
    ("teh", "the"),
    ("hte", "the"),
    ("adn", "and"),
    ("nad", "and"),
    ("taht", "that"),
    ("htat", "that"),
    ("waht", "what"),
    ("whta", "what"),
    ("thier", "their"),
    ("thsi", "this"),
    ("sitll", "still"),
    ("wrold", "world"),
    ("wrod", "word"),
    ("hlep", "help"),
    ("tpyo", "typo"),
    ("tyop", "typo"),
    ("yuo", "you"),
    ("oyu", "you"),
    ("yoru", "your"),
    ("ohter", "other"),
    ("omre", "more"),
    ("onyl", "only"),
    ("deos", "does"),
    ("coudl", "could"),
    ("shoudl", "should"),
    ("woudl", "would"),
    ("jsut", "just"),
    ("liek", "like"),
    ("knwo", "know"),
    ("konw", "know"),
    ("mkae", "make"),
    ("maek", "make"),
    ("wehn", "when"),
    ("iwth", "with"),
    ("wiht", "with"),
    ("otu", "out"),
    ("owrk", "work"),
    ("wrok", "work"),
    ("smae", "same"),
    ("tahn", "than"),
    ("tiem", "time"),
    ("tkae", "take"),
    ("palce", "place"),
    ("peice", "piece"),
    ("poeple", "people"),
    ("plaese", "please"),
    ("baout", "about"),
    ("flase", "false"),
    ("breif", "brief"),
    ("cheif", "chief"),
    ("gaurd", "guard"),
    ("freind", "friend"),
    ("firend", "friend"),
    ("graet", "great"),
    ("hda", "had"),
    ("alos", "also"),
    ("ahve", "have"),
    ("nver", "never"),
    ("wnat", "want"),
    ("whant", "want"),
    ("soudn", "sound"),
    ("foudn", "found"),
    ("mian", "main"),
    ("mnay", "many"),
    ("sotp", "stop"),
    ("swtich", "switch"),
    ("swticher", "switcher"),
    ("thnaks", "thanks"),
    ("vrey", "very"),
    ("baord", "board"),
    ("blcok", "block"),
    ("claer", "clear"),
    ("deatil", "detail"),
    ("porblem", "problem"),
    ("refrence", "reference"),
    ("saftey", "safety"),
    ("togeather", "together"),
    ("yera", "year"),
    ("lonly", "lonely"),
    ("childern", "children"),
    ("wierd", "weird"),
    // Классические частотные misspellings.
    ("recieve", "receive"),
    ("acheive", "achieve"),
    ("achive", "achieve"),
    ("beleive", "believe"),
    ("seperate", "separate"),
    ("definately", "definitely"),
    ("definatly", "definitely"),
    ("definate", "definite"),
    ("occured", "occurred"),
    ("occurence", "occurrence"),
    ("occurance", "occurrence"),
    ("untill", "until"),
    ("wich", "which"),
    ("whcih", "which"),
    ("becuase", "because"),
    ("becasue", "because"),
    ("beacuse", "because"),
    ("alot", "a lot"),
    ("havent", "haven't"),
    ("doesnt", "doesn't"),
    ("didnt", "didn't"),
    ("wouldnt", "wouldn't"),
    ("couldnt", "couldn't"),
    ("shouldnt", "shouldn't"),
    ("isnt", "isn't"),
    ("arent", "aren't"),
    ("wasnt", "wasn't"),
    ("werent", "weren't"),
    ("thats", "that's"),
    ("adress", "address"),
    ("comit", "commit"),
    ("comming", "coming"),
    ("beggining", "beginning"),
    ("begining", "beginning"),
    ("calender", "calendar"),
    ("catagory", "category"),
    ("collegue", "colleague"),
    ("commited", "committed"),
    ("concious", "conscious"),
    ("descision", "decision"),
    ("diffrent", "different"),
    ("diferent", "different"),
    ("disapear", "disappear"),
    ("embarass", "embarrass"),
    ("embarassed", "embarrassed"),
    ("enviroment", "environment"),
    ("existance", "existence"),
    ("experiance", "experience"),
    ("explaination", "explanation"),
    ("familar", "familiar"),
    ("finaly", "finally"),
    ("foriegn", "foreign"),
    ("fourty", "forty"),
    ("garantee", "guarantee"),
    ("goverment", "government"),
    ("grammer", "grammar"),
    ("harrass", "harass"),
    ("hierachy", "hierarchy"),
    ("immediatly", "immediately"),
    ("intresting", "interesting"),
    ("irrelavant", "irrelevant"),
    ("knowlege", "knowledge"),
    ("libary", "library"),
    ("lisence", "license"),
    ("maintainance", "maintenance"),
    ("mispell", "misspell"),
    ("neccessary", "necessary"),
    ("necesary", "necessary"),
    ("noticable", "noticeable"),
];

const RU_TYPO_FIXES: &[(&str, &str)] = &[
    // Приветствия и вежливость.
    ("превет", "привет"),
    ("привте", "привет"),
    ("пожалуста", "пожалуйста"),
    ("пожалйста", "пожалуйста"),
    ("пожалусто", "пожалуйста"),
    ("здраствуйте", "здравствуйте"),
    ("здравсвуйте", "здравствуйте"),
    ("спосибо", "спасибо"),
    ("спасиба", "спасибо"),
    ("спосиба", "спасибо"),
    ("благадарю", "благодарю"),
    ("извените", "извините"),
    ("прастити", "простите"),
    // Техника и приложения (домен переключателя раскладки).
    ("денги", "деньги"),
    ("телепон", "телефон"),
    ("компютер", "компьютер"),
    ("кампьютер", "компьютер"),
    ("нотбук", "ноутбук"),
    ("интренет", "интернет"),
    ("броузер", "браузер"),
    ("пограмма", "программа"),
    ("програмист", "программист"),
    ("клавиутура", "клавиатура"),
    ("клавишы", "клавиши"),
    ("раскалдка", "раскладка"),
    ("расскладка", "раскладка"),
    ("переключатлеь", "переключатель"),
    ("переключатль", "переключатель"),
    ("абновление", "обновление"),
    ("скочать", "скачать"),
    ("вапрос", "вопрос"),
    ("атвет", "ответ"),
    ("атветить", "ответить"),
    ("помошь", "помощь"),
    ("помагите", "помогите"),
    ("памоги", "помоги"),
    ("помоч", "помочь"),
    ("собщение", "сообщение"),
    ("писмо", "письмо"),
    ("аккаут", "аккаунт"),
    ("странница", "страница"),
    ("сылка", "ссылка"),
    ("докумет", "документ"),
    ("колега", "коллега"),
    ("коментарий", "комментарий"),
    ("комент", "коммент"),
    ("возрост", "возраст"),
    ("адресс", "адрес"),
    ("руский", "русский"),
    ("перевот", "перевод"),
    ("ошыбка", "ошибка"),
    ("ошыбки", "ошибки"),
    ("правельно", "правильно"),
    ("група", "группа"),
    ("маладец", "молодец"),
    // Глаголы.
    ("зделать", "сделать"),
    ("зделал", "сделал"),
    ("зделаю", "сделаю"),
    ("зделали", "сделали"),
    ("роботать", "работать"),
    ("роботает", "работает"),
    ("роботаю", "работаю"),
    ("роботал", "работал"),
    ("говарить", "говорить"),
    ("говарил", "говорил"),
    ("скозать", "сказать"),
    ("скозал", "сказал"),
    ("скожи", "скажи"),
    ("скожешь", "скажешь"),
    ("сматреть", "смотреть"),
    ("посматреть", "посмотреть"),
    ("смотрил", "смотрел"),
    ("аткрыть", "открыть"),
    ("аткрыл", "открыл"),
    ("палучить", "получить"),
    ("праверить", "проверить"),
    ("праверка", "проверка"),
    ("праверь", "проверь"),
    ("праверил", "проверил"),
    ("напеши", "напиши"),
    ("напесал", "написал"),
    ("хочеш", "хочешь"),
    ("делаеш", "делаешь"),
    ("будеш", "будешь"),
    ("можеш", "можешь"),
    ("панял", "понял"),
    ("понемать", "понимать"),
    ("придти", "прийти"),
    ("быват", "бывает"),
    // Наречия, местоимения, служебные слова.
    ("очен", "очень"),
    ("болше", "больше"),
    ("болшой", "большой"),
    ("миньше", "меньше"),
    ("лутше", "лучше"),
    ("лутший", "лучший"),
    ("тепер", "теперь"),
    ("почиму", "почему"),
    ("потаму", "потому"),
    ("паэтому", "поэтому"),
    ("кокой", "какой"),
    ("какои", "какой"),
    ("такои", "такой"),
    ("каторый", "который"),
    ("этат", "этот"),
    ("черес", "через"),
    ("напремер", "например"),
    ("интресно", "интересно"),
    ("бытро", "быстро"),
    ("завтро", "завтра"),
    ("сгодня", "сегодня"),
    ("сдесь", "здесь"),
    ("здес", "здесь"),
    ("позно", "поздно"),
    ("довно", "давно"),
    ("ранше", "раньше"),
    ("всигда", "всегда"),
    ("инагда", "иногда"),
    ("никагда", "никогда"),
    ("кагда", "когда"),
    ("когла", "когда"),
    ("тагда", "тогда"),
    ("толко", "только"),
    ("сичас", "сейчас"),
    ("сечас", "сейчас"),
    ("пака", "пока"),
    ("хачу", "хочу"),
    ("нада", "надо"),
    ("нелзя", "нельзя"),
    ("што", "что"),
    ("штобы", "чтобы"),
    ("есле", "если"),
    ("атлично", "отлично"),
    ("нармально", "нормально"),
    ("вазможно", "возможно"),
    ("обезательно", "обязательно"),
    ("миня", "меня"),
    ("тябя", "тебя"),
    ("тибе", "тебе"),
    ("сибя", "себя"),
    // Клавиатурные вставки и перестановки.
    ("ждля", "для"),
    ("дамой", "домой"),
    ("справо", "справа"),
    ("слево", "слева"),
    ("сколька", "сколько"),
    ("канечно", "конечно"),
    ("конешно", "конечно"),
    ("вообше", "вообще"),
    ("монжо", "можно"),
    ("хоршо", "хорошо"),
    ("харашо", "хорошо"),
];

pub fn fix_typo(token: &str, layout: Layout) -> Option<&'static str> {
    let table = match layout {
        Layout::EnUs => EN_TYPO_FIXES,
        Layout::Ru => RU_TYPO_FIXES,
        Layout::Other(_) => return None,
    };

    table
        .iter()
        .find_map(|(from, to)| (*from == token).then_some(*to))
}

/// Нижняя граница длины токена (в символах) для поиска по Левенштейну:
/// слишком короткие токены не «исправляем» — риск ложных срабатываний на
/// однобуквенных и двухбуквенных словах слишком велик.
pub const AUTOCORRECT_MIN_TOKEN_CHARS: usize = 3;

/// Результат автокоррекции (T2.5): слово словаря на расстоянии 1 от токена.
#[derive(Debug, Clone, PartialEq)]
pub struct AutocorrectSuggestion {
    pub word: String,
    pub weight: f32,
    /// Правка — замена на соседнюю клавишу (qwerty/йцукен).
    pub qwerty_adjacent: bool,
}

/// Автокоррекция на расстоянии Левенштейна ≤1 (T2.5).
///
/// Применяется, только если токен не найден ни в одном словаре (en, ru или
/// парном) — иначе реальные слова «исправлялись» бы в похожие. Кандидаты
/// ищутся среди слов словаря соответствующей раскладки с весом ≥ 6.0;
/// приоритет у замен соседних клавиш, затем у большего словарного веса.
/// Токены короче [`AUTOCORRECT_MIN_TOKEN_CHARS`] и длиннее
/// [`AUTOCORRECT_MAX_TOKEN_CHARS`] не рассматриваются.
pub fn autocorrect_suggestion(token: &str, layout: Layout) -> Option<AutocorrectSuggestion> {
    match layout {
        Layout::EnUs | Layout::Ru => {}
        Layout::Other(_) => return None,
    }

    let normalized = token.to_lowercase().replace('ё', "е");
    let char_len = normalized.chars().count();
    if !(AUTOCORRECT_MIN_TOKEN_CHARS..=AUTOCORRECT_MAX_TOKEN_CHARS).contains(&char_len) {
        return None;
    }

    // Гейт «неизвестен везде»: токен, известный любому словарю, опечаткой
    // не считается.
    if lexicon::word_weight(Layout::EnUs, &normalized) > 0.0
        || lexicon::word_weight(Layout::Ru, &normalized) > 0.0
    {
        return None;
    }
    if let Some(dictionary) = pair_dictionary::global() {
        let key = pair_dictionary::normalize_key(&normalized);
        if dictionary.lookup_by_en(&key).is_some() || dictionary.lookup_by_ru(&key).is_some() {
            return None;
        }
    }

    let neighbors = lexicon::levenshtein1_neighbors(layout, &normalized);
    best_neighbor(neighbors)
}

/// Выбор лучшего кандидата: сначала замены соседних клавиш (механическая
/// описка одним пальцем), затем больший словарный вес; при равенстве —
/// лексикографически меньшее слово (детерминизм).
fn best_neighbor(candidates: Vec<NeighborCandidate>) -> Option<AutocorrectSuggestion> {
    let mut best: Option<(bool, AutocorrectSuggestion)> = None;
    for candidate in candidates {
        let qwerty_adjacent = candidate
            .substitution
            .map(|(from, to)| keyboard::chars_adjacent(from, to))
            .unwrap_or(false);
        let suggestion = AutocorrectSuggestion {
            word: candidate.word,
            weight: candidate.weight,
            qwerty_adjacent,
        };

        let better = match (&best, qwerty_adjacent) {
            (None, _) => true,
            // Соседняя клавиша приоритетнее не-соседней.
            (Some((best_adjacent, _)), true) if !*best_adjacent => true,
            // Одинаковый класс правки: больший вес, при равенстве — меньшее слово.
            (Some((best_adjacent, best_suggestion)), adjacent) if adjacent == *best_adjacent => {
                suggestion.weight.total_cmp(&best_suggestion.weight) == std::cmp::Ordering::Greater
                    || (suggestion.weight == best_suggestion.weight
                        && suggestion.word < best_suggestion.word)
            }
            (Some(_), _) => false,
        };
        if better {
            best = Some((qwerty_adjacent, suggestion));
        }
    }

    best.map(|(_, suggestion)| suggestion)
}

#[cfg(test)]
mod tests {
    use super::{autocorrect_suggestion, best_neighbor, fix_typo, EN_TYPO_FIXES, RU_TYPO_FIXES};
    use crate::lexicon::NeighborCandidate;
    use crate::models::Layout;

    #[test]
    fn typo_tables_are_expanded_to_about_150_pairs() {
        // T2.5: таблицы расширены до ~150 частых опечаток на язык.
        assert!(EN_TYPO_FIXES.len() >= 150, "en: {}", EN_TYPO_FIXES.len());
        assert!(RU_TYPO_FIXES.len() >= 150, "ru: {}", RU_TYPO_FIXES.len());
    }

    #[test]
    fn typo_tables_have_no_duplicates_and_sane_pairs() {
        for (table, name) in [(EN_TYPO_FIXES, "en"), (RU_TYPO_FIXES, "ru")] {
            let mut seen = std::collections::HashSet::new();
            for (from, to) in table {
                assert!(!from.is_empty() && !to.is_empty(), "{name}: empty pair");
                assert_ne!(from, to, "{name}: {from} maps to itself");
                // Короче 3 символов таблица не ловит: минимальная длина
                // авто-коррекции — 3 (min_auto_len).
                assert!(from.chars().count() >= 3, "{name}: {from} too short");
                assert!(seen.insert(*from), "{name}: duplicate key {from}");
            }
        }
    }

    #[test]
    fn fixes_acceptance_typos() {
        assert_eq!(fix_typo("teh", Layout::EnUs), Some("the"));
        assert_eq!(fix_typo("превет", Layout::Ru), Some("привет"));
    }

    #[test]
    fn unknown_layout_has_no_fixes() {
        assert_eq!(fix_typo("teh", Layout::Other("de".to_string())), None);
        assert_eq!(
            autocorrect_suggestion("hellp", Layout::Other("de".to_string())),
            None
        );
    }

    #[test]
    fn autocorrect_fixes_extra_keyboard_char() {
        // ждля → для: лишняя буква, слово «для» есть в словаре с весом ≥ 6.
        let suggestion = autocorrect_suggestion("ждля", Layout::Ru).expect("ждля → для");
        assert_eq!(suggestion.word, "для");
        assert!(!suggestion.qwerty_adjacent);
    }

    #[test]
    fn autocorrect_fixes_qwerty_neighbor_substitution() {
        // tge → the: g и h — соседи по qwerty, замена приоритетнее веса.
        let suggestion = autocorrect_suggestion("tge", Layout::EnUs).expect("tge → the");
        assert_eq!(suggestion.word, "the");
        assert!(suggestion.qwerty_adjacent);
    }

    #[test]
    fn autocorrect_fixes_typo_on_layout_mapped_seed() {
        // hellp → hello (p и o — соседи по qwerty).
        let suggestion = autocorrect_suggestion("hellp", Layout::EnUs).expect("hellp → hello");
        assert_eq!(suggestion.word, "hello");
        assert!(suggestion.qwerty_adjacent);
    }

    #[test]
    fn autocorrect_never_touches_real_words() {
        // Негативные тесты: слова из словарей не «исправляются».
        for (token, layout) in [
            ("the", Layout::EnUs),
            ("hello", Layout::EnUs),
            ("world", Layout::EnUs),
            ("would", Layout::EnUs),
            ("привет", Layout::Ru),
            ("для", Layout::Ru),
            ("мир", Layout::Ru),
            ("работа", Layout::Ru),
        ] {
            assert!(
                autocorrect_suggestion(token, layout).is_none(),
                "{token} must not be autocorrected"
            );
        }
    }

    #[test]
    fn autocorrect_respects_length_bounds() {
        // Слишком короткие и слишком длинные токены не рассматриваются.
        assert!(autocorrect_suggestion("ад", Layout::Ru).is_none());
        assert!(autocorrect_suggestion("to", Layout::EnUs).is_none());
        assert!(autocorrect_suggestion("аcastleenormous", Layout::Ru).is_none());
        assert!(autocorrect_suggestion("verylongtypotoken", Layout::EnUs).is_none());
    }

    #[test]
    fn autocorrect_skips_pair_dictionary_tokens() {
        // ghbdtn — ключ парного словаря (ghbdtn → привет): автокоррект
        // не должен превращать его в похожее английское слово.
        assert!(autocorrect_suggestion("ghbdtn", Layout::EnUs).is_none());
    }

    #[test]
    fn best_neighbor_prefers_qwerty_adjacent_over_weight() {
        let candidates = vec![
            NeighborCandidate {
                word: "tie".to_string(),
                weight: 9.9,
                substitution: Some(('g', 'i')),
            },
            NeighborCandidate {
                word: "the".to_string(),
                weight: 6.1,
                substitution: Some(('g', 'h')),
            },
        ];
        // g→h — сосед по qwerty, g→i — нет: соседняя замена выигрывает
        // несмотря на меньший вес.
        let best = best_neighbor(candidates).expect("candidate");
        assert_eq!(best.word, "the");
        assert!(best.qwerty_adjacent);
    }

    #[test]
    fn best_neighbor_prefers_higher_weight_and_deterministic_tie() {
        let candidates = vec![
            NeighborCandidate {
                word: "zebra".to_string(),
                weight: 7.0,
                substitution: None,
            },
            NeighborCandidate {
                word: "amber".to_string(),
                weight: 7.0,
                substitution: None,
            },
            NeighborCandidate {
                word: "crane".to_string(),
                weight: 8.0,
                substitution: None,
            },
        ];
        let best = best_neighbor(candidates).expect("candidate");
        assert_eq!(best.word, "crane");

        let candidates = vec![
            NeighborCandidate {
                word: "zebra".to_string(),
                weight: 7.0,
                substitution: None,
            },
            NeighborCandidate {
                word: "amber".to_string(),
                weight: 7.0,
                substitution: None,
            },
        ];
        // Равный вес — лексикографически меньшее слово.
        let best = best_neighbor(candidates).expect("candidate");
        assert_eq!(best.word, "amber");
        assert!(!best.qwerty_adjacent);
    }

    #[test]
    fn best_neighbor_empty_input() {
        assert!(best_neighbor(Vec::new()).is_none());
    }
}
