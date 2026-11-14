use crate::models::Layout;
use once_cell::sync::{Lazy, OnceCell};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// Built-in fallback words when external dictionaries are not available.
/// Top 100 most common words for each language.
const EN_FALLBACK_WORDS: &[(&str, f32)] = &[
    ("the", 9.0),
    ("be", 8.8),
    ("to", 8.8),
    ("of", 8.8),
    ("and", 8.8),
    ("a", 8.7),
    ("in", 8.7),
    ("that", 8.7),
    ("have", 8.6),
    ("i", 8.6),
    ("it", 8.6),
    ("for", 8.5),
    ("not", 8.5),
    ("on", 8.5),
    ("with", 8.4),
    ("he", 8.4),
    ("as", 8.4),
    ("you", 8.4),
    ("do", 8.3),
    ("at", 8.3),
    ("this", 8.3),
    ("but", 8.2),
    ("his", 8.2),
    ("by", 8.2),
    ("from", 8.1),
    ("they", 8.1),
    ("we", 8.1),
    ("say", 8.0),
    ("her", 8.0),
    ("she", 8.0),
    ("or", 8.0),
    ("an", 7.9),
    ("will", 7.9),
    ("my", 7.9),
    ("one", 7.8),
    ("all", 7.8),
    ("would", 7.8),
    ("there", 7.7),
    ("their", 7.7),
    ("what", 7.7),
    ("so", 7.6),
    ("up", 7.6),
    ("out", 7.6),
    ("if", 7.5),
    ("about", 7.5),
    ("who", 7.5),
    ("get", 7.4),
    ("which", 7.4),
    ("go", 7.4),
    ("me", 7.4),
    ("when", 7.3),
    ("make", 7.3),
    ("can", 7.3),
    ("like", 7.2),
    ("time", 7.2),
    ("no", 7.2),
    ("just", 7.1),
    ("him", 7.1),
    ("know", 7.1),
    ("take", 7.0),
    ("people", 7.0),
    ("into", 7.0),
    ("year", 6.9),
    ("your", 6.9),
    ("come", 6.9),
    ("could", 6.8),
    ("see", 6.8),
    ("same", 6.8),
    ("them", 6.7),
    ("way", 6.7),
    ("than", 6.7),
    ("first", 6.6),
    ("been", 6.6),
    ("call", 6.6),
    ("has", 6.5),
    ("look", 6.5),
    ("more", 6.5),
    ("did", 6.4),
    ("need", 6.4),
    ("down", 6.4),
    ("day", 6.3),
    ("also", 6.3),
    ("only", 6.3),
    ("come", 6.2),
    ("right", 6.2),
    ("think", 6.2),
    ("see", 6.1),
    ("now", 6.1),
    ("two", 6.1),
    ("use", 6.0),
    ("want", 6.0),
    ("how", 6.0),
    ("then", 5.9),
    ("look", 5.9),
    ("something", 5.9),
    ("most", 5.8),
    ("such", 5.8),
    ("here", 5.8),
    ("than", 5.7),
    ("well", 5.7),
    ("back", 5.7),
    ("after", 5.6),
    ("work", 5.6),
    ("good", 5.6),
    ("still", 5.5),
    ("great", 5.5),
    ("system", 5.5),
    ("service", 5.4),
    ("keyboard", 5.4),
    ("switcher", 5.4),
    ("layout", 5.4),
    ("linux", 5.4),
    ("rust", 5.4),
    ("daemon", 5.3),
    ("input", 5.3),
    ("output", 5.3),
    ("config", 5.3),
    ("settings", 5.2),
    ("editor", 5.2),
    ("terminal", 5.2),
    ("window", 5.1),
    ("correct", 5.1),
    ("language", 5.1),
    ("user", 5.0),
    ("example", 5.0),
    ("status", 5.0),
    ("driver", 4.9),
    ("native", 4.9),
    ("offline", 4.9),
    ("project", 4.9),
];

const RU_FALLBACK_WORDS: &[(&str, f32)] = &[
    ("в", 9.0),
    ("не", 8.9),
    ("и", 8.9),
    ("на", 8.8),
    ("я", 8.8),
    ("что", 8.7),
    ("он", 8.7),
    ("быть", 8.6),
    ("с", 8.6),
    ("а", 8.5),
    ("это", 8.5),
    ("как", 8.4),
    ("то", 8.4),
    ("этот", 8.3),
    ("по", 8.3),
    ("но", 8.2),
    ("они", 8.2),
    ("мы", 8.1),
    ("ты", 8.1),
    ("за", 8.0),
    ("к", 8.0),
    ("из", 7.9),
    ("мне", 7.9),
    ("уже", 7.8),
    ("вы", 7.8),
    ("все", 7.7),
    ("тот", 7.7),
    ("она", 7.6),
    ("так", 7.6),
    ("ее", 7.5),
    ("мочь", 7.5),
    ("у", 7.4),
    ("для", 7.4),
    ("нет", 7.3),
    ("если", 7.3),
    ("или", 7.2),
    ("бы", 7.2),
    ("же", 7.1),
    ("под", 7.1),
    ("год", 7.0),
    ("от", 7.0),
    ("знать", 7.0),
    ("вы", 6.9),
    ("хотеть", 6.9),
    ("видеть", 6.8),
    ("дело", 6.8),
    ("час", 6.7),
    ("жизнь", 6.7),
    ("первый", 6.6),
    ("время", 6.6),
    ("лицо", 6.5),
    ("другой", 6.5),
    ("рука", 6.4),
    ("наш", 6.4),
    ("город", 6.3),
    ("место", 6.3),
    ("день", 6.2),
    ("слово", 6.2),
    ("дом", 6.1),
    ("мир", 6.1),
    ("раз", 6.0),
    ("сторона", 6.0),
    ("после", 5.9),
    ("глаз", 5.9),
    ("страна", 5.8),
    ("между", 5.8),
    ("идти", 5.7),
    ("свой", 5.7),
    ("нога", 5.6),
    ("вопрос", 5.6),
    ("люди", 5.5),
    ("дверь", 5.5),
    ("вода", 5.4),
    ("мать", 5.4),
    ("голова", 5.3),
    ("земля", 5.3),
    ("ребенок", 5.2),
    ("папа", 5.2),
    ("мама", 5.1),
    ("брат", 5.1),
    ("сестра", 5.0),
    ("друг", 5.0),
    ("работа", 4.9),
    ("проблема", 4.9),
    ("случай", 4.8),
    ("исключение", 4.8),
    ("приложение", 4.7),
    ("окно", 4.7),
    ("терминал", 4.6),
    ("редактор", 4.6),
    ("программа", 4.5),
    ("система", 4.5),
    ("сервис", 4.4),
    ("проект", 4.4),
    ("клавиатура", 4.4),
    ("переключатель", 4.3),
    ("переключение", 4.3),
    ("раскладка", 4.3),
    ("язык", 4.2),
    ("ввод", 4.2),
    ("исправление", 4.1),
    ("ошибка", 4.1),
    ("пользователь", 4.0),
    ("настройка", 4.0),
    ("настройки", 4.0),
    ("режим", 3.9),
    ("пример", 3.9),
    ("обучение", 3.8),
    ("статистика", 3.8),
    ("локальный", 3.7),
    ("офлайн", 3.7),
    ("русский", 3.6),
    ("английский", 3.6),
    ("документация", 3.5),
    ("привет", 3.5),
    ("спасибо", 3.5),
    ("пожалуйста", 3.4),
];

