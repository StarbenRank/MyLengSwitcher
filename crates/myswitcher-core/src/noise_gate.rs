//! Regex-гейт шума (паритет Caramba).
//!
//! Caramba перед словарным путём пропускает токен через «гейт шума»:
//! слово с ≥8 значимыми байтами (>0xBF — старшие байты кириллицы в
//! UTF-8), совпавшее хотя бы с одним из паттернов-детекторов, считается
//! шумом (аббревиатура, артикул, цифро-буквенная смесь, QWERTY-мусор)
//! и не заменяется. Единственный числовой порог гейта — байтовый.

use once_cell::sync::Lazy;
use regex::Regex;

/// Настройки гейта шума (`[engine.noise_gate]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoiseGateConfig {
    /// Гейт шума включён: шумные токены получают `Keep` с причиной
    /// `NoiseGate` до словаря/скоринга.
    pub enabled: bool,
}

impl Default for NoiseGateConfig {
    fn default() -> Self {
        // Дефолт T2.2 — гейт включён (как в Caramba, гейт всегда в цепочке).
        Self { enabled: true }
    }
}

/// Единственный числовой порог гейта: при меньшем числе
/// значимых байтов слово гарантированно не шум.
const SIGNIFICANT_BYTES_THRESHOLD: usize = 8;

/// Паттерны-детекторы шума (как в Caramba).
///
/// Примечание: базовый корпус — 11 паттернов; дополнительно включён
/// `^[A-Z][a-z…]+$` (инициалы «Ivanov.») 12-м. Под байтовым порогом он
/// инертен (как и прочие якорные паттерны с ASCII-алфавитом: полный
/// матч такого паттерна не содержит байтов >0xBF), то есть не меняет
/// вердикты относительно корпуса из 11.
/// Источник пунктуационного паттерна: нужен отдельно, чтобы не считать
/// одиночные знаки препинания внутри естественных кириллических слов/фраз
/// («по-русски», «что-нибудь», «привет, мир») шумом.
const PUNCTUATION_PATTERN_SOURCE: &str = r"[[:punct:]]+";

const NOISE_PATTERN_SOURCES: &[&str] = &[
    // Цифровые последовательности (номера, артикулы).
    r"\d+",
    // Пунктуационный мусор.
    PUNCTUATION_PATTERN_SOURCE,
    // Латиница внутри «кириллического» токена.
    r"[a-z]+",
    r"[A-Z]+",
    // Инициалы: «Ivanov.».
    r"^[A-Z][a-z\[\];',.]+$",
    // Инициалы через слэши: «A/B/Cedric».
    r"^[A-Z]/[A-Z]/[A-Z][a-z\[\];',.]+$",
    // Цифро-буквенные смеси: «12abc34».
    r"[0123456789]+[a-zA-Z]+[0123456789]+",
    // Произвольный символ + заглавная латинская.
    r"^.{1}[A-Z]{1}",
    // Инициалы с клавиатурным префиксом: ek/gun/gth/ghjcg — это «про»-подобные
    // приставки, набранные в EN-раскладке.
    r"^([A-Za-z<]|ek|gun|gth|ghjcg|Ek|Gth|Ghjcg)/[A-Z][a-z\[\];',.]+$",
    // Хвост из заглавных латинских после ≥2 любых символов.
    r"^.{2,}[A-Z]+",
    // Эмотивный хвост: «word!!!».
    r"^[a-zA-Z]+[!?]+$",
    // QWERTY-мусор: символы трёх основных рядов клавиатуры + хвост !?/.
    r#"^[QWERTYUIOP{}ASDFGHJKL":|ZXCVBNM<>?]+[!?/]*$"#,
];

static NOISE_PATTERNS: Lazy<Vec<Regex>> = Lazy::new(|| {
    NOISE_PATTERN_SOURCES
        .iter()
        .map(|pattern| Regex::new(pattern).expect("noise gate pattern must compile"))
        .collect()
});

/// Число «значимых» байтов (>0xBF). В UTF-8 это по одному старшему байту
/// на каждую кириллическую букву (D0/D1/D2/D3), тогда как латиница и
/// пунктуация таких байтов не имеют — то есть порог эквивалентен
/// «кириллических букв ≥ 8».
pub fn significant_byte_count(word: &str) -> usize {
    word.bytes().filter(|byte| *byte > 0xBF).count()
}

