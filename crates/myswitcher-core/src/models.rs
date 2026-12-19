use serde::{Deserialize, Serialize};

use crate::{
    scorer::ScoreBreakdown,
    tiny_nn::{TinyFeatureVector, TinyModelClass},
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Layout {
    EnUs,
    Ru,
    Other(String),
}

impl Layout {
    pub fn opposite(&self) -> Self {
        match self {
            Self::EnUs => Self::Ru,
            Self::Ru => Self::EnUs,
            Self::Other(code) => {
                // Heuristic: if code contains "ru", return EnUs, otherwise return Ru
                if code.to_lowercase().contains("ru") {
                    Self::EnUs
                } else {
                    Self::Ru
                }
            }
        }
    }

    pub fn as_code(&self) -> String {
        match self {
            Self::EnUs => "en_US".to_string(),
            Self::Ru => "ru_RU".to_string(),
            Self::Other(code) => code.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FieldKind {
    Normal,
    Terminal,
    CodeEditor,
    Search,
    Password,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionContext {
    pub active_layout: Layout,
    pub previous_token: Option<String>,
    pub app_name: Option<String>,
    pub window_class: Option<String>,
    pub field_kind: FieldKind,
    pub manual: bool,
    /// K7: внутренний флаг демона «форсировать переложение в противоположную
    /// раскладку» — ставится только путями ручной конвертации последнего
    /// слова (DoubleShift-обработчик и hotkey-путь `trigger_last_word_conversion`);
    /// ConvertSelection и авто-режим его не ставят. Движок при
    /// `manual && force_relayout` обходит AlreadyBestCandidate и пороги
    /// скоринга и перекладывает валидное слово принудительно. Через
    /// serde не передаётся (`skip`, при десериализации всегда `false`) —
    /// флаг выставляет сам демон, а не клиент по проводу.
    #[serde(skip)]
    pub force_relayout: bool,
}

impl Default for DecisionContext {
    fn default() -> Self {
        Self {
            active_layout: Layout::EnUs,
            previous_token: None,
            app_name: None,
            window_class: None,
            field_kind: FieldKind::Normal,
            manual: false,
            force_relayout: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionAction {
    Keep,
    Replace,
    Bypass,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionReason {
    ManualRequest,
    ExceptionWord,
    ExceptionApp,
    UnsafeField,
    TechnicalToken,
    UrlLike,
    EmailLike,
    FilePathLike,
    IdentifierLike,
    MixedScript,
    ShortToken,
    AlreadyBestCandidate,
    LowConfidence,
    LayoutMapped,
    /// K14: длинное (>= auto_long_mapped_min_len) переложенное слово прошло
    /// авто-Replace без словарного output. Наблюдаемость; решение не учится.
    LayoutMappedLong,
    TypoFixed,
    CaseFixed,
    Yofied,
    LearnedPreference,
    TinyModelAssist,
    TinyModelVeto,
    /// Точное попадание парного словаря ru↔en (T2.1).
    PairDictionaryMatch,
    /// Строгий режим парного словаря: точной пары нет — замена запрещена.
    PairDictionaryMiss,
    /// Regex-гейт шума Caramba (T2.2): токен похож на шум
    /// (аббревиатура/артикул/QWERTY-мусор) и не заменяется.
    NoiseGate,
    /// Точное попадание в словарь пользователя (T2.3): принудительная
    /// замена в целевую раскладку, пороги скоринга не применяются.
    UserRule,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ExceptionSet {
    pub words: Vec<String>,
    pub apps: Vec<String>,
    pub abbreviations: Vec<String>,
}

impl ExceptionSet {
    pub fn contains_word(&self, token: &str) -> bool {
        let token = token.to_lowercase();
        self.words.iter().any(|candidate| candidate == &token)
            || self
                .abbreviations
                .iter()
                .any(|candidate| candidate == &token)
    }

    pub fn matches_app(&self, app_name: Option<&str>, window_class: Option<&str>) -> bool {
        let app_name = app_name.map(|item| item.to_lowercase());
        let window_class = window_class.map(|item| item.to_lowercase());

        self.apps.iter().any(|item| {
            let item = item.to_lowercase();
            app_name.as_deref() == Some(item.as_str())
                || window_class.as_deref() == Some(item.as_str())
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub action: DecisionAction,
    pub replacement: Option<String>,
    pub target_layout: Option<Layout>,
    pub confidence: f32,
    pub reasons: Vec<DecisionReason>,
    pub details: String,
    #[serde(default)]
    pub explanation: Option<DecisionExplanation>,
}

impl Decision {
    pub fn keep(reason: DecisionReason, details: impl Into<String>) -> Self {
        Self {
            action: DecisionAction::Keep,
            replacement: None,
            target_layout: None,
            confidence: 0.0,
            reasons: vec![reason],
            details: details.into(),
            explanation: None,
        }
    }

    pub fn bypass(reason: DecisionReason, details: impl Into<String>) -> Self {
        Self {
            action: DecisionAction::Bypass,
            replacement: None,
            target_layout: None,
            confidence: 0.0,
            reasons: vec![reason],
            details: details.into(),
            explanation: None,
        }
    }

    pub fn replace(
        replacement: String,
        target_layout: Option<Layout>,
        confidence: f32,
        reasons: Vec<DecisionReason>,
        details: impl Into<String>,
    ) -> Self {
        Self {
            action: DecisionAction::Replace,
            replacement: Some(replacement),
            target_layout,
            confidence,
            reasons,
            details: details.into(),
            explanation: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateExplanation {
    pub layout: Layout,
    pub output: String,
    pub normalized: String,
    pub mapped: bool,
    pub output_changed: bool,
    pub reasons: Vec<DecisionReason>,
    pub score: ScoreBreakdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TinyModelExplanation {
    pub enabled: bool,
    pub sample_count: usize,
    pub min_samples_before_influence: usize,
    pub predicted_class: TinyModelClass,
    pub keep_probability: f32,
    pub replace_ru_probability: f32,
    pub replace_en_probability: f32,
    pub delta_ru: f32,
    pub delta_en: f32,
    pub features: TinyFeatureVector,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecisionExplanation {
    pub token: String,
    pub baseline_layout: Layout,
    pub baseline_score: ScoreBreakdown,
    pub candidates: Vec<CandidateExplanation>,
    pub improvement: f32,
    pub hard_blocked: bool,
    pub notes: Vec<String>,
    pub tiny_model: Option<TinyModelExplanation>,
}
