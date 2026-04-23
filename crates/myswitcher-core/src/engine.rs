use crate::{
    casing, context, keyboard,
    learning::LearningStore,
    models::{
        CandidateExplanation, Decision, DecisionContext, DecisionExplanation, DecisionReason,
        ExceptionSet, Layout, TinyModelExplanation,
    },
    scorer::{self, ScoreBreakdown},
    tiny_nn::{
        self, CandidateSummary, TinyAssistant, TinyFeatureVector, TinyInference, TinyModelConfig,
    },
    typo, yo,
};

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub min_auto_len: usize,
    pub correction_threshold: f32,
    pub confidence_margin: f32,
    pub enable_typo_fix: bool,
    pub enable_case_fix: bool,
    pub enable_yofication: bool,
    pub allow_manual_in_terminal: bool,
    pub tiny_nn: TinyModelConfig,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            min_auto_len: 3,
            correction_threshold: 1.4,
            confidence_margin: 1.0,
            enable_typo_fix: true,
            enable_case_fix: true,
            enable_yofication: true,
            allow_manual_in_terminal: true,
            tiny_nn: TinyModelConfig::default(),
        }
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    output: String,
    normalized: String,
    layout: Layout,
    raw_score: ScoreBreakdown,
    adjusted_score: ScoreBreakdown,
    reasons: Vec<DecisionReason>,
    mapped: bool,
    output_changed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DecisionEngine {
    pub config: EngineConfig,
    pub exceptions: ExceptionSet,
    pub learning: LearningStore,
    pub tiny_assistant: TinyAssistant,
}

impl DecisionEngine {
    pub fn new(config: EngineConfig, exceptions: ExceptionSet, learning: LearningStore) -> Self {
        Self::with_tiny_assistant(config, exceptions, learning, TinyAssistant::default())
    }

    pub fn with_tiny_assistant(
        config: EngineConfig,
        exceptions: ExceptionSet,
        learning: LearningStore,
        tiny_assistant: TinyAssistant,
    ) -> Self {
        Self {
            config,
            exceptions,
            learning,
            tiny_assistant,
        }
    }

    pub fn observe_user_choice(
        &mut self,
        typed: &str,
        corrected: &str,
        layout: Layout,
        decision: Option<&Decision>,
    ) {
        self.learning
            .observe(&typed.to_lowercase(), &corrected.to_lowercase(), layout);

        if let Some(features) = decision_tiny_features(decision) {
            self.tiny_assistant
                .manual_feedback(typed, layout, features, &self.config.tiny_nn);
        }
    }

    pub fn observe_false_positive(&mut self, token: &str, decision: &Decision) {
        if let Some(features) = decision_tiny_features(Some(decision)) {
            self.tiny_assistant
                .false_positive_feedback(token, features, &self.config.tiny_nn);
        }
    }

    pub fn train_pending_feedback(&mut self) -> usize {
        self.tiny_assistant
            .train_pending_feedback(&self.config.tiny_nn)
    }

