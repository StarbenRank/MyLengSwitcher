use serde::{Deserialize, Serialize};

use crate::{context, keyboard, learning::LearningStore, lexicon, models::Layout};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    pub total: f32,
    pub lexicon: f32,
    pub ngram: f32,
    pub script: f32,
    pub learning: f32,
    pub length: f32,
    pub penalties: f32,
    #[serde(default)]
    pub tiny_nn: f32,
}

impl Default for ScoreBreakdown {
    fn default() -> Self {
        Self {
            total: 0.0,
            lexicon: 0.0,
            ngram: 0.0,
            script: 0.0,
            learning: 0.0,
            length: 0.0,
            penalties: 0.0,
            tiny_nn: 0.0,
        }
    }
}

impl ScoreBreakdown {
    pub fn with_tiny_nn(mut self, delta: f32) -> Self {
        self.tiny_nn = delta;
        self.total += delta;
        self
    }
}

/// Доля кириллических букв в самом токене. Для mapped-кандидата это уже
/// переложенный выход (а не исходный латинский ввод), поэтому бонус помогает
/// именно конвертированному кириллическому кандидату.
fn mapped_cyrillic_ratio(token: &str, layout: Layout) -> f32 {
    if layout != Layout::Ru {
        return 0.0;
    }
    let total_alpha = keyboard::alphabetic_len(token);
    if total_alpha == 0 {
        return 0.0;
    }

    let cyrillic_count = token
        .chars()
        .filter(|ch| matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё'))
        .count();

    cyrillic_count as f32 / total_alpha as f32
}

/// `learning_enabled` (`learning.enabled`, поле `EngineConfig.learning_enabled`):
/// когда `false`, learning-компонента скоринга (`LearningStore::boost_for`)
/// считается нулём — выученные поправки не влияют на решение.
pub fn score_token(
    token: &str,
    layout: Layout,
    learning: &LearningStore,
    learning_enabled: bool,
    mapped: bool,
) -> ScoreBreakdown {
    let alpha_len = keyboard::alphabetic_len(token);
    // C1: пунктуация mapped-выхода — артефакт переложения, а не
    // пользовательский текст. Мульти-сегментные веса словаря (например
    // односимвольное «j» в «j,hfnbcm» или «k» в «lf,k») не должны
    // вознаграждать ложное направление; для mapped-сида с несколькими
    // буквенными сегментами lexicon-компонента равна нулю. При mapped=true
    // инвариант действует для коротких/длинных и ручных/selection-сидов;
    // движок передаёт mapped=true всем mapped-кандидатам, кроме явно
    // документированного исключения «выключенный словарный гейт в
    // авто-режиме = прежний plain scoring» (см. build_candidate). Unmapped-сиды
    // и пробельные mapped-фразы сохраняют прежнее multi-segment поведение
    // `word_weight` (C2 отложен к D3; фразы — многословный скоринг).
    let mapped_multi_segment =
        mapped && !token.chars().any(char::is_whitespace) && !lexicon::is_single_word(token);
    let lexicon_score = if mapped_multi_segment {
        0.0
    } else {
        lexicon::word_weight(layout.clone(), token)
    };
    let ngram_score = lexicon::ngram_weight(layout.clone(), token);
    let script_score = keyboard::script_match_bonus(token, layout.clone());
    let learning_score = if learning_enabled {
        learning.boost_for(token, layout.clone())
    } else {
        0.0
    };
    let length_score = (alpha_len.min(12) as f32) * 0.12;

    // P2 FIX: Bonus for long mapped candidates whose converted output is
    // mostly Cyrillic (e.g., "zcvjnhfybvt" → "ясмотрениме"). The bonus applies
    // only when `mapped` is true, i.e. the candidate actually changed text;
    // the unchanged source candidate in RU layout must not be rewarded (M1).
    let mapped_cyrillic_bonus = if mapped && alpha_len >= 6 && layout == Layout::Ru {
        let ratio = mapped_cyrillic_ratio(token, layout);
        if ratio >= 0.7 {
            // 70%+ becomes Cyrillic → strong bonus based on length
            // Longer tokens get more bonus: up to +4.0 for 12+ char tokens
            (ratio * 2.0) * (alpha_len as f32 / 6.0).min(2.0)
        } else {
            0.0
        }
    } else {
        0.0
    };

    let penalty = context::technical_penalty(token)
        + if alpha_len < 2 { -0.9 } else { 0.0 }
        + if token
            .chars()
            .any(|ch| ch.is_ascii_punctuation() && ch != '\'' && ch != '-')
        {
            -0.3
        } else {
            0.0
        };

    let total = lexicon_score * 1.3
        + ngram_score
        + script_score
        + learning_score
        + length_score
        + penalty
        + mapped_cyrillic_bonus;

    ScoreBreakdown {
        total,
        lexicon: lexicon_score,
        ngram: ngram_score,
        script: script_score,
        learning: learning_score,
        length: length_score,
        penalties: penalty,
        tiny_nn: 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::score_token;
    use crate::learning::LearningStore;
    use crate::models::Layout;

    #[test]
    fn learning_component_follows_learning_enabled() {
        // learning.enabled=false: learning-компонента скоринга ровно 0,
        // с флагом — boost_for выученной пары попадает в total.
        let mut learning = LearningStore::default();
        learning.observe("превет", "привет", Layout::Ru);

        let with_boost = score_token("привет", Layout::Ru, &learning, true, false);
        assert!(with_boost.learning > 0.0);

        let without_boost = score_token("привет", Layout::Ru, &learning, false, false);
        assert_eq!(without_boost.learning, 0.0);
        assert!(without_boost.total < with_boost.total);
    }

    #[test]
    fn mapped_multi_segment_token_gets_no_lexicon_score() {
        // C1: сегментный словарный вес mapped-осколка с пунктуацией
        // («lf,k» = lf + k) не должен начисляться; unmapped поведение
        // многосегментного word_weight сохранено (C2 отложен к D3).
        crate::lexicon::install_test_lexicon();
        let learning = LearningStore::default();
        let token = "lf,k";
        assert!(!crate::lexicon::is_single_word(token));
        assert!(
            crate::lexicon::word_weight(Layout::EnUs, token) > 0.0,
            "precondition: fixture gives the multi-segment token segment weight"
        );

        let mapped = score_token(token, Layout::EnUs, &learning, true, true);
        assert_eq!(mapped.lexicon, 0.0);
        let unmapped = score_token(token, Layout::EnUs, &learning, true, false);
        assert!(unmapped.lexicon > 0.0);
        assert_eq!(
            unmapped.lexicon,
            crate::lexicon::word_weight(Layout::EnUs, token)
        );
        assert!(unmapped.total > mapped.total);

        // Цельное mapped-слово и пробельная mapped-фраза словарный вес
        // сохраняют (фразовый скоринг — C2, отложен к D3).
        let single_mapped = score_token("hello", Layout::EnUs, &learning, true, true);
        assert!(single_mapped.lexicon > 0.0);
        let mapped_phrase = score_token("привет мир", Layout::Ru, &learning, true, true);
        assert!(mapped_phrase.lexicon > 0.0);
    }

    #[test]
    fn mapped_cyrillic_bonus_goes_only_to_converted_mapped_candidate() {
        // M1: бонус за «стало кириллицей» принадлежит конвертированному
        // mapped-кандидату, а не неизменённому латинскому токену в RU.
        crate::lexicon::install_test_lexicon();
        let learning = LearningStore::default();
        let latin = "zcvjnhfybvt";
        let cyrillic = crate::keyboard::remap_token(latin, Layout::Ru);
        let alpha_len = crate::keyboard::alphabetic_len(&cyrillic) as f32;
        assert_eq!(alpha_len, 11.0);
        assert!(cyrillic
            .chars()
            .all(|ch| matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё')));

        let unchanged_ru = score_token(latin, Layout::Ru, &learning, true, false);
        let unchanged_components = unchanged_ru.lexicon * 1.3
            + unchanged_ru.ngram
            + unchanged_ru.script
            + unchanged_ru.learning
            + unchanged_ru.length
            + unchanged_ru.penalties;
        assert!(
            (unchanged_ru.total - unchanged_components).abs() < 1e-4,
            "unchanged Latin candidate must not receive mapped Cyrillic bonus"
        );

        let mapped = score_token(&cyrillic, Layout::Ru, &learning, true, true);
        let mapped_components = mapped.lexicon * 1.3
            + mapped.ngram
            + mapped.script
            + mapped.learning
            + mapped.length
            + mapped.penalties;
        let expected_bonus = (1.0_f32 * 2.0) * (alpha_len / 6.0).min(2.0);
        assert!(
            (mapped.total - mapped_components - expected_bonus).abs() < 1e-3,
            "mapped Cyrillic candidate must receive length-scaled bonus"
        );
        assert!(mapped.total > unchanged_ru.total);

        // Без mapped-флага даже кириллический токен бонуса не получает:
        // baseline/native-кандидат не должен вознаграждаться как переложение.
        let native_ru = score_token(&cyrillic, Layout::Ru, &learning, true, false);
        let native_components = native_ru.lexicon * 1.3
            + native_ru.ngram
            + native_ru.script
            + native_ru.learning
            + native_ru.length
            + native_ru.penalties;
        assert!((native_ru.total - native_components).abs() < 1e-4);
    }
}