/// Естественное кириллическое слово/фраза с одиночными знаками препинания
/// между буквами («по-русски», «что-нибудь», «привет, мир»): такие токены
/// не должны отбрасываться пунктуационным паттерном. Серии пунктуации
/// («проверка...»), цифры, латиница и смешанные скрипты сюда не попадают и
/// по-прежнему гейтятся.
fn is_punctuated_natural_cyrillic(word: &str) -> bool {
    let mut has_letter = false;
    let mut punctuation_run = 0usize;
    for ch in word.chars() {
        if matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё') {
            has_letter = true;
            punctuation_run = 0;
        } else if ch.is_whitespace() {
            punctuation_run = 0;
        } else if matches!(
            ch,
            '-' | '\'' | ',' | '.' | '!' | '?' | ':' | ';' | '(' | ')' | '"' | '«' | '»'
        ) {
            punctuation_run += 1;
            if punctuation_run >= 2 {
                return false;
            }
        } else {
            return false;
        }
    }
    has_letter
}

/// Гейт шума Caramba: слово считается шумом и не должно заменяться, если
/// значимых (кириллических) байтов не меньше 8 И оно совпало хотя бы с
/// одним паттерном-детектором. Порядок проверок: сначала
/// байтовый порог (при промахе — сразу false), потом regex.
pub fn is_noise_word(word: &str) -> bool {
    // C++-мост передаёт в гейт trim-нутую UTF-8 строку
    // (strlen → from_utf8 → trim).
    let word = word.trim();
    if significant_byte_count(word) < SIGNIFICANT_BYTES_THRESHOLD {
        return false;
    }
    let natural_punctuated = is_punctuated_natural_cyrillic(word);
    NOISE_PATTERNS.iter().any(|regex| {
        if natural_punctuated && regex.as_str() == PUNCTUATION_PATTERN_SOURCE {
            return false;
        }
        regex.is_match(word)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Находит скомпилированный паттерн по его исходнику — для изоляции
    /// классов паттернов в тестах.
    fn pattern(source: &str) -> &Regex {
        NOISE_PATTERN_SOURCES
            .iter()
            .zip(NOISE_PATTERNS.iter())
            .find(|(candidate, _)| **candidate == source)
            .map(|(_, regex)| regex)
            .expect("pattern source must exist in NOISE_PATTERN_SOURCES")
    }

    #[test]
    fn significant_byte_count_and_threshold_gate() {
        // Каждая кириллическая буква в UTF-8 даёт один старший байт >0xBF.
        assert_eq!(significant_byte_count("привет"), 6);
        assert_eq!(significant_byte_count("проверка"), 8);
        assert_eq!(significant_byte_count("Ёёлка"), 5);
        assert_eq!(significant_byte_count("hello"), 0);
        assert_eq!(significant_byte_count("привет123"), 6);
        assert_eq!(significant_byte_count(""), 0);

        // Меньше 8 значимых байтов — гейт всегда false, даже при совпадении
        // паттерна.
        assert!(significant_byte_count("привет") < SIGNIFICANT_BYTES_THRESHOLD);
        assert!(!is_noise_word("привет123"));
        assert!(!is_noise_word("привет!!!"));
        assert!(!is_noise_word("hello!!!"));
    }

    #[test]
    fn regex_classes_match_noise_patterns() {
        // Класс `\d+`: артикул/номер внутри длинного кириллического токена.
        assert!(pattern(r"\d+").is_match("123"));
        assert!(is_noise_word("проверка123"));

        // Класс `[[:punct:]]+`.
        assert!(pattern(r"[[:punct:]]+").is_match("..."));
        assert!(is_noise_word("проверка..."));

        // Класс `[a-z]+`.
        assert!(pattern(r"[a-z]+").is_match("hello"));
        assert!(is_noise_word("проверкаhello"));

        // Класс `[A-Z]+` (и `^.{2,}[A-Z]+`: длинное начало + заглавный хвост).
        assert!(pattern(r"[A-Z]+").is_match("ABC"));
        assert!(pattern(r"^.{2,}[A-Z]+").is_match("приветWORLD"));
        assert!(is_noise_word("проверкаABC"));

        // Класс `[0123456789]+[a-zA-Z]+[0123456789]+`.
        assert!(pattern(r"[0123456789]+[a-zA-Z]+[0123456789]+").is_match("12abc34"));
        assert!(is_noise_word("проверка12abc34"));

        // Класс `^.{1}[A-Z]{1}`: `.` юникодный — матчит кириллицу, поэтому
        // класс достижим под байтовым порогом.
        assert!(pattern(r"^.{1}[A-Z]{1}").is_match("ПAроверка"));
        assert!(is_noise_word("ПAроверка"));
    }

    #[test]
    fn anchored_ascii_patterns_never_reach_gate() {
        // Класс `^[A-Z][a-z…]+$`: инициалы «Ivanov.».
        assert!(pattern(r"^[A-Z][a-z\[\];',.]+$").is_match("Ivanov."));
        // Сам по себе якорный ASCII-матч не проходит байтовый порог гейта.
        assert!(!is_noise_word("Ivanov."));

        // Класс `^[A-Z]/[A-Z]/[A-Z][a-z…]+$`.
        assert!(pattern(r"^[A-Z]/[A-Z]/[A-Z][a-z\[\];',.]+$").is_match("A/B/Cedric"));
        // Сам по себе якорный ASCII-матч не проходит байтовый порог гейта.
        assert!(!is_noise_word("A/B/Cedric"));

        // Класс `^([A-Za-z<]|ek|gun|gth|ghjcg|Ek|Gth|Ghjcg)/[A-Z][a-z…]+$`.
        let source = r"^([A-Za-z<]|ek|gun|gth|ghjcg|Ek|Gth|Ghjcg)/[A-Z][a-z\[\];',.]+$";
        assert!(pattern(source).is_match("ek/Borts"));
        assert!(pattern(source).is_match("Gth/Borts"));
        // Сам по себе якорный ASCII-матч не проходит байтовый порог гейта.
        assert!(!is_noise_word("ek/Borts"));

        // Класс `^[a-zA-Z]+[!?]+$`.
        assert!(pattern(r"^[a-zA-Z]+[!?]+$").is_match("hello!!!"));
        // Сам по себе якорный ASCII-матч не проходит байтовый порог гейта.
        assert!(!is_noise_word("hello!!!"));
    }

    #[test]
    fn qwerty_rows_junk_matches_pattern() {
        // Класс `^[QWERTYUIOP{}ASDFGHJKL":|ZXCVBNM<>?]+[!?/]*$`.
        let source = r#"^[QWERTYUIOP{}ASDFGHJKL":|ZXCVBNM<>?]+[!?/]*$"#;
        assert!(pattern(source).is_match("QWERTY"));
        assert!(pattern(source).is_match("QWERTY!?/"));
        assert!(!pattern(source).is_match("asdfghjkl;"));
        // Якорный ASCII-класс не матчит кириллицу и не проходит байтовый
        // порог: QWERTY-мусор из кириллицы (ЙЦУКЕНГШЩ) остаётся на
        // словарном/скоринговом пути, как в Caramba.
        assert!(!is_noise_word("ЙЦУКЕНГШЩ"));
    }

    #[test]
    fn normal_words_pass_the_gate() {
        // Обычные кириллические слова (даже длинные) не совпадают ни с одним
        // паттерном — гейт их пропускает.
        assert!(!is_noise_word("проверка"));
        assert!(!is_noise_word("приветствие"));
        assert!(!is_noise_word("Проверкапроходит"));
        assert!(!is_noise_word("ёжиктесёт"));

        // У латиницы нет байтов >0xBF — гейт не действует.
        assert!(!is_noise_word("Hello"));
        assert!(!is_noise_word("HELLO123"));
    }

    #[test]
    fn whitespace_trim_and_empty_token_are_not_noise() {
        // C++-мост передаёт в гейт trim-нутую строку.
        assert!(is_noise_word("  проверка123  "));
        assert!(!is_noise_word(""));
        assert!(!is_noise_word("   "));
    }

    #[test]
    fn punctuated_cyrillic_words_and_phrases_are_not_noise() {
        // M4: валидные длинные кириллические слова с дефисом и фразы с
        // одиночной пунктуацией не должны блокироваться пунктуационным
        // паттерном.
        for word in [
            "по-русски",
            "что-нибудь",
            "привет, мир",
            "Привет, мир!",
            "(проверка)",
        ] {
            assert!(!is_noise_word(word), "{word} must not be noise");
        }

        // Прежняя защита сохранена: серии пунктуации и грязные смеси —
        // по-прежнему шум; одиночная пунктуация не отменяет цифры/латиницу.
        assert!(is_noise_word("проверка..."));
        assert!(is_noise_word("проверка--тест"));
        assert!(is_noise_word("проверка-123"));
        assert!(is_noise_word("по-русскиhello"));
        assert!(is_noise_word("привет, мир123"));
    }
}
