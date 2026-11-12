use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{
    context, keyboard,
    models::{DecisionContext, FieldKind, Layout},
    scorer::ScoreBreakdown,
};

pub const FEATURE_COUNT: usize = 25;
const CLASS_COUNT: usize = 3;
const SCORE_SCALE: f32 = 12.0;
const SCRIPT_SCALE: f32 = 2.0;
const DEFAULT_LEARNING_RATE: f32 = 0.08;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TinyModelConfig {
    pub enabled: bool,
    pub mode: String,
    pub max_samples: usize,
    pub train_on_manual_corrections: bool,
    pub train_on_false_positive_reverts: bool,
    pub confidence_weight: f32,
    pub min_samples_before_influence: usize,
    pub background_training_interval_ms: u64,
    pub learning_rate: f32,
}

impl Default for TinyModelConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "assist".to_string(),
            max_samples: 512,
            train_on_manual_corrections: true,
            train_on_false_positive_reverts: true,
            confidence_weight: 0.35,
            min_samples_before_influence: 6,
            background_training_interval_ms: 30_000,
            learning_rate: DEFAULT_LEARNING_RATE,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TinyModelClass {
    Keep,
    ReplaceToRu,
    ReplaceToEn,
}

impl TinyModelClass {
    pub fn from_layout(layout: Layout) -> Self {
        match layout {
            Layout::Ru => Self::ReplaceToRu,
            Layout::EnUs => Self::ReplaceToEn,
            Layout::Other(_) => Self::Keep,
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Keep => 0,
            Self::ReplaceToRu => 1,
            Self::ReplaceToEn => 2,
        }
    }