const EN_FALLBACK_NGRAMS: &[(&str, f32)] = &[
    ("th", 0.9),
    ("he", 0.9),
    ("in", 0.8),
    ("er", 0.8),
    ("an", 0.8),
    ("re", 0.7),
    ("on", 0.7),
    ("at", 0.7),
    ("en", 0.7),
    ("nd", 0.6),
    ("ing", 1.2),
    ("ion", 1.1),
    ("ent", 1.0),
    ("ter", 0.9),
    ("tio", 0.9),
    ("ati", 0.8),
    ("nal", 0.8),
    ("ess", 0.7),
    ("men", 0.7),
    ("sta", 0.7),
];

const RU_FALLBACK_NGRAMS: &[(&str, f32)] = &[
    ("ст", 0.9),
    ("но", 0.8),
    ("ра", 0.8),
    ("ов", 0.8),
    ("на", 0.8),
    ("то", 0.7),
    ("пр", 0.7),
    ("ен", 0.7),
    ("ни", 0.7),
    ("ко", 0.6),
    ("ени", 1.2),
    ("про", 1.1),
    ("пер", 1.0),
    ("ово", 0.9),
    ("лад", 0.9),
    ("кла", 0.9),
    ("иво", 0.8),
    ("при", 0.8),
    ("ние", 0.8),
    ("ск", 0.7),
];

/// JSON dictionary structure
#[derive(Debug, Deserialize)]
struct JsonDictionary {
    words: HashMap<String, f32>,
    ngrams: JsonNgrams,
}

#[derive(Debug, Deserialize)]
struct JsonNgrams {
    #[serde(default)]
    bigrams: HashMap<String, f32>,
    #[serde(default)]
    trigrams: HashMap<String, f32>,
}

/// Lexicon store with loaded dictionaries
pub struct LexiconStore {
    en_words: HashMap<String, f32>,
    ru_words: HashMap<String, f32>,
    en_bigrams: HashMap<String, f32>,
    ru_bigrams: HashMap<String, f32>,
    en_trigrams: HashMap<String, f32>,
    ru_trigrams: HashMap<String, f32>,
    loaded: bool,
    /// Индекс автокоррекции (T2.5); строится лениво, один раз, по словарям,
    /// фактически загруженным на момент первого поиска. Слова, добавленные
    /// в словари после первого поиска, в индекс не попадают.
    levenshtein_indices: OnceCell<(LevenshteinIndex, LevenshteinIndex)>,
}

impl LexiconStore {
    /// Create a new LexiconStore with fallback dictionaries
    pub fn new() -> Self {
        Self {
            en_words: Self::build_word_fallback_map(EN_FALLBACK_WORDS),
            ru_words: Self::build_word_fallback_map(RU_FALLBACK_WORDS),
            en_bigrams: Self::build_ngram_fallback_map(EN_FALLBACK_NGRAMS),
            ru_bigrams: Self::build_ngram_fallback_map(RU_FALLBACK_NGRAMS),
            en_trigrams: HashMap::new(),
            ru_trigrams: HashMap::new(),
            loaded: false,
            levenshtein_indices: OnceCell::new(),
        }
    }

    fn build_word_fallback_map(words: &[(&str, f32)]) -> HashMap<String, f32> {
        words
            .iter()
            .map(|(word, weight)| (word.to_string().to_lowercase(), *weight))
            .collect()
    }

    fn build_ngram_fallback_map(ngrams: &[(&str, f32)]) -> HashMap<String, f32> {
        ngrams
            .iter()
            .map(|(ngram, weight)| (ngram.to_string().to_lowercase(), *weight))
            .collect()
    }

    /// Load dictionaries from JSON files without a word limit.
    pub fn load_from_path<P: AsRef<Path>>(path: P) -> Result<Self, LexiconError> {
        Self::load_from_path_limited(path, None)
    }

    /// Load dictionaries from JSON files, keeping at most `max_words` words
    /// per language (highest weights win) when `Some`.
    pub fn load_from_path_limited<P: AsRef<Path>>(
        path: P,
        max_words: Option<usize>,
    ) -> Result<Self, LexiconError> {
        let path = path.as_ref();
        let en_path = path.join("en_dict.json");
        let ru_path = path.join("ru_dict.json");
        let en_exists = en_path.is_file();
        let ru_exists = ru_path.is_file();

        if !en_exists && !ru_exists {
            return Err(LexiconError::NotFound(format!(
                "dictionary files not found in {}",
                path.display()
            )));
        }

        let mut store = Self::new();
        let mut loaded_any = false;

        // Load English dictionary
        if en_exists {
            let content = fs::read_to_string(&en_path).map_err(|e| {
                LexiconError::IoError(format!("Failed to read en_dict.json: {}", e))
            })?;
            let dict: JsonDictionary = serde_json::from_str(&content).map_err(|e| {
                LexiconError::ParseError(format!("Failed to parse en_dict.json: {}", e))
            })?;
            store.en_words = cap_words(dict.words, max_words);
            store.en_bigrams = dict.ngrams.bigrams;
            store.en_trigrams = dict.ngrams.trigrams;
            loaded_any = true;
        }

        // Load Russian dictionary
        if ru_exists {
            let content = fs::read_to_string(&ru_path).map_err(|e| {
                LexiconError::IoError(format!("Failed to read ru_dict.json: {}", e))
            })?;
            let dict: JsonDictionary = serde_json::from_str(&content).map_err(|e| {
                LexiconError::ParseError(format!("Failed to parse ru_dict.json: {}", e))
            })?;
            store.ru_words = cap_words(dict.words, max_words);
            store.ru_bigrams = dict.ngrams.bigrams;
            store.ru_trigrams = dict.ngrams.trigrams;
            loaded_any = true;
        }

        store.loaded = loaded_any;
        Ok(store)
    }

