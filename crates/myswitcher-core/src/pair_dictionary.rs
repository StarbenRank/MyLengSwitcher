//! Парный словарь ru↔en (задача T2.1, ядро паритета Caramba).
//!
//! Компактный бинарник `dictionaries/pairs_ru_en.bin` собирается скриптом
//! `scripts/build_pair_dictionary.py` из en/ru_dict.json: две группы пар
//! {ru: привет, en: ghbdtn} и {ru: руддщ, en: hello} — переложения таблицей
//! йцукен в обе стороны, без обязательного членства в противоположном
//! словаре. Формат файла:
//!
//! ```text
//! u32 LE count
//! затем count записей:
//!   [u8 len_ru][ru UTF-8][u8 len_en][en UTF-8][u16 LE вес]
//! ```
//!
//! Вес хранится с точностью до 0.01 (`round(weight * 100)`) — это вес
//! слова-источника из словаря той раскладки, куда слово попадает правильно.
//!
//! Поиск — бинарный по двум отсортированным индексам (по en-полю и по
//! ru-полю) с нормализацией ключа: нижний регистр и ё→е.

use once_cell::sync::Lazy;
use std::fs;
use std::path::{Path, PathBuf};

/// Имя файла парного словаря, искомого рядом с en/ru_dict.json.
pub const FILE_NAME: &str = "pairs_ru_en.bin";

/// Бонус точной пары к скору кандидата в нестрогом режиме (T2.1).
pub const PAIR_BONUS: f32 = 4.0;

/// Масштаб u16-веса: в файле лежит `round(weight * 100)`.
const WEIGHT_SCALE: f32 = 100.0;

/// Настройки парного словаря (`[engine.pair_dictionary]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairDictionaryConfig {
    /// Парный словарь включён: точное попадание пары участвует в решении
    /// (строгий режим — заменяет, обычный — даёт бонус к скору кандидата).
    pub enabled: bool,
    /// Строгий «бинарный» режим Caramba: Replace возможен ТОЛЬКО при точном
    /// попадании пары; пороги скоринга не применяются, остальной
    /// нормализационный конвейер (опечатки, ёфикация) не выполняется.
    pub strict: bool,
}

impl Default for PairDictionaryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            strict: false,
        }
    }
}

/// Одна пара словаря.
#[derive(Debug, Clone, PartialEq)]
pub struct PairEntry {
    pub ru: String,
    pub en: String,
    /// Вес слова-источника (4.0..9.0 в текущих словарях).
    pub weight: f32,
}

/// Ошибки чтения/разбора бинарника парного словаря.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairDictionaryError {
    Io(String),
    /// Файл кончился раньше, чем обещает заголовок/запись.
    UnexpectedEof {
        offset: usize,
    },
    /// Поле не является корректным UTF-8.
    InvalidUtf8 {
        offset: usize,
    },
    /// Пустое поле ru или en.
    EmptyField {
        offset: usize,
    },
    /// После последней записи остались байты.
    TrailingBytes {
        expected: usize,
        actual: usize,
    },
}

impl std::fmt::Display for PairDictionaryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PairDictionaryError::Io(message) => write!(f, "pair dictionary IO error: {message}"),
            PairDictionaryError::UnexpectedEof { offset } => {
                write!(f, "pair dictionary truncated at byte {offset}")
            }
            PairDictionaryError::InvalidUtf8 { offset } => {
                write!(f, "pair dictionary has invalid UTF-8 at byte {offset}")
            }
            PairDictionaryError::EmptyField { offset } => {
                write!(f, "pair dictionary has an empty word at byte {offset}")
            }
            PairDictionaryError::TrailingBytes { expected, actual } => {
                write!(
                    f,
                    "pair dictionary has {actual} bytes, records end at {expected}"
                )
            }
        }
    }
}

impl std::error::Error for PairDictionaryError {}

/// Нормализация ключа поиска: нижний регистр и ё→е (та же нормализация,
/// что у лексикона).
pub fn normalize_key(token: &str) -> String {
    token.to_lowercase().replace('ё', "е")
}

#[derive(Debug)]
struct PairIndex {
    /// Отсортировано по нормализованному ключу; дубликаты ключей сняты в
    /// пользу большего веса.
    items: Vec<(String, u32)>,
}

