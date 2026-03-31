use crate::models::Layout;

const EN_TO_RU: &[(char, char)] = &[
    ('`', 'ё'),
    ('q', 'й'),
    ('w', 'ц'),
    ('e', 'у'),
    ('r', 'к'),
    ('t', 'е'),
    ('y', 'н'),
    ('u', 'г'),
    ('i', 'ш'),
    ('o', 'щ'),
    ('p', 'з'),
    ('[', 'х'),
    (']', 'ъ'),
    ('a', 'ф'),
    ('s', 'ы'),
    ('d', 'в'),
    ('f', 'а'),
    ('g', 'п'),
    ('h', 'р'),
    ('j', 'о'),
    ('k', 'л'),
    ('l', 'д'),
    (';', 'ж'),
    ('\'', 'э'),
    ('z', 'я'),
    ('x', 'ч'),
    ('c', 'с'),
    ('v', 'м'),
    ('b', 'и'),
    ('n', 'т'),
    ('m', 'ь'),
    (',', 'б'),
    ('.', 'ю'),
];

pub fn map_char(ch: char, target: Layout) -> char {
    let lower = ch.to_lowercase().next().unwrap_or(ch);
    let mapped = match target {
        Layout::Ru => EN_TO_RU
            .iter()
            .find_map(|(left, right)| (*left == lower).then_some(*right))
            .unwrap_or(ch),
        Layout::EnUs => EN_TO_RU
            .iter()
            .find_map(|(left, right)| (*right == lower).then_some(*left))
            .unwrap_or(ch),
    };

    if ch.is_uppercase() {
        mapped.to_uppercase().next().unwrap_or(mapped)
    } else {
        mapped
    }
}

pub fn remap_token(token: &str, target: Layout) -> String {
    token.chars().map(|ch| map_char(ch, target)).collect()
}

pub fn has_latin(token: &str) -> bool {
    token.chars().any(|ch| ch.is_ascii_alphabetic())
}

pub fn has_cyrillic(token: &str) -> bool {
    token
        .chars()
        .any(|ch| matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё'))
}

pub fn has_mixed_script(token: &str) -> bool {
    has_latin(token) && has_cyrillic(token)
}

pub fn dominant_layout(token: &str) -> Option<Layout> {
    let latin = token.chars().filter(|ch| ch.is_ascii_alphabetic()).count();
    let cyrillic = token
        .chars()
        .filter(|ch| matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё'))
        .count();

    match latin.cmp(&cyrillic) {
        std::cmp::Ordering::Greater if latin > 0 => Some(Layout::EnUs),
        std::cmp::Ordering::Less => Some(Layout::Ru),
        _ => None,
    }
}

pub fn alphabetic_len(token: &str) -> usize {
    token
        .chars()
        .filter(|ch| ch.is_ascii_alphabetic() || matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё'))
        .count()
}

pub fn script_match_bonus(token: &str, layout: Layout) -> f32 {
    // P2 FIX: Смешанная раскладка больше не блокируется полностью
    // Вместо -1.4 используем дифференцированный штраф:
    // - Короткие токены (≤4 символов): -0.3 (мягкий штраф)
    // - Длинные токены (>4 символов): -0.7 (умеренный штраф)
    if has_mixed_script(token) {
        let alpha_len = alphabetic_len(token);
        if alpha_len <= 4 {
            return -0.3; // Мягкий штраф для коротких смешанных токенов
        } else {
            return -0.7; // Умеренный штраф для длинных смешанных токенов
        }
    }

    if has_latin(token) && !has_cyrillic(token) {
        return if layout == Layout::EnUs { 0.8 } else { -0.9 };
    }

    if has_cyrillic(token) && !has_latin(token) {
        return if layout == Layout::Ru { 0.8 } else { -0.9 };
    }

    0.0
}
