use crate::{context, keyboard, learning::LearningStore, lexicon, models::Layout};

#[derive(Debug, Clone, Copy)]
pub struct ScoreBreakdown {
    pub total: f32,
    pub lexicon: f32,
    pub ngram: f32,
    pub script: f32,
    pub learning: f32,
    pub length: f32,
    pub penalties: f32,
}

pub fn score_token(token: &str, layout: Layout, learning: &LearningStore) -> ScoreBreakdown {
    let alpha_len = keyboard::alphabetic_len(token);
    let lexicon_score = lexicon::word_weight(layout, token);
    let ngram_score = lexicon::ngram_weight(layout, token);
    let script_score = keyboard::script_match_bonus(token, layout);
    let learning_score = learning.boost_for(token, layout);
    let length_score = (alpha_len.min(12) as f32) * 0.12;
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

    let total =
        lexicon_score * 1.3 + ngram_score + script_score + learning_score + length_score + penalty;

    ScoreBreakdown {
        total,
        lexicon: lexicon_score,
        ngram: ngram_score,
        script: script_score,
        learning: learning_score,
        length: length_score,
        penalties: penalty,
    }
}