impl PairIndex {
    fn build(entries: &[PairEntry], key_of: impl Fn(&PairEntry) -> String) -> Self {
        let mut items: Vec<(String, u32)> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (key_of(entry), index as u32))
            .collect();
        items.sort_by(|left, right| {
            left.0.cmp(&right.0).then_with(|| {
                let left_weight = entries[left.1 as usize].weight;
                let right_weight = entries[right.1 as usize].weight;
                right_weight
                    .total_cmp(&left_weight)
                    .then_with(|| left.1.cmp(&right.1))
            })
        });
        items.dedup_by(|current, previous| current.0 == previous.0);
        Self { items }
    }

    fn lookup<'a>(&self, entries: &'a [PairEntry], normalized: &str) -> Option<&'a PairEntry> {
        let position = self
            .items
            .binary_search_by(|(key, _)| key.as_str().cmp(normalized))
            .ok()?;
        entries.get(self.items[position].1 as usize)
    }
}

/// Парный словарь: записи + два индекса (по en-полю и по ru-полю).
#[derive(Debug)]
pub struct PairDictionary {
    entries: Vec<PairEntry>,
    en_index: PairIndex,
    ru_index: PairIndex,
}

impl PairDictionary {
    /// Собирает словарь из уже разобранных записей.
    pub fn from_entries(entries: Vec<PairEntry>) -> Self {
        Self {
            en_index: PairIndex::build(&entries, |entry| normalize_key(&entry.en)),
            ru_index: PairIndex::build(&entries, |entry| normalize_key(&entry.ru)),
            entries,
        }
    }

    /// Разбирает бинарник формата T2.1.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PairDictionaryError> {
        let mut cursor = 0usize;
        let count = read_u32_le(bytes, &mut cursor)?;
        // Запись не может быть короче 6 байт (1 + 1 + 1 + 1 + 2) — защита
        // от завышенного count в повреждённом файле.
        let plausible = (bytes.len().saturating_sub(4) / 6 + 1).min(count as usize);

        let mut entries = Vec::with_capacity(plausible);
        for _ in 0..count {
            let len_ru = read_u8(bytes, &mut cursor)? as usize;
            let ru = read_string(bytes, &mut cursor, len_ru)?;
            let len_en = read_u8(bytes, &mut cursor)? as usize;
            let en = read_string(bytes, &mut cursor, len_en)?;
            let weight_raw = read_u16_le(bytes, &mut cursor)?;
            entries.push(PairEntry {
                ru,
                en,
                weight: weight_raw as f32 / WEIGHT_SCALE,
            });
        }

        if cursor != bytes.len() {
            return Err(PairDictionaryError::TrailingBytes {
                expected: cursor,
                actual: bytes.len(),
            });
        }

        Ok(Self::from_entries(entries))
    }

    /// Читает бинарник по пути файла.
    pub fn load_from_path(path: &Path) -> Result<Self, PairDictionaryError> {
        let bytes = fs::read(path).map_err(|error| PairDictionaryError::Io(error.to_string()))?;
        Self::from_bytes(&bytes)
    }

    /// Поиск по en-полю (латинское переложение): замена — `entry.ru`.
    pub fn lookup_by_en(&self, normalized_en: &str) -> Option<&PairEntry> {
        self.en_index.lookup(&self.entries, normalized_en)
    }

    /// Поиск по ru-полю (кириллическое переложение): замена — `entry.en`.
    pub fn lookup_by_ru(&self, normalized_ru: &str) -> Option<&PairEntry> {
        self.ru_index.lookup(&self.entries, normalized_ru)
    }

    /// Число пар в словаре.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Всегда `false` — пустой словарь не строится (ошибка чтения даёт `None`).
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Записи словаря (для диагностики и тестов).
    pub fn entries(&self) -> &[PairEntry] {
        &self.entries
    }
}

fn read_u8(bytes: &[u8], cursor: &mut usize) -> Result<u8, PairDictionaryError> {
    let offset = *cursor;
    let byte = *bytes
        .get(offset)
        .ok_or(PairDictionaryError::UnexpectedEof { offset })?;
    *cursor += 1;
    Ok(byte)
}

fn read_u16_le(bytes: &[u8], cursor: &mut usize) -> Result<u16, PairDictionaryError> {
    let low = read_u8(bytes, cursor)? as u16;
    let high = read_u8(bytes, cursor)? as u16;
    Ok(low | (high << 8))
}

fn read_u32_le(bytes: &[u8], cursor: &mut usize) -> Result<u32, PairDictionaryError> {
    let low = read_u16_le(bytes, cursor)? as u32;
    let high = read_u16_le(bytes, cursor)? as u32;
    Ok(low | (high << 16))
}

fn read_string(
    bytes: &[u8],
    cursor: &mut usize,
    length: usize,
) -> Result<String, PairDictionaryError> {
    let offset = *cursor;
    if bytes.len() < offset.saturating_add(length) {
        return Err(PairDictionaryError::UnexpectedEof {
            offset: bytes.len(),
        });
    }
    *cursor += length;
    if length == 0 {
        return Err(PairDictionaryError::EmptyField { offset });
    }
    std::str::from_utf8(&bytes[offset..offset + length])
        .map(str::to_string)
        .map_err(|_| PairDictionaryError::InvalidUtf8 { offset })
}