    pub fn decide(&self, token: &str, context: &DecisionContext) -> Decision {
        let trimmed = token.trim();
        let normalized_token = trimmed.to_lowercase();

        if trimmed.is_empty() {
            return self.blocked_decision(
                Decision::keep(DecisionReason::AlreadyBestCandidate, "empty token"),
                trimmed,
                context.active_layout,
                ScoreBreakdown::default(),
                true,
                vec!["empty token".to_string()],
            );
        }

        if self.exceptions.contains_word(trimmed) {
            return self.blocked_decision(
                Decision::keep(DecisionReason::ExceptionWord, "token is in exception list"),
                trimmed,
                context.active_layout,
                ScoreBreakdown::default(),
                true,
                vec!["token matched explicit word/abbreviation exception".to_string()],
            );
        }

        if self
            .exceptions
            .matches_app(context.app_name.as_deref(), context.window_class.as_deref())
        {
            return self.blocked_decision(
                Decision::bypass(DecisionReason::ExceptionApp, "application is excluded"),
                trimmed,
                context.active_layout,
                ScoreBreakdown::default(),
                true,
                vec!["application/window class is blacklisted".to_string()],
            );
        }

        if context::unsafe_even_for_manual(context) {
            return self.blocked_decision(
                Decision::bypass(DecisionReason::UnsafeField, "password field"),
                trimmed,
                context.active_layout,
                ScoreBreakdown::default(),
                true,
                vec![
                    "manual and automatic correction are disabled in password-like fields"
                        .to_string(),
                ],
            );
        }

        if context.manual
            && matches!(context.field_kind, crate::models::FieldKind::Terminal)
            && !self.config.allow_manual_in_terminal
        {
            return self.blocked_decision(
                Decision::bypass(
                    DecisionReason::UnsafeField,
                    "manual conversion is disabled in terminal by configuration",
                ),
                trimmed,
                context.active_layout,
                ScoreBreakdown::default(),
                true,
                vec!["general.allow_manual_in_terminal=false".to_string()],
            );
        }

        let is_common_single_char = trimmed.len() == 1
            && matches!(
                trimmed.to_lowercase().as_str(),
                "z" | "я" | "a" | "о" | "i" | "ы"
            );

        if !is_common_single_char && keyboard::alphabetic_len(trimmed) < self.config.min_auto_len {
            return self.blocked_decision(
                Decision::keep(
                    DecisionReason::ShortToken,
                    "token is shorter than auto threshold",
                ),
                trimmed,
                context.active_layout,
                ScoreBreakdown::default(),
                true,
                vec![format!(
                    "alphabetic_len={} is below min_auto_len={}",
                    keyboard::alphabetic_len(trimmed),
                    self.config.min_auto_len
                )],
            );
        }

        if !context.manual {
            if context::unsafe_for_auto(context) {
                return self.blocked_decision(
                    Decision::bypass(
                        DecisionReason::UnsafeField,
                        "auto mode disabled in this field",
                    ),
                    trimmed,
                    context.active_layout,
                    ScoreBreakdown::default(),
                    true,
                    vec![
                        "auto mode is suppressed in terminal/editor/password contexts".to_string(),
                    ],
                );
            }

            if context::looks_technical(trimmed) {
                let reason = context::technical_reason(trimmed);
                return self.blocked_decision(
                    Decision::keep(reason, "token looks technical"),
                    trimmed,
                    context.active_layout,
                    ScoreBreakdown::default(),
                    true,
                    vec![format!(
                        "technical classifier={:?}",
                        context::classify_token(trimmed)
                    )],
                );
            }
        }

        let has_latin = keyboard::has_latin(trimmed);
        let has_cyrillic = keyboard::has_cyrillic(trimmed);

        let baseline_layout = if has_latin && !has_cyrillic {
            Layout::EnUs
        } else if has_cyrillic && !has_latin {
            Layout::Ru
        } else {
            context.active_layout
        };

        let baseline = scorer::score_token(&normalized_token, baseline_layout, &self.learning);

        let mapped_en = keyboard::remap_token(trimmed, Layout::EnUs);
        let mapped_ru = keyboard::remap_token(trimmed, Layout::Ru);

        let mut seeds = vec![
            (trimmed.to_string(), Layout::EnUs, false),
            (trimmed.to_string(), Layout::Ru, false),
        ];

        if mapped_en != trimmed {
            seeds.push((mapped_en, Layout::EnUs, true));
        }

        if mapped_ru != trimmed {
            seeds.push((mapped_ru, Layout::Ru, true));
        }

        let mut candidates = Vec::new();
        for (seed, layout, mapped) in seeds {
            let candidate = self.build_candidate(trimmed, &seed, layout, mapped);
            if candidates.iter().any(|item: &Candidate| {
                item.output == candidate.output && item.layout == candidate.layout
            }) {
                continue;
            }
            candidates.push(candidate);
        }

        let best_en = candidate_summary(&candidates, Layout::EnUs);
        let best_ru = candidate_summary(&candidates, Layout::Ru);
        let tiny_inference = self.tiny_assistant.infer(tiny_nn::extract_features(
            trimmed, context, baseline, best_en, best_ru,
        ));
        let delta_en = self.tiny_assistant.delta_for_layout(
            &tiny_inference,
            Layout::EnUs,
            &self.config.tiny_nn,
        );
        let delta_ru =
            self.tiny_assistant
                .delta_for_layout(&tiny_inference, Layout::Ru, &self.config.tiny_nn);

        for candidate in &mut candidates {
            let delta = match candidate.layout {
                Layout::EnUs => delta_en,
                Layout::Ru => delta_ru,
            };
            candidate.adjusted_score = candidate.raw_score.with_tiny_nn(delta);
        }

        let Some(best) = candidates
            .iter()
            .max_by(|left, right| {
                left.adjusted_score
                    .total
                    .total_cmp(&right.adjusted_score.total)
            })
            .cloned()
        else {
            return self.blocked_decision(
                Decision::keep(DecisionReason::AlreadyBestCandidate, "no candidates"),
                trimmed,
                baseline_layout,
                baseline,
                false,
                vec!["candidate generation returned no alternatives".to_string()],
            );
        };

        let improvement = best.adjusted_score.total - baseline.total;
        let replacement_changed = best.output_changed;
        let normalization_only = !best.mapped
            && best
                .reasons
                .iter()
                .any(|reason| matches!(reason, DecisionReason::CaseFixed | DecisionReason::Yofied));
        let mut explanation = build_explanation(
            trimmed,
            baseline_layout,
            baseline,
            &candidates,
            improvement,
            false,
            tiny_model_explanation(&tiny_inference, delta_ru, delta_en, &self.config.tiny_nn),
            vec![format!(
                "baseline active_layout={}",
                context.active_layout.as_code()
            )],
        );

        if !replacement_changed {
            let mut decision = Decision::keep(
                DecisionReason::AlreadyBestCandidate,
                format!(
                    "best candidate already matches input (layout={}, score={:.2})",
                    best.layout.as_code(),
                    best.adjusted_score.total
                ),
            );
            decision.explanation = Some(explanation);
            return decision;
        }

        let keep_probability = tiny_inference.probabilities[0];
        let replace_probability = match best.layout {
            Layout::Ru => tiny_inference.probabilities[1],
            Layout::EnUs => tiny_inference.probabilities[2],
        };
        let tiny_model_veto = !context.manual
            && keep_probability > (replace_probability + 0.20)
            && improvement < (self.config.confidence_margin * 1.5)
            && best.adjusted_score.total < (self.config.correction_threshold + 1.5);
        if tiny_model_veto {
            explanation.notes.push(format!(
                "tiny model veto: keep={keep_probability:.2}, replace={replace_probability:.2}"
            ));
            let mut decision = Decision::keep(
                DecisionReason::TinyModelVeto,
                format!(
                    "tiny model rejected borderline replace (keep={keep_probability:.2}, replace={replace_probability:.2})"
                ),
            );
            decision.explanation = Some(explanation);
            return decision;
        }

        if best.adjusted_score.total < self.config.correction_threshold
            || (!context.manual
                && improvement < self.config.confidence_margin
                && !normalization_only
                && !is_common_single_char)
        {
            if !normalization_only {
                let mut decision = Decision::keep(
                    DecisionReason::LowConfidence,
                    format!(
                        "baseline={:.2}, best={:.2}, improvement={:.2}, ml={:.2}",
                        baseline.total,
                        best.adjusted_score.total,
                        improvement,
                        best.adjusted_score.tiny_nn
                    ),
                );
                decision.explanation = Some(explanation);
                return decision;
            }
        }

        let mut reasons = best.reasons.clone();
        if context.manual {
            reasons.insert(0, DecisionReason::ManualRequest);
        }
        if self.learning.boost_for(&best.normalized, best.layout) > 0.0 {
            reasons.push(DecisionReason::LearnedPreference);
        }
        if best.adjusted_score.tiny_nn > 0.05 {
            reasons.push(DecisionReason::TinyModelAssist);
        }

        let mut decision = Decision::replace(
            best.output,
            Some(best.layout),
            best.adjusted_score.total,
            reasons,
            format!(
                "baseline={:.2}, best={:.2}, improvement={:.2}, layout={}, ml_delta={:.2}",
                baseline.total,
                best.adjusted_score.total,
                improvement,
                best.layout.as_code(),
                best.adjusted_score.tiny_nn
            ),
        );
        decision.explanation = Some(explanation);
        decision
    }

