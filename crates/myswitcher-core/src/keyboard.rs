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
    let mapped = match &target {
        Layout::Ru => EN_TO_RU
            .iter()
            .find_map(|(left, right)| (*left == lower).then_some(*right))
            .unwrap_or(ch),
        Layout::EnUs => EN_TO_RU
            .iter()
            .find_map(|(left, right)| (*right == lower).then_some(*left))
            .unwrap_or(ch),
        Layout::Other(_) => ch,
    };

    if ch.is_uppercase() {
        mapped.to_uppercase().next().unwrap_or(mapped)
    } else {
        mapped
    }
}

pub fn remap_token(token: &str, target: Layout) -> String {
    token
        .chars()
        .map(|ch| map_char(ch, target.clone()))
        .collect()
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

/// Ряды qwerty (EN) для проверки соседства клавиш.
const QWERTY_ROWS: &[&str] = &["qwertyuiop", "asdfghjkl", "zxcvbnm"];

/// Ряды йцукен (RU) для проверки соседства клавиш.
const YCUKEN_ROWS: &[&str] = &["йцукенгшщзхъ", "фывапролджэ", "ячсмитьбю"];

/// Соседние ли клавиши: сосед в том же ряду (±1) либо клавиша с тем же
/// индексом в соседнем ряду. Аппроксимация геометрии клавиатуры, которой
/// достаточно для приоритизации опечаток (T2.5): буквы из разных скриптов
/// соседями не считаются.
pub fn chars_adjacent(left: char, right: char) -> bool {
    let left = left.to_lowercase().next().unwrap_or(left);
    let right = right.to_lowercase().next().unwrap_or(right);
    if left == right {
        return false;
    }

    for rows in [QWERTY_ROWS, YCUKEN_ROWS] {
        let mut positions: [Option<(usize, usize)>; 2] = [None, None];
        for (row_index, row) in rows.iter().enumerate() {
            for (column, ch) in row.chars().enumerate() {
                if ch == left {
                    positions[0] = Some((row_index, column));
                }
                if ch == right {
                    positions[1] = Some((row_index, column));
                }
            }
        }

        match (positions[0], positions[1]) {
            (Some((row_a, column_a)), Some((row_b, column_b))) => {
                if row_a == row_b && column_a.abs_diff(column_b) == 1 {
                    return true;
                }
                if row_a.abs_diff(row_b) == 1 && column_a == column_b {
                    return true;
                }
                // Обе буквы принадлежат этой раскладке — дальше не ищем.
                return false;
            }
            _ => continue,
        }
    }

    false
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

#[cfg(test)]
mod tests {
    use super::chars_adjacent;

    #[test]
    fn qwerty_horizontal_neighbors_are_adjacent() {
        assert!(chars_adjacent('g', 'h'));
        assert!(chars_adjacent('h', 'g'));
        assert!(chars_adjacent('o', 'i'));
        assert!(chars_adjacent('q', 'w'));
        assert!(chars_adjacent('m', 'n'));
    }

    #[test]
    fn qwerty_vertical_neighbors_are_adjacent() {
        // Один и тот же индекс в соседних рядах: y над h, q над a.
        assert!(chars_adjacent('y', 'h'));
        assert!(chars_adjacent('a', 'q'));
        assert!(chars_adjacent('s', 'w'));
    }

    #[test]
    fn distant_keys_are_not_adjacent() {
        assert!(!chars_adjacent('a', 't'));
        assert!(!chars_adjacent('q', 'p'));
        assert!(!chars_adjacent('z', 'u'));
        // Соседние ряды, но разный индекс — не соседи.
        assert!(!chars_adjacent('q', 's'));
    }

    #[test]
    fn ycuken_neighbors_are_adjacent() {
        // ф-ы-в-а-п-р-о-л-д-ж-э: д и ж соседи в ряду.
        assert!(chars_adjacent('д', 'ж'));
        assert!(chars_adjacent('ж', 'д'));
        // я-ч-с-м-и-т-ь-б-ю: и и т соседи.
        assert!(chars_adjacent('и', 'т'));
        // йцукенгшщзхъ / фывапролджэ: ц (ряд 0) над ы (ряд 1).
        assert!(chars_adjacent('ц', 'ы'));
    }

    #[test]
    fn cross_script_chars_are_never_adjacent() {
        assert!(!chars_adjacent('a', 'ф'));
        assert!(!chars_adjacent('д', 'd'));
    }

    #[test]
    fn identical_and_case_insensitive() {
        assert!(!chars_adjacent('a', 'a'));
        assert!(chars_adjacent('G', 'h'));
        assert!(chars_adjacent('Д', 'ж'));
    }
}