    /// Get word weight for a given layout
    /// Tries both ё and е variants for better matching
    pub fn word_weight(&self, layout: Layout, token: &str) -> f32 {
        let map = match layout {
            Layout::EnUs => &self.en_words,
            Layout::Ru => &self.ru_words,
            Layout::Other(_) => return 0.0,
        };

        let normalized = normalize_token(token);
        if let Some(weight) = lookup_word_weight(map, &normalized) {
            return weight;
        }

        let words = normalized_words(token);
        if words.len() <= 1 {
            // Токен с небуквенными символами («слово,», «(слово)») распадается
            // на один сегмент: вес берём по сегменту, как делает мульти-словный
            // путь ниже. Безусловный 0.0 «исправлял» словарное слово вместе
            // с удалением запятой.
            return words
                .first()
                .and_then(|word| lookup_word_weight(map, word))
                .unwrap_or(0.0);
        }

        let mut total = 0.0;
        let mut matched = 0usize;

        for word in &words {
            if let Some(weight) = lookup_word_weight(map, word) {
                total += weight;
                matched += 1;
            }
        }

        if matched == 0 {
            return 0.0;
        }

        let coverage = matched as f32 / words.len() as f32;
        (total / words.len() as f32) + coverage * 0.25
    }

    /// Get n-gram weight for a given layout
    pub fn ngram_weight(&self, layout: Layout, token: &str) -> f32 {
        let (bigrams, trigrams) = match layout {
            Layout::EnUs => (&self.en_bigrams, &self.en_trigrams),
            Layout::Ru => (&self.ru_bigrams, &self.ru_trigrams),
            Layout::Other(_) => return 0.0,
        };

        let segments = normalized_words(token);
        let mut total_weight = 0.0;
        let mut total_len = 0.0;

        if segments.is_empty() {
            let normalized = normalize_token(token);
            let (weight, len) = segment_ngram_weight(bigrams, trigrams, &normalized);
            total_weight += weight;
            total_len += len;
        } else {
            for segment in &segments {
                let (weight, len) = segment_ngram_weight(bigrams, trigrams, segment);
                total_weight += weight;
                total_len += len;
            }
        }

        if total_len > 0.0 {
            total_weight / total_len
        } else {
            0.0
        }
    }

    /// Check if external dictionaries were loaded
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Get word count for statistics
    pub fn word_count(&self) -> (usize, usize) {
        (self.en_words.len(), self.ru_words.len())
    }
}

impl Default for LexiconStore {
    fn default() -> Self {
        Self::new()
    }
}

/// Normalize token for dictionary lookup
fn normalize_token(token: &str) -> String {
    token.to_lowercase().replace('ё', "е") // Normalize ё to е for Russian
}

fn normalized_words(token: &str) -> Vec<String> {
    token
        .split(|ch: char| !ch.is_alphabetic() && ch != '\'' && ch != '-')
        .map(normalize_token)
        .filter(|item| item.chars().any(char::is_alphabetic))
        .collect()
}

/// Один ли буквенный сегмент у токена по той же логике разбора, что в
/// [`LexiconStore::word_weight`] (см. [`normalized_words`]): «hello» и
/// «привет» — цельные слова, «f,f;eh» (f+f+eh) или «hello,world» — нет.
///
/// Используется гардом парного словаря (K2, C33): токен с интерпунктуацией
/// б/ю/ж-клавиш, набранный в чужой раскладке, распадается на несколько
/// сегментов, каждый из которых может оказаться словарным словом («f»,
/// «eh») — такой осколок валидным словом не является и гардом
/// «не трогай валидное слово» не защищается.
pub(crate) fn is_single_word(token: &str) -> bool {
    normalized_words(token).len() == 1
}

/// Вход всегда проходит `normalize_token` (ё→е) до вызова, поэтому вариант
/// ё→е здесь недостижим; остаётся е→ё для ключей словаря, хранящихся с «ё».
fn lookup_word_weight(map: &HashMap<String, f32>, normalized: &str) -> Option<f32> {
    if let Some(&weight) = map.get(normalized) {
        return Some(weight);
    }

    let ye_replaced = normalized.replace('е', "ё");
    if ye_replaced != normalized {
        if let Some(&weight) = map.get(&ye_replaced) {
            return Some(weight);
        }
    }

    None
}

fn segment_ngram_weight(
    bigrams: &HashMap<String, f32>,
    trigrams: &HashMap<String, f32>,
    token: &str,
) -> (f32, f32) {
    let chars: Vec<char> = token.chars().collect();
    let len = chars.len() as f32;
    if chars.is_empty() {
        return (0.0, 0.0);
    }

    let mut total = 0.0;

    for window in chars.windows(2) {
        let bigram: String = window.iter().collect();
        if let Some(weight) = bigrams.get(&bigram) {
            total += weight;
        }
    }

    for window in chars.windows(3) {
        let trigram: String = window.iter().collect();
        if let Some(weight) = trigrams.get(&trigram) {
            total += weight;
        }
    }

    (total, len.max(1.0))
}

/// Минимальный вес слова в словаре, при котором автокоррект (T2.5) считает
/// его целью замены на расстоянии Левенштейна ≤1.
pub(crate) const AUTOCORRECT_MIN_WEIGHT: f32 = 6.0;

/// Верхняя граница длины токена (в символах) для поиска по Левенштейну:
/// более длинные токены исправляются только точными таблицами опечаток.
pub(crate) const AUTOCORRECT_MAX_TOKEN_CHARS: usize = 12;

/// Кандидат автокоррекции на расстоянии Левенштейна ≤1 от токена (T2.5).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NeighborCandidate {
    pub word: String,
    pub weight: f32,
    /// Правка «замена одного символа»: (символ токена, символ кандидата).
    /// Для вставки/пропуска буквы — `None`.
    pub substitution: Option<(char, char)>,
}

