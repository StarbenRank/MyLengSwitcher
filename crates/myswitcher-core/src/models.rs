use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Layout {
    EnUs,
    Ru,
}

impl Layout {
    pub fn opposite(self) -> Self {
        match self {
            Self::EnUs => Self::Ru,
            Self::Ru => Self::EnUs,
        }
    }

    pub fn as_code(self) -> &'static str {
        match self {
            Self::EnUs => "en_US",
            Self::Ru => "ru_RU",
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
    ShortToken,
    AlreadyBestCandidate,
    LowConfidence,
    LayoutMapped,
    TypoFixed,
    CaseFixed,
    Yofied,
    LearnedPreference,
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
        }
    }
}