static PAIR_DICTIONARY: Lazy<Option<PairDictionary>> = Lazy::new(|| {
    // Та же цепочка каталогов и тот же dict_path из конфига, что у
    // en/ru_dict.json (lexicon::dictionary_candidate_paths учитывает
    // dictionaries.dict_path, MYSWITCHER_DICT_DIR, каталоги репозитория,
    // /usr/share и флаг enable_external_dicts).
    let settings = crate::lexicon::current_settings();
    for directory in crate::lexicon::dictionary_candidate_paths(&settings) {
        let path: PathBuf = directory.join(FILE_NAME);
        if let Ok(dictionary) = PairDictionary::load_from_path(&path) {
            return Some(dictionary);
        }
    }
    None
});

/// Глобальный парный словарь, найденный по цепочке путей лексикона.
/// `None`, если файл не найден или повреждён — движок тогда работает без
/// парного словаря (в strict-режиме замен нет вовсе).
pub fn global() -> Option<&'static PairDictionary> {
    PAIR_DICTIONARY.as_ref()
}

/// Принудительно инициализирует глобальный парный словарь (T5.1).
///
/// Вызывается из ленивой инициализации лексикона: en/ru_dict.json и
/// pairs_ru_en.bin читаются одним одноразовым запуском, и к моменту
/// готовности лексикона готова и пара. Поиск уже реализован бинарным
/// поиском по отсортированным индексам (без HashMap на весь файл), поэтому
/// загрузка сводится к одному чтению бинарника и двум сортировкам.
pub(crate) fn preload() {
    Lazy::force(&PAIR_DICTIONARY);
}