/// Индекс слов с весом ≥ [`AUTOCORRECT_MIN_WEIGHT`] для поиска на расстоянии 1.
///
/// Полный скан словаря (50k слов) на каждый кандидат запрещён задачей T2.5.
/// Слова сгруппированы в бакеты так, чтобы каждый срез покрывал свой класс
/// правок одной буквы и был при этом узким:
///
/// - замена буквы на позиции ≥1 — совпадает первый символ: бакет
///   (первый символ, длина);
/// - замена первой буквы — совпадают второй и третий символы: бакет
///   (второй, третий символ, длина) для слов длины ≥ 3; слова длины 2 —
///   в отдельном малом бакете по второму символу;
/// - пропуск буквы на позиции ≥1 — совпадает первый символ, длина +1;
/// - пропуск первой буквы — второй и третий символы кандидата равны первым
///   двум символам токена (длина +1);
/// - лишняя буква в токене ищется вовсе без индекса — прямыми lookup'ами
///   `len` вариантов с удалённой буквой.
#[derive(Debug, Default)]
struct LevenshteinIndex {
    words: Vec<(String, f32)>,
    by_first: HashMap<(char, usize), Vec<u32>>,
    by_pair: HashMap<(char, char, usize), Vec<u32>>,
    by_second_short: HashMap<(char, usize), Vec<u32>>,
}

impl LevenshteinIndex {
    fn build(words: &HashMap<String, f32>) -> Self {
        // Нормализуем ключи (регистр, ё→е) и снимаем дубликаты в пользу
        // большего веса. Слова длиннее «токен + 1 символ» не нужны: кандидат
        // максимум на символ длиннее токена, а токен ограничен сверху.
        let mut normalized: HashMap<String, f32> = HashMap::new();
        for (word, weight) in words {
            if *weight < AUTOCORRECT_MIN_WEIGHT {
                continue;
            }
            let key = normalize_token(word);
            if key.chars().count() > AUTOCORRECT_MAX_TOKEN_CHARS + 1 {
                continue;
            }
            let entry = normalized.entry(key).or_insert(0.0);
            if *weight > *entry {
                *entry = *weight;
            }
        }

        // Сортировка — детерминизм (порядок HashMap нестабилен).
        let mut words: Vec<(String, f32)> = normalized.into_iter().collect();
        words.sort_by(|left, right| left.0.cmp(&right.0));

        let mut index = Self {
            words,
            by_first: HashMap::new(),
            by_pair: HashMap::new(),
            by_second_short: HashMap::new(),
        };
        for (position, (word, _)) in index.words.iter().enumerate() {
            let chars: Vec<char> = word.chars().collect();
            if chars.is_empty() {
                continue;
            }
            index
                .by_first
                .entry((chars[0], chars.len()))
                .or_default()
                .push(position as u32);
            if chars.len() >= 3 {
                index
                    .by_pair
                    .entry((chars[1], chars[2], chars.len()))
                    .or_default()
                    .push(position as u32);
            } else if chars.len() == 2 {
                index
                    .by_second_short
                    .entry((chars[1], 2))
                    .or_default()
                    .push(position as u32);
            }
        }
        index
    }
}

/// Проверка «расстояние Левенштейна ровно 1» с классификацией правки.
/// `None` — слова равны или расстояние больше 1; `Some(None)` — вставка
/// либо пропуск одной буквы; `Some(Some((из левого, в правый)))` — замена
/// одного символа.
fn levenshtein1_edit(left: &[char], right: &[char]) -> Option<Option<(char, char)>> {
    match left.len().cmp(&right.len()) {
        std::cmp::Ordering::Equal => {
            let mut edit = None;
            let mut differences = 0usize;
            for (a, b) in left.iter().zip(right.iter()) {
                if a != b {
                    differences += 1;
                    if differences > 1 {
                        return None;
                    }
                    edit = Some((*a, *b));
                }
            }
            if differences == 0 {
                None
            } else {
                Some(edit)
            }
        }
        std::cmp::Ordering::Less => {
            if right.len() - left.len() != 1 || !one_deletion_matches(left, right) {
                None
            } else {
                Some(None)
            }
        }
        std::cmp::Ordering::Greater => {
            if left.len() - right.len() != 1 || !one_deletion_matches(right, left) {
                None
            } else {
                Some(None)
            }
        }
    }
}

/// Добавить в `positions` все слова бакета `key` (срезы индекса).
fn collect_bucket<K>(buckets: &HashMap<K, Vec<u32>>, key: K, positions: &mut Vec<u32>)
where
    K: std::hash::Hash + Eq,
{
    if let Some(bucket) = buckets.get(&key) {
        positions.extend_from_slice(bucket);
    }
}

/// `long` — это `short` с одной вставленной буквой (правка удалением).
fn one_deletion_matches(short: &[char], long: &[char]) -> bool {
    let mut position = 0usize;
    let mut skipped = false;
    for &ch in long {
        if position < short.len() && short[position] == ch {
            position += 1;
        } else if skipped {
            return false;
        } else {
            skipped = true;
        }
    }
    position == short.len()
}

