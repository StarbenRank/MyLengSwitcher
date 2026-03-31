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
    if token.is_empty() {
        return CasePattern::Lower;
    }

    let graphemes: Vec<&str> = UnicodeSegmentation::graphemes(token, true).collect();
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