    fn from_index(index: usize) -> Self {
        match index {
            1 => Self::ReplaceToRu,
            2 => Self::ReplaceToEn,
            _ => Self::Keep,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct TinyFeatureVector {
    pub values: [f32; FEATURE_COUNT],
}

impl Default for TinyFeatureVector {
    fn default() -> Self {
        Self {
            values: [0.0; FEATURE_COUNT],
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CandidateSummary {
    pub mapped: bool,
    pub breakdown: ScoreBreakdown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TinyInference {
    pub features: TinyFeatureVector,
    pub logits: [f32; CLASS_COUNT],
    pub probabilities: [f32; CLASS_COUNT],
    pub predicted_class: TinyModelClass,
    pub sample_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TinyFeedbackSource {
    ManualCorrection,
    FalsePositiveRevert,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TinyFeedbackSample {
    pub timestamp_ms: u64,
    pub token: String,
    pub source: TinyFeedbackSource,
    pub class: TinyModelClass,
    pub features: TinyFeatureVector,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TinyAssistant {
    pub weights: [[f32; FEATURE_COUNT]; CLASS_COUNT],
    pub bias: [f32; CLASS_COUNT],
    pub feedback: Vec<TinyFeedbackSample>,
    #[serde(default)]
    pub pending_feedback: Vec<TinyFeedbackSample>,
    pub trained_samples: usize,
}

impl Default for TinyAssistant {
    fn default() -> Self {
        Self {
            weights: [[0.0; FEATURE_COUNT]; CLASS_COUNT],
            bias: [0.35, 0.0, 0.0],
            feedback: Vec::new(),
            pending_feedback: Vec::new(),
            trained_samples: 0,
        }
    }
}

impl TinyAssistant {
    pub fn infer(&self, features: TinyFeatureVector) -> TinyInference {
        let logits = self.logits(&features);
        let probabilities = softmax(logits);
        let predicted_class = probabilities
            .iter()
            .enumerate()
            .max_by(|left, right| left.1.total_cmp(right.1))
            .map(|(index, _)| TinyModelClass::from_index(index))
            .unwrap_or(TinyModelClass::Keep);

        TinyInference {
            features,
            logits,
            probabilities,
            predicted_class,
            sample_count: self.trained_samples,
        }
    }

    pub fn delta_for_layout(
        &self,
        inference: &TinyInference,
        layout: Layout,
        config: &TinyModelConfig,
    ) -> f32 {
        if !config.enabled || inference.sample_count < config.min_samples_before_influence {
            return 0.0;
        }

        let keep_probability = inference.probabilities[TinyModelClass::Keep.index()];
        let replace_probability =
            inference.probabilities[TinyModelClass::from_layout(layout).index()];
        let maturity = ((inference.sample_count - config.min_samples_before_influence + 1) as f32
            / config.max_samples.max(1) as f32)
            .clamp(0.15, 1.0);

        (replace_probability - keep_probability).clamp(-1.0, 1.0)
            * config.confidence_weight.clamp(0.0, 1.0)
            * maturity
    }

    pub fn has_pending_feedback(&self) -> bool {
        !self.pending_feedback.is_empty()
    }

    pub fn train_pending_feedback(&mut self, config: &TinyModelConfig) -> usize {
        let samples: Vec<_> = self.pending_feedback.drain(..).collect();
        let count = samples.len();

        for sample in samples {
            self.train_sample(&sample.features, sample.class, config.learning_rate);
            self.trained_samples = self.trained_samples.saturating_add(1);
        }

        count
    }

    pub fn record_feedback(&mut self, sample: TinyFeedbackSample, config: &TinyModelConfig) {
        self.feedback.push(sample.clone());
        self.pending_feedback.push(sample);

        if self.feedback.len() > config.max_samples.max(1) {
            let overflow = self.feedback.len() - config.max_samples.max(1);
            self.feedback.drain(0..overflow);
        }

        if self.pending_feedback.len() > config.max_samples.max(1) {
            let overflow = self.pending_feedback.len() - config.max_samples.max(1);
            self.pending_feedback.drain(0..overflow);
        }
    }

    pub fn manual_feedback(
        &mut self,
        token: &str,
        layout: Layout,
        features: TinyFeatureVector,
        config: &TinyModelConfig,
    ) {
        if !config.enabled || !config.train_on_manual_corrections {
            return;
        }

        self.record_feedback(
            TinyFeedbackSample {
                timestamp_ms: unix_time_ms(),
                token: token.to_string(),
                source: TinyFeedbackSource::ManualCorrection,
                class: TinyModelClass::from_layout(layout),
                features,
            },
            config,
        );
    }

    pub fn false_positive_feedback(
        &mut self,
        token: &str,
        features: TinyFeatureVector,
        config: &TinyModelConfig,
    ) {
        if !config.enabled || !config.train_on_false_positive_reverts {
            return;
        }

        self.record_feedback(
            TinyFeedbackSample {
                timestamp_ms: unix_time_ms(),
                token: token.to_string(),
                source: TinyFeedbackSource::FalsePositiveRevert,
                class: TinyModelClass::Keep,
                features,
            },
            config,
        );
    }

    fn logits(&self, features: &TinyFeatureVector) -> [f32; CLASS_COUNT] {
        let mut logits = self.bias;
        for (class_index, class_weights) in self.weights.iter().enumerate() {
            for (feature_index, weight) in class_weights.iter().enumerate() {
                logits[class_index] += *weight * features.values[feature_index];
            }
        }
        logits
    }

    fn train_sample(
        &mut self,
        features: &TinyFeatureVector,
        label: TinyModelClass,
        learning_rate: f32,
    ) {
        let logits = self.logits(features);
        let probabilities = softmax(logits);
        let lr = learning_rate.clamp(0.001, 0.25);

        for (class_index, prob) in probabilities.iter().enumerate() {
            let expected = if class_index == label.index() {
                1.0
            } else {
                0.0
            };
            let error = expected - prob;
            self.bias[class_index] += error * lr;

            for feature_index in 0..FEATURE_COUNT {
                self.weights[class_index][feature_index] +=
                    error * features.values[feature_index] * lr;
            }
        }
    }
}

pub fn extract_features(
    token: &str,
    context: &DecisionContext,
    baseline: ScoreBreakdown,
    best_en: Option<CandidateSummary>,
    best_ru: Option<CandidateSummary>,
) -> TinyFeatureVector {
    let mut values = [0.0; FEATURE_COUNT];
    let has_latin = keyboard::has_latin(token);
    let has_cyrillic = keyboard::has_cyrillic(token);
    let mixed_script = keyboard::has_mixed_script(token);
    let punctuation = token
        .chars()
        .any(|ch| ch.is_ascii_punctuation() && ch != '\'' && ch != '-');
    let technical = context::looks_technical(token);
    let previous_layout_hint = context
        .previous_token
        .as_deref()
        .and_then(keyboard::dominant_layout);

    let en = best_en.unwrap_or(CandidateSummary {
        mapped: false,
        breakdown: ScoreBreakdown::default(),
    });
    let ru = best_ru.unwrap_or(CandidateSummary {
        mapped: false,
        breakdown: ScoreBreakdown::default(),
    });

    values[0] = normalize_score(baseline.total);
    values[1] = normalize_score(en.breakdown.total);
    values[2] = normalize_score(ru.breakdown.total);
    values[3] = normalize_score(en.breakdown.total - baseline.total);
    values[4] = normalize_score(ru.breakdown.total - baseline.total);
    values[5] = normalize_score(en.breakdown.lexicon);
    values[6] = normalize_score(ru.breakdown.lexicon);
    values[7] = normalize_score(en.breakdown.ngram);
    values[8] = normalize_score(ru.breakdown.ngram);
    values[9] = normalize_script(en.breakdown.script);
    values[10] = normalize_script(ru.breakdown.script);
    values[11] = (keyboard::alphabetic_len(token).min(24) as f32) / 24.0;
    values[12] = bool_feature(has_latin);
    values[13] = bool_feature(has_cyrillic);
    values[14] = bool_feature(mixed_script);
    values[15] = bool_feature(punctuation);
    values[16] = bool_feature(technical);
    values[17] = bool_feature(context.manual);
    values[18] = bool_feature(matches!(
        context.field_kind,
        FieldKind::Terminal | FieldKind::Password
    ));
    values[19] = bool_feature(matches!(context.field_kind, FieldKind::CodeEditor));
    values[20] = bool_feature(matches!(context.field_kind, FieldKind::Search));
    values[21] = bool_feature(matches!(previous_layout_hint, Some(Layout::Ru)));
    values[22] = bool_feature(matches!(previous_layout_hint, Some(Layout::EnUs)));
    values[23] = bool_feature(en.mapped);
    values[24] = bool_feature(ru.mapped);

    TinyFeatureVector { values }
}

fn bool_feature(value: bool) -> f32 {
    if value {
        1.0
    } else {
        0.0
    }
}

fn normalize_score(score: f32) -> f32 {
    (score / SCORE_SCALE).clamp(-1.5, 1.5)
}

fn normalize_script(score: f32) -> f32 {
    (score / SCRIPT_SCALE).clamp(-1.0, 1.0)
}

fn softmax(logits: [f32; CLASS_COUNT]) -> [f32; CLASS_COUNT] {
    let max = logits
        .iter()
        .copied()
        .fold(f32::NEG_INFINITY, |acc, value| acc.max(value));
    let mut exps = [0.0; CLASS_COUNT];
    let mut sum = 0.0;
    for (index, value) in logits.iter().enumerate() {
        let exp = (*value - max).exp();
        exps[index] = exp;
        sum += exp;
    }

    if sum <= f32::EPSILON {
        return [1.0, 0.0, 0.0];
    }

    let mut probabilities = [0.0; CLASS_COUNT];
    for (index, value) in exps.iter().enumerate() {
        probabilities[index] = *value / sum;
    }
    probabilities
}

fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_features() -> TinyFeatureVector {
        extract_features(
            "ghbdtn",
            &DecisionContext::default(),
            ScoreBreakdown {
                total: 1.2,
                lexicon: 0.2,
                ngram: 0.3,
                script: 0.8,
                learning: 0.0,
                length: 0.6,
                penalties: -0.7,
                tiny_nn: 0.0,
            },
            Some(CandidateSummary {
                mapped: false,
                breakdown: ScoreBreakdown {
                    total: 2.1,
                    lexicon: 0.4,
                    ngram: 0.3,
                    script: 0.8,
                    learning: 0.0,
                    length: 0.6,
                    penalties: 0.0,
                    tiny_nn: 0.0,
                },
            }),
            Some(CandidateSummary {
                mapped: true,
                breakdown: ScoreBreakdown {
                    total: 12.7,
                    lexicon: 6.5,
                    ngram: 2.1,
                    script: 0.8,
                    learning: 0.0,
                    length: 0.6,
                    penalties: 0.0,
                    tiny_nn: 0.0,
                },
            }),
        )
    }

    #[test]
    fn extract_features_keeps_vector_stable() {
        let features = build_features();
        assert_eq!(features.values.len(), FEATURE_COUNT);
        assert!(features.values[2] > features.values[1]);
        assert_eq!(features.values[12], 1.0);
        assert_eq!(features.values[13], 0.0);
    }

    #[test]
    fn assistant_needs_samples_before_influence() {
        let assistant = TinyAssistant::default();
        let config = TinyModelConfig::default();
        let inference = assistant.infer(build_features());

        assert_eq!(
            assistant.delta_for_layout(&inference, Layout::Ru, &config),
            0.0
        );
        assert_eq!(
            assistant.delta_for_layout(&inference, Layout::EnUs, &config),
            0.0
        );
    }

    #[test]
    fn manual_feedback_trains_model_towards_layout() {
        let mut assistant = TinyAssistant::default();
        let config = TinyModelConfig {
            min_samples_before_influence: 1,
            ..TinyModelConfig::default()
        };
        let features = build_features();

        assistant.manual_feedback("ghbdtn", Layout::Ru, features, &config);
        assert!(assistant.has_pending_feedback());
        assistant.train_pending_feedback(&config);
        let inference = assistant.infer(features);

        assert!(assistant.delta_for_layout(&inference, Layout::Ru, &config) > 0.0);
        assert!(assistant.delta_for_layout(&inference, Layout::EnUs, &config) <= 0.0);
    }

    #[test]
    fn false_positive_feedback_pushes_model_to_keep() {
        let mut assistant = TinyAssistant::default();
        let config = TinyModelConfig {
            min_samples_before_influence: 1,
            ..TinyModelConfig::default()
        };
        let features = build_features();

        assistant.false_positive_feedback("ghbdtn", features, &config);
        assistant.train_pending_feedback(&config);
        let inference = assistant.infer(features);

        assert_eq!(inference.predicted_class, TinyModelClass::Keep);
    }
}
