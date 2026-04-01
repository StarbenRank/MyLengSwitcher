use crate::models::Layout;
use once_cell::sync::Lazy;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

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

    /// Load dictionaries from JSON files
    pub fn load_from_path<P: AsRef<Path>>(path: P) -> Result<Self, LexiconError> {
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
            store.en_words = dict.words;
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
            store.ru_words = dict.words;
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
        };

        let normalized = normalize_token(token);
        if let Some(weight) = lookup_word_weight(map, &normalized) {
            return weight;
        }

        let words = normalized_words(token);
        if words.len() <= 1 {
            return 0.0;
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

fn lookup_word_weight(map: &HashMap<String, f32>, normalized: &str) -> Option<f32> {
    if let Some(&weight) = map.get(normalized) {
        return Some(weight);
    }

    let yo_replaced = normalized.replace('ё', "е");
    if yo_replaced != normalized {
        if let Some(&weight) = map.get(&yo_replaced) {
            return Some(weight);
        }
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

fn dictionary_candidate_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();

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

    push_candidate(
        &mut candidates,
        &mut seen,
        PathBuf::from("/usr/share/myswitcher/dictionaries"),
    );

    candidates
}

// Global lexicon store - lazy initialized
// Tries workspace/dev paths first, then packaged system paths.
pub(crate) static LEXICON: Lazy<LexiconStore> = Lazy::new(|| {
    for path in dictionary_candidate_paths() {
        if let Ok(store) = LexiconStore::load_from_path(path) {
            return store;
        }
    }

    LexiconStore::new()
});

/// Get word weight using global lexicon
pub fn word_weight(layout: Layout, token: &str) -> f32 {
    LEXICON.word_weight(layout, token)
}

/// Get n-gram weight using global lexicon
pub fn ngram_weight(layout: Layout, token: &str) -> f32 {
    LEXICON.ngram_weight(layout, token)
}

/// Check if external dictionaries are loaded
pub fn are_dictionaries_loaded() -> bool {
    LEXICON.is_loaded()
}

/// Get dictionary statistics
pub fn get_dictionary_stats() -> (usize, usize) {
    LEXICON.word_count()
}

#[cfg(test)]
mod tests {
    use super::{LexiconError, LexiconStore};
    use crate::models::Layout;
    use std::{
        fs,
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
}