    fn build_candidate(
        &self,
        original_input: &str,
        seed: &str,
        layout: Layout,
        mapped: bool,
    ) -> Candidate {
        let mut normalized = seed.to_lowercase();
        let mut reasons = Vec::new();

        if mapped {
            reasons.push(DecisionReason::LayoutMapped);
        }

        if self.config.enable_typo_fix {
            if let Some(fixed) = typo::fix_typo(&normalized, layout) {
                normalized = fixed.to_string();
                reasons.push(DecisionReason::TypoFixed);
            }
        }

        if self.config.enable_yofication && layout == Layout::Ru {
            if let Some(fixed) = yo::yoficate(&normalized) {
                normalized = fixed.to_string();
                reasons.push(DecisionReason::Yofied);
            }
        }

        let mut output = normalized.clone();
        if self.config.enable_case_fix {
            output = casing::apply_case_pattern(original_input, &normalized);
            if casing::case_changed(seed, &output) || casing::case_changed(original_input, &output)
            {
                reasons.push(DecisionReason::CaseFixed);
            }
        }

        let output_changed = output != original_input;
        let raw_score = scorer::score_token(&normalized, layout, &self.learning);

        Candidate {
            output,
            normalized,
            layout,
            adjusted_score: raw_score,
            raw_score,
            reasons,
            mapped,
            output_changed,
        }
    }