#[cfg(test)]
mod tests {
    use super::{
        global, normalize_key, PairDictionary, PairDictionaryConfig, PairDictionaryError,
        PairEntry, FILE_NAME, WEIGHT_SCALE,
    };
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("myswitcher-{name}-{unique}"))
    }

    fn encode(pairs: &[(&str, &str, f32)]) -> Vec<u8> {
        let mut payload = (pairs.len() as u32).to_le_bytes().to_vec();
        for (ru, en, weight) in pairs {
            let ru_bytes = ru.as_bytes();
            let en_bytes = en.as_bytes();
            payload.push(ru_bytes.len() as u8);
            payload.extend_from_slice(ru_bytes);
            payload.push(en_bytes.len() as u8);
            payload.extend_from_slice(en_bytes);
            payload.extend_from_slice(&((weight * WEIGHT_SCALE) as u16).to_le_bytes());
        }
        payload
    }

    fn sample_dictionary() -> PairDictionary {
        PairDictionary::from_entries(vec![
            PairEntry {
                ru: "привет".to_string(),
                en: "ghbdtn".to_string(),
                weight: 8.88,
            },
            PairEntry {
                ru: "руддщ".to_string(),
                en: "hello".to_string(),
                weight: 8.99,
            },
            PairEntry {
                ru: "ещё".to_string(),
                en: "to`".to_string(),
                weight: 8.97,
            },
        ])
    }

    #[test]
    fn parses_stream_and_looks_up_both_ways() {
        let dictionary = sample_dictionary();
        assert_eq!(dictionary.len(), 3);

        let entry = dictionary.lookup_by_en("ghbdtn").expect("en side");
        assert_eq!(entry.ru, "привет");
        assert!((entry.weight - 8.88).abs() < 1e-4);

        let entry = dictionary.lookup_by_ru("руддщ").expect("ru side");
        assert_eq!(entry.en, "hello");
        assert!((entry.weight - 8.99).abs() < 1e-4);

        assert!(dictionary.lookup_by_en("руддщ").is_none());
        assert!(dictionary.lookup_by_ru("ghbdtn").is_none());
    }

    #[test]
    fn lookup_normalizes_case_and_yo() {
        let dictionary = sample_dictionary();

        let entry = dictionary
            .lookup_by_en(&normalize_key("GHBDTN"))
            .expect("upper-case en key");
        assert_eq!(entry.ru, "привет");

        let entry = dictionary
            .lookup_by_ru(&normalize_key("ЕЩЁ"))
            .expect("ё-normalized ru key");
        assert_eq!(entry.en, "to`");

        let entry = dictionary
            .lookup_by_en(&normalize_key("TO`"))
            .expect("backtick en key");
        assert_eq!(entry.ru, "ещё");
    }

    #[test]
    fn duplicate_keys_keep_higher_weight() {
        let dictionary = PairDictionary::from_entries(vec![
            PairEntry {
                ru: "мир".to_string(),
                en: "vbh".to_string(),
                weight: 7.5,
            },
            PairEntry {
                ru: "мираж".to_string(),
                en: "vbhf".to_string(),
                weight: 9.0,
            },
            PairEntry {
                ru: "мирный".to_string(),
                en: "vbh".to_string(),
                weight: 8.0,
            },
        ]);

        let entry = dictionary.lookup_by_en("vbh").expect("deduped key");
        assert_eq!(entry.ru, "мирный");
        assert!((entry.weight - 8.0).abs() < 1e-4);
        assert_eq!(dictionary.len(), 3);
    }

    #[test]
    fn round_trips_through_file() {
        let payload = encode(&[("привет", "ghbdtn", 8.88), ("руддщ", "hello", 8.99)]);
        let dir = temp_dir("pair-dict-file");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(FILE_NAME);
        std::fs::write(&path, &payload).unwrap();

        let dictionary = PairDictionary::load_from_path(&path).unwrap();
        assert_eq!(dictionary.len(), 2);
        assert_eq!(dictionary.lookup_by_en("ghbdtn").unwrap().ru, "привет");
        assert_eq!(dictionary.lookup_by_ru("руддщ").unwrap().en, "hello");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_truncated_streams() {
        let payload = encode(&[("привет", "ghbdtn", 8.88), ("руддщ", "hello", 8.99)]);
        // Срезаем байты на каждом префиксе, кроме полного файла.
        for cut in 0..payload.len() {
            let result = PairDictionary::from_bytes(&payload[..cut]);
            assert!(
                matches!(result, Err(PairDictionaryError::UnexpectedEof { .. })),
                "prefix of {cut} bytes must be rejected as truncated"
            );
        }
        assert!(PairDictionary::from_bytes(&payload).is_ok());
    }

    #[test]
    fn rejects_trailing_bytes_and_bad_count() {
        let mut payload = encode(&[("привет", "ghbdtn", 8.88)]);
        payload.push(0);
        let result = PairDictionary::from_bytes(&payload);
        assert!(matches!(
            result,
            Err(PairDictionaryError::TrailingBytes { .. })
        ));

        // count=2, но данных хватает на одну запись.
        let mut short = encode(&[("привет", "ghbdtn", 8.88)]);
        short[0] = 2;
        assert!(matches!(
            PairDictionary::from_bytes(&short),
            Err(PairDictionaryError::UnexpectedEof { .. })
        ));
    }

    #[test]
    fn rejects_invalid_utf8_and_empty_fields() {
        let mut payload = [
            1u32.to_le_bytes().as_slice(),
            &[3][..],
            &[0xFF, 0xFE, 0xFF][..],
        ]
        .concat();
        payload.extend_from_slice(&[6]);
        payload.extend_from_slice(b"ghbdtn");
        payload.extend_from_slice(&900u16.to_le_bytes());
        assert!(matches!(
            PairDictionary::from_bytes(&payload),
            Err(PairDictionaryError::InvalidUtf8 { .. })
        ));

        let mut empty = [1u32.to_le_bytes().as_slice(), &[0][..]].concat();
        empty.extend_from_slice(&[6]);
        empty.extend_from_slice(b"ghbdtn");
        empty.extend_from_slice(&900u16.to_le_bytes());
        assert!(matches!(
            PairDictionary::from_bytes(&empty),
            Err(PairDictionaryError::EmptyField { .. })
        ));
    }

    #[test]
    fn empty_file_and_header_only_are_valid_but_empty_lookups_fail() {
        let result = PairDictionary::from_bytes(&0u32.to_le_bytes()).unwrap();
        assert_eq!(result.len(), 0);
        assert!(result.lookup_by_en("ghbdtn").is_none());
        assert!(result.lookup_by_ru("руддщ").is_none());
    }

    #[test]
    fn config_defaults_match_task() {
        let config = PairDictionaryConfig::default();
        assert!(config.enabled);
        assert!(!config.strict);
    }

    #[test]
    fn global_finds_bundled_dictionary_with_test_pairs() {
        // Приёмка T2.1: >= 30000 пар, файл в dictionaries/, тестовые пары на месте.
        let dictionary = global().expect("bundled pairs_ru_en.bin must be found");
        assert!(
            dictionary.len() >= 30000,
            "expected >= 30000 pairs, got {}",
            dictionary.len()
        );
        assert_eq!(
            dictionary.lookup_by_en("ghbdtn").expect("ghbdtn pair").ru,
            "привет"
        );
        assert_eq!(
            dictionary.lookup_by_ru("руддщ").expect("руддщ pair").en,
            "hello"
        );
    }
}