impl LexiconStore {
    /// Кандидаты на расстоянии Левенштейна ≤1 от токена среди слов словаря
    /// `layout` с весом ≥ [`AUTOCORRECT_MIN_WEIGHT`] (T2.5). Полного скана
    /// нет: лишняя буква ищется прямыми lookup'ами вариантов с удалённой
    /// буквой, замена/пропуск — по бакетам индекса с точной проверкой
    /// расстояния для каждого кандидата бакета.
    pub(crate) fn levenshtein1_neighbors(
        &self,
        layout: Layout,
        token: &str,
    ) -> Vec<NeighborCandidate> {
        let normalized = normalize_token(token);
        let chars: Vec<char> = normalized.chars().collect();
        let len = chars.len();
        if !(2..=AUTOCORRECT_MAX_TOKEN_CHARS).contains(&len) {
            return Vec::new();
        }

        let indices = self.levenshtein_indices.get_or_init(|| {
            (
                LevenshteinIndex::build(&self.en_words),
                LevenshteinIndex::build(&self.ru_words),
            )
        });
        let (map, index) = match layout {
            Layout::EnUs => (&self.en_words, &indices.0),
            Layout::Ru => (&self.ru_words, &indices.1),
            Layout::Other(_) => return Vec::new(),
        };

        let mut candidates: Vec<NeighborCandidate> = Vec::new();

        // 1) Лишняя буква в токене: len вариантов с удалённой буквой,
        //    каждый — прямой lookup словаря.
        for skip in 0..len {
            let variant: String = chars
                .iter()
                .enumerate()
                .filter(|(position, _)| *position != skip)
                .map(|(_, ch)| ch)
                .collect();
            if let Some(weight) = lookup_word_weight(map, &variant) {
                if weight >= AUTOCORRECT_MIN_WEIGHT {
                    candidates.push(NeighborCandidate {
                        word: variant,
                        weight,
                        substitution: None,
                    });
                }
            }
        }

        // 2) Замена/пропуск буквы: индексные бакеты + точная проверка.
        let mut positions: Vec<u32> = Vec::new();
        let first = chars[0];
        collect_bucket(&index.by_first, (first, len), &mut positions); // замена/пропуск на позиции ≥1
        collect_bucket(&index.by_first, (first, len + 1), &mut positions); // пропуск на позиции ≥1
        if len >= 3 {
            let (second, third) = (chars[1], chars[2]);
            // Замена первой буквы: совпадают второй и третий символы.
            collect_bucket(&index.by_pair, (second, third, len), &mut positions);
            // Пропуск первой буквы: второй/третий символы кандидата —
            // первые два символа токена.
            collect_bucket(&index.by_pair, (first, second, len + 1), &mut positions);
        } else {
            let second = chars[1];
            collect_bucket(&index.by_second_short, (second, 2), &mut positions); // замена первой буквы
            collect_bucket(&index.by_pair, (first, second, 3), &mut positions); // пропуск первой буквы
        }
        positions.sort_unstable();
        positions.dedup();

        // Буфер переиспользуется между кандидатами: на поиск — одна аллокация
        // вместо тысячи (в debug-сборке это основная цена проверки).
        let mut word_chars: Vec<char> = Vec::with_capacity(len + 1);
        let token_bytes = normalized.as_bytes();
        for position in positions {
            let (word, weight) = &index.words[position as usize];
            // Быстрый побайтовый отсев перед посимвольной проверкой: одна
            // символьная правка меняет не более двух байтов UTF-8 (кириллица
            // и латиница — 1–2 байта на символ).
            let word_bytes = word.as_bytes();
            match word_bytes.len().cmp(&token_bytes.len()) {
                std::cmp::Ordering::Equal => {
                    // Замена одного символа: расхожих байтов ≤ 2.
                    let mut differences = 0usize;
                    let mut rejected = false;
                    for (a, b) in word_bytes.iter().zip(token_bytes) {
                        if a != b {
                            differences += 1;
                            if differences > 2 {
                                rejected = true;
                                break;
                            }
                        }
                    }
                    if rejected {
                        continue;
                    }
                }
                std::cmp::Ordering::Greater | std::cmp::Ordering::Less => {
                    // Вставка/удаление одного символа: байтовый зазор ≤ 2,
                    // строки совпадают до и после зазора. Побайтовое
                    // совпадение хвостов валидного UTF-8 даёт ту же разбивку
                    // на символы; нечестный зазор отсечётся полной проверкой.
                    let gap = word_bytes.len().abs_diff(token_bytes.len());
                    if gap > 2 {
                        continue;
                    }
                    let (long, short) = if word_bytes.len() > token_bytes.len() {
                        (word_bytes, token_bytes)
                    } else {
                        (token_bytes, word_bytes)
                    };
                    let split = long
                        .iter()
                        .zip(short)
                        .position(|(a, b)| a != b)
                        .unwrap_or(short.len());
                    if long[split + gap..] != short[split..] {
                        continue;
                    }
                }
            }
            word_chars.clear();
            word_chars.extend(word.chars());
            if let Some(substitution) = levenshtein1_edit(&chars, &word_chars) {
                candidates.push(NeighborCandidate {
                    word: word.clone(),
                    weight: *weight,
                    substitution,
                });
            }
        }

        candidates
    }
}

/// Keep at most `max_words` entries with the highest weights; `None` or a
/// limit above the map size leaves the map untouched.
fn cap_words(words: HashMap<String, f32>, max_words: Option<usize>) -> HashMap<String, f32> {
    let Some(max_words) = max_words else {
        return words;
    };
    if words.len() <= max_words {
        return words;
    }

    let mut entries: Vec<(String, f32)> = words.into_iter().collect();
    entries.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    entries.truncate(max_words);
    entries.into_iter().collect()
}

/// Lexicon error types
#[derive(Debug, Clone)]
pub enum LexiconError {
    NotFound(String),
    IoError(String),
    ParseError(String),
}

impl std::fmt::Display for LexiconError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LexiconError::NotFound(msg) => write!(f, "Lexicon not found: {}", msg),
            LexiconError::IoError(msg) => write!(f, "Lexicon IO error: {}", msg),
            LexiconError::ParseError(msg) => write!(f, "Lexicon parse error: {}", msg),
        }
    }
}

impl std::error::Error for LexiconError {}

/// Dictionary discovery settings supplied by the `[dictionaries]` config
/// section and applied globally via [`configure`].
///
/// The lazily initialized global store reads them once at creation, so
/// binaries must call [`configure`] before the first lexicon lookup.
#[derive(Debug, Clone)]
pub struct LexiconSettings {
    /// `dictionaries.enable_external_dicts`: when `false` only the built-in
    /// fallback words are used and no dictionary directory is searched.
    pub external_enabled: bool,
    /// `dictionaries.max_dict_words`: cap on words kept from each dictionary
    /// file (highest weights win); `None` means unlimited.
    pub max_dict_words: Option<usize>,
    /// `dictionaries.dict_path` resolved to a directory; searched before the
    /// built-in candidate chain.
    pub configured_path: Option<PathBuf>,
}

impl Default for LexiconSettings {
    fn default() -> Self {
        // Defaults must preserve the historical behavior for binaries that
        // never call `configure`: external dictionaries enabled, no limit,
        // no config-provided override.
        Self {
            external_enabled: true,
            max_dict_words: None,
            configured_path: None,
        }
    }
}

static SETTINGS: Lazy<RwLock<LexiconSettings>> =
    Lazy::new(|| RwLock::new(LexiconSettings::default()));

/// Apply dictionary settings from the application config.
///
/// Must run before the first lexicon lookup: the global store initializes on
/// first use and keeps the settings it saw at that moment.
pub fn configure(settings: LexiconSettings) {
    *SETTINGS
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
}