    fn blocked_decision(
        &self,
        mut decision: Decision,
        token: &str,
        baseline_layout: Layout,
        baseline_score: ScoreBreakdown,
        hard_blocked: bool,
        notes: Vec<String>,
    ) -> Decision {
        decision.explanation = Some(DecisionExplanation {
            token: token.to_string(),
            baseline_layout,
            baseline_score,
            candidates: Vec::new(),
            improvement: 0.0,
            hard_blocked,
            notes,
            tiny_model: None,
        });
        decision
    }
}

fn candidate_summary(candidates: &[Candidate], layout: Layout) -> Option<CandidateSummary> {
    candidates
        .iter()
        .filter(|candidate| candidate.layout == layout)
        .max_by(|left, right| left.raw_score.total.total_cmp(&right.raw_score.total))
        .map(|candidate| CandidateSummary {
            mapped: candidate.mapped,
            breakdown: candidate.raw_score,
        })
}

fn build_explanation(
    token: &str,
    baseline_layout: Layout,
    baseline_score: ScoreBreakdown,
    candidates: &[Candidate],
    improvement: f32,
    hard_blocked: bool,
    tiny_model: Option<TinyModelExplanation>,
    notes: Vec<String>,
) -> DecisionExplanation {
    DecisionExplanation {
        token: token.to_string(),
        baseline_layout,
        baseline_score,
        candidates: candidates
            .iter()
            .map(|candidate| CandidateExplanation {
                layout: candidate.layout,
                output: candidate.output.clone(),
                normalized: candidate.normalized.clone(),
                mapped: candidate.mapped,
                output_changed: candidate.output_changed,
                reasons: candidate.reasons.clone(),
                score: candidate.adjusted_score,
            })
            .collect(),
        improvement,
        hard_blocked,
        notes,
        tiny_model,
    }
}

