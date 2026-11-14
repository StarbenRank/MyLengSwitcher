//! Ёфикатор: замена «е» → «ё» в общеизвестных русских словах.
//!
//! Словарь `yofikator.json` подбирается той же цепочкой путей, что и
//! словари лексикона (см. [`crate::lexicon::dictionary_candidate_paths`]):
//! сначала `dictionaries.dict_path` из конфига, затем `MYSWITCHER_DICT_DIR`,
//! каталоги `dictionaries` вдоль текущей директории и исполняемого файла и
//! т.д. Если файл не найден или не разбирается, используется встроенный
//! fallback из трёх исторических слов.
//!
//! Сопоставление — точное по токену в нижнем регистре. Слова без
//! общепринятого ё-варианта («всех», «легко», «подъезд») в словарь не
//! входят и потому не трогаются.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use once_cell::sync::Lazy;
use serde::Deserialize;

use crate::lexicon;

/// Имя файла ёфикатора, искомого в каждой директории-кандидате.
const DICT_FILE_NAME: &str = "yofikator.json";

/// Встроенный fallback, когда `yofikator.json` недоступен, — историческая
/// таблица из двух слов.
const FALLBACK_WORDS: &[(&str, &str)] = &[("еще", "ещё"), ("елка", "ёлка")];

#[derive(Debug, Deserialize)]
struct JsonYofikator {
    #[serde(default)]
    words: HashMap<String, String>,
}

/// Курированный корпус «е-форма → ё-форма».
#[derive(Debug)]
struct Yofikator {
    words: HashMap<String, String>,
}

impl Yofikator {
    /// Загружает словарь по стандартной цепочке путей; при отсутствии или
    /// нечитаемости файла — встроенный fallback.
    fn load() -> Self {
        let settings = lexicon::current_settings();
        Self::from_candidates(lexicon::dictionary_candidate_paths(&settings))
    }

    /// Перебирает директории-кандидаты в порядке приоритета и берёт первый
    /// непустой корректный словарь.
    fn from_candidates<I>(candidates: I) -> Self
    where
        I: IntoIterator<Item = PathBuf>,
    {
        for dir in candidates {
            if let Ok(words) = load_dictionary(&dir.join(DICT_FILE_NAME)) {
                // Пустой словарь лишает ёфикации смысла — продолжаем поиск,
                // чтобы файл-заглушка не перекрыл настоящий словарь дальше
                // по цепочке.
                if !words.is_empty() {
                    return Self { words };
                }
            }
        }
        Self::fallback()
    }

    /// Встроенная минимальная таблица (два слова).
    fn fallback() -> Self {
        Self {
            words: FALLBACK_WORDS
                .iter()
                .map(|(from, to)| ((*from).to_string(), (*to).to_string()))
                .collect(),
        }
    }

    fn get(&self, token: &str) -> Option<&str> {
        self.words.get(token).map(String::as_str)
    }
}

static YOFIKATOR: Lazy<Yofikator> = Lazy::new(Yofikator::load);

/// Разбирает один файл `yofikator.json`: `{"words": {"еще": "ещё", ...}}`.
fn load_dictionary(path: &Path) -> Result<HashMap<String, String>, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|error| format!("Failed to read {}: {}", path.display(), error))?;
    let dict: JsonYofikator = serde_json::from_str(&content)
        .map_err(|error| format!("Failed to parse {}: {}", path.display(), error))?;
    Ok(dict.words)
}

