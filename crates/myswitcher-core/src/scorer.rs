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

/// Check if token becomes mostly Cyrillic when mapped to Russian layout.
/// This helps detect long phrases typed in wrong layout.
fn mapped_cyrillic_ratio(token: &str, layout: Layout) -> f32 {
    if layout == Layout::Ru {
        let total_alpha = keyboard::alphabetic_len(token);
        if total_alpha == 0 {
            return 0.0;
        }

        let cyrillic_count = token
            .chars()
            .filter(|ch| ch.is_ascii_alphabetic())
            .map(|ch| keyboard::map_char(ch, Layout::Ru))
            .filter(|ch| matches!(ch, 'А'..='Я' | 'а'..='я' | 'Ё' | 'ё'))
            .count();

        cyrillic_count as f32 / total_alpha as f32
    } else {
        0.0
    }
}

/// `learning_enabled` (`learning.enabled`, поле `EngineConfig.learning_enabled`):
/// когда `false`, learning-компонента скоринга (`LearningStore::boost_for`)
/// считается нулём — выученные поправки не влияют на решение.
pub fn score_token(
    token: &str,
    layout: Layout,
    learning: &LearningStore,
    learning_enabled: bool,
) -> ScoreBreakdown {
    let alpha_len = keyboard::alphabetic_len(token);
    let lexicon_score = lexicon::word_weight(layout.clone(), token);
    let ngram_score = lexicon::ngram_weight(layout.clone(), token);
    let script_score = keyboard::script_match_bonus(token, layout.clone());
    let learning_score = if learning_enabled {
        learning.boost_for(token, layout.clone())
    } else {
        0.0
    };
    let length_score = (alpha_len.min(12) as f32) * 0.12;

    // P2 FIX: Bonus for long tokens that become mostly Cyrillic when mapped to Russian
    // This helps detect phrases typed in wrong layout (e.g., "zcvjnhfybvt" → "ясмотрюаниме")
    let mapped_cyrillic_bonus = if alpha_len >= 6 && layout == Layout::Ru.clone() {
        let ratio = mapped_cyrillic_ratio(token, layout);
        if ratio >= 0.7 {
            // 70%+ becomes Cyrillic → strong bonus based on length
            // Longer tokens get more bonus: up to +3.0 for 12+ char tokens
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

        let with_boost = score_token("привет", Layout::Ru, &learning, true);
        assert!(with_boost.learning > 0.0);

        let without_boost = score_token("привет", Layout::Ru, &learning, false);
        assert_eq!(without_boost.learning, 0.0);
        assert!(without_boost.total < with_boost.total);
    }
}
