use crate::{
    casing, context, keyboard,
    learning::LearningStore,
    lexicon,
    models::{
        CandidateExplanation, Decision, DecisionContext, DecisionExplanation, DecisionReason,
        ExceptionSet, Layout, TinyModelExplanation,
    },
    noise_gate::{self, NoiseGateConfig},
    pair_dictionary::{self, PairDictionaryConfig},
    scorer::{self, ScoreBreakdown},
    tiny_nn::{
        self, CandidateSummary, TinyAssistant, TinyFeatureVector, TinyInference, TinyModelConfig,
    },
    typo,
    user_rules::UserRuleStore,
    yo,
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
    pub pair_dictionary: PairDictionaryConfig,
    /// Regex-гейт шума Caramba (T2.2).
    pub noise_gate: NoiseGateConfig,
    /// `learning.enabled`: когда `false`, learning-компонента скоринга
    /// ([`LearningStore::boost_for`]) считается нулём и причина
    /// `DecisionReason::LearnedPreference` не выставляется. Наблюдение
    /// (`observe_user_choice`) гейтится демоном по
    /// `learning.observe_manual_corrections`.
    pub learning_enabled: bool,
    /// K14: авто-Replace remap-кандидата требует словарного output. В
    /// авто-режиме (`manual = false`) финальный Replace кандидата с причиной
    /// `DecisionReason::LayoutMapped` и без `DecisionReason::PairDictionaryMatch`
    /// разрешён только если каждый пробельный компонент переложенного
    /// варианта — цельное слово с весом в словаре целевой раскладки
    /// ([`lexicon::is_single_word`] + [`lexicon::word_weight`] > 0); иначе —
    /// Keep/LowConfidence. Гейт закрывает конвертацию неизвестных слов
    /// вероятностным скорингом («дабл» → «lf,k»: англицизма нет в ru_dict,
    /// baseline ~0). Нормализационные причины (`CaseFixed`/`Yofied` без
    /// `LayoutMapped`) и ручной режим не ограничиваются — иначе умерла бы
    /// ёфикация слов с нулевым весом и DoubleShift-перекладка.
    pub auto_requires_dict_output: bool,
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
            pair_dictionary: PairDictionaryConfig::default(),
            noise_gate: NoiseGateConfig::default(),
            learning_enabled: true,
            auto_requires_dict_output: true,
            tiny_nn: TinyModelConfig::default(),
        }
    }
}

/// Направление парного поиска: определяется сценарием токена.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairDirection {
    /// Латинский токен (набор в EN-раскладке) — ищем среди en-полей,
    /// заменяем ru-полем.
    EnToRu,
    /// Кириллический токен (набор в RU-раскладке) — ищем среди ru-полей,
    /// заменяем en-полем.
    RuToEn,
}

/// Точное попадание парного словаря для токена.
#[derive(Debug, Clone)]
struct PairHit {
    output: String,
    target_layout: Layout,
    weight: f32,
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
    /// Словарь пользователя (T2.3): принудительные замены без порогов.
    pub user_rules: UserRuleStore,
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
            user_rules: UserRuleStore::default(),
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
        self.learning.observe(
            &typed.to_lowercase(),
            &corrected.to_lowercase(),
            layout.clone(),
        );