pub(crate) fn current_settings() -> LexiconSettings {
    SETTINGS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn push_candidate(candidates: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    if seen.insert(path.clone()) {
        candidates.push(path);
    }
}

fn collect_ancestor_candidates(
    candidates: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
    start: &Path,
    suffix: &Path,
) {
    for ancestor in start.ancestors() {
        push_candidate(candidates, seen, ancestor.join(suffix));
    }
}

pub(crate) fn dictionary_candidate_paths(settings: &LexiconSettings) -> Vec<PathBuf> {
    if !settings.external_enabled {
        return Vec::new();
    }

    let mut candidates = Vec::new();
    let mut seen = HashSet::new();

    // dictionaries.dict_path has priority over the built-in search chain.
    if let Some(path) = &settings.configured_path {
        push_candidate(&mut candidates, &mut seen, path.clone());
    }

    if let Some(path) = std::env::var_os("MYSWITCHER_DICT_DIR") {
        push_candidate(&mut candidates, &mut seen, PathBuf::from(path));
    }

    if let Ok(current_dir) = std::env::current_dir() {
        collect_ancestor_candidates(
            &mut candidates,
            &mut seen,
            &current_dir,
            Path::new("dictionaries"),
        );
    }

    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(exe_dir) = current_exe.parent() {
            collect_ancestor_candidates(
                &mut candidates,
                &mut seen,
                exe_dir,
                Path::new("dictionaries"),
            );
            collect_ancestor_candidates(
                &mut candidates,
                &mut seen,
                exe_dir,
                Path::new("share/myswitcher/dictionaries"),
            );
        }
    }

    // Dev-only: в release-сборку CARGO_MANIFEST_DIR компилирует абсолютный
    // путь машины сборки — не ищем по нему, остаются exe-dir и системные пути.
    #[cfg(debug_assertions)]
    {
        let manifest_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        push_candidate(
            &mut candidates,
            &mut seen,
            manifest_root.join("../../dictionaries"),
        );
        collect_ancestor_candidates(
            &mut candidates,
            &mut seen,
            &manifest_root,
            Path::new("dictionaries"),
        );
    }

    push_candidate(
        &mut candidates,
        &mut seen,
        PathBuf::from("/usr/share/myswitcher/dictionaries"),
    );

    candidates
}

// Global lexicon store - lazy initialized
// Tries the config-provided path first, then workspace/dev paths, then
// packaged system paths. Falls back to the built-in words when external
// dictionaries are disabled or not found.
pub(crate) static LEXICON: Lazy<LexiconStore> = Lazy::new(|| {
    let settings = current_settings();
    let store = dictionary_candidate_paths(&settings)
        .into_iter()
        .find_map(|path| LexiconStore::load_from_path_limited(&path, settings.max_dict_words).ok())
        .unwrap_or_else(LexiconStore::new);
    // T5.1: парный словарь читается тем же одноразовым Lazy-путём — после
    // первой инициализации лексикона готовы все словари (en/ru_dict.json и
    // pairs_ru_en.bin), и замер времени старта в тесте покрывает их вместе.
    // Замыкание PAIR_DICTIONARY трогает только SETTINGS, рекурсии в LEXICON
    // нет.
    crate::pair_dictionary::preload();
    store
});

/// Get word weight using global lexicon
pub fn word_weight(layout: Layout, token: &str) -> f32 {
    LEXICON.word_weight(layout, token)
}

/// Кандидаты автокоррекции на расстоянии Левенштейна ≤1 (T2.5) по
/// глобальному хранилищу словарей.
pub(crate) fn levenshtein1_neighbors(layout: Layout, token: &str) -> Vec<NeighborCandidate> {
    LEXICON.levenshtein1_neighbors(layout, token)
}

/// Get n-gram weight using global lexicon
pub fn ngram_weight(layout: Layout, token: &str) -> f32 {
    LEXICON.ngram_weight(layout, token)
}

/// Check if external dictionaries are loaded
pub fn are_dictionaries_loaded() -> bool {
    LEXICON.is_loaded()
}

/// T3 (e): прогрев словарей на старте демона (аудит C18). Инициализирует
/// глобальное хранилище — загрузку en/ru_dict.json из цепочки кандидатов и
/// preload парного словаря — и строит индекс автокоррекции одним
/// levenshtein-поиском (единый get_or_init строит оба индекса: en и ru).
/// Первое нажатие после старта не платит ни холодную загрузку словарей
/// (~90 мс на этой машине), ни построение индекса. Идемпотентно: Lazy и
/// OnceCell выполняют работу один раз.
pub fn warmup() {
    // Касание LEXICON запускает ленивую инициализацию хранилища; диагностика
    // («внешние словари не найдены») — на вызывающей стороне через
    // are_dictionaries_loaded().
    let _ = are_dictionaries_loaded();
    // Один levenshtein-поиск по допустимой длине токена строит оба индекса.
    levenshtein1_neighbors(Layout::EnUs, "warmup");
}

