use crate::{
    casing, context, keyboard,
    learning::LearningStore,
    models::{Decision, DecisionContext, DecisionReason, ExceptionSet, Layout},
    scorer, typo, yo,
};

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub min_auto_len: usize,
    pub correction_threshold: f32,
    pub confidence_margin: f32,
    pub enable_typo_fix: bool,
    pub enable_case_fix: bool,
    pub enable_yofication: bool,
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
        }
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    output: String,
    normalized: String,
    layout: Layout,
    score: f32,
    reasons: Vec<DecisionReason>,
    mapped: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DecisionEngine {
    pub config: EngineConfig,
    pub exceptions: ExceptionSet,
    pub learning: LearningStore,
}

impl DecisionEngine {
    pub fn new(config: EngineConfig, exceptions: ExceptionSet, learning: LearningStore) -> Self {
        Self {
            config,
            exceptions,
            learning,
        }
    }

    pub fn observe_user_choice(&mut self, typed: &str, corrected: &str, layout: Layout) {
        self.learning
            .observe(&typed.to_lowercase(), &corrected.to_lowercase(), layout);
    }

    pub fn decide(&self, token: &str, context: &DecisionContext) -> Decision {
        let trimmed = token.trim();
        let normalized_token = trimmed.to_lowercase();

        if trimmed.is_empty() {
            return Decision::keep(DecisionReason::AlreadyBestCandidate, "empty token");
        }

        if self.exceptions.contains_word(trimmed) {
            return Decision::keep(DecisionReason::ExceptionWord, "token is in exception list");
        }

        if self
            .exceptions
            .matches_app(context.app_name.as_deref(), context.window_class.as_deref())
        {
            return Decision::bypass(DecisionReason::ExceptionApp, "application is excluded");
        }

        if context::unsafe_even_for_manual(context) {
            return Decision::bypass(DecisionReason::UnsafeField, "password field");
        }

        if !context.manual {
            if context::unsafe_for_auto(context) {
                return Decision::bypass(
                    DecisionReason::UnsafeField,
                    "auto mode disabled in this field",
                );
            }

            if keyboard::alphabetic_len(trimmed) < self.config.min_auto_len {
                return Decision::keep(
                    DecisionReason::ShortToken,
                    "token is shorter than auto threshold",
                );
            }

            if context::looks_technical(trimmed) {
                return Decision::keep(DecisionReason::TechnicalToken, "token looks technical");
            }
        }

        let baseline = scorer::score_token(&normalized_token, Layout::EnUs, &self.learning)
            .total
            .max(scorer::score_token(&normalized_token, Layout::Ru, &self.learning).total);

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
            if candidates.iter().any(|candidate: &Candidate| {
                candidate.normalized == seed.to_lowercase() && candidate.layout == layout
            }) {
                continue;
            }
            candidates.push(self.build_candidate(trimmed, &seed, layout, mapped));
        }

        let Some(best) = candidates
            .into_iter()
            .max_by(|left, right| left.score.total_cmp(&right.score))
        else {
            return Decision::keep(DecisionReason::AlreadyBestCandidate, "no candidates");
        };

        let improvement = best.score - baseline;
        let replacement_changed = best.output != trimmed;
        let normalization_only = !best.mapped
            && best
                .reasons
                .iter()
                .any(|reason| matches!(reason, DecisionReason::CaseFixed | DecisionReason::Yofied));

        if !replacement_changed {
            return Decision::keep(
                DecisionReason::AlreadyBestCandidate,
                format!(
                    "best candidate already matches input (layout={}, score={:.2})",
                    best.layout.as_code(),
                    best.score
                ),
            );
        }

        if best.score < self.config.correction_threshold
            || (!context.manual
                && improvement < self.config.confidence_margin
                && !normalization_only)
        {
            return Decision::keep(
                DecisionReason::LowConfidence,
                format!(
                    "baseline={baseline:.2}, best={:.2}, improvement={improvement:.2}",
                    best.score
                ),
            );
        }

        let mut reasons = best.reasons.clone();
        if context.manual {
            reasons.insert(0, DecisionReason::ManualRequest);
        }
        if self.learning.boost_for(&best.normalized, best.layout) > 0.0 {
            reasons.push(DecisionReason::LearnedPreference);
        }

        Decision::replace(
            best.output,
            Some(best.layout),
            best.score,
            reasons,
            format!(
                "baseline={baseline:.2}, best={:.2}, improvement={improvement:.2}, layout={}",
                best.score,
                best.layout.as_code()
            ),
        )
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

        let score = scorer::score_token(&normalized, layout, &self.learning).total;

        Candidate {
            output,
            normalized,
            layout,
            score,
            reasons,
            mapped,
        }
    }
}
