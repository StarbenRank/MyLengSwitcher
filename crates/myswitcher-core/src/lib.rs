pub mod casing;
pub mod context;
pub mod engine;
pub mod keyboard;
pub mod learning;
pub mod lexicon;
pub mod models;
pub mod noise_gate;
pub mod pair_dictionary;
pub mod scorer;
pub mod tiny_nn;
pub mod typo;
pub mod user_rules;
pub mod yo;

pub use engine::{DecisionEngine, EngineConfig};
pub use learning::LearningStore;
pub use lexicon::{are_dictionaries_loaded, get_dictionary_stats, LexiconStore};
pub use models::{
    CandidateExplanation, Decision, DecisionAction, DecisionContext, DecisionExplanation,
    DecisionReason, ExceptionSet, FieldKind, Layout, TinyModelExplanation,
};
pub use noise_gate::{is_noise_word, NoiseGateConfig};
pub use pair_dictionary::{
    normalize_key as normalize_pair_key, PairDictionary, PairDictionaryConfig, PairDictionaryError,
    PairEntry,
};
pub use tiny_nn::{
    extract_features as extract_tiny_features, TinyAssistant, TinyFeatureVector,
    TinyFeedbackSample, TinyFeedbackSource, TinyInference, TinyModelClass, TinyModelConfig,
};
pub use user_rules::{UserRule, UserRuleStore, UserRuleTarget};