fn tiny_model_explanation(
    inference: &TinyInference,
    delta_ru: f32,
    delta_en: f32,
    config: &TinyModelConfig,
) -> Option<TinyModelExplanation> {
    if !config.enabled {
        return None;
    }

    Some(TinyModelExplanation {
        enabled: config.enabled,
        sample_count: inference.sample_count,
        min_samples_before_influence: config.min_samples_before_influence,
        predicted_class: inference.predicted_class,
        keep_probability: inference.probabilities[0],
        replace_ru_probability: inference.probabilities[1],
        replace_en_probability: inference.probabilities[2],
        delta_ru,
        delta_en,
        features: inference.features,
    })
}

fn decision_tiny_features(decision: Option<&Decision>) -> Option<TinyFeatureVector> {
    decision
        .and_then(|item| item.explanation.as_ref())
        .and_then(|explanation| explanation.tiny_model.as_ref())
        .map(|model| model.features)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FieldKind, Layout};

    fn engine() -> DecisionEngine {
        DecisionEngine::new(
            EngineConfig::default(),
            ExceptionSet {
                words: vec!["git".to_string(), "cargo".to_string(), "sudo".to_string()],
                apps: vec!["code".to_string()],
                abbreviations: vec!["api".to_string(), "ui".to_string(), "url".to_string()],
            },
            LearningStore::default(),
        )
    }

    #[test]
    fn converts_ghbdtn_to_privet() {
        let decision = engine().decide("ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
    }

    #[test]
    fn converts_ruddsh_to_hello() {
        let decision = engine().decide(
            "руддщ",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.replacement.as_deref(), Some("hello"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
    }

    #[test]
    fn preserves_case_for_mapped_words() {
        let decision = engine().decide("Ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("Привет"));
    }

    #[test]
    fn converts_multiword_phrases() {
        let decision = engine().decide("ghbdtn vbh", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет мир"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
    }

    #[test]
    fn bypasses_auto_in_code_editor() {
        let decision = engine().decide(
            "руддщ",
            &DecisionContext {
                active_layout: Layout::Ru,
                field_kind: FieldKind::CodeEditor,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Bypass);
    }

    #[test]
    fn allows_manual_conversion_in_terminal() {
        let decision = engine().decide(
            "ghbdtn",
            &DecisionContext {
                field_kind: FieldKind::Terminal,
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
    }

    #[test]
    fn blocks_manual_conversion_in_terminal_when_disabled_by_config() {
        let mut engine = engine();
        engine.config.allow_manual_in_terminal = false;
        let decision = engine.decide(
            "ghbdtn",
            &DecisionContext {
                field_kind: FieldKind::Terminal,
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Bypass);
    }

    #[test]
    fn blocks_password_even_in_manual_mode() {
        let decision = engine().decide(
            "ghbdtn",
            &DecisionContext {
                field_kind: FieldKind::Password,
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Bypass);
    }

    #[test]
    fn keeps_urls_untouched() {
        let decision = engine().decide("https://example.com", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(decision
            .reasons
            .iter()
            .any(|reason| matches!(reason, DecisionReason::UrlLike)));
    }

    #[test]
    fn exception_words_are_never_rewritten() {
        let decision = engine().decide("git", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(decision
            .reasons
            .iter()
            .any(|reason| matches!(reason, DecisionReason::ExceptionWord)));
    }

    #[test]
    fn manual_feedback_updates_tiny_model() {
        let mut engine = engine();
        engine.config.tiny_nn.min_samples_before_influence = 1;
        let decision = engine.decide("ghbdtn", &DecisionContext::default());

        engine.observe_user_choice("ghbdtn", "привет", Layout::Ru, Some(&decision));
        engine.train_pending_feedback();
        let next = engine.decide("ghbdtn", &DecisionContext::default());

        assert!(next.confidence >= decision.confidence);
        assert!(engine.tiny_assistant.trained_samples >= 1);
    }
}