#[cfg(test)]
mod tests {
    use super::{dictionary_candidate_paths, LexiconError, LexiconSettings, LexiconStore};
    use crate::models::Layout;
    use std::{
        fs,
        path::{Path, PathBuf},
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("myswitcher-{name}-{unique}"))
    }

    #[test]
    fn settings_with_external_disabled_skip_all_candidates() {
        let settings = LexiconSettings {
            external_enabled: false,
            ..LexiconSettings::default()
        };
        assert!(dictionary_candidate_paths(&settings).is_empty());
    }

    #[test]
    fn configured_dict_path_is_searched_before_builtin_chain() {
        let settings = LexiconSettings {
            configured_path: Some(PathBuf::from("/opt/my-dicts")),
            ..LexiconSettings::default()
        };
        let candidates = dictionary_candidate_paths(&settings);
        assert_eq!(
            candidates.first().map(PathBuf::as_path),
            Some(Path::new("/opt/my-dicts"))
        );
        // The built-in chain stays in place as a fallback.
        assert!(candidates.len() > 1);
    }

    #[test]
    fn manifest_dir_candidates_present_only_in_debug_builds() {
        let candidates = dictionary_candidate_paths(&LexiconSettings::default());
        let manifest_candidate =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../dictionaries");
        if cfg!(debug_assertions) {
            assert!(
                candidates.contains(&manifest_candidate),
                "debug build must search the workspace dictionaries: {candidates:?}"
            );
        } else {
            assert!(
                !candidates.contains(&manifest_candidate),
                "release build must not embed the build-machine path: {candidates:?}"
            );
        }
    }

    #[test]
    fn max_dict_words_keeps_highest_weights() {
        let dir = temp_dir("capped-dicts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("en_dict.json"),
            r#"{"words":{"aaa":1.0,"bbb":9.0,"ccc":5.0,"ddd":0.5},"ngrams":{}}"#,
        )
        .unwrap();

        let store = LexiconStore::load_from_path_limited(&dir, Some(2)).unwrap();
        let (en_words, _) = store.word_count();
        assert_eq!(en_words, 2);
        assert!(store.word_weight(Layout::EnUs, "bbb") > 0.0);
        assert!(store.word_weight(Layout::EnUs, "ccc") > 0.0);
        assert_eq!(store.word_weight(Layout::EnUs, "aaa"), 0.0);
        assert_eq!(store.word_weight(Layout::EnUs, "ddd"), 0.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unlimited_load_keeps_all_words() {
        let dir = temp_dir("unlimited-dicts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("ru_dict.json"),
            r#"{"words":{"привет":3.0,"мир":2.0},"ngrams":{}}"#,
        )
        .unwrap();

        let store = LexiconStore::load_from_path(&dir).unwrap();
        let (_, ru_words) = store.word_count();
        assert_eq!(ru_words, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_path_requires_real_dictionary_files() {
        let dir = temp_dir("missing-dicts");
        fs::create_dir_all(&dir).unwrap();

        let result = LexiconStore::load_from_path(&dir);
        assert!(matches!(result, Err(LexiconError::NotFound(_))));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_from_path_marks_store_loaded_when_json_exists() {
        let dir = temp_dir("partial-dicts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("en_dict.json"),
            r#"{"words":{"hello":9.9},"ngrams":{"bigrams":{"he":1.0},"trigrams":{"hel":1.5}}}"#,
        )
        .unwrap();

        let store = LexiconStore::load_from_path(&dir).unwrap();
        assert!(store.is_loaded());
        assert!(store.word_weight(crate::models::Layout::EnUs, "hello") > 0.0);

        let _ = fs::remove_dir_all(&dir);
    }

    // T5.1: суммарное время холодной загрузки словарей (en/ru_dict.json +
    // pairs_ru_en.bin) — приёмка «≤1 с», жёсткая отсечка 2 с — запас на
    // медленные CI-раннеры. Замеряется именно холодная загрузка с диска теми
    // же загрузчиками, что выполняет Lazy-инициализация LEXICON: глобальные
    // static-хранилища к моменту теста могут быть уже инициализированы
    // параллельными тестами, и их «время загрузки» было бы нулевым.
    #[test]
    fn dictionary_load_time_within_budget() {
        use std::time::{Duration, Instant};

        let settings = LexiconSettings::default();
        let directory = dictionary_candidate_paths(&settings)
            .into_iter()
            .find(|path| path.join("en_dict.json").is_file() || path.join("ru_dict.json").is_file())
            .expect("bundled dictionaries directory must be discoverable");

        let start = Instant::now();
        let store = LexiconStore::load_from_path(&directory).expect("lexicon must load");
        let pair = crate::pair_dictionary::PairDictionary::load_from_path(
            &directory.join(crate::pair_dictionary::FILE_NAME),
        )
        .ok();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "dictionary load took {elapsed:?}, cutoff is 2s (target 1s)"
        );
        let (en_words, ru_words) = store.word_count();
        let pairs = pair.map(|dictionary| dictionary.len()).unwrap_or(0);
        println!(
            "dictionary cold load: {elapsed:?} (en={en_words} words, ru={ru_words} words, {pairs} pairs)"
        );
    }

    #[test]
    fn ngram_weight_handles_unicode_cyrillic_tokens() {
        let mut store = LexiconStore::new();
        store.ru_bigrams.insert("пр".to_string(), 1.2);
        store.ru_bigrams.insert("ри".to_string(), 1.0);
        store.ru_trigrams.insert("при".to_string(), 2.0);

        assert!(store.ngram_weight(Layout::Ru, "привет") > 0.0);
        assert!(store.ngram_weight(Layout::Ru, "привет мир") > 0.0);
    }

    #[test]
    fn word_weight_scores_multiword_phrases_from_known_words() {
        let mut store = LexiconStore::new();
        store.ru_words.insert("привет".to_string(), 3.5);
        store.ru_words.insert("мир".to_string(), 2.4);

        assert!(store.word_weight(Layout::Ru, "привет мир") > 0.0);
    }

    // Пунктуация не ломает слова: одиночный сегмент проверяется по словарю.

    #[test]
    fn word_weight_scores_punctuated_single_word_by_segment() {
        let store = LexiconStore::new();
        let bare = store.word_weight(Layout::Ru, "слово");
        assert!(bare > 0.0);
        // «слово,» весит как «слово»: запятая не обнуляет вес и не
        // «исправляется» вместе со словом.
        assert_eq!(store.word_weight(Layout::Ru, "слово,"), bare);
        assert_eq!(store.word_weight(Layout::Ru, "(слово)"), bare);
        // Несловарный сегмент по-прежнему 0.0.
        assert_eq!(store.word_weight(Layout::Ru, "хххххххх,"), 0.0);
        // Токен без буквенных сегментов — 0.0.
        assert_eq!(store.word_weight(Layout::Ru, "123"), 0.0);
    }

    #[test]
    fn lookup_word_weight_resolves_yo_dictionary_keys_from_normalized_input() {
        // Вход lookup_word_weight всегда после normalize_token (ё→е), поэтому
        // ключи словаря с «ё» находятся веткой е→ё; вариант ё→е на входе
        // удалён как недостижимый.
        let mut store = LexiconStore::new();
        store.ru_words.insert("ёлка".to_string(), 7.0);
        assert_eq!(store.word_weight(Layout::Ru, "елка"), 7.0);
        assert_eq!(store.word_weight(Layout::Ru, "ёлка"), 7.0);

        let mut plain = LexiconStore::new();
        plain.ru_words.insert("елка".to_string(), 6.5);
        assert_eq!(plain.word_weight(Layout::Ru, "ёлка"), 6.5);
    }

    // T2.5: поиск кандидатов на расстоянии Левенштейна ≤1.

    fn neighbor<'a>(
        neighbors: &'a [super::NeighborCandidate],
        word: &str,
    ) -> &'a super::NeighborCandidate {
        neighbors
            .iter()
            .find(|candidate| candidate.word == word)
            .unwrap_or_else(|| panic!("expected neighbor {word}, got {neighbors:?}"))
    }

    #[test]
    fn levenshtein_neighbors_cover_substitution_extra_and_missing_char() {
        let mut store = LexiconStore::new();
        store.en_words.insert("hello".to_string(), 9.0);
        store.en_words.insert("help".to_string(), 7.5);
        store.ru_words.insert("для".to_string(), 7.4);
        store.ru_words.insert("мир".to_string(), 6.5);

        // Замена одного символа.
        let neighbors = store.levenshtein1_neighbors(Layout::EnUs, "hellp");
        assert_eq!(neighbor(&neighbors, "hello").substitution, Some(('p', 'o')));

        // Лишняя буква (внутри и в начале токена) — замены нет.
        let neighbors = store.levenshtein1_neighbors(Layout::EnUs, "helllo");
        assert_eq!(neighbor(&neighbors, "hello").substitution, None);
        let neighbors = store.levenshtein1_neighbors(Layout::EnUs, "hhello");
        assert_eq!(neighbor(&neighbors, "hello").substitution, None);

        // Пропущенная буква (ждля → для).
        let neighbors = store.levenshtein1_neighbors(Layout::Ru, "ждля");
        assert_eq!(neighbor(&neighbors, "для").substitution, None);

        // Известное слово само себе соседом не возвращается.
        assert!(store.levenshtein1_neighbors(Layout::Ru, "мир").is_empty());
    }

    #[test]
    fn levenshtein_neighbors_skip_words_below_min_weight() {
        let mut store = LexiconStore::new();
        // Оба слова на расстоянии 1 от токена «редкиу» (замена последней
        // буквы), но у «редкий» вес ниже порога.
        store.ru_words.insert("редкий".to_string(), 2.0);
        store.ru_words.insert("редкие".to_string(), 7.0);

        let neighbors = store.levenshtein1_neighbors(Layout::Ru, "редкиу");
        assert!(!neighbors.iter().any(|candidate| candidate.word == "редкий"));
        assert!(neighbors.iter().any(|candidate| candidate.word == "редкие"));
    }

    #[test]
    fn levenshtein_neighbors_normalize_case_and_yo() {
        let mut store = LexiconStore::new();
        store.en_words.insert("HELLO".to_string(), 8.0);
        store.ru_words.insert("ёлка".to_string(), 7.0);

        // Ключ "HELLO" нормализуется в индекс как "hello".
        let neighbors = store.levenshtein1_neighbors(Layout::EnUs, "hellp");
        assert!(neighbors.iter().any(|candidate| candidate.word == "hello"));

        // "ёлка" индексируется как "елка" (ё→е), "елки" — сосед.
        let neighbors = store.levenshtein1_neighbors(Layout::Ru, "елки");
        assert!(neighbors.iter().any(|candidate| candidate.word == "елка"));
    }

    #[test]
    fn levenshtein_neighbors_respect_length_bounds() {
        let mut store = LexiconStore::new();
        // 12 символов — граница; сосед длиной 13 должен находиться.
        store.en_words.insert("abcdefghijkl".to_string(), 8.0);
        store.en_words.insert("abcdefghijklx".to_string(), 8.0);

        let neighbors = store.levenshtein1_neighbors(Layout::EnUs, "abcdefghijkl");
        assert!(neighbors
            .iter()
            .any(|candidate| candidate.word == "abcdefghijklx"));

        // Токен длиннее границы — поиск не выполняется вовсе.
        assert!(store
            .levenshtein1_neighbors(Layout::EnUs, "abcdefghijklm")
            .is_empty());
        assert!(store.levenshtein1_neighbors(Layout::EnUs, "a").is_empty());
    }

    #[test]
    fn levenshtein_neighbors_avoid_full_dictionary_scan() {
        // T2.5: поиск не должен сканировать весь словарь на каждый кандидат.
        // Строим словарь на 50k слов (все с весом ≥ порога — хуже реального
        // случая, где квалифицированных слов ~35k) и меряем единичный поиск:
        // отсечка — 10 мс на поиск.
        use std::collections::HashMap;
        use std::time::{Duration, Instant};

        let dir = temp_dir("levenshtein-perf");
        fs::create_dir_all(&dir).unwrap();

        const SYLLABLES: &[&str] = &[
            "ba", "ce", "di", "fo", "gu", "ha", "ki", "lo", "me", "na", "po", "re", "si", "ta",
            "vu", "ze", "ry", "wu", "xo", "ch", "ja", "ve", "mo", "lu", "pr", "st",
        ];

        let mut rng: u64 = 0x5EED_5EED;
        // splitmix64: перемешивает все биты, младшие биты пригодны для mod
        // (у простого LCG младшие биты циклятся с коротким периодом).
        let next_random = |rng: &mut u64| {
            *rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = *rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let mut words: HashMap<String, f32> = HashMap::new();
        while words.len() < 50_000 {
            let syllable_count = 2 + (next_random(&mut rng) as usize) % 4;
            let mut word = String::new();
            for _ in 0..syllable_count {
                word.push_str(SYLLABLES[(next_random(&mut rng) as usize) % SYLLABLES.len()]);
            }
            word.truncate(10);
            words
                .entry(word)
                .or_insert_with(|| 6.5 + (next_random(&mut rng) % 200) as f32 / 100.0);
        }

        let payload: String = words
            .iter()
            .map(|(word, weight)| format!("\"{}\":{:.2}", word, weight))
            .collect::<Vec<_>>()
            .join(",");
        fs::write(
            dir.join("en_dict.json"),
            format!("{{\"words\":{{{}}},\"ngrams\":{{}}}}", payload),
        )
        .unwrap();

        let store = LexiconStore::load_from_path(&dir).unwrap();
        // Прогрев: строит индекс, в замер не входит.
        store.levenshtein1_neighbors(Layout::EnUs, "warmup");

        let sample: Vec<String> = words.keys().take(200).cloned().collect();
        let mut worst = Duration::ZERO;
        for word in &sample {
            // Подмена последней буквы: сосед на расстоянии 1 гарантирован.
            let mut token = word.clone();
            let last = token.len() - 1;
            token.replace_range(last.., "q");

            let start = Instant::now();
            let neighbors = store.levenshtein1_neighbors(Layout::EnUs, &token);
            worst = worst.max(start.elapsed());

            assert!(
                neighbors.iter().any(|candidate| &candidate.word == word),
                "expected neighbor {word} for token {token}"
            );
        }

        assert!(
            worst < Duration::from_millis(10),
            "levenshtein search took {worst:?}, cutoff is 10ms"
        );
        println!(
            "levenshtein search worst: {worst:?} over {} tokens (50k-word dict)",
            sample.len()
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
