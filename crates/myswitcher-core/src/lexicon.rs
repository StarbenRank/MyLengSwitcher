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

#[derive(Debug, Default, Deserialize)]
struct JsonNgrams {
    #[serde(default)]
    bigrams: HashMap<String, f32>,
    #[serde(default)]
    trigrams: HashMap<String, f32>,
}

/// Only the (small) ngrams section of `ru_dict.json`. When the compact
/// `ru_dict.bin` supplies the word table, serde skips the huge `words`
/// object without allocating per-word strings, and we keep ngram scoring
/// identical to the JSON load path.
#[derive(Debug, Deserialize)]
struct JsonNgramsDocument {
    #[serde(default)]
    ngrams: JsonNgrams,
}

/// Compact word table backed by the `ru_dict.bin` v1 record bytes.
///
/// Records are stored back to back in `data` (u16 LE key_len, key UTF-8 bytes,
/// f32 LE weight); `offsets` holds each record start plus a final sentinel.
/// Keys are validated strictly ascending, so lookup is a binary search over
/// byte slices without any per-word `String` allocation.
#[derive(Debug, Clone)]
pub(crate) struct CompactWords {
    data: Vec<u8>,
    offsets: Vec<u32>,
}

impl CompactWords {
    fn record(&self, index: usize) -> &[u8] {
        let start = self.offsets[index] as usize;
        let end = self.offsets[index + 1] as usize;
        &self.data[start..end]
    }

    fn key_bytes(&self, index: usize) -> &[u8] {
        let record = self.record(index);
        let key_len = u16::from_le_bytes([record[0], record[1]]) as usize;
        &record[2..2 + key_len]
    }

    fn key_str(&self, index: usize) -> &str {
        std::str::from_utf8(self.key_bytes(index)).expect("validated UTF-8 key")
    }

    fn weight_at(&self, index: usize) -> f32 {
        let record = self.record(index);
        let key_len = u16::from_le_bytes([record[0], record[1]]) as usize;
        let weight = &record[2 + key_len..];
        f32::from_le_bytes([weight[0], weight[1], weight[2], weight[3]])
    }