        if let Some(features) = decision_tiny_features(decision) {
            self.tiny_assistant.manual_feedback(
                typed,
                layout.clone(),
                features,
                &self.config.tiny_nn,
            );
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
                context.active_layout.clone(),
                ScoreBreakdown::default(),
                true,
                vec!["empty token".to_string()],
            );
        }

        // T2.3: блокировки ExceptionApp и небезопасных полей (пароль,
        // терминал с ручным режимом) стоят выше словаря пользователя —
        // правила их не обрабатывают.
        if self
            .exceptions
            .matches_app(context.app_name.as_deref(), context.window_class.as_deref())
        {
            return self.blocked_decision(
                Decision::bypass(DecisionReason::ExceptionApp, "application is excluded"),
                trimmed,
                context.active_layout.clone(),
                ScoreBreakdown::default(),
                true,
                vec!["application/window class is blacklisted".to_string()],
            );
        }

        if context::unsafe_even_for_manual(context) {
            return self.blocked_decision(
                Decision::bypass(DecisionReason::UnsafeField, "password field"),
                trimmed,
                context.active_layout.clone(),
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
                context.active_layout.clone(),
                ScoreBreakdown::default(),
                true,
                vec!["general.allow_manual_in_terminal=false".to_string()],
            );
        }

        // T2.3: словарь пользователя. Точное совпадение без учёта регистра
        // даёт принудительный Replace в целевую раскладку: лимит длины,
        // технический классификатор, гейт шума, парный словарь и пороги
        // скоринга не применяются. Правило стоит выше словарных исключений
        // (слово из exceptions.words всё равно заменяется).
        if let Some(rule) = self.user_rules.lookup(trimmed) {
            let target_layout = rule.target.layout();
            // Замена считается по слову правила (в нижнем регистре), чтобы
            // замена всегда была чистым переложением правила, а не токена;
            // регистр исходника переносится apply_case_pattern:
            // vbh→мир, Vbh→Мир, VBH→МИР.
            let remapped = keyboard::remap_token(&rule.word.to_lowercase(), target_layout.clone());
            let output = casing::apply_case_pattern(trimmed, &remapped);
            return Decision::replace(
                output.clone(),
                Some(target_layout),
                1.0,
                vec![DecisionReason::UserRule],
                format!(
                    "user rule: '{trimmed}' -> '{output}' (target {}, case-insensitive match, thresholds skipped)",
                    rule.target.as_str()
                ),
            );
        }

        if self.exceptions.contains_word(trimmed) {
            return self.blocked_decision(
                Decision::keep(DecisionReason::ExceptionWord, "token is in exception list"),
                trimmed,
                context.active_layout.clone(),
                ScoreBreakdown::default(),
                true,
                vec!["token matched explicit word/abbreviation exception".to_string()],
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
                context.active_layout.clone(),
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
                    context.active_layout.clone(),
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
                    context.active_layout.clone(),
                    ScoreBreakdown::default(),
                    true,
                    vec![format!(
                        "technical classifier={:?}",
                        context::classify_token(trimmed)
                    )],
                );
            }
        }

        // T2.2: regex-гейт шума Caramba (реверс §3.3): токен с ≥8 значимыми
        // (кириллическими) байтами, похожий на аббревиатуру/артикул/цифро-
        // буквенную смесь, не заменяется вовсе.
        if self.config.noise_gate.enabled && noise_gate::is_noise_word(trimmed) {
            return self.blocked_decision(
                Decision::keep(
                    DecisionReason::NoiseGate,
                    format!(
                        "token looks like noise: significant_bytes={}, noise pattern matched",
                        noise_gate::significant_byte_count(trimmed)
                    ),
                ),
                trimmed,
                context.active_layout.clone(),
                ScoreBreakdown::default(),
                true,
                vec![format!(
                    "engine.noise_gate.enabled=true: {} significant bytes (>= 8) \
                     matched a Caramba noise pattern",
                    noise_gate::significant_byte_count(trimmed)
                )],
            );
        }

        // T2.1: точное попадание парного словаря ru↔en. В strict-режиме это
        // бинарное решение Caramba (Replace только по паре), в обычном —
        // парный кандидат получает бонус к скору ниже по конвейеру.
        let mut pair_hit = None;
        if self.config.pair_dictionary.enabled {
            let hit = self.pair_dictionary_hit(trimmed, &normalized_token);
            if self.config.pair_dictionary.strict {
                return self.strict_pair_decision(trimmed, hit, context);
            }
            pair_hit = hit;
        }

        let has_latin = keyboard::has_latin(trimmed);
        let has_cyrillic = keyboard::has_cyrillic(trimmed);

        let baseline_layout = if has_latin && !has_cyrillic {
            Layout::EnUs
        } else if has_cyrillic && !has_latin {
            Layout::Ru
        } else {
            context.active_layout.clone()
        };

        let baseline = scorer::score_token(
            &normalized_token,
            baseline_layout.clone(),
            &self.learning,
            self.config.learning_enabled,
        );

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
            let candidate = self.build_candidate(trimmed, &seed, layout, mapped, context.manual);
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
            let delta = match &candidate.layout {
                Layout::EnUs => delta_en,
                Layout::Ru => delta_ru,
                Layout::Other(_) => 0.0,
            };
            candidate.adjusted_score = candidate.raw_score.with_tiny_nn(delta);
        }

        // T2.1: парный кандидат получает бонус +4.0 к скору (строгий режим
        // выключен — пороги скоринга продолжают применяться, бонус лишь
        // продвигает точную пару наверх).
        if let Some(hit) = &pair_hit {
            let normalized_output = pair_dictionary::normalize_key(&hit.output);
            for candidate in &mut candidates {
                if candidate.layout == hit.target_layout
                    && candidate.normalized == normalized_output
                {
                    candidate.adjusted_score.total += pair_dictionary::PAIR_BONUS;
                    candidate.reasons.push(DecisionReason::PairDictionaryMatch);
                }
            }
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
            // K7: клон — baseline_layout нужен ниже force-ветке
            // forced_remap_decision.
            baseline_layout.clone(),
            baseline,
            &candidates,
            improvement,
            tiny_model_explanation(&tiny_inference, delta_ru, delta_en, &self.config.tiny_nn),
            vec![format!(
                "baseline active_layout={}",
                context.active_layout.clone().as_code()
            )],
        );

        // K7: ручная конвертация последнего слова (DoubleShift-обработчик и
        // hotkey-путь trigger_last_word_conversion ставят force_relayout):
        // если лучший кандидат совпадает с оригиналом (валидное слово своей
        // раскладки — выход AlreadyBestCandidate imminent), запрос
        // пользователя всё равно перекладывает слово в противоположную от
        // baseline раскладку — иначе DoubleShift не переводит валидное слово
        // обратно (оукл → jerk → оукл). Пороги скоринга обходятся; remap
        // невозможен (символы вне KEYMAP, перекладывать нечего) — Keep как
        // раньше. ConvertSelection флаг не ставит: его семантика не меняется.
        if context.manual && context.force_relayout && !replacement_changed {
            if let Some(decision) =
                self.forced_remap_decision(trimmed, baseline_layout.clone(), explanation.clone())
            {
                return decision;
            }
        }

        if !replacement_changed {
            let mut decision = Decision::keep(
                DecisionReason::AlreadyBestCandidate,
                format!(
                    "best candidate already matches input (layout={}, score={:.2})",
                    best.layout.clone().as_code(),
                    best.adjusted_score.total
                ),
            );
            decision.explanation = Some(explanation);
            return decision;
        }

        let keep_probability = tiny_inference.probabilities[0];
        let replace_probability = match &best.layout.clone() {
            Layout::Ru => tiny_inference.probabilities[1],
            Layout::EnUs => tiny_inference.probabilities[2],
            Layout::Other(_) => 0.0,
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

        if (best.adjusted_score.total < self.config.correction_threshold
            || (!context.manual
                && improvement < self.config.confidence_margin
                && !normalization_only
                && !is_common_single_char))
            && !normalization_only
        {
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

        // K14: авто-Replace remap-кандидата требует словарного output.
        // Remap (LayoutMapped) без точной пары (PairDictionaryMatch) в
        // авто-режиме заменяет токен только если переложенный вариант есть в
        // словаре целевой раскладки: иначе вероятностный скоринг конвертирует
        // неизвестные слова («дабл» → «lf,k» — англицизма нет в ru_dict,
        // baseline ~0, а remap-кандидат проходит пороги). Нормализационные
        // причины (CaseFixed/Yofied) сюда не доходят: у них нет LayoutMapped,
        // а их output может законно иметь вес 0 (ёфикация слов вне словаря).
        // Ручной режим — явный запрос пользователя, не ограничивается.
        //
        // Словарность output проверяется по пробельным компонентам: каждый
        // обязан быть ЦЕЛЬНЫМ словарным словом (is_single_word +
        // word_weight > 0). Голый word_weight(normalized) осколку «lf,k» дал
        // бы вес 9.05 — сегменты «lf» и «k» есть в en_dict, а осколок набора
        // в чужой раскладке (K2/C33: «hello,world» — не цельное слово)
        // словарным output не является. Многословная фраза «привет мир»
        // проходит: оба слова цельные и словарные.
        let dictionary_output = best.normalized.split_whitespace().all(|word| {
            lexicon::is_single_word(word) && lexicon::word_weight(best.layout.clone(), word) > 0.0
        });
        if !context.manual
            && self.config.auto_requires_dict_output
            && best
                .reasons
                .iter()
                .any(|reason| matches!(reason, DecisionReason::LayoutMapped))
            && !best
                .reasons
                .iter()
                .any(|reason| matches!(reason, DecisionReason::PairDictionaryMatch))
            && !dictionary_output
        {
            let mut decision = Decision::keep(
                DecisionReason::LowConfidence,
                format!(
                    "auto replace requires dictionary output: remapped '{}' has no weight in {} \
                     (baseline={:.2}, best={:.2})",
                    best.normalized,
                    best.layout.clone().as_code(),
                    baseline.total,
                    best.adjusted_score.total
                ),
            );
            decision.explanation = Some(explanation);
            return decision;
        }

        let mut reasons = best.reasons.clone();
        if context.manual {
            reasons.insert(0, DecisionReason::ManualRequest);
        }
        if self.config.learning_enabled
            && self
                .learning
                .boost_for(&best.normalized, best.layout.clone())
                > 0.0
        {
            reasons.push(DecisionReason::LearnedPreference);
        }
        if best.adjusted_score.tiny_nn > 0.05 {
            reasons.push(DecisionReason::TinyModelAssist);
        }

        let mut decision = Decision::replace(
            best.output,
            Some(best.layout.clone()),
            best.adjusted_score.total,
            reasons,
            format!(
                "baseline={:.2}, best={:.2}, improvement={:.2}, layout={}, ml_delta={:.2}",
                baseline.total,
                best.adjusted_score.total,
                improvement,
                best.layout.clone().as_code(),
                best.adjusted_score.tiny_nn
            ),
        );
        decision.explanation = Some(explanation);
        decision
    }

    /// Направленный lookup парного словаря с гейтом по раскладке токена:
    /// латинский токен ищется среди en-полей (замена ru-полем), кириллический
    /// — среди ru-полей (замена en-полем). Guard: ЦЕЛЬНЫЙ токен (один
    /// буквенный сегмент), имеющий вес в словаре собственной раскладки, парой
    /// не заменяется — иначе strict-режим ломал бы нормальный набор
    /// (hello → руддщ, привет → ghbdtn). Токен, распавшийся на несколько
    /// сегментов («f,f;eh» = f+f+eh), под гард не попадает: это осколок
    /// набора в чужой раскладке (K2, аудит C33), а не правильно набранное
    /// слово — правильно набранный текст с запятой режется границей слова
    /// до движка и в токен целиком не попадает.
    fn pair_dictionary_hit(&self, trimmed: &str, normalized_token: &str) -> Option<PairHit> {
        let dictionary = pair_dictionary::global()?;
        // Guard от пустого лексикона: при незагруженных внешних словарях
        // word_weight возвращает 0 для всего, включая валидно набранные
        // слова, — гард «не трогай валидное слово» ниже молчит, и каждая
        // пара (в обе стороны) заменяет нормальный текст. Без словарей
        // парный путь отключается (консервативное поведение Caramba).
        if !lexicon::are_dictionaries_loaded() {
            return None;
        }
        let direction = match keyboard::dominant_layout(trimmed)? {
            Layout::EnUs => PairDirection::EnToRu,
            Layout::Ru => PairDirection::RuToEn,
            Layout::Other(_) => return None,
        };
        let key = pair_dictionary::normalize_key(trimmed);
        let entry = match direction {
            PairDirection::EnToRu => dictionary.lookup_by_en(&key)?,
            PairDirection::RuToEn => dictionary.lookup_by_ru(&key)?,
        };

        let source_layout = match direction {
            PairDirection::EnToRu => Layout::EnUs,
            PairDirection::RuToEn => Layout::Ru,
        };
        if lexicon::is_single_word(normalized_token)
            && lexicon::word_weight(source_layout, normalized_token) > 0.0
        {
            return None;
        }

        let (output, target_layout) = match direction {
            PairDirection::EnToRu => (entry.ru.clone(), Layout::Ru),
            PairDirection::RuToEn => (entry.en.clone(), Layout::EnUs),
        };
        Some(PairHit {
            output,
            target_layout,
            weight: entry.weight,
        })
    }

    /// Строгий «бинарный» режим Caramba: точная пара → Replace (пороги
    /// скоринга не применяются), промах → Keep.
    fn strict_pair_decision(
        &self,
        trimmed: &str,
        hit: Option<PairHit>,
        context: &DecisionContext,
    ) -> Decision {
        if let Some(hit) = hit {
            let output = casing::apply_case_pattern(trimmed, &hit.output);
            return Decision::replace(
                output,
                Some(hit.target_layout),
                hit.weight,
                vec![DecisionReason::PairDictionaryMatch],
                format!(
                    "strict pair mode: '{}' -> '{}' (pair weight {:.2}, scoring thresholds skipped)",
                    trimmed, hit.output, hit.weight
                ),
            );
        }

        self.blocked_decision(
            Decision::keep(
                DecisionReason::PairDictionaryMiss,
                format!("strict pair mode: no exact pair entry for '{trimmed}'"),
            ),
            trimmed,
            context.active_layout.clone(),
            ScoreBreakdown::default(),
            true,
            vec![format!(
                "engine.pair_dictionary.strict=true: replace only on exact pair hit \
                 (enabled={})",
                self.config.pair_dictionary.enabled
            )],
        )
    }

    /// K7: принудительный remap в противоположную от baseline раскладку для
    /// ручной конвертации последнего слова (`force_relayout`, K7-ветка в
    /// [`Self::decide`]). Валидное слово своей раскладки не даёт более
    /// скорого кандидата (выход AlreadyBestCandidate imminent), но
    /// DoubleShift обязан переводить и обратно (оукл → jerk → оукл):
    /// замена — чистое переложение токена (посимвольный remap, как у
    /// одиночного тапа), AlreadyBestCandidate и пороги скоринга обходятся.
    /// K12c: регистр исходника переносится на результат
    /// ([`casing::apply_case_pattern`], как в user_rules и strict-паре):
    /// «оукл»→«jerk», «Оукл»→«Jerk», «ОУКЛ»→«JERK».
    /// `None` — remap невозможен (символы вне KEYMAP, перекладывать
    /// нечего): вызывающий оставляет Keep как раньше.
    fn forced_remap_decision(
        &self,
        trimmed: &str,
        baseline_layout: Layout,
        explanation: DecisionExplanation,
    ) -> Option<Decision> {
        let target_layout = baseline_layout.opposite();
        let remapped = keyboard::remap_token(trimmed, target_layout.clone());
        if remapped == trimmed {
            return None;
        }
        let output = casing::apply_case_pattern(trimmed, &remapped);
        let confidence = scorer::score_token(
            &remapped.to_lowercase(),
            target_layout.clone(),
            &self.learning,
            self.config.learning_enabled,
        )
        .total;
        let mut decision = Decision::replace(
            output.clone(),
            Some(target_layout.clone()),
            confidence,
            vec![DecisionReason::ManualRequest, DecisionReason::LayoutMapped],
            format!(
                "forced manual relayout: '{trimmed}' -> '{output}' ({}), \
                 AlreadyBestCandidate and thresholds bypassed",
                target_layout.as_code()
            ),
        );
        decision.explanation = Some(explanation);
        Some(decision)
    }

    /// `manual` — ручная конвертация по явному запросу пользователя: в
    /// авто-режиме (`manual = false`) дистанция-1 автокоррект принимается
    /// только для механических правок (см. [`typo::autocorrect_suggestion`]).
    fn build_candidate(
        &self,
        original_input: &str,
        seed: &str,
        layout: Layout,
        mapped: bool,
        manual: bool,
    ) -> Candidate {
        let mut normalized = seed.to_lowercase();
        let mut reasons = Vec::new();

        if mapped {
            reasons.push(DecisionReason::LayoutMapped);
        }

        // Аудит K5/C3: ёфикация прогоняется ДО автокоррекции. Если у токена
        // есть общеизвестный ё-вариант, он и есть правильное слово —
        // дистанция-1 автокоррект к нему не применяется (иначе «меда»
        // успевала переписаться в «мера» до ёфикации: у соседних лемм
        // словарный вес выше, чем у отсутствующих в словаре е-форм).
        let mut yofied = false;
        if self.config.enable_yofication && layout == Layout::Ru {
            if let Some(fixed) = yo::yoficate(&normalized) {
                normalized = fixed;
                reasons.push(DecisionReason::Yofied);
                yofied = true;
            }
        }

        if self.config.enable_typo_fix && !yofied {
            // T2.5: сначала точная таблица опечаток (перестановки и
            // частотные ошибки), затем автокоррекция на расстоянии
            // Левенштейна ≤1 — только для токенов, не найденных ни в одном
            // словаре (en/ru/pair); у кандидатов словарный вес ≥ 6.0,
            // приоритет у замен соседних клавиш. В авто-режиме принимаются
            // только механические правки (qwerty-сосед либо вставка/
            // удаление буквы рядом с намеченной клавишей, аудит K3/K5),
            // в ручном — любые. Регистр переносится ниже case_fix'ом.
            if let Some(fixed) = typo::fix_typo(&normalized, layout.clone()) {
                normalized = fixed.to_string();
                reasons.push(DecisionReason::TypoFixed);
            } else if let Some(suggestion) =
                typo::autocorrect_suggestion(&normalized, layout.clone(), manual)
            {
                normalized = suggestion.word;
                reasons.push(DecisionReason::TypoFixed);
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
        let raw_score = scorer::score_token(
            &normalized,
            layout.clone(),
            &self.learning,
            self.config.learning_enabled,
        );

        Candidate {
            output,
            normalized,
            layout: layout.clone(),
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
        .filter(|candidate| candidate.layout == layout.clone())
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
                layout: candidate.layout.clone(),
                output: candidate.output.clone(),
                normalized: candidate.normalized.clone(),
                mapped: candidate.mapped,
                output_changed: candidate.output_changed,
                reasons: candidate.reasons.clone(),
                score: candidate.adjusted_score,
            })
            .collect(),
        improvement,
        // Единственный вызов — обычный путь решения; hard_blocked выставляет
        // только blocked_decision (свой параметр).
        hard_blocked: false,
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
    use crate::user_rules::UserRuleTarget;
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

    fn strict_engine() -> DecisionEngine {
        let mut engine = engine();
        engine.config.pair_dictionary.strict = true;
        engine
    }

    fn has_reason(decision: &Decision, reason: DecisionReason) -> bool {
        decision.reasons.iter().any(|item| item == &reason)
    }

    #[test]
    fn converts_ghbdtn_to_privet() {
        let decision = engine().decide("ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        // T2.1: замена сделана парным кандидатом с бонусом.
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));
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
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));
    }

    #[test]
    fn strict_mode_replaces_exact_pairs_without_scoring_thresholds() {
        let engine = strict_engine();

        let decision = engine.decide("ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));

        let decision = engine.decide(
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
    fn strict_mode_keeps_unpaired_token() {
        // Фраза не является точной парой (ключи словаря — одиночные слова),
        // в strict-режиме замен нет, обычный скоринг не применяется.
        let decision = strict_engine().decide("ghbdtn vbh", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMiss));

        // Нестрогий режим тот же токен переложит через обычный конвейер.
        let decision = engine().decide("ghbdtn vbh", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет мир"));
    }

    #[test]
    fn strict_mode_guard_keeps_words_of_own_layout() {
        // hello и привет — поля пар, но у них есть вес в словаре своей
        // раскладки: guard запрещает замену правильно набранных слов.
        let engine = strict_engine();

        let decision = engine.decide("hello", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert_eq!(decision.replacement.as_deref(), None);

        let decision = engine.decide(
            "привет",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert_eq!(decision.replacement.as_deref(), None);
    }

    #[test]
    fn disabled_pair_dictionary_falls_back_to_plain_scoring() {
        let mut config = EngineConfig::default();
        config.pair_dictionary.enabled = false;
        let engine = DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default());

        // Обычный скоринг всё ещё перелагает ghbdtn -> привет, но без
        // парного бонуса и без причины PairDictionaryMatch.
        let decision = engine.decide("ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert!(!has_reason(&decision, DecisionReason::PairDictionaryMatch));
    }

    #[test]
    fn pair_bonus_mode_never_touches_correctly_typed_words() {
        let decision = engine().decide("hello", &DecisionContext::default());
        assert_ne!(decision.replacement.as_deref(), Some("руддщ"));
        assert!(!has_reason(&decision, DecisionReason::PairDictionaryMatch));
    }

    #[test]
    fn pair_guard_spares_whole_words_but_reaches_multi_segment_shards() {
        // K2 (аудит C33, гард по цельным словам): «f,f;eh» — «абажур»,
        // набранное в EN-раскладке (клавиши «б» и «ж» дают ',' и ';'). Токен
        // распадается на сегменты f+f+eh — все три есть в en_dict, поэтому
        // word_weight > 0, но это осколок набора в чужой раскладке, а не
        // валидно набранное слово: гард «не трогай валидное слово» действует
        // только на цельные слова, и пара из словаря доезжает до замены.
        let decision = engine().decide("f,f;eh", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("абажур"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));

        // Цельные слова своей раскладки под гардом как раньше (см.
        // strict_mode_guard_keeps_words_of_own_layout): hello и привет —
        // поля пар, но имеют вес в своей раскладке и не заменяются.
        assert_eq!(
            engine().decide("hello", &DecisionContext::default()).action,
            crate::DecisionAction::Keep
        );
        assert_eq!(
            engine()
                .decide(
                    "привет",
                    &DecisionContext {
                        active_layout: Layout::Ru,
                        ..DecisionContext::default()
                    },
                )
                .action,
            crate::DecisionAction::Keep
        );

        // Многосегментный осколок без пары в словаре: «h,jctfq.»
        // (h+j+ctfq) пары не имеет, remap «рбосеайю» — не слово, обычный
        // скоринг оставляет токен как есть.
        let decision = engine().decide("h,jctfq.", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(!has_reason(&decision, DecisionReason::PairDictionaryMatch));
    }

    #[test]
    fn pair_shard_reaches_russian_word_with_trailing_punctuation() {
        // K2: «нужно», набранное в EN — клавиша «ж» даёт ';' в середине
        // слова. Осколок «ye;yj» распадается на сегменты ye+yj, «ye» есть
        // в en_dict (word_weight > 0), но это не валидно набранное слово:
        // суженный до цельных слов гард пропускает пару, и в обычном, и в
        // строгом режиме осколок заменяется русским словом.
        let decision = engine().decide("ye;yj", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("нужно"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));

        // Строгий режим: та же пара заменяет без порогов скоринга.
        let decision = strict_engine().decide("ye;yj", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("нужно"));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));
    }

    #[test]
    fn preserves_case_for_mapped_words() {
        let decision = engine().decide("Ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("Привет"));
    }

    #[test]
    fn yofication_applies_before_case_fix() {
        // Е-форма в нижнем регистре: ёфикатор меняет normalized, регистр не трогается.
        let candidate = engine().build_candidate("еще", "еще", Layout::Ru, false, false);
        assert_eq!(candidate.normalized, "ещё");
        assert_eq!(candidate.output, "ещё");
        assert!(candidate.reasons.contains(&DecisionReason::Yofied));

        // CAPS-исходник: ё-вариант проходит через case-fix и сохраняет
        // верхний регистр — значит, case_fix применяется после ёфикации.
        // (Флага CaseFixed при этом нет: casing::case_changed видит только
        // чистую смену регистра, а здесь вместе с регистром меняется е→ё.
        // Слово без грамматической омонимии: «все» исключено из словаря
        // ёфикатора как форма мн. ч. «весь», см. yo::skips_grammatical_homonyms.)
        let candidate = engine().build_candidate("ПОПЕРЕК", "поперек", Layout::Ru, false, false);
        assert_eq!(candidate.normalized, "поперёк");
        assert_eq!(candidate.output, "ПОПЕРЁК");
        assert!(candidate.reasons.contains(&DecisionReason::Yofied));
        assert!(!candidate.reasons.contains(&DecisionReason::CaseFixed));

        // Title Case аналогично.
        let candidate = engine().build_candidate("Еще", "еще", Layout::Ru, false, false);
        assert_eq!(candidate.output, "Ещё");
    }

    #[test]
    fn yoficates_token_in_full_pipeline() {
        let decision = engine().decide("еще", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("ещё"));
        assert!(has_reason(&decision, DecisionReason::Yofied));
    }

    #[test]
    fn disabled_yofication_keeps_e_form() {
        let config = EngineConfig {
            enable_yofication: false,
            ..EngineConfig::default()
        };
        let engine = DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default());

        let candidate = engine.build_candidate("еще", "еще", Layout::Ru, false, false);
        assert_eq!(candidate.normalized, "еще");
        assert!(!candidate.reasons.contains(&DecisionReason::Yofied));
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

    // learning wiring: learning.enabled=false → буст не применяется.

    #[test]
    fn learning_enabled_true_applies_learned_preference() {
        // Выученная поправка (learning.json): превет → привет. Кандидат
        // «привет» получает learning-компоненту скоринга и причину
        // LearnedPreference.
        let mut learning = LearningStore::default();
        learning.observe("превет", "привет", Layout::Ru);

        let engine_on = DecisionEngine::new(
            EngineConfig::default(),
            ExceptionSet::default(),
            learning.clone(),
        );
        let decision_on = engine_on.decide("превет", &DecisionContext::default());
        assert_eq!(decision_on.replacement.as_deref(), Some("привет"));
        assert!(has_reason(&decision_on, DecisionReason::LearnedPreference));

        let explanation = decision_on.explanation.expect("explanation present");
        assert!(
            explanation
                .candidates
                .iter()
                .any(|candidate| candidate.normalized == "привет" && candidate.score.learning > 0.0),
            "learning boost must reach the candidate score breakdown"
        );
    }

    #[test]
    fn learning_disabled_zeroes_boost_and_learned_preference() {
        // learning.enabled=false: движок не применяет boost_for — ни
        // learning-компоненты скоринга (ровно 0 в разборах), ни причины
        // LearnedPreference.
        let mut learning = LearningStore::default();
        learning.observe("превет", "привет", Layout::Ru);

        let config_off = EngineConfig {
            learning_enabled: false,
            ..EngineConfig::default()
        };
        let engine_off = DecisionEngine::new(config_off, ExceptionSet::default(), learning);
        let decision_off = engine_off.decide("превет", &DecisionContext::default());
        assert_eq!(decision_off.replacement.as_deref(), Some("привет"));
        assert!(!has_reason(
            &decision_off,
            DecisionReason::LearnedPreference
        ));

        let explanation = decision_off.explanation.expect("explanation present");
        assert_eq!(explanation.baseline_score.learning, 0.0);
        assert!(
            explanation
                .candidates
                .iter()
                .all(|candidate| candidate.score.learning == 0.0),
            "no candidate may carry a learning score with learning disabled"
        );
    }

    #[test]
    fn noise_gate_keeps_digit_articul_even_in_manual_mode() {
        // T2.2: токен с ≥8 кириллическими байтами и цифрами — шум; keep с
        // причиной NoiseGate даже при ручной конвертации.
        let decision = engine().decide(
            "проверка123",
            &DecisionContext {
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(has_reason(&decision, DecisionReason::NoiseGate));
    }

    #[test]
    fn noise_gate_keeps_mixed_script_token_in_auto_mode() {
        // Класс [a-z]+: длинный кириллический токен с латинской вставкой —
        // шум; технический классификатор его не перехватывает (нет цифр и
        // служебных символов).
        let decision = engine().decide("проверкаhello", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(has_reason(&decision, DecisionReason::NoiseGate));
    }

    #[test]
    fn noise_gate_skipped_when_disabled() {
        let mut engine = engine();
        engine.config.noise_gate.enabled = false;
        let decision = engine.decide("проверкаhello", &DecisionContext::default());
        assert!(!has_reason(&decision, DecisionReason::NoiseGate));
    }

    #[test]
    fn noise_gate_passes_normal_cyrillic_words() {
        // Обычное кириллическое слово (даже длинное) не гейтится и проходит
        // дальше по конвейеру.
        let decision = engine().decide("проверкапроходит", &DecisionContext::default());
        assert!(!has_reason(&decision, DecisionReason::NoiseGate));
    }

    // T2.3: словарь пользователя.

    fn engine_with_rule(word: &str, target: UserRuleTarget) -> DecisionEngine {
        let mut engine = engine();
        engine.user_rules.add(word, target, 1_700_000_000);
        engine
    }

    #[test]
    fn user_rule_forces_replace_without_thresholds() {
        // Правило «vbh»→ru заменяет всегда: ни min_auto_len, ни технический
        // классификатор, ни гейт шума, ни пороги скоринга не применяются.
        let decision =
            engine_with_rule("vbh", UserRuleTarget::Ru).decide("vbh", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("мир"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::UserRule));
        assert_eq!(decision.confidence, 1.0);
    }

    #[test]
    fn user_rule_transfers_source_case() {
        let engine = engine_with_rule("vbh", UserRuleTarget::Ru);
        // Приёмка T2.3: регистр исходника переносится на замену.
        let decision = engine.decide("Vbh", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("Мир"));

        let decision = engine.decide("VBH", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("МИР"));

        let decision = engine.decide("vbh", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("мир"));
    }

    #[test]
    fn user_rule_forces_replace_to_english_for_cyrillic_token() {
        // Обратное направление: кириллический токен принудительно
        // перекладывается в EN (руддщ → hello).
        let decision = engine_with_rule("руддщ", UserRuleTarget::En).decide(
            "Руддщ",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("Hello"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
        assert!(has_reason(&decision, DecisionReason::UserRule));
    }

    #[test]
    fn user_rule_beats_exception_word() {
        // Правило стоит выше словарных исключений: слово из exceptions.words
        // всё равно заменяется принудительно.
        let mut engine = engine_with_rule("vbh", UserRuleTarget::Ru);
        engine.exceptions.words.push("vbh".to_string());

        let decision = engine.decide("vbh", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("мир"));
        assert!(has_reason(&decision, DecisionReason::UserRule));
        assert!(!has_reason(&decision, DecisionReason::ExceptionWord));
    }

    #[test]
    fn user_rule_beats_noise_gate_and_min_auto_len() {
        // Шумовой токен (T2.2) и токен короче min_auto_len заменяются по
        // правилу — «заменяет всегда».
        let decision = engine_with_rule("проверка123", UserRuleTarget::En)
            .decide("проверка123", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("ghjdthrf123"));
        assert!(has_reason(&decision, DecisionReason::UserRule));

        let decision = engine_with_rule("ми", UserRuleTarget::En).decide(
            "ми",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("vb"));
    }

    #[test]
    fn user_rule_respects_app_and_password_blocks() {
        // Блокировки ExceptionApp и пароля стоят ВЫШЕ правила и не
        // обходятся.
        let engine = engine_with_rule("vbh", UserRuleTarget::Ru);

        let decision = engine.decide(
            "vbh",
            &DecisionContext {
                app_name: Some("code".to_string()),
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Bypass);
        assert!(has_reason(&decision, DecisionReason::ExceptionApp));

        let decision = engine.decide(
            "vbh",
            &DecisionContext {
                field_kind: FieldKind::Password,
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Bypass);
        assert!(has_reason(&decision, DecisionReason::UnsafeField));
    }

    #[test]
    fn without_user_rules_normal_path_is_unchanged() {
        // Отсутствие правил — прежний путь: ни одной причины UserRule.
        let decision = engine().decide("vbh", &DecisionContext::default());
        assert!(!has_reason(&decision, DecisionReason::UserRule));

        // После удаления правила токен снова идёт по обычному конвейеру.
        let mut engine = engine_with_rule("vbh", UserRuleTarget::Ru);
        assert!(engine.user_rules.remove("vbh"));
        let decision = engine.decide("vbh", &DecisionContext::default());
        assert!(!has_reason(&decision, DecisionReason::UserRule));
    }

    // T2.5: таблицы опечаток + автокоррекция на расстоянии Левенштейна ≤1.

    #[test]
    fn typo_table_fixes_teh_in_full_pipeline() {
        let decision = engine().decide("teh", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("the"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn typo_table_fixes_prevet_in_full_pipeline() {
        let decision = engine().decide("превет", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn autocorrect_fixes_extra_char_in_full_pipeline() {
        // ждля → для: лишняя клавиша, «для» есть в словаре с весом ≥ 6.0.
        let decision = engine().decide("ждля", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("для"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn autocorrect_fixes_typo_on_layout_mapped_seed() {
        // руддш = «hello» с одним промахом (ш вместо щ): после переложения
        // в EN получаем «helli», автокоррекция поднимает до «hello»
        // (замена i→o — соседние клавиши).
        let decision = engine().decide(
            "руддш",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.replacement.as_deref(), Some("hello"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn autocorrect_transfers_case_of_source_token() {
        let decision = engine().decide("Ждля", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("Для"));

        // Минимальная длина автокоррекции теперь 4: не «tge», а 4-символьный
        // токен с соседней заменой (p→o — qwerty-соседи).
        let decision = engine().decide("Wprd", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("Word"));
    }

    // Аудит K3/K5: дистанция-1 автокоррект в auto-режиме — только для
    // механических правок.

    #[test]
    fn auto_mode_keeps_valid_word_form_with_non_neighbor_suggestion() {
        // «слова» — валидная словоформа, отсутствующая в лемматизированном
        // словаре; сосед на расстоянии 1 «слово» (замена а→о, не qwerty-соседи)
        // в auto-режиме не принимается.
        let decision = engine().decide("слова", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(!has_reason(&decision, DecisionReason::TypoFixed));
        assert_eq!(decision.replacement.as_deref(), None);
    }

    #[test]
    fn manual_mode_keeps_distance1_corrections_as_before() {
        // Ручная конвертация — как раньше: любой кандидат на расстоянии 1
        // принимается (а→о — не соседи, но ручной режим ведёт себя как до
        // гейта).
        let decision = engine().decide(
            "слова",
            &DecisionContext {
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.replacement.as_deref(), Some("слово"));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn auto_mode_keeps_short_token_with_non_neighbor_substitution() {
        // Аудит K5: «гит» — 3 символа (ниже нового минимума 4), и сосед
        // «щит» — замена г→щ, а г и щ не qwerty-соседи (колонки 6 и 8).
        let decision = engine().decide("гит", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(!has_reason(&decision, DecisionReason::TypoFixed));

        // Ручной режим тоже не исправляет: токен короче минимума автокорректа.
        let decision = engine().decide(
            "гит",
            &DecisionContext {
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(!has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn auto_mode_replaces_adjacent_substitution() {
        // hellp → hello: p→o — qwerty-соседи, механическая правка → Replace.
        let decision = engine().decide("hellp", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("hello"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn yofication_beats_autocorrect_for_yo_words() {
        // Аудит K5/C3: «меда» — е-форма ё-слова. Ёфикация прогоняется ДО
        // автокоррекции: даёт «мёда», и дистанция-1 автокоррект не
        // применяется — до ёфикации автокоррект переписывал «меда» в «мера»
        // (вес «мера» 8.98, у е-форм «меда»/«мёда» вес 0 в лемматизированном
        // ru_dict). Ё-приоритет работает в обоих режимах.
        let candidate = engine().build_candidate("меда", "меда", Layout::Ru, false, false);
        assert_eq!(candidate.normalized, "мёда");
        assert!(candidate.reasons.contains(&DecisionReason::Yofied));
        assert!(!candidate.reasons.contains(&DecisionReason::TypoFixed));

        let candidate = engine().build_candidate("меда", "меда", Layout::Ru, false, true);
        assert_eq!(candidate.normalized, "мёда");
        assert!(!candidate.reasons.contains(&DecisionReason::TypoFixed));

        // Полный конвейер: «мера» не появляется ни в каком виде; TypoFixed
        // нет. Само решение — Keep (LowConfidence: «меда»/«мёда» отсутствуют
        // в словаре, вес считается по n-граммам; Replace появится после
        // синхронизации данных ru_dict, аудит C3).
        let decision = engine().decide("меда", &DecisionContext::default());
        assert_ne!(decision.replacement.as_deref(), Some("мера"));
        assert!(!has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn yo_homonym_wordform_stays_untouched() {
        // Аудит C32: «села» — грамматический омоним («она села»), исключён
        // из словаря ёфикатора: фраза не ёфицируется и не исправляется.
        let decision = engine().decide("она села", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert_eq!(decision.replacement.as_deref(), None);
        assert!(!has_reason(&decision, DecisionReason::TypoFixed));
        assert!(!has_reason(&decision, DecisionReason::Yofied));
    }

    #[test]
    fn disabled_typo_fix_keeps_unknown_tokens() {
        let config = EngineConfig {
            enable_typo_fix: false,
            ..EngineConfig::default()
        };
        let engine = DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default());

        for token in ["превет", "ждля", "teh"] {
            let decision = engine.decide(token, &DecisionContext::default());
            assert_eq!(
                decision.replacement.as_deref(),
                None,
                "{token} must not be replaced with typo fix disabled"
            );
        }
    }

    #[test]
    fn real_words_are_never_autocorrected() {
        // Негативные тесты: известные слова не «исправляются» ни таблицей,
        // ни Левенштейном.
        let engine = engine();
        for (token, layout) in [
            ("the", Layout::EnUs),
            ("hello", Layout::EnUs),
            ("world", Layout::EnUs),
            ("привет", Layout::Ru),
            ("для", Layout::Ru),
            ("мир", Layout::Ru),
        ] {
            let decision = engine.decide(
                token,
                &DecisionContext {
                    active_layout: layout,
                    ..DecisionContext::default()
                },
            );
            assert_eq!(
                decision.replacement.as_deref(),
                None,
                "real word {token} must not be rewritten"
            );
        }
    }

    // K7: ручная конвертация последнего слова форсирует противоположную
    // раскладку. force_relayout ставят DoubleShift-обработчик и hotkey-путь
    // trigger_last_word_conversion; ConvertSelection и авто-режим — нет.

    fn manual_force_context() -> DecisionContext {
        DecisionContext {
            manual: true,
            force_relayout: true,
            ..DecisionContext::default()
        }
    }

    #[test]
    fn manual_force_relayout_converts_valid_latin_word_to_ru() {
        // jerk — валидное слово EN: раньше manual давал Keep
        // (AlreadyBestCandidate — ранний выход best==original срабатывал до
        // manual-логики). С force_relayout слово перекладывается в RU.
        let decision = engine().decide("jerk", &manual_force_context());
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("оукл"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::ManualRequest));
        assert!(has_reason(&decision, DecisionReason::LayoutMapped));
    }

    #[test]
    fn manual_force_relayout_converts_valid_cyrillic_word_back_to_en() {
        // Обратная сторона: DoubleShift возвращает слово в EN (оукл → jerk).
        let decision = engine().decide(
            "оукл",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..manual_force_context()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("jerk"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
        assert!(has_reason(&decision, DecisionReason::ManualRequest));
        assert!(has_reason(&decision, DecisionReason::LayoutMapped));
    }

    // K12c: форс-путь переносит регистр исходника на результат
    // (apply_case_pattern, как в user_rules и strict-паре). Фиксация
    // фактического поведения apply_case_pattern для стандартных паттернов.

    #[test]
    fn manual_force_relayout_transfers_lower_case() {
        // «оукл» (Lower) → «jerk»: нижний регистр сохраняется.
        let decision = engine().decide(
            "оукл",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..manual_force_context()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("jerk"));
    }

    #[test]
    fn manual_force_relayout_transfers_title_case() {
        // «Оукл» (Title) → «Jerk»: title-case результата, не «JERK» и не
        // «jerk».
        let decision = engine().decide(
            "Оукл",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..manual_force_context()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("Jerk"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
    }

    #[test]
    fn manual_force_relayout_transfers_upper_case() {
        // «ОУКЛ» (Upper) → «JERK»: верхний регистр сохраняется целиком.
        let decision = engine().decide(
            "ОУКЛ",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..manual_force_context()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("JERK"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
    }

    #[test]
    fn manual_force_relayout_converts_hello_to_ru() {
        // hello — поле пары, но гард парного словаря щадит валидное слово
        // своей раскладки; force_relayout перекладывает принудительно.
        let decision = engine().decide("hello", &manual_force_context());
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("руддщ"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::ManualRequest));
        assert!(has_reason(&decision, DecisionReason::LayoutMapped));
    }

    #[test]
    fn manual_without_force_keeps_valid_word_hello() {
        // ConvertSelection-семантика (manual без force_relayout) не
        // изменилась: валидное слово остаётся как есть — AlreadyBestCandidate.
        let decision = engine().decide(
            "hello",
            &DecisionContext {
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(has_reason(&decision, DecisionReason::AlreadyBestCandidate));
        assert_eq!(decision.replacement.as_deref(), None);
    }

    #[test]
    fn auto_mode_without_force_is_unchanged() {
        // auto-режим (manual=false, force_relayout=false) — прежнее поведение:
        // валидные слова обеих раскладок не заменяются.
        assert_eq!(
            engine().decide("hello", &DecisionContext::default()).action,
            crate::DecisionAction::Keep
        );
        assert_eq!(
            engine().decide("jerk", &DecisionContext::default()).action,
            crate::DecisionAction::Keep
        );
        // И обратное направление.
        assert_eq!(
            engine()
                .decide(
                    "привет",
                    &DecisionContext {
                        active_layout: Layout::Ru,
                        ..DecisionContext::default()
                    },
                )
                .action,
            crate::DecisionAction::Keep
        );
    }

    // K14: авто-Replace remap-кандидата требует словарного output.

    #[test]
    fn auto_remap_without_dictionary_output_is_kept() {
        // «дабл» отсутствует в ru_dict (словарный вес ~0): remap-кандидат
        // «lf,k» веса в EN-словаре не имеет — авто-режим больше не
        // конвертирует неизвестные слова (до K14: Replace «lf,k»,
        // LayoutMapped).
        let decision = engine().decide("дабл", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert_eq!(decision.replacement.as_deref(), None);
        assert!(has_reason(&decision, DecisionReason::LowConfidence));
    }

    #[test]
    fn auto_remap_gate_disabled_restores_plain_scoring() {
        // engine.auto_requires_dict_output=false — прежнее поведение:
        // remap-кандидат заменяет без словарного веса.
        let config = EngineConfig {
            auto_requires_dict_output: false,
            ..EngineConfig::default()
        };
        let engine = DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default());
        let decision = engine.decide("дабл", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("lf,k"));
        assert!(has_reason(&decision, DecisionReason::LayoutMapped));
    }

    #[test]
    fn auto_remap_requires_dictionary_output() {
        // Прямая проверка требования: замена разрешена, только когда output —
        // цельные словарные слова целевой раскладки. «lf,k» — осколок набора
        // (K2/C33): цельным словом не является, хотя его сегменты «lf»/«k»
        // есть в en_dict — голый word_weight(normalized) дал бы ему 9.05.
        let engine = engine();
        assert!(
            lexicon::word_weight(Layout::Ru, "дабл") <= 0.0,
            "precondition: «дабл» has no weight in ru_dict"
        );
        assert!(
            lexicon::word_weight(Layout::EnUs, "lf,k") > 0.0,
            "precondition: segment fallback gives «lf,k» a weight — the gate \
             must require whole words (lexicon::is_single_word), not the raw sum"
        );
        assert!(!lexicon::is_single_word("lf,k"));
        assert!(lexicon::is_single_word("hello"));
        assert!(lexicon::word_weight(Layout::Ru, "привет") > 0.0);

        let decision = engine.decide("дабл", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
    }

    #[test]
    fn pair_dictionary_matches_pass_the_dictionary_gate() {
        // Точная пара проходит: у кандидата есть PairDictionaryMatch, гейт
        // требует словарный output только у remap-кандидатов без пары.
        let decision = engine().decide("ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));

        let decision = engine().decide("nt,z", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("тебя"));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));
    }

    #[test]
    fn typo_and_normalization_replacements_pass_the_dictionary_gate() {
        // typo-замена: кандидат не remap (родная раскладка), output «hello»
        // словарный — Replace как раньше.
        let decision = engine().decide("hellp", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("hello"));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));

        // Валидное слово своей раскладки — Keep как раньше.
        let decision = engine().decide("привет", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
    }

    #[test]
    fn manual_mode_is_not_restricted_by_dictionary_gate() {
        // Ручная конвертация — явный запрос пользователя: remap без
        // словарного веса заменяет (force_relayout: jerk → «оукл», «оукл»
        // в ru_dict веса не имеет), пороги и гейт обходятся.
        assert!(lexicon::word_weight(Layout::Ru, "оукл") <= 0.0);
        let decision = engine().decide("jerk", &manual_force_context());
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("оукл"));
        assert!(has_reason(&decision, DecisionReason::LayoutMapped));
        assert!(has_reason(&decision, DecisionReason::ManualRequest));
    }
}
