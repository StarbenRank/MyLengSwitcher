//! Regex-гейт шума (T2.2, parity Caramba — реверс §3.3, FUN_14009e320).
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

/// Единственный числовой порог гейта (реверс §3.3): при меньшем числе
/// значимых байтов слово гарантированно не шум.
const SIGNIFICANT_BYTES_THRESHOLD: usize = 8;

/// Паттерны-детекторы шума, снятые из `.rdata` бинарника Caramba
/// (VA 140a3a98e–140a3ab94, реверс §3.3).
///
/// Примечание: RE-док описывает корпус из 11 паттернов; задача T2.2 и план
/// дополнительно перечисляют `^[A-Z][a-z…]+$` (инициалы «Ivanov.») — он
/// включён 12-м. Под байтовым порогом он инертен (как и прочие якорные
/// паттерны с ASCII-алфавитом: полный матч такого паттерна не содержит
/// байтов >0xBF), то есть не меняет вердикты относительно корпуса из 11.
const NOISE_PATTERN_SOURCES: &[&str] = &[
    // Цифровые последовательности (номера, артикулы).
    r"\d+",
    // Пунктуационный мусор.
    r"[[:punct:]]+",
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

/// Гейт шума Caramba: слово считается шумом и не должно заменяться, если
/// значимых (кириллических) байтов не меньше 8 И оно совпало хотя бы с
/// одним паттерном-детектором. Порядок проверок — как в реверсе: сначала
/// байтовый порог (при промахе — сразу false), потом regex.
pub fn is_noise_word(word: &str) -> bool {
    // Реверс §3.3: C++-мост передаёт в гейт trim-нутую UTF-8 строку
    // (FUN_140031b90: strlen → from_utf8 → trim → FUN_14009e320).
    let word = word.trim();
    if significant_byte_count(word) < SIGNIFICANT_BYTES_THRESHOLD {
        return false;
    }
    NOISE_PATTERNS.iter().any(|regex| regex.is_match(word))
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
    fn significant_byte_count_counts_cyrillic_letters() {
        // Каждая кириллическая буква в UTF-8 даёт один старший байт >0xBF.
        assert_eq!(significant_byte_count("привет"), 6);
        assert_eq!(significant_byte_count("проверка"), 8);
        assert_eq!(significant_byte_count("Ёёлка"), 5);
        assert_eq!(significant_byte_count("hello"), 0);
        assert_eq!(significant_byte_count("привет123"), 6);
        assert_eq!(significant_byte_count(""), 0);
    }

    #[test]
    fn threshold_requires_at_least_eight_significant_bytes() {
        // Меньше 8 значимых байтов — гейт всегда false, даже при совпадении
        // паттерна.
        assert!(significant_byte_count("привет") < SIGNIFICANT_BYTES_THRESHOLD);
        assert!(!is_noise_word("привет123"));
        assert!(!is_noise_word("привет!!!"));
        assert!(!is_noise_word("hello!!!"));
    }

    #[test]
    fn digits_inside_cyrillic_word_are_noise() {
        // Класс `\d+`: артикул/номер внутри длинного кириллического токена.
        assert!(pattern(r"\d+").is_match("123"));
        assert!(is_noise_word("проверка123"));
    }

    #[test]
    fn punctuation_tail_is_noise() {
        // Класс `[[:punct:]]+`.
        assert!(pattern(r"[[:punct:]]+").is_match("..."));
        assert!(is_noise_word("проверка..."));
    }

    #[test]
    fn lowercase_latin_inside_cyrillic_word_is_noise() {
        // Класс `[a-z]+`.
        assert!(pattern(r"[a-z]+").is_match("hello"));
        assert!(is_noise_word("проверкаhello"));
    }

    #[test]
    fn uppercase_latin_inside_cyrillic_word_is_noise() {
        // Класс `[A-Z]+` (и `^.{2,}[A-Z]+`: длинное начало + заглавный хвост).
        assert!(pattern(r"[A-Z]+").is_match("ABC"));
        assert!(pattern(r"^.{2,}[A-Z]+").is_match("приветWORLD"));
        assert!(is_noise_word("проверкаABC"));
    }

    #[test]
    fn capitalized_abbreviation_is_noise() {
        // Класс `^[A-Z][a-z…]+$`: инициалы «Ivanov.».
        assert!(pattern(r"^[A-Z][a-z\[\];',.]+$").is_match("Ivanov."));
        // Сам по себе якорный ASCII-матч не проходит байтовый порог гейта.
        assert!(!is_noise_word("Ivanov."));
    }

    #[test]
    fn slash_initials_are_noise() {
        // Класс `^[A-Z]/[A-Z]/[A-Z][a-z…]+$`.
        assert!(pattern(r"^[A-Z]/[A-Z]/[A-Z][a-z\[\];',.]+$").is_match("A/B/Cedric"));
        // Сам по себе якорный ASCII-матч не проходит байтовый порог гейта.
        assert!(!is_noise_word("A/B/Cedric"));
    }

    #[test]
    fn digit_letter_digit_mix_is_noise() {
        // Класс `[0123456789]+[a-zA-Z]+[0123456789]+`.
        assert!(pattern(r"[0123456789]+[a-zA-Z]+[0123456789]+").is_match("12abc34"));
        assert!(is_noise_word("проверка12abc34"));
    }

    #[test]
    fn second_char_capital_is_noise() {
        // Класс `^.{1}[A-Z]{1}`: `.` юникодный — матчит кириллицу, поэтому
        // класс достижим под байтовым порогом.
        assert!(pattern(r"^.{1}[A-Z]{1}").is_match("ПAроверка"));
        assert!(is_noise_word("ПAроверка"));
    }

    #[test]
    fn keyboard_prefix_initials_are_noise() {
        // Класс `^([A-Za-z<]|ek|gun|gth|ghjcg|Ek|Gth|Ghjcg)/[A-Z][a-z…]+$`.
        let source = r"^([A-Za-z<]|ek|gun|gth|ghjcg|Ek|Gth|Ghjcg)/[A-Z][a-z\[\];',.]+$";
        assert!(pattern(source).is_match("ek/Borts"));
        assert!(pattern(source).is_match("Gth/Borts"));
        // Сам по себе якорный ASCII-матч не проходит байтовый порог гейта.
        assert!(!is_noise_word("ek/Borts"));
    }

    #[test]
    fn bang_tail_is_noise() {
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
    fn normal_cyrillic_words_pass_the_gate() {
        // Обычные кириллические слова (даже длинные) не совпадают ни с одним
        // паттерном — гейт их пропускает.
        assert!(!is_noise_word("проверка"));
        assert!(!is_noise_word("приветствие"));
        assert!(!is_noise_word("Проверкапроходит"));
        assert!(!is_noise_word("ёжиктесёт"));
    }

    #[test]
    fn latin_words_never_reach_the_gate() {
        // У латиницы нет байтов >0xBF — гейт не действует.
        assert!(!is_noise_word("Hello"));
        assert!(!is_noise_word("HELLO123"));
    }

    #[test]
    fn gate_trims_whitespace_like_reverse_bridge() {
        // C++-мост передаёт в гейт trim-нутую строку.
        assert!(is_noise_word("  проверка123  "));
    }

    #[test]
    fn empty_token_is_not_noise() {
        assert!(!is_noise_word(""));
        assert!(!is_noise_word("   "));
    }
}