/// Заменяет «е» на «ё» в общеизвестных словах (точное совпадение в нижнем
/// регистре).
///
/// Возвращает `None` для слов без общепринятого ё-варианта, для токенов
/// другого языка и для всего, что не является точным ключом словаря.
pub fn yoficate(token: &str) -> Option<String> {
    YOFIKATOR.get(token).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::{load_dictionary, yoficate, Yofikator, DICT_FILE_NAME, FALLBACK_WORDS};
    use crate::lexicon::{dictionary_candidate_paths, LexiconSettings};
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_dir(name: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("myswitcher-yo-{name}-{unique}"))
    }

    /// Приёмочные примеры плюс самые частотные карты (существенно больше 20 слов).
    #[test]
    fn yoficates_frequent_words() {
        let cases = [
            ("еще", "ещё"),
            ("идет", "идёт"),
            ("елка", "ёлка"),
            ("шел", "шёл"),
            ("пошел", "пошёл"),
            ("пришел", "пришёл"),
            ("нашел", "нашёл"),
            ("дает", "даёт"),
            ("даешь", "даёшь"),
            ("идешь", "идёшь"),
            ("идем", "идём"),
            ("живет", "живёт"),
            ("берет", "берёт"),
            ("несет", "несёт"),
            ("ведет", "ведёт"),
            ("ждет", "ждёт"),
            ("найдет", "найдёт"),
            ("поймет", "поймёт"),
            ("возьмет", "возьмёт"),
            ("пойдет", "пойдёт"),
            ("придет", "придёт"),
            ("зайдет", "зайдёт"),
            ("войдет", "войдёт"),
            ("сойдет", "сойдёт"),
            ("пройдет", "пройдёт"),
            ("черный", "чёрный"),
            ("тяжелый", "тяжёлый"),
            ("легкий", "лёгкий"),
            ("темный", "тёмный"),
            ("надежный", "надёжный"),
            ("четко", "чётко"),
            ("ребенок", "ребёнок"),
            ("счет", "счёт"),
            ("учет", "учёт"),
            ("отчет", "отчёт"),
            ("подъем", "подъём"),
            ("объем", "объём"),
            ("прием", "приём"),
            ("днем", "днём"),
            ("причем", "причём"),
            ("поперек", "поперёк"),
        ];
        for (from, to) in cases {
            assert_eq!(yoficate(from).as_deref(), Some(to), "failed for {from:?}");
        }
    }

    #[test]
    fn leaves_words_without_yo_variant_untouched() {
        for token in [
            "привет",
            "вера",
            "подъезд",
            "всех",
            "всем",
            "всего",
            "может",
            "легко",
            "весело",
            "вышел",
            "приехал",
            "идут",
            "дома",
            "пример",
            "текст",
            "money",
        ] {
            assert_eq!(yoficate(token), None, "token {token:?} must not be touched");
        }
    }

    /// Грамматические омонимы (аудит C32): е-форма может быть валидной
    /// словоформой другого слова или другой граммемы, поэтому безусловная
    /// ёфикация портила бы корректный текст («она села» → «она сёла»,
    /// «свет звезды» → «свет звёзды», «все люди» → «всё люди»). Такие ключи
    /// исключены из словаря и должны оставаться нетронутыми.
    #[test]
    fn skips_grammatical_homonyms() {
        for token in [
            "все",    // им. п. мн. ч. «весь»: «все люди»
            "села",   // прош. время «сесть»: «она села»; род. п. «села́»
            "осел",   // прош. время «осесть»: «ил осел на дне»
            "звезды", // род. п. ед. ч. «звезды́»: «свет звезды»
            "пчелы",  // род. п. ед. ч. «пчелы́»: «укус пчелы»
            "озера",  // род. п. ед. ч. «озера́»
            "ведра",  // род. п. ед. ч. «ведра́»
            "ребра",  // род. п. ед. ч. «ребра́»: «перелом ребра»
            "щеки",   // род. п. ед. ч. «щеки́»
            "березы", // род. п. «берёзы» набирается без ё (список C32)
            "свеклы", // род. п. «свёклы» набирается без ё (список C32)
            "счета",  // им. п. мн. ч. «счета́»: «счета выставлены»
            "почем",  // нареч. «почем» (разг.): «почем зря»
        ] {
            assert_eq!(yoficate(token), None, "token {token:?} must not be touched");
        }
    }

    #[test]
    fn requires_exact_lowercase_match() {
        // Подстроки и производные слова не ёфицируются — только точное совпадение.
        assert_eq!(yoficate("ещерка"), None);
        assert_eq!(yoficate("вселенная"), None);
        assert_eq!(yoficate("ежевика"), None);
        // Токен в верхнем регистре не является ключом: build_candidate
        // приводит seed к нижнему регистру до вызова ёфикатора.
        assert_eq!(yoficate("ЕЩЕ"), None);
        // Уже ёфицированное слово не меняется.
        assert_eq!(yoficate("ещё"), None);
    }

    #[test]
    fn dictionary_file_is_reached_through_candidate_chain() {
        let chain = dictionary_candidate_paths(&LexiconSettings::default());
        let dir = chain
            .iter()
            .find(|dir| dir.join(DICT_FILE_NAME).is_file())
            .expect("yofikator.json должен находиться по стандартной цепочке путей");
        let words = load_dictionary(&dir.join(DICT_FILE_NAME)).expect("словарь разбирается");
        assert!(
            words.len() >= 300,
            "ожидался курируемый корпус ~300 слов, получено {}",
            words.len()
        );
        for (from, to) in &words {
            assert!(!from.contains('ё'), "ключ {from:?} должен быть е-формой");
            assert!(to.contains('ё'), "значение {to:?} должно содержать ё");
            assert_eq!(
                *from,
                to.replace('ё', "е"),
                "пара {from}->{to} несогласована"
            );
        }
    }

    #[test]
    fn custom_dictionary_is_taken_from_first_candidate() {
        let dir = temp_dir("custom");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("yofikator.json"),
            r#"{"words":{"желудь":"жёлудь"}}"#,
        )
        .unwrap();

        let yofikator = Yofikator::from_candidates([dir.clone()]);
        assert_eq!(yofikator.get("желудь"), Some("жёлудь"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_candidates_fall_back_to_builtin_words() {
        let yofikator = Yofikator::from_candidates(std::iter::empty::<PathBuf>());
        for (from, to) in FALLBACK_WORDS {
            assert_eq!(yofikator.get(from), Some(*to));
        }
        assert_eq!(yofikator.get("привет"), None);
    }

    #[test]
    fn broken_or_empty_dictionary_files_are_skipped() {
        let broken = temp_dir("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("yofikator.json"), "{ not json").unwrap();

        let empty = temp_dir("empty");
        fs::create_dir_all(&empty).unwrap();
        fs::write(empty.join("yofikator.json"), r#"{"words":{}}"#).unwrap();

        let good = temp_dir("good");
        fs::create_dir_all(&good).unwrap();
        fs::write(
            good.join("yofikator.json"),
            r#"{"words":{"свекор":"свёкор"}}"#,
        )
        .unwrap();

        // Сломанный и пустой файлы пропускаются, поиск продолжается по цепочке.
        let dirs = [broken, empty, good];
        let yofikator = Yofikator::from_candidates(dirs.iter().cloned());
        assert_eq!(yofikator.get("свекор"), Some("свёкор"));
        assert_eq!(yofikator.get("привет"), None);

        for dir in &dirs {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn load_dictionary_rejects_missing_file() {
        let dir = temp_dir("missing");
        fs::create_dir_all(&dir).unwrap();
        assert!(load_dictionary(&dir.join("yofikator.json")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