    fn find_index(&self, key: &str) -> Option<usize> {
        let needle = key.as_bytes();
        let count = self.len();
        let mut low = 0usize;
        let mut high = count;
        while low < high {
            let mid = low + (high - low) / 2;
            match self.key_bytes(mid).cmp(needle) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    fn get(&self, key: &str) -> Option<f32> {
        self.find_index(key).map(|index| self.weight_at(index))
    }

    /// Lower-bound binary search over sorted key byte slices: true when some
    /// key starts with `prefix`. No per-word allocation; O(log n) probes.
    fn has_prefix(&self, prefix: &str) -> bool {
        let needle = prefix.as_bytes();
        if needle.is_empty() {
            return false;
        }
        let count = self.len();
        let mut low = 0usize;
        let mut high = count;
        while low < high {
            let mid = low + (high - low) / 2;
            let key = self.key_bytes(mid);
            if key < needle {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low < count && self.key_bytes(low).starts_with(needle)
    }

    fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    #[cfg(test)]
    fn to_map(&self) -> HashMap<String, f32> {
        let mut map = HashMap::with_capacity(self.len());
        for index in 0..self.len() {
            let key = std::str::from_utf8(self.key_bytes(index))
                .expect("validated UTF-8 key")
                .to_string();
            map.insert(key, self.weight_at(index));
        }
        map
    }
}

/// Parse and validate the compact `ru_dict.bin` v1 format.
fn parse_compact_words(bytes: &[u8]) -> Result<CompactWords, LexiconError> {
    const HEADER_LEN: usize = 12;
    if bytes.len() < HEADER_LEN {
        return Err(LexiconError::ParseError(format!(
            "ru_dict.bin truncated: {} bytes, header needs {HEADER_LEN}",
            bytes.len()
        )));
    }
    if &bytes[0..4] != b"MWRU" {
        return Err(LexiconError::ParseError(
            "ru_dict.bin: bad magic (expected MWRU)".to_string(),
        ));
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 1 {
        return Err(LexiconError::ParseError(format!(
            "ru_dict.bin: unsupported version {version} (expected 1)"
        )));
    }
    let count = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if count == 0 {
        return Err(LexiconError::ParseError(
            "ru_dict.bin: empty dictionary (count 0)".to_string(),
        ));
    }
    let records = &bytes[HEADER_LEN..];
    if records.len() > u32::MAX as usize {
        return Err(LexiconError::ParseError(
            "ru_dict.bin: record section exceeds u32 offsets".to_string(),
        ));
    }

    let mut offsets = Vec::with_capacity(count + 1);
    let mut cursor = 0usize;
    let mut previous: Option<&[u8]> = None;
    for index in 0..count {
        if cursor + 2 > records.len() {
            return Err(LexiconError::ParseError(format!(
                "ru_dict.bin: truncated at record {index} key length"
            )));
        }
        let key_len = u16::from_le_bytes([records[cursor], records[cursor + 1]]) as usize;
        if key_len == 0 {
            return Err(LexiconError::ParseError(format!(
                "ru_dict.bin: record {index} has empty key"
            )));
        }
        let key_start = cursor + 2;
        let key_end = key_start
            .checked_add(key_len)
            .filter(|end| *end <= records.len())
            .ok_or_else(|| {
                LexiconError::ParseError(format!(
                    "ru_dict.bin: truncated at record {index} key"
                ))
            })?;
        let weight_end = key_end
            .checked_add(4)
            .filter(|end| *end <= records.len())
            .ok_or_else(|| {
                LexiconError::ParseError(format!(
                    "ru_dict.bin: truncated at record {index} weight"
                ))
            })?;
        let key = &records[key_start..key_end];
        std::str::from_utf8(key).map_err(|error| {
            LexiconError::ParseError(format!(
                "ru_dict.bin: record {index} key is not valid UTF-8: {error}"
            ))
        })?;
        if let Some(prev) = previous {
            match prev.cmp(key) {
                std::cmp::Ordering::Less => {}
                std::cmp::Ordering::Equal => {
                    return Err(LexiconError::ParseError(format!(
                        "ru_dict.bin: duplicate key at record {index}"
                    )));
                }
                std::cmp::Ordering::Greater => {
                    return Err(LexiconError::ParseError(format!(
                        "ru_dict.bin: keys not strictly ascending at record {index}"
                    )));
                }
            }
        }
        let weight = f32::from_le_bytes([
            records[key_end],
            records[key_end + 1],
            records[key_end + 2],
            records[key_end + 3],
        ]);
        if !weight.is_finite() || weight < 0.0 {
            return Err(LexiconError::ParseError(format!(
                "ru_dict.bin: record {index} has invalid weight {weight}"
            )));
        }
        offsets.push(cursor as u32);
        cursor = weight_end;
        previous = Some(key);
    }
    if cursor != records.len() {
        return Err(LexiconError::ParseError(format!(
            "ru_dict.bin: {} trailing bytes after {count} records",
            records.len() - cursor
        )));
    }
    offsets.push(cursor as u32);
    Ok(CompactWords {
        data: records.to_vec(),
        offsets,
    })
}

fn load_compact_words(path: &Path) -> Result<CompactWords, LexiconError> {
    let bytes = fs::read(path).map_err(|error| {
        LexiconError::IoError(format!("Failed to read ru_dict.bin: {error}"))
    })?;
    parse_compact_words(&bytes)
}

/// Word table: either a JSON-loaded `HashMap` or the compact binary table.
pub(crate) enum WordTable {
    Map(HashMap<String, f32>),
    Compact(CompactWords),
}

impl WordTable {
    fn get(&self, key: &str) -> Option<f32> {
        match self {
            WordTable::Map(map) => map.get(key).copied(),
            WordTable::Compact(compact) => compact.get(key),
        }
    }

    fn len(&self) -> usize {
        match self {
            WordTable::Map(map) => map.len(),
            WordTable::Compact(compact) => compact.len(),
        }
    }

    /// Insert a word; a compact table is converted to a map on first mutation
    /// rather than panicking.
    #[cfg(test)]
    fn insert(&mut self, key: String, weight: f32) {
        match self {
            WordTable::Map(map) => {
                map.insert(key, weight);
            }
            WordTable::Compact(compact) => {
                let mut map = compact.to_map();
                map.insert(key, weight);
                *self = WordTable::Map(map);
            }
        }
    }
}

/// Lexicon store with loaded dictionaries
pub struct LexiconStore {
    en_words: WordTable,
    ru_words: WordTable,
    en_bigrams: HashMap<String, f32>,
    ru_bigrams: HashMap<String, f32>,
    en_trigrams: HashMap<String, f32>,
    ru_trigrams: HashMap<String, f32>,
    loaded: bool,
    /// Загружен ли именно en_dict.json (а не fallback-набор). Раньше
    /// `loaded = loaded_any` маскировал отсутствующий язык: словарь только
    /// en выглядел полностью загруженным, и парный путь полагался на
    /// fallback-веса отсутствующей стороны.
    en_loaded: bool,
    /// Загружен ли именно ru_dict.json (а не fallback-набор).
    ru_loaded: bool,
    /// Индекс автокоррекции (T2.5); строится лениво, один раз, по словарям,
    /// фактически загруженным на момент первого поиска. Слова, добавленные
    /// в словари после первого поиска, в индекс не попадают.
    levenshtein_indices: OnceCell<(LevenshteinIndex, LevenshteinIndex)>,
    /// T5b: отсортированные ключи Map-таблиц для O(log n) prefix-поиска
    /// (CompactWords ищет сам по бинарному массиву). Строятся лениво один раз.
    en_prefix_keys: OnceCell<Vec<String>>,
    ru_prefix_keys: OnceCell<Vec<String>>,
}

impl LexiconStore {
    /// Create a new LexiconStore with fallback dictionaries
    pub fn new() -> Self {
        Self {
            en_words: WordTable::Map(Self::build_word_fallback_map(EN_FALLBACK_WORDS)),
            ru_words: WordTable::Map(Self::build_word_fallback_map(RU_FALLBACK_WORDS)),
            en_bigrams: Self::build_ngram_fallback_map(EN_FALLBACK_NGRAMS),
            ru_bigrams: Self::build_ngram_fallback_map(RU_FALLBACK_NGRAMS),
            en_trigrams: HashMap::new(),
            ru_trigrams: HashMap::new(),
            loaded: false,
            en_loaded: false,
            ru_loaded: false,
            levenshtein_indices: OnceCell::new(),
            en_prefix_keys: OnceCell::new(),
            ru_prefix_keys: OnceCell::new(),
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
        let ru_bin_path = path.join("ru_dict.bin");
        let en_exists = en_path.is_file();
        let ru_exists = ru_path.is_file();
        let ru_bin_exists = ru_bin_path.is_file();

        if !en_exists && !ru_exists && !ru_bin_exists {
            return Err(LexiconError::NotFound(format!(
                "dictionary files not found in {}",
                path.display()
            )));
        }

        // An explicit word cap needs ru_dict.json (the cap is applied while
        // loading JSON); a bin-only directory cannot silently fall back to an
        // empty/fallback RU table when the caller asked for capping.
        if ru_bin_exists && !ru_exists && max_words.is_some() {
            return Err(LexiconError::NotFound(format!(
                "ru_dict.json is required to apply dictionaries.max_dict_words in {} (found only ru_dict.bin)",
                path.display()
            )));
        }

        let mut store = Self::new();

        // Load English dictionary
        if en_exists {
            let content = fs::read_to_string(&en_path).map_err(|e| {
                LexiconError::IoError(format!("Failed to read en_dict.json: {}", e))
            })?;
            let dict: JsonDictionary = serde_json::from_str(&content).map_err(|e| {
                LexiconError::ParseError(format!("Failed to parse en_dict.json: {}", e))
            })?;
            store.en_words = WordTable::Map(cap_words(dict.words, max_words));
            store.en_bigrams = dict.ngrams.bigrams;
            store.en_trigrams = dict.ngrams.trigrams;
            store.en_loaded = true;
        }

        // Load Russian dictionary. With an explicit word cap the compact
        // binary table is ignored (caps apply to the JSON loader); without a
        // cap a valid ru_dict.bin is preferred and any invalid bin falls back
        // to ru_dict.json with a warning.
        let mut ru_bin_loaded = false;
        if ru_bin_exists && max_words.is_none() {
            match load_compact_words(&ru_bin_path) {
                Ok(compact) => {
                    store.ru_words = WordTable::Compact(compact);
                    store.ru_loaded = true;
                    ru_bin_loaded = true;
                }
                Err(error) => {
                    tracing::warn!(
                        path = %ru_bin_path.display(),
                        error = %error,
                        "failed to load compact ru_dict.bin; falling back to ru_dict.json"
                    );
                    if !ru_exists {
                        return Err(error);
                    }
                }
            }
        }
        // The compact binary carries words only; ngrams always come from
        // ru_dict.json when it exists (bin-only directory keeps empty
        // ngrams, same as a JSON file with `"ngrams":{}`). Streaming parse
        // ignores `words` without building a HashMap.
        if ru_bin_loaded && ru_exists {
            let file = fs::File::open(&ru_path).map_err(|e| {
                LexiconError::IoError(format!("Failed to open ru_dict.json: {}", e))
            })?;
            let document: JsonNgramsDocument = serde_json::from_reader(
                std::io::BufReader::new(file),
            )
            .map_err(|e| {
                LexiconError::ParseError(format!(
                    "Failed to parse ru_dict.json ngrams: {}",
                    e
                ))
            })?;
            store.ru_bigrams = document.ngrams.bigrams;
            store.ru_trigrams = document.ngrams.trigrams;
        }
        if !ru_bin_loaded && ru_exists {
            let content = fs::read_to_string(&ru_path).map_err(|e| {
                LexiconError::IoError(format!("Failed to read ru_dict.json: {}", e))
            })?;
            let dict: JsonDictionary = serde_json::from_str(&content).map_err(|e| {
                LexiconError::ParseError(format!("Failed to parse ru_dict.json: {}", e))
            })?;
            store.ru_words = WordTable::Map(cap_words(dict.words, max_words));
            store.ru_bigrams = dict.ngrams.bigrams;
            store.ru_trigrams = dict.ngrams.trigrams;
            store.ru_loaded = true;
        }

        // Честное состояние: общий флаг — «хоть что-то загрузилось», а
        // per-language флаги выше говорят правду по каждому языку.
        store.loaded = store.en_loaded || store.ru_loaded;
        if store.en_loaded != store.ru_loaded {
            tracing::warn!(
                path = %path.display(),
                en_loaded = store.en_loaded,
                ru_loaded = store.ru_loaded,
                "dictionary directory loaded only one language; the other side runs on built-in fallback words"
            );
        }
        Ok(store)
    }

    /// Whether any dictionary word for `layout` starts with `prefix`.
    /// Case/trim-normalized like `word_weight` (ё→е), then bounded `е`->`ё`
    /// variants so both "ел" and "ёж" match their dictionary forms.
    pub fn has_prefix(&self, layout: Layout, prefix: &str) -> bool {
        if let Layout::Other(_) = &layout {
            return false;
        }
        let normalized = normalize_token(prefix.trim());
        if normalized.is_empty() {
            return false;
        }
        if self.raw_has_prefix(&layout, &normalized) {
            return true;
        }
        if !normalized.contains('е') {
            return false;
        }
        let ye_positions: Vec<usize> = normalized
            .chars()
            .enumerate()
            .filter_map(|(index, ch)| (ch == 'е').then_some(index))
            .take(MAX_YO_LOOKUP_POSITIONS)
            .collect();
        if ye_positions.is_empty() {
            return false;
        }
        let mut chars: Vec<char> = normalized.chars().collect();
        let mut budget = MAX_YO_LOOKUP_VARIANTS;
        prefix_yo_variants(self, &layout, &mut chars, &ye_positions, 0, &mut budget)
    }

    /// Один прямой prefix-запрос без yo-вариантов. Для Map-таблиц ключи
    /// один раз сортируются в OnceCell (O(log n) на запрос вместо O(N)
    /// линейного скана на каждое нажатие в grab-mode); CompactWords делает
    /// бинарный поиск по своему отсортированному массиву без аллокаций.
    fn raw_has_prefix(&self, layout: &Layout, normalized: &str) -> bool {
        let (table, cache) = match layout {
            Layout::EnUs => (&self.en_words, &self.en_prefix_keys),
            Layout::Ru => (&self.ru_words, &self.ru_prefix_keys),
            Layout::Other(_) => return false,
        };
        match table {
            WordTable::Compact(compact) => compact.has_prefix(normalized),
            WordTable::Map(map) => {
                let keys = cache.get_or_init(|| {
                    let mut keys: Vec<String> = map.keys().cloned().collect();
                    keys.sort_unstable();
                    keys
                });
                sorted_prefix_exists(keys, normalized)
            }
        }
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
            // с удалением запятой. Односимвольный сегмент в пунктуационной
            // обёртке (",k,") — осколок, а не слово: вес не даём.
            let Some(word) = words.first() else {
                return 0.0;
            };
            let pure_word_chars = token
                .chars()
                .all(|ch| ch.is_alphabetic() || ch == '\'' || ch == '-');
            if word.chars().count() < 2 && !pure_word_chars {
                return 0.0;
            }
            return lookup_word_weight(map, word).unwrap_or(0.0);
        }

        let mut total = 0.0;
        let mut matched = 0usize;

        for word in &words {
            // G1: односимвольные сегменты (f/j/k/e в «ghj,e.», «lf,k»)
            // не дают веса многосегментному токену: иначе осколок чужой
            // раскладки получает ложный baseline-вес.
            if word.chars().count() < 2 {
                continue;
            }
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

    /// Check if external dictionaries were loaded (хотя бы один язык)
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Загружен ли внешний словарь именно этой раскладки (не fallback).
    /// Парный путь движка отключает направление, чей словарь не загружен,
    /// вместо того чтобы полагаться на fallback-веса.
    pub fn is_loaded_for(&self, layout: Layout) -> bool {
        match layout {
            Layout::EnUs => self.en_loaded,
            Layout::Ru => self.ru_loaded,
            Layout::Other(_) => false,
        }
    }

    /// Загружен ли внешний словарь английского языка.
    pub fn is_en_loaded(&self) -> bool {
        self.en_loaded
    }

    /// Загружен ли внешний словарь русского языка.
    pub fn is_ru_loaded(&self) -> bool {
        self.ru_loaded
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

/// Максимум вариантов е→ё, проверяемых для одного сегмента: защита от
/// экспоненциального перебора на очень длинных токенах с множеством «е».
const MAX_YO_LOOKUP_VARIANTS: usize = 1024;

/// Максимум позиций «е», по которым перебираются варианты ё→е: вместе с
/// [`MAX_YO_LOOKUP_VARIANTS`] ограничивает и глубину рекурсии (≤10), чтобы
/// длинный токен с множеством «е» не мог переполнить стек.
const MAX_YO_LOOKUP_POSITIONS: usize = 10;

/// Вход всегда проходит `normalize_token` (ё→е) до вызова, поэтому вариант
/// ё→е здесь недостижим; остаётся е→ё для ключей словаря, хранящихся с «ё».
/// Перебираем все подмножества позиций «е», а не только тотальную замену
/// `е→ё`: слова вроде «ребёнка» (р-е-б-ё-н-к-а) и «четырёхколёсный»
/// содержат и «е», и «ё», поэтому старая замена всех «е» на «ё» их не
/// находила (H1).
fn lookup_word_weight(map: &WordTable, normalized: &str) -> Option<f32> {
    if let Some(weight) = map.get(normalized) {
        return Some(weight);
    }

    let ye_positions: Vec<usize> = normalized
        .chars()
        .enumerate()
        .filter_map(|(index, ch)| (ch == 'е').then_some(index))
        .take(MAX_YO_LOOKUP_POSITIONS)
        .collect();
    if ye_positions.is_empty() {
        return None;
    }

    let mut chars: Vec<char> = normalized.chars().collect();
    let mut budget = MAX_YO_LOOKUP_VARIANTS;
    lookup_yo_variants(map, &mut chars, &ye_positions, 0, &mut budget)
}

fn lookup_yo_variants(
    map: &WordTable,
    chars: &mut [char],
    ye_positions: &[usize],
    position: usize,
    budget: &mut usize,
) -> Option<f32> {
    if *budget == 0 {
        return None;
    }
    if position == ye_positions.len() {
        *budget -= 1;
        let candidate: String = chars.iter().collect();
        return map.get(&candidate);
    }

    let index = ye_positions[position];
    chars[index] = 'е';
    if let Some(weight) = lookup_yo_variants(map, chars, ye_positions, position + 1, budget) {
        chars[index] = 'е';
        return Some(weight);
    }
    chars[index] = 'ё';
    let found = lookup_yo_variants(map, chars, ye_positions, position + 1, budget);
    chars[index] = 'е';
    found
}

fn sorted_prefix_exists(keys: &[String], prefix: &str) -> bool {
    let index = keys.partition_point(|key| key.as_str() < prefix);
    keys.get(index)
        .is_some_and(|key| key.starts_with(prefix))
}

fn prefix_yo_variants(
    store: &LexiconStore,
    layout: &Layout,
    chars: &mut [char],
    ye_positions: &[usize],
    position: usize,
    budget: &mut usize,
) -> bool {
    if *budget == 0 {
        return false;
    }
    if position == ye_positions.len() {
        *budget -= 1;
        let candidate: String = chars.iter().collect();
        return store.raw_has_prefix(layout, &candidate);
    }

    let index = ye_positions[position];
    chars[index] = 'е';
    if prefix_yo_variants(store, layout, chars, ye_positions, position + 1, budget) {
        chars[index] = 'е';
        return true;
    }
    chars[index] = 'ё';
    let found = prefix_yo_variants(store, layout, chars, ye_positions, position + 1, budget);
    chars[index] = 'е';
    found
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
    /// Для `WordTable::Map`: нормализованные ключи + веса (как раньше).
    owned: Vec<(String, f32)>,
    /// Для `WordTable::Compact`: ординалы слов компактной таблицы в порядке
    /// нормализованных ключей (без копий строк).
    compact_entries: Vec<u32>,
    by_first: HashMap<(char, usize), Vec<u32>>,
    by_pair: HashMap<(char, char, usize), Vec<u32>>,
    by_second_short: HashMap<(char, usize), Vec<u32>>,
}

/// Меняет ли `normalize_token` этот ключ (верхний регистр или ё→е).
fn key_needs_normalization(key: &str) -> bool {
    key.chars().any(|ch| ch == 'ё' || ch.is_uppercase())
}

impl LevenshteinIndex {
    fn build(words: &WordTable) -> Self {
        match words {
            WordTable::Map(map) => Self::build_owned(map),
            WordTable::Compact(compact) => Self::build_compact(compact),
        }
    }

    fn build_owned(map: &HashMap<String, f32>) -> Self {
        // Нормализуем ключи (регистр, ё→е) и снимаем дубликаты в пользу
        // большего веса. Слова длиннее «токен + 1 символ» не нужны: кандидат
        // максимум на символ длиннее токена, а токен ограничен сверху.
        let mut normalized: HashMap<String, f32> = HashMap::new();
        for (word, weight) in map.iter() {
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
        let mut owned: Vec<(String, f32)> = normalized.into_iter().collect();
        owned.sort_by(|left, right| left.0.cmp(&right.0));

        let mut by_first = HashMap::new();
        let mut by_pair = HashMap::new();
        let mut by_second_short = HashMap::new();
        for (position, (word, _)) in owned.iter().enumerate() {
            push_buckets_for(
                &mut by_first,
                &mut by_pair,
                &mut by_second_short,
                position,
                word,
            );
        }
        Self {
            owned,
            compact_entries: Vec::new(),
            by_first,
            by_pair,
            by_second_short,
        }
    }

    fn build_compact(compact: &CompactWords) -> Self {
        let max_len = AUTOCORRECT_MAX_TOKEN_CHARS + 1;
        // Компактная таблица уже отсортирована по сырым UTF-8 ключам.
        // Обычные ключи (нижний регистр, без ё) совпадают с нормализованными,
        // поэтому сохраняют порядок; редкие ё/верхний регистр обрабатываем
        // отдельной малой таблицей и сливаем два отсортированных потока.
        let mut normalized_ords: Vec<u32> = Vec::new();
        let mut rare: HashMap<String, (u32, f32)> = HashMap::new();
        for ordinal in 0..compact.len() {
            let weight = compact.weight_at(ordinal);
            if weight < AUTOCORRECT_MIN_WEIGHT {
                continue;
            }
            let raw = compact.key_str(ordinal);
            if key_needs_normalization(raw) {
                let norm = normalize_token(raw);
                if norm.chars().count() > max_len {
                    continue;
                }
                match rare.get_mut(&norm) {
                    Some((best_ord, best_weight)) => {
                        if weight > *best_weight {
                            *best_ord = ordinal as u32;
                            *best_weight = weight;
                        }
                    }
                    None => {
                        rare.insert(norm, (ordinal as u32, weight));
                    }
                }
            } else if raw.chars().count() <= max_len {
                normalized_ords.push(ordinal as u32);
            }
        }

        let mut rare_entries: Vec<(String, u32, f32)> = Vec::new();
        let mut skip: HashSet<u32> = HashSet::new();
        for (norm, (ordinal, weight)) in rare {
            match compact.find_index(&norm) {
                Some(raw_ord) => {
                    let raw_weight = compact.weight_at(raw_ord);
                    let raw_eligible = raw_weight >= AUTOCORRECT_MIN_WEIGHT
                        && compact.key_str(raw_ord).chars().count() <= max_len;
                    if raw_eligible && raw_weight >= weight {
                        // Обычный ключ уже в normalized_ords и не слабее.
                    } else {
                        if raw_eligible {
                            skip.insert(raw_ord as u32);
                        }
                        rare_entries.push((norm, ordinal, weight));
                    }
                }
                None => rare_entries.push((norm, ordinal, weight)),
            }
        }
        rare_entries.sort_by(|left, right| left.0.cmp(&right.0));

        let mut entries: Vec<u32> = Vec::with_capacity(normalized_ords.len() + rare_entries.len());
        let mut ni = 0usize;
        let mut ri = 0usize;
        while ni < normalized_ords.len() || ri < rare_entries.len() {
            while ni < normalized_ords.len() && skip.contains(&normalized_ords[ni]) {
                ni += 1;
            }
            if ni == normalized_ords.len() {
                while ri < rare_entries.len() {
                    entries.push(rare_entries[ri].1);
                    ri += 1;
                }
                break;
            }
            if ri == rare_entries.len() {
                entries.push(normalized_ords[ni]);
                ni += 1;
                continue;
            }
            let n_key = compact.key_str(normalized_ords[ni] as usize);
            let r_key = rare_entries[ri].0.as_str();
            if n_key < r_key {
                entries.push(normalized_ords[ni]);
                ni += 1;
            } else {
                entries.push(rare_entries[ri].1);
                ri += 1;
            }
        }

        let mut by_first = HashMap::new();
        let mut by_pair = HashMap::new();
        let mut by_second_short = HashMap::new();
        for (position, &ordinal) in entries.iter().enumerate() {
            let raw = compact.key_str(ordinal as usize);
            if key_needs_normalization(raw) {
                let normalized = normalize_token(raw);
                push_buckets_for(
                    &mut by_first,
                    &mut by_pair,
                    &mut by_second_short,
                    position,
                    &normalized,
                );
            } else {
                push_buckets_for(
                    &mut by_first,
                    &mut by_pair,
                    &mut by_second_short,
                    position,
                    raw,
                );
            }
        }
        Self {
            owned: Vec::new(),
            compact_entries: entries,
            by_first,
            by_pair,
            by_second_short,
        }
    }

    /// Кандидат по позиции в индексе: (нормализованное слово, вес).
    fn entry_at<'a>(
        &'a self,
        position: usize,
        table: &'a WordTable,
    ) -> (std::borrow::Cow<'a, str>, f32) {
        match table {
            WordTable::Compact(compact) => {
                let ordinal = self.compact_entries[position] as usize;
                let raw = compact.key_str(ordinal);
                let weight = compact.weight_at(ordinal);
                let word = if key_needs_normalization(raw) {
                    std::borrow::Cow::Owned(normalize_token(raw))
                } else {
                    std::borrow::Cow::Borrowed(raw)
                };
                (word, weight)
            }
            WordTable::Map(_) => {
                let (word, weight) = &self.owned[position];
                (std::borrow::Cow::Borrowed(word.as_str()), *weight)
            }
        }
    }
}

fn push_buckets_for(
    by_first: &mut HashMap<(char, usize), Vec<u32>>,
    by_pair: &mut HashMap<(char, char, usize), Vec<u32>>,
    by_second_short: &mut HashMap<(char, usize), Vec<u32>>,
    position: usize,
    word: &str,
) {
    let mut chars = word.chars();
    let first = match chars.next() {
        Some(ch) => ch,
        None => return,
    };
    let char_len = word.chars().count();
    by_first
        .entry((first, char_len))
        .or_default()
        .push(position as u32);
    if char_len >= 3 {
        let second = chars.next().expect("len >= 3");
        let third = chars.next().expect("len >= 3");
        by_pair
            .entry((second, third, char_len))
            .or_default()
            .push(position as u32);
    } else if char_len == 2 {
        let second = chars.next().expect("len == 2");
        by_second_short
            .entry((second, 2))
            .or_default()
            .push(position as u32);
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
            let (word, weight) = index.entry_at(position as usize, map);
            let word_str: &str = word.as_ref();
            // Быстрый побайтовый отсев перед посимвольной проверкой: одна
            // символьная правка меняет не более двух байтов UTF-8 (кириллица
            // и латиница — 1–2 байта на символ).
            let word_bytes = word_str.as_bytes();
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
            word_chars.extend(word_str.chars());
            if let Some(substitution) = levenshtein1_edit(&chars, &word_chars) {
                candidates.push(NeighborCandidate {
                    word: word.into_owned(),
                    weight,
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
        .find_map(|path| {
            match LexiconStore::load_from_path_limited(&path, settings.max_dict_words) {
                Ok(store) => Some(store),
                Err(error) => {
                    // Раньше `.ok()` молча глотал повреждённые файлы на
                    // каждом кандидате цепочки — оставался только fallback,
                    // и причина была невидима. Логируем каждый отказ перед
                    // фолбэком на следующий кандидат (NotFound — обычный
                    // пропуск отсутствующего каталога, не ошибка загрузки).
                    if !matches!(error, LexiconError::NotFound(_)) {
                        tracing::warn!(
                            path = %path.display(),
                            error = %error,
                            "failed to load dictionaries from candidate path; trying next candidate"
                        );
                    }
                    None
                }
            }
        })
        .unwrap_or_else(LexiconStore::new);
    // T5.1: парный словарь читается тем же одноразовым Lazy-путём — после
    // первой инициализации лексикона готовы все словари (en/ru_dict.json и
    // pairs_ru_en.bin), и замер времени старта в тесте покрывает их вместе.
    // Замыкание PAIR_DICTIONARY трогает только SETTINGS, рекурсии в LEXICON
    // нет.
    crate::pair_dictionary::preload();
    store
});

/// Маленькая детерминированная
/// тестовая фикстура лексикона. Тесты движка больше не зависят от
/// поставленных словарей на 46 301 лемму: веса ниже — точные значения из
/// `dictionaries/en_dict.json` и `ru_dict.json` для тех слов, от которых
/// фактически зависят закреплённые ожидания (остатки herr/gen/dyer,
/// автокоррект hellp/ждля/слова→слово, ёфикация, гейт словарного output),
/// а n-граммы скопированы из тех же файлов целиком (они малы: 30 би- и
/// 20 триграмм на язык). Намеренно ОТСУТСТВУЮТ словоформы с нулевым весом
/// в лемматизированном словаре («слова», «года», «меда»/«мёда», «дабл»,
/// «оукл») — тесты закрепляют именно их отсутствие.
#[cfg(any(test, feature = "test-lexicon"))]
pub mod fixture_lexicon {
    use once_cell::sync::OnceCell;
    use std::collections::HashMap;

    use super::{LexiconStore, WordTable};

    const EN_WORDS: &[(&str, f32)] = &[
        ("the", 9.0),
        ("hello", 8.99),
        ("world", 8.99),
        ("would", 8.99),
        ("word", 8.97),
        ("jerk", 8.87),
        ("herr", 8.75),
        ("gen", 7.97),
        ("dyer", 6.5),
        ("lf", 8.85),
        ("k", 8.75),
        ("f", 8.87),
        ("eh", 8.95),
        ("ye", 8.75),
        ("pr", 8.48),
    ];

    const RU_WORDS: &[(&str, f32)] = &[
        ("привет", 8.88),
        ("мир", 8.99),
        ("для", 9.0),
        ("слово", 8.99),
        ("год", 9.0),
        ("мера", 8.98),
        ("тебя", 8.99),
        ("нужно", 8.99),
        ("абажур", 7.52),
        ("зелёный", 7.45),
        ("зеленый", 8.93),
        ("еще", 9.0),
        ("ещё", 8.97),
        ("поперек", 8.5),
        ("поперёк", 5.52),
        ("работа", 8.99),
        ("работаю", 8.39),
        ("она", 9.0),
        ("на", 9.0),
        ("по", 9.0),
        ("из", 9.0),
    ];

    const EN_BIGRAMS: &[(&str, f32)] = &[
        ("al", 4.81), ("an", 6.23), ("ar", 5.54), ("at", 5.3), ("co", 4.18), ("de", 4.33),
        ("ed", 5.78), ("el", 4.0), ("en", 5.44), ("er", 8.02), ("es", 6.19), ("in", 9.0),
        ("is", 4.28), ("la", 4.12), ("le", 5.26), ("li", 4.51), ("ma", 4.13), ("ne", 4.22),
        ("ng", 6.03), ("nt", 4.41), ("on", 6.09), ("or", 4.74), ("ra", 5.14), ("re", 6.12),
        ("ri", 4.9), ("ro", 4.14), ("se", 4.0), ("st", 5.17), ("te", 5.72), ("ti", 5.59),
    ];

    const EN_TRIGRAMS: &[(&str, f32)] = &[
        ("all", 4.01), ("and", 4.08), ("ate", 4.64), ("ati", 4.75), ("con", 4.17), ("ent", 4.88),
        ("ers", 4.73), ("ess", 4.15), ("est", 4.06), ("ine", 4.02), ("ing", 9.0), ("ion", 5.44),
        ("ist", 4.0), ("lin", 4.2), ("ons", 4.11), ("res", 4.16), ("ted", 4.26), ("ter", 4.94),
        ("tin", 4.46), ("tio", 4.87),
    ];

    const RU_BIGRAMS: &[(&str, f32)] = &[
        ("ан", 4.44), ("ат", 6.72), ("ва", 4.93), ("во", 4.05), ("ен", 4.8), ("ер", 4.69),
        ("ий", 4.0), ("ит", 5.02), ("ка", 4.75), ("ко", 4.16), ("ль", 4.09), ("на", 4.04),
        ("ни", 4.79), ("но", 4.68), ("ны", 4.93), ("ов", 5.13), ("ор", 4.22), ("ос", 4.32),
        ("по", 4.5), ("пр", 4.33), ("ра", 5.12), ("ре", 4.56), ("ри", 4.16), ("ро", 5.02),
        ("ск", 4.13), ("ст", 5.75), ("ся", 4.24), ("ть", 9.0), ("ый", 5.62), ("ьс", 4.29),
    ];

    // Веса — данные словаря, не математические константы: 6.28 у «ься»
    // случайно совпал с приближением TAU, которое ловит clippy.
    #[allow(clippy::approx_constant)]
    const RU_TRIGRAMS: &[(&str, f32)] = &[
        ("ать", 9.0), ("ват", 6.1), ("ель", 4.31), ("ени", 4.2), ("енн", 4.0), ("ить", 6.34),
        ("кий", 4.96), ("льн", 4.34), ("ние", 4.74), ("нны", 4.04), ("ный", 7.78), ("ова", 4.75),
        ("ост", 4.73), ("про", 4.27), ("ров", 4.27), ("ски", 4.88), ("сть", 4.1), ("тел", 4.03),
        ("тьс", 6.26), ("ься", 6.28),
    ];

    fn table_map(table: &[(&str, f32)]) -> HashMap<String, f32> {
        table
            .iter()
            .map(|(word, weight)| ((*word).to_string(), *weight))
            .collect()
    }

    /// Собирает фикстурное хранилище. Флаги `loaded`/`en_loaded`/`ru_loaded`
    /// — `true` для обоих языков: парный путь движка отключает направление
    /// без загруженного словаря, а тесты парного словаря на фикстуре
    /// должны работать как с реальными словарями.
    pub(crate) fn build() -> LexiconStore {
        LexiconStore {
            en_words: WordTable::Map(table_map(EN_WORDS)),
            ru_words: WordTable::Map(table_map(RU_WORDS)),
            en_bigrams: table_map(EN_BIGRAMS),
            ru_bigrams: table_map(RU_BIGRAMS),
            en_trigrams: table_map(EN_TRIGRAMS),
            ru_trigrams: table_map(RU_TRIGRAMS),
            loaded: true,
            en_loaded: true,
            ru_loaded: true,
            levenshtein_indices: OnceCell::new(),
            en_prefix_keys: OnceCell::new(),
            ru_prefix_keys: OnceCell::new(),
        }
    }

    /// [`super::is_single_word`] — публичная обёртка для интеграционных
    /// тестов (сам [`super::is_single_word`] виден только внутри крейта).
    pub fn is_single_word(token: &str) -> bool {
        super::is_single_word(token)
    }
}

/// Слот тестовой фикстуры. Глобальный [`LEXICON`] —
/// одноразовый Lazy: инициализируется при первом использовании и кеширует
/// результат, перечитать словарь в том же процессе нельзя. Поэтому тесты
/// ставят фикстуру в этот слот ДО первого обращения к лексикону, а все
/// глобальные акцессоры ниже сначала смотрят в слот и только при его
/// пустоте идут в [`LEXICON`] штатной загрузкой. В продакшене слот всегда
/// пуст: [`install_test_lexicon`] оттуда не вызывается.
static TEST_LEXICON: Lazy<RwLock<Option<LexiconStore>>> = Lazy::new(|| RwLock::new(None));

/// Быстрый признак установленной фикстуры: в продакшене всегда `false`,
/// поэтому [`with_lexicon_store`] не берёт read-lock на каждом обращении.
static FIXTURE_INSTALLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Устанавливает тестовую фикстуру лексикона ([`fixture_lexicon`]) в
/// глобальный слот. Идемпотентно: первое установленное значение побеждает.
///
/// ТОЛЬКО ДЛЯ ТЕСТОВ (D3-prep): вызывать из продакшен-кода запрещено —
/// фикстура подменяет словари шестью десятками слов вместо полных
/// `en_dict.json`/`ru_dict.json`. Вызывать до первого использования
/// лексикона процессом (в lib-тестах — из хелперов тестов движка, в
/// интеграционных — первой строкой каждого теста).
#[cfg(any(test, feature = "test-lexicon"))]
#[doc(hidden)]
pub fn install_test_lexicon() {
    let mut guard = TEST_LEXICON
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_none() {
        *guard = Some(fixture_lexicon::build());
    }
    FIXTURE_INSTALLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Выполняет `f` над фикстурным хранилищем, если оно установлено, иначе —
/// над штатным глобальным [`LEXICON`] (продакшен-путь байт-в-байт прежний).
/// В продакшене (фикстура не установлена) read-lock не берётся вовсе.
fn with_lexicon_store<R>(f: impl FnOnce(&LexiconStore) -> R) -> R {
    if FIXTURE_INSTALLED.load(std::sync::atomic::Ordering::Relaxed) {
        let guard = TEST_LEXICON
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = guard.as_ref() {
            return f(store);
        }
    }
    f(&LEXICON)
}

/// Get word weight using global lexicon
pub fn word_weight(layout: Layout, token: &str) -> f32 {
    with_lexicon_store(|store| store.word_weight(layout, token))
}

/// Prefix existence using the global lexicon (mid-word prefix gate).
pub fn has_prefix(layout: Layout, prefix: &str) -> bool {
    with_lexicon_store(|store| store.has_prefix(layout, prefix))
}

/// Кандидаты автокоррекции на расстоянии Левенштейна ≤1 (T2.5) по
/// глобальному хранилищу словарей.
pub(crate) fn levenshtein1_neighbors(layout: Layout, token: &str) -> Vec<NeighborCandidate> {
    with_lexicon_store(|store| store.levenshtein1_neighbors(layout, token))
}

/// Get n-gram weight using global lexicon
pub fn ngram_weight(layout: Layout, token: &str) -> f32 {
    with_lexicon_store(|store| store.ngram_weight(layout, token))
}

/// Check if external dictionaries were loaded (хотя бы один язык)
pub fn are_dictionaries_loaded() -> bool {
    with_lexicon_store(|store| store.is_loaded())
}

/// Загружен ли внешний словарь именно этой раскладки. Парный путь движка
/// по этому признаку отключает направление без реальных данных.
pub fn is_dictionary_loaded_for(layout: Layout) -> bool {
    with_lexicon_store(|store| store.is_loaded_for(layout))
}

/// Прогрев словарей на старте демона. Инициализирует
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
    fn dictionary_candidate_paths_matrix() {
        let settings = LexiconSettings {
            external_enabled: false,
            ..LexiconSettings::default()
        };
        assert!(dictionary_candidate_paths(&settings).is_empty());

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
    fn load_from_path_word_cap_and_unlimited() {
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
    fn per_language_loaded_state_tracks_each_file() {
        // Только en_dict.json: общий is_loaded() — true (совместимость), но
        // per-language состояние честно говорит, что ru не загружен (раньше
        // loaded = loaded_any маскировал отсутствующий язык).
        let dir = temp_dir("en-only-dicts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("en_dict.json"),
            r#"{"words":{"hello":9.9},"ngrams":{}}"#,
        )
        .unwrap();

        let store = LexiconStore::load_from_path(&dir).unwrap();
        assert!(store.is_loaded());
        assert!(store.is_en_loaded());
        assert!(store.is_loaded_for(crate::models::Layout::EnUs));
        assert!(!store.is_ru_loaded());
        assert!(!store.is_loaded_for(crate::models::Layout::Ru));

        let _ = fs::remove_dir_all(&dir);

        // Только ru_dict.json — зеркально.
        let dir = temp_dir("ru-only-dicts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("ru_dict.json"),
            r#"{"words":{"привет":9.9},"ngrams":{}}"#,
        )
        .unwrap();

        let store = LexiconStore::load_from_path(&dir).unwrap();
        assert!(store.is_loaded());
        assert!(!store.is_en_loaded());
        assert!(store.is_ru_loaded());
        assert!(store.is_loaded_for(crate::models::Layout::Ru));

        let _ = fs::remove_dir_all(&dir);

        // Fallback-стор без файлов: ни один язык не загружен.
        let store = LexiconStore::new();
        assert!(!store.is_loaded());
        assert!(!store.is_loaded_for(crate::models::Layout::EnUs));
        assert!(!store.is_loaded_for(crate::models::Layout::Ru));

        // Повреждённый файл по-прежнему ошибка загрузки (Lazy-цепочка её
        // логирует tracing::warn перед фолбэком, а не глотает молча).
        let dir = temp_dir("corrupt-dicts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("en_dict.json"), "{not json").unwrap();
        assert!(matches!(
            LexiconStore::load_from_path(&dir),
            Err(LexiconError::ParseError(_))
        ));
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

    #[test]
    fn single_letter_segments_do_not_weight_multi_segment_tokens() {
        let mut store = LexiconStore::new();
        store.en_words.insert("lf".to_string(), 8.85);
        store.en_words.insert("k".to_string(), 8.75);
        store.en_words.insert("hello".to_string(), 9.0);
        store.en_words.insert("world".to_string(), 8.0);

        let lf_weight = 8.85_f32;
        assert_eq!(store.word_weight(Layout::EnUs, "lf"), lf_weight);
        assert!(store.word_weight(Layout::EnUs, "lf,k") > 0.0);
        assert_eq!(
            store.word_weight(Layout::EnUs, "lf,k"),
            lf_weight / 2.0 + 0.5 * 0.25
        );

        // Только односимвольный известный сегмент — веса нет.
        assert_eq!(store.word_weight(Layout::EnUs, "x,k"), 0.0);
        assert_eq!(store.word_weight(Layout::EnUs, ",k,"), 0.0);

        // Многосегментный токен из многосимвольных слов по-прежнему весит.
        assert!(store.word_weight(Layout::EnUs, "hello,world") > 0.0);
        assert!(store.word_weight(Layout::EnUs, "hello,k") > 0.0);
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

    #[test]
    fn lookup_word_weight_resolves_partial_and_multi_yo_variants() {
        // H1: «ребёнка» содержит и «е», и «ё»; старая тотальная замена
        // е→ё искала «рёбёнка» и возвращала 0.0, из-за чего слово
        // авто-конвертировалось в латиницу. Мульти-ё слово
        // «четырёхколёсный» (ё на двух позициях, «е» на третьей) — тоже.
        let mut store = LexiconStore::new();
        store.ru_words.insert("ребёнка".to_string(), 7.25);
        store.ru_words.insert("четырёхколёсный".to_string(), 6.5);

        assert_eq!(store.word_weight(Layout::Ru, "ребенка"), 7.25);
        assert_eq!(store.word_weight(Layout::Ru, "ребёнка"), 7.25);
        assert_eq!(store.word_weight(Layout::Ru, "четырехколесный"), 6.5);
        assert_eq!(store.word_weight(Layout::Ru, "четырёхколёсный"), 6.5);
        // Неизвестная форма не получает вес.
        assert_eq!(store.word_weight(Layout::Ru, "ребенк"), 0.0);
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

    fn raw_bin(records: &[(&[u8], f32)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"MWRU");
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(records.len() as u32).to_le_bytes());
        for (key, weight) in records {
            out.extend_from_slice(&(key.len() as u16).to_le_bytes());
            out.extend_from_slice(key);
            out.extend_from_slice(&weight.to_le_bytes());
        }
        out
    }

    fn sorted_bin(words: &[(&str, f32)]) -> Vec<u8> {
        let mut sorted = words.to_vec();
        sorted.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let records: Vec<(&[u8], f32)> = sorted
            .iter()
            .map(|(word, weight)| (word.as_bytes(), *weight))
            .collect();
        raw_bin(&records)
    }

    #[test]
    fn compact_bin_loads_lookup_yo_variants_and_multiword() {
        let dir = temp_dir("compact-basic");
        fs::create_dir_all(&dir).unwrap();
        let words: &[(&str, f32)] = &[
            ("ещё", 8.0),
            ("зелёный", 7.45),
            ("привет", 8.88),
            ("мир", 8.99),
        ];
        fs::write(dir.join("ru_dict.bin"), sorted_bin(words)).unwrap();

        let mut store = LexiconStore::load_from_path(&dir).unwrap();
        assert!(store.is_loaded());
        assert!(store.is_ru_loaded());
        assert!(!store.is_en_loaded());
        assert_eq!(store.word_count().1, 4);

        assert_eq!(store.word_weight(Layout::Ru, "ещё"), 8.0);
        assert_eq!(store.word_weight(Layout::Ru, "еще"), 8.0);
        assert_eq!(store.word_weight(Layout::Ru, "зелёный"), 7.45);
        assert_eq!(store.word_weight(Layout::Ru, "зеленый"), 7.45);
        assert_eq!(store.word_weight(Layout::Ru, "привет мир"), (8.88 + 8.99) / 2.0 + 0.25);
        assert!(store.word_weight(Layout::Ru, "привет,мир") > 0.0);
        assert_eq!(store.word_weight(Layout::Ru, "неизвестное"), 0.0);

        // Compact table holds all records; conversion for mutation is lossless.
        let compact = match &store.ru_words {
            super::WordTable::Compact(compact) => compact,
            _ => panic!("expected compact word table"),
        };
        assert_eq!(compact.len(), 4);
        assert_eq!(compact.to_map().len(), 4);

        // Insert on a compact table converts to map without losing entries.
        store.ru_words.insert("новый".to_string(), 5.5);
        assert_eq!(store.word_weight(Layout::Ru, "новый"), 5.5);
        assert_eq!(store.word_weight(Layout::Ru, "мир"), 8.99);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_bin_matches_json_word_table() {
        let json_dir = temp_dir("equiv-json");
        let bin_dir = temp_dir("equiv-bin");
        fs::create_dir_all(&json_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        fs::write(
            json_dir.join("ru_dict.json"),
            r#"{"words":{"ещё":8.5,"зелёный":7.75,"мир":8.25,"привет":8.5,"для":7.5,"ёлка":7.0},"ngrams":{}}"#,
        )
        .unwrap();
        let words: &[(&str, f32)] = &[
            ("ещё", 8.5),
            ("зелёный", 7.75),
            ("мир", 8.25),
            ("привет", 8.5),
            ("для", 7.5),
            ("ёлка", 7.0),
        ];
        fs::write(bin_dir.join("ru_dict.bin"), sorted_bin(words)).unwrap();

        let json_store = LexiconStore::load_from_path(&json_dir).unwrap();
        let bin_store = LexiconStore::load_from_path(&bin_dir).unwrap();
        assert_eq!(json_store.word_count(), bin_store.word_count());

        for token in [
            "ещё",
            "еще",
            "зелёный",
            "зеленый",
            "мир",
            "привет мир",
            "ндля",
            "елка",
            "ёлки",
        ] {
            assert_eq!(
                json_store.word_weight(Layout::Ru, token),
                bin_store.word_weight(Layout::Ru, token),
                "word_weight mismatch for {token}"
            );
        }

        for token in ["ждля", "мир", "елки", "елка"] {
            let mut json_neighbors = json_store.levenshtein1_neighbors(Layout::Ru, token);
            let mut bin_neighbors = bin_store.levenshtein1_neighbors(Layout::Ru, token);
            json_neighbors.sort_by(|a, b| a.word.cmp(&b.word));
            bin_neighbors.sort_by(|a, b| a.word.cmp(&b.word));
            assert_eq!(json_neighbors, bin_neighbors, "neighbors mismatch for {token}");
        }

        let _ = fs::remove_dir_all(&json_dir);
        let _ = fs::remove_dir_all(&bin_dir);
    }

    #[test]
    fn compact_bin_loads_json_ngrams_like_json_path() {
        let json_dir = temp_dir("ngrams-json");
        let bin_dir = temp_dir("ngrams-bin");
        fs::create_dir_all(&json_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        let json = r#"{"words":{"привет":8.0,"мир":8.5},"ngrams":{"bigrams":{"пр":4.0,"ри":5.0,"ми":6.0},"trigrams":{"при":4.5,"мир":5.5}}}"#;
        fs::write(json_dir.join("ru_dict.json"), json).unwrap();
        fs::write(bin_dir.join("ru_dict.json"), json).unwrap();
        fs::write(
            bin_dir.join("ru_dict.bin"),
            sorted_bin(&[("мир", 8.5), ("привет", 8.0)]),
        )
        .unwrap();

        let json_store = LexiconStore::load_from_path(&json_dir).unwrap();
        let bin_store = LexiconStore::load_from_path(&bin_dir).unwrap();
        assert_eq!(json_store.word_count(), bin_store.word_count());
        for token in ["привет", "мир", "привет мир", "рим"] {
            assert_eq!(
                json_store.ngram_weight(Layout::Ru, token),
                bin_store.ngram_weight(Layout::Ru, token),
                "ngrams mismatch for {token}"
            );
        }
        assert!(bin_store.ngram_weight(Layout::Ru, "мир") > 0.0);

        let _ = fs::remove_dir_all(&json_dir);
        let _ = fs::remove_dir_all(&bin_dir);
    }

    #[test]
    fn compact_bin_levenshtein_index_works() {
        let dir = temp_dir("compact-levenshtein");
        fs::create_dir_all(&dir).unwrap();
        let words: &[(&str, f32)] = &[("ёлка", 7.0), ("для", 7.4), ("мир", 6.5), ("редкий", 2.0)];
        fs::write(dir.join("ru_dict.bin"), sorted_bin(words)).unwrap();

        let store = LexiconStore::load_from_path(&dir).unwrap();
        let neighbors = store.levenshtein1_neighbors(Layout::Ru, "ждля");
        assert!(neighbors.iter().any(|c| c.word == "для"));
        let neighbors = store.levenshtein1_neighbors(Layout::Ru, "елки");
        assert!(neighbors.iter().any(|c| c.word == "елка"));
        assert!(store.levenshtein1_neighbors(Layout::Ru, "мир").is_empty());
        let neighbors = store.levenshtein1_neighbors(Layout::Ru, "редкиу");
        assert!(!neighbors.iter().any(|c| c.word == "редкий"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_words_some_ignores_compact_bin_and_caps_json() {
        let dir = temp_dir("compact-capped");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("ru_dict.json"),
            r#"{"words":{"ааа":1.0,"ббб":9.0,"ввв":5.0,"ггг":0.5},"ngrams":{}}"#,
        )
        .unwrap();
        let bin_words: &[(&str, f32)] = &[("ббб", 9.0), ("только_в_бине", 4.0)];
        fs::write(dir.join("ru_dict.bin"), sorted_bin(bin_words)).unwrap();

        let capped = LexiconStore::load_from_path_limited(&dir, Some(2)).unwrap();
        assert_eq!(capped.word_count().1, 2);
        assert!(capped.word_weight(Layout::Ru, "ббб") > 0.0);
        assert!(capped.word_weight(Layout::Ru, "ввв") > 0.0);
        assert_eq!(capped.word_weight(Layout::Ru, "ааа"), 0.0);
        assert_eq!(capped.word_weight(Layout::Ru, "ггг"), 0.0);
        assert_eq!(capped.word_weight(Layout::Ru, "только_в_бине"), 0.0);

        // Without a cap the valid binary table wins.
        let uncapped = LexiconStore::load_from_path(&dir).unwrap();
        assert_eq!(uncapped.word_count().1, 2);
        assert!(uncapped.word_weight(Layout::Ru, "только_в_бине") > 0.0);
        assert_eq!(uncapped.word_weight(Layout::Ru, "ааа"), 0.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_compact_bin_falls_back_to_json_and_bin_only_loads() {
        let good_bin = sorted_bin(&[("мир", 3.0), ("привет", 5.5)]);
        let mut truncated = good_bin.clone();
        truncated.pop();
        let mut trailing = good_bin.clone();
        trailing.push(0);
        let mut bad_count = sorted_bin(&[("мир", 3.0)]);
        bad_count[8..12].copy_from_slice(&3u32.to_le_bytes());
        let mut empty_file = Vec::new();
        let mut bad_magic = good_bin.clone();
        bad_magic[0] = b'X';
        let mut bad_version = good_bin.clone();
        bad_version[4..8].copy_from_slice(&2u32.to_le_bytes());

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty_file", std::mem::take(&mut empty_file)),
            ("bad_magic", bad_magic),
            ("bad_version", bad_version),
            ("truncated", truncated),
            ("trailing", trailing),
            ("short_header", b"MWRU".to_vec()),
            ("empty_count", raw_bin(&[])),
            ("bad_count", bad_count),
            ("unsorted", raw_bin(&[("мир".as_bytes(), 3.0), ("привет".as_bytes(), 5.5)])),
            ("duplicate", raw_bin(&[("мир".as_bytes(), 3.0), ("мир".as_bytes(), 3.5)])),
            ("invalid_utf8", raw_bin(&[(&[0xFF, 0xFE], 3.0)])),
            ("empty_key", raw_bin(&[(&[], 3.0)])),
            ("nan_weight", raw_bin(&[("мир".as_bytes(), f32::NAN)])),
            ("inf_weight", raw_bin(&[("мир".as_bytes(), f32::INFINITY)])),
            ("neg_weight", raw_bin(&[("мир".as_bytes(), -1.0)])),
        ];

        for (name, bytes) in cases {
            let dir = temp_dir(&format!("bad-bin-{name}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("ru_dict.json"),
                r#"{"words":{"привет":5.5,"мир":3.0},"ngrams":{}}"#,
            )
            .unwrap();
            fs::write(dir.join("ru_dict.bin"), bytes).unwrap();

            let store = LexiconStore::load_from_path(&dir)
                .unwrap_or_else(|error| panic!("{name}: fallback to JSON failed: {error}"));
            assert_eq!(store.word_count().1, 2, "{name}");
            assert_eq!(store.word_weight(Layout::Ru, "привет"), 5.5, "{name}");
            assert_eq!(store.word_weight(Layout::Ru, "мир"), 3.0, "{name}");
            let _ = fs::remove_dir_all(&dir);
        }

        // A valid bin loads without any ru_dict.json beside it.
        let dir = temp_dir("bin-only");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("ru_dict.bin"), sorted_bin(&[("мир", 3.0)])).unwrap();
        let store = LexiconStore::load_from_path(&dir).unwrap();
        assert_eq!(store.word_count().1, 1);
        assert_eq!(store.word_weight(Layout::Ru, "мир"), 3.0);
        let _ = fs::remove_dir_all(&dir);

        // A corrupt bin without JSON is an error, not a silent empty load.
        let dir = temp_dir("bad-bin-only");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("ru_dict.bin"), b"not a bin").unwrap();
        assert!(matches!(
            LexiconStore::load_from_path(&dir),
            Err(LexiconError::ParseError(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_words_cap_requires_json_even_with_valid_compact_bin() {
        let dir = temp_dir("cap-bin-only");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("ru_dict.bin"),
            sorted_bin(&[("мир", 3.0), ("привет", 5.5)]),
        )
        .unwrap();

        let result = LexiconStore::load_from_path_limited(&dir, Some(1));
        assert!(
            matches!(result, Err(LexiconError::NotFound(_))),
            "capped load with bin-only dir must error explicitly: {:?}",
            result.map(|store| store.word_count())
        );
        // Without a cap the same bin-only directory still loads.
        let store = LexiconStore::load_from_path(&dir).unwrap();
        assert_eq!(store.word_count().1, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_prefix_fallback_and_layout_guards() {
        let store = LexiconStore::new();
        assert!(store.has_prefix(Layout::Ru, "при"));
        assert!(store.has_prefix(Layout::Ru, "прив"));
        assert!(store.has_prefix(Layout::Ru, "ПРИ"));
        assert!(store.has_prefix(Layout::Ru, "  прив  "));
        assert!(!store.has_prefix(Layout::Ru, ""));
        assert!(!store.has_prefix(Layout::Ru, "   "));
        // "проб" actually prefixes the fallback word "проблема"; use a
        // genuinely absent prefix for the negative case.
        assert!(store.has_prefix(Layout::Ru, "проблем"));
        assert!(!store.has_prefix(Layout::Ru, "провал"));
        assert!(!store.has_prefix(Layout::Other("xx".to_string()), "при"));
        assert!(store.has_prefix(Layout::EnUs, "th"));
        assert!(!store.has_prefix(Layout::EnUs, "qzx"));
    }

    #[test]
    fn has_prefix_map_yo_variants() {
        let mut store = LexiconStore::new();
        store.ru_words = super::WordTable::Map(std::collections::HashMap::new());
        store.ru_prefix_keys = super::OnceCell::new();
        store.ru_words.insert("ёлка".to_string(), 7.0);

        assert!(store.has_prefix(Layout::Ru, "ё"));
        assert!(store.has_prefix(Layout::Ru, "ёл"));
        // Direct "ел" is absent; the е→ё variant finds "ёлка".
        assert!(store.has_prefix(Layout::Ru, "ел"));
        assert!(store.has_prefix(Layout::Ru, "елк"));
        assert!(!store.has_prefix(Layout::Ru, "ёж"));

        store.ru_words.insert("елка".to_string(), 6.5);
        // Tests mutate Map directly after a query; reset lazy sorted cache.
        store.ru_prefix_keys = super::OnceCell::new();
        assert!(store.has_prefix(Layout::Ru, "ел"));
        assert!(store.has_prefix(Layout::Ru, "ёл"));
        assert!(store.has_prefix(Layout::Ru, "елк"));
        assert!(!store.has_prefix(Layout::Ru, "ёж"));

        // Input ё normalized to е before lookup: dictionary key "еж" must be
        // found even when no "ёж" key exists (same asymmetry as word_weight).
        store.ru_words = super::WordTable::Map(std::collections::HashMap::new());
        store.ru_prefix_keys = super::OnceCell::new();
        store.ru_words.insert("еж".to_string(), 5.0);
        assert!(store.has_prefix(Layout::Ru, "ёж"));
        assert!(store.has_prefix(Layout::Ru, "еж"));
    }

    #[test]
    fn has_prefix_compact_bin_yo_and_binary_search() {
        let dir = temp_dir("compact-prefix");
        fs::create_dir_all(&dir).unwrap();
        let words: &[(&str, f32)] = &[
            ("ёж", 5.0),
            ("ёлка", 7.0),
            ("мир", 8.0),
            ("при", 3.0),
            ("привет", 8.5),
        ];
        fs::write(dir.join("ru_dict.bin"), sorted_bin(words)).unwrap();
        let store = LexiconStore::load_from_path(&dir).unwrap();
        let compact = match &store.ru_words {
            super::WordTable::Compact(compact) => compact,
            _ => panic!("expected compact word table"),
        };

        // Raw compact search: direct prefixes only, no variant expansion.
        assert!(compact.has_prefix("ё"));
        assert!(compact.has_prefix("ёл"));
        assert!(compact.has_prefix("ёлк"));
        assert!(!compact.has_prefix("ел"));
        assert!(!compact.has_prefix("елк"));
        // "при" is shorter than "прив" and must compare less; "привет"
        // starts with "прив".
        assert!(compact.has_prefix("при"));
        assert!(compact.has_prefix("прив"));
        assert!(!compact.has_prefix("провал"));
        assert!(!compact.has_prefix(""));

        // Store-level path adds bounded е→ё variants on top of compact search.
        assert!(store.has_prefix(Layout::Ru, "ел"));
        assert!(store.has_prefix(Layout::Ru, "елк"));
        assert!(store.has_prefix(Layout::Ru, "ёл"));
        // Input ё→е normalization then ё-variant finds dictionary "ёж".
        assert!(store.has_prefix(Layout::Ru, "ёж"));
        assert!(store.has_prefix(Layout::Ru, "прив"));
        assert!(!store.has_prefix(Layout::Ru, "провал"));
        assert!(!store.has_prefix(Layout::Ru, ""));
        assert!(!store.has_prefix(Layout::Other("x".to_string()), "ел"));
        // Many е positions must stay bounded and return false, not hang.
        assert!(!store.has_prefix(Layout::Ru, &"е".repeat(24)));

        let _ = fs::remove_dir_all(&dir);
    }
}
