use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasePattern {
    Lower,
    Upper,
    Title,
    DoubleCaps,
    Mixed,
}

pub fn detect_pattern(token: &str) -> CasePattern {
    // Учитываем только буквенные графемы: пунктуация (и прочие не-буквы)
    // внутри токена не влияет на классификацию. Иначе «слово,» или
    // «h,jctfq.» попадают в Mixed, а через classify_token — в MixedScript,
    // и конвертация блокируется на пустом месте.
    let graphemes: Vec<&str> = UnicodeSegmentation::graphemes(token, true)
        .filter(|item| item.chars().any(char::is_alphabetic))
        .collect();

    if graphemes.is_empty() {
        return CasePattern::Lower;
    }

    let upper = graphemes
        .iter()
        .filter(|item| item.chars().all(|ch| ch.is_uppercase()))
        .count();
    let lower = graphemes
        .iter()
        .filter(|item| item.chars().all(|ch| ch.is_lowercase()))
        .count();

    if upper == graphemes.len() {
        return CasePattern::Upper;
    }

    if lower == graphemes.len() {
        return CasePattern::Lower;
    }

    let first_upper = graphemes
        .first()
        .map(|item| item.chars().all(|ch| ch.is_uppercase()))
        .unwrap_or(false);
    let second_upper = graphemes
        .get(1)
        .map(|item| item.chars().all(|ch| ch.is_uppercase()))
        .unwrap_or(false);
    let rest_lower = graphemes
        .iter()
        .skip(2)
        .all(|item| item.chars().all(|ch| ch.is_lowercase()));

    if first_upper
        && !second_upper
        && graphemes
            .iter()
            .skip(1)
            .all(|item| item.chars().all(|ch| ch.is_lowercase()))
    {
        return CasePattern::Title;
    }

    if first_upper && second_upper && rest_lower {
        return CasePattern::DoubleCaps;
    }

    CasePattern::Mixed
}

fn title_case(token: &str) -> String {
    let mut graphemes = UnicodeSegmentation::graphemes(token, true);
    let Some(first) = graphemes.next() else {
        return String::new();
    };

    let mut result = first.to_uppercase();
    for rest in graphemes {
        result.push_str(&rest.to_lowercase());
    }
    result
}

pub fn apply_case_pattern(source: &str, corrected: &str) -> String {
    match detect_pattern(source) {
        CasePattern::Lower => corrected.to_lowercase(),
        CasePattern::Upper => corrected.to_uppercase(),
        CasePattern::Title | CasePattern::DoubleCaps => title_case(corrected),
        CasePattern::Mixed => corrected.to_string(),
    }
}

pub fn case_changed(source: &str, corrected: &str) -> bool {
    source != corrected && source.to_lowercase() == corrected.to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::{detect_pattern, CasePattern};

    #[test]
    fn punctuation_does_not_make_token_mixed() {
        // Пунктуация в токене не влияет на классификацию: буквенная часть
        // определяет регистр целиком.
        assert_eq!(detect_pattern("слово,"), CasePattern::Lower);
        assert_eq!(detect_pattern("слово."), CasePattern::Lower);
        assert_eq!(detect_pattern("(слово)"), CasePattern::Lower);
        assert_eq!(detect_pattern(",слово"), CasePattern::Lower);
        // Типичный wrong-layout токен с запятой и точкой (б/ю на EN-раскладке).
        assert_eq!(detect_pattern("h,jctfq."), CasePattern::Lower);
    }

    #[test]
    fn letter_patterns_are_preserved() {
        assert_eq!(detect_pattern("привет"), CasePattern::Lower);
        assert_eq!(detect_pattern("ПРИВЕТ"), CasePattern::Upper);
        assert_eq!(detect_pattern("Привет"), CasePattern::Title);
        assert_eq!(detect_pattern("HEllo"), CasePattern::DoubleCaps);
        // Смешение регистров в самих буквах по-прежнему Mixed.
        assert_eq!(detect_pattern("пРивет"), CasePattern::Mixed);
    }

    #[test]
    fn leading_punctuation_does_not_hide_title_case() {
        // Первая буквенная графема, а не первый символ токена.
        assert_eq!(detect_pattern(".Привет"), CasePattern::Title);
        assert_eq!(detect_pattern("\"ПРИВЕТ\""), CasePattern::Upper);
    }

    #[test]
    fn token_without_letters_is_lower() {
        // Небуквенные токены (пунктуация, цифры) без регистра — Lower,
        // как и пустой токен.
        assert_eq!(detect_pattern(","), CasePattern::Lower);
        assert_eq!(detect_pattern("123"), CasePattern::Lower);
        assert_eq!(detect_pattern(""), CasePattern::Lower);
    }
}
