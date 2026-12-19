use std::cell::Cell;

use crate::{
    casing, context, keyboard,
    learning::LearningStore,
    lexicon,
    models::{
        CandidateExplanation, Decision, DecisionAction, DecisionContext, DecisionExplanation,
        DecisionReason, ExceptionSet, Layout, TinyModelExplanation,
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

thread_local! {
    /// CW2-B5: признак автоматической границы слова демона — Keep-решения
    /// не собирают `DecisionExplanation` (и не клонируют кандидатов ради неё).
    /// Ручные пути и CLI/IPC-конвертация флаг не ставят.
    static AUTO_KEEP_EXPLANATION_SKIPPED: Cell<bool> = const { Cell::new(false) };
}

/// CW2-B5: выполнить `f` в режиме автоматической границы слова демона.
/// На решениях, которые заканчиваются Keep (и только на них), движок не
/// собирает `DecisionExplanation` и не клонирует кандидатов для неё.
/// Replace-решения сохраняют объяснение (по нему учится tiny-модель), ручные
/// пути и CLI/IPC-конвертация работают как раньше. Флаг потоколокальный и
/// восстанавливается на выходе, в том числе при панике.
pub fn with_auto_keep_explanation_skipped<R>(f: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            AUTO_KEEP_EXPLANATION_SKIPPED.with(|flag| flag.set(self.0));
        }
    }
    let previous = AUTO_KEEP_EXPLANATION_SKIPPED.with(|flag| flag.replace(true));
    let _restore = Restore(previous);
    f()
}

/// CW2-B5: скипать ли объяснение Keep-решения для данного контекста.
/// Ручной запрос никогда не скипает — даже внутри потока-скоупа границы.
fn skip_keep_explanation_for(context: &DecisionContext) -> bool {
    !context.manual && AUTO_KEEP_EXPLANATION_SKIPPED.with(Cell::get)
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub min_auto_len: usize,
    pub correction_threshold: f32,
    pub confidence_margin: f32,
    pub enable_typo_fix: bool,
    pub enable_case_fix: bool,
    pub enable_yofication: bool,
    pub allow_manual_in_terminal: bool,
    /// T3: точная двухбуквенная пара парного словаря (`yt` → `не`) обходит
    /// ShortToken-гейт `min_auto_len` в авто-режиме. `false` возвращает
    /// прежнее поведение — короткий токен остаётся Keep/ShortToken.
    /// Действует только при `pair_dictionary.enabled`.
    pub allow_short_pair_conversions: bool,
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
    /// K14: порог длины (в буквах исходного токена, [`keyboard::alphabetic_len`])
    /// для обхода словарного требования `auto_requires_dict_output`. Длинное
    /// переложенное слово (>= порога) в авто-режиме заменяется без словарного
    /// output: опечатка сохраняется буква-в-букву, а mapped-сиды не правятся
    /// typo-таблицами/ёфикацией. C3: обход разрешён только цельному слову
    /// (`lexicon::is_single_word` remapped-output); многосегментные осколки с
    /// пунктуацией от переложения bypass не получают. C1: для mapped-сида с
    /// нецельным однотокенным output (не `is_single_word`) сегментная
    /// lexicon-компонента скоринга равна нулю (`scorer::score_token`); это не
    /// зависит от длины токена и ручного/selection-режима (явное исключение —
    /// выключенный словарный гейт `auto_requires_dict_output=false` в
    /// авто-режиме: он сохраняет прежний plain-scoring, см. build_candidate).
    /// `0` выключает послабление. Решения с этим обходом помечаются
    /// `DecisionReason::LayoutMappedLong` и не участвуют в обучении.
    pub auto_long_mapped_min_len: usize,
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
            allow_short_pair_conversions: true,
            pair_dictionary: PairDictionaryConfig::default(),
            noise_gate: NoiseGateConfig::default(),
            learning_enabled: true,
            auto_requires_dict_output: true,
            auto_long_mapped_min_len: 8,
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

/// M2: минимальный вес пары для обхода ShortToken в авто-режиме. Вес пары —
/// это вес слова-источника из целевого словаря; порог отсекает редкие
/// двухбуквенные сокращения вне en_dict («fd»→«ав» 7.53, «hz»→«ря» 7.15),
/// сохраняя частотные пары вроде «yt»→«не» (9.0).
const SHORT_PAIR_MIN_WEIGHT: f32 = 8.0;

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

/// X3: распространённые односимвольные токены, освобождённые от порога
/// `min_auto_len`. Длина считается в СИМВОЛАХ, а не в байтах: кириллические
/// «я», «о», «ы» занимают два байта UTF-8, и байтовый гейт `len() == 1`
/// делал кириллические ветки мёртвым кодом.
fn is_common_single_char(token: &str) -> bool {
    token.chars().count() == 1
        && matches!(
            token.to_lowercase().as_str(),
            "z" | "я" | "a" | "о" | "i" | "ы"
        )
}

/// D4: перенос регистра входного токена на нормализованный кандидат при
/// выключенном `enable_case_fix`. В отличие от [`casing::apply_case_pattern`]
/// не схлопывает Mixed-паттерн в нижний регистр кандидата:
/// - при равном числе символов флаги верхнего регистра исходника копируются
///   на кандидат позиционно («ПрИвЕт» остаётся «ПрИвЕт»);
/// - при разном числе символов переносятся только цельнословные классы
///   (Upper/Title/Lower); Mixed и DoubleCaps оставляют естественный регистр
///   кандидата — не изобретаем отображение, которого нет.
fn preserve_input_case(source: &str, corrected: &str) -> String {
    let source_chars: Vec<char> = source.chars().collect();
    let corrected_chars: Vec<char> = corrected.chars().collect();

    if source_chars.len() == corrected_chars.len() {
        let mut result = String::with_capacity(corrected.len());
        for (src, dst) in source_chars.iter().zip(corrected_chars.iter()) {
            if src.is_uppercase() {
                result.extend(dst.to_uppercase());
            } else if src.is_lowercase() {
                result.extend(dst.to_lowercase());
            } else {
                result.push(*dst);
            }
        }
        return result;
    }

    match casing::detect_pattern(source) {
        casing::CasePattern::Upper => corrected.to_uppercase(),
        casing::CasePattern::Title => casing::apply_case_pattern(source, corrected),
        casing::CasePattern::Lower => corrected.to_lowercase(),
        // Mixed/DoubleCaps: отображение регистра по длинному слову не
        // определено — оставляем кандидат как есть.
        casing::CasePattern::DoubleCaps | casing::CasePattern::Mixed => corrected.to_string(),
    }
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
        // K14: LayoutMappedLong — авто-перекладка длинного слова без
        // словарного output, не факт предпочтения пользователя; не учим.
        if !decision_feeds_learning(decision) {
            return;
        }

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
        if !decision_feeds_learning(Some(decision)) {
            return;
        }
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
        // CW2-B5: Keep на автоматической границе демона не собирает
        // объяснение; Replace и все ручные/CLI/IPC-пути — как раньше.
        let skip_keep_explanation = skip_keep_explanation_for(context);

        if trimmed.is_empty() {
            return self.blocked_decision(
                Decision::keep(DecisionReason::AlreadyBestCandidate, "empty token"),
                trimmed,
                context.active_layout.clone(),
                ScoreBreakdown::default(),
                true,
                vec!["empty token".to_string()],
                skip_keep_explanation,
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
                skip_keep_explanation,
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
                skip_keep_explanation,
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
                skip_keep_explanation,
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
            // Фантомное правило той же раскладки: переложение даёт тот же
            // текст — Replace был бы нулевым (ноль бэкспейсов), но всё равно
            // флипал раскладку и считал коррекцию. Такое правило не
            // срабатывает: токен идёт обычным конвейером решения ниже.
            if output != trimmed {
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
        }

        if self.exceptions.contains_word(trimmed) {
            return self.blocked_decision(
                Decision::keep(DecisionReason::ExceptionWord, "token is in exception list"),
                trimmed,
                context.active_layout.clone(),
                ScoreBreakdown::default(),
                true,
                vec!["token matched explicit word/abbreviation exception".to_string()],
                skip_keep_explanation,
            );
        }

        // X3: минимальная длина — порог АВТО-замены. Ручная конвертация
        // последнего слова короткими словами («на», «по», «из» → yf, gj, bp)
        // законна: для manual гейт не действует, явный запрос пользователя.
        // точная двухбуквенная пара («yt» → «не»)
        // обходит гейт в авто-режиме при allow_short_pair_conversions.
        let short_pair_exempt =
            !context.manual && self.short_pair_gate_bypassed(trimmed, &normalized_token);
        if !context.manual
            && !is_common_single_char(trimmed)
            && keyboard::layout_letter_len(trimmed) < self.config.min_auto_len
            && !short_pair_exempt
        {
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
                    "layout_letter_len={} is below min_auto_len={}",
                    keyboard::layout_letter_len(trimmed),
                    self.config.min_auto_len
                )],
                skip_keep_explanation,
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
                    skip_keep_explanation,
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
                    skip_keep_explanation,
                );
            }
        }

        // regex-гейт шума Caramba: токен с ≥8 значимыми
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
                skip_keep_explanation,
            );
        }

        // T2.1: точное попадание парного словаря ru↔en. В strict-режиме это
        // бинарное решение Caramba (Replace только по паре), в обычном —
        // парный кандидат получает бонус к скору ниже по конвейеру.
        // strict — политика НАД решениями движка,
        // а не над механическими жестами пользователя: запрос с
        // force_relayout (DoubleShift, hotkey-путь, CLI --manual) обходит
        // strict — иначе жест молча ничего не делал на токене без точной
        // пары (все словоформы и обратная перекладка леммы: «привет» →
        // ghbdtn), ломая контракты чистой перекладки (toggle-back).
        // ConvertSelection (manual без force) — «умный»
        // запрос, остаётся под strict.
        let mut pair_hit = None;
        if self.config.pair_dictionary.enabled {
            let hit = self.pair_dictionary_hit(trimmed, &normalized_token);
            let forced_gesture = context.manual && context.force_relayout;
            if self.config.pair_dictionary.strict && !forced_gesture {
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
            false,
        );

        let mapped_en = keyboard::remap_token(trimmed, Layout::EnUs);
        let mapped_ru = keyboard::remap_token(trimmed, Layout::Ru);

        // G1/D3: в авто-режиме валидное цельное слово из словаря своей
        // раскладки не перекладывается в чужую только потому, что переложение
        // случайно оказалось словарным/высокоскоринговым («ешь» → «tim»,
        // «жду» → «;le»). Это тот же принцип guard'а парного словаря
        // (`pair_dictionary_hit`), но для mapped-кандидатов обычного
        // скоринга. Ручной/force-путь не ограничивается.
        let source_is_valid_word = !context.manual
            && ((has_latin && !has_cyrillic && baseline_layout == Layout::EnUs)
                || (has_cyrillic && !has_latin && baseline_layout == Layout::Ru))
            && normalized_token
                .chars()
                .all(|ch| ch.is_alphabetic() || ch == '\'' || ch == '-')
            && lexicon::is_single_word(&normalized_token)
            && lexicon::is_dictionary_loaded_for(baseline_layout.clone())
            && lexicon::word_weight(baseline_layout.clone(), &normalized_token) > 0.0;

        let mut seeds = vec![
            (trimmed.to_string(), Layout::EnUs, false),
            (trimmed.to_string(), Layout::Ru, false),
        ];

        if !source_is_valid_word && mapped_en != trimmed {
            seeds.push((mapped_en, Layout::EnUs, true));
        }

        if !source_is_valid_word && mapped_ru != trimmed {
            seeds.push((mapped_ru, Layout::Ru, true));
        }

        let mut candidates = Vec::new();
        for (seed, layout, mapped) in seeds {
            let candidate = self.build_candidate(
                trimmed,
                &seed,
                layout,
                mapped,
                context.manual,
                context.force_relayout,
            );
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
                // Обе стороны нормализуются одинаково (ё→е): candidate.normalized
                // сохраняет ё (ёфикация/переложение), а hit.output без
                // нормализации кандидата никогда не совпадала бы для ё-слов.
                if candidate.layout == hit.target_layout
                    && pair_dictionary::normalize_key(&candidate.normalized) == normalized_output
                {
                    candidate.adjusted_score.total += pair_dictionary::PAIR_BONUS;
                    candidate.reasons.push(DecisionReason::PairDictionaryMatch);
                }
            }
        }

        let Some(best) = candidates.iter().max_by(|left, right| {
            left.adjusted_score
                .total
                .total_cmp(&right.adjusted_score.total)
        }) else {
            return self.blocked_decision(
                Decision::keep(DecisionReason::AlreadyBestCandidate, "no candidates"),
                trimmed,
                baseline_layout,
                baseline,
                false,
                vec!["candidate generation returned no alternatives".to_string()],
                skip_keep_explanation,
            );
        };

        let improvement = best.adjusted_score.total - baseline.total;
        let replacement_changed = best.output_changed;
        let normalization_only = !best.mapped
            && best
                .reasons
                .iter()
                .any(|reason| matches!(reason, DecisionReason::CaseFixed | DecisionReason::Yofied));
        // CW2-B5: объяснение строится лениво — на Keep автоматической
        // границы демона его нет вовсе (кандидаты не клонируются), а
        // Replace/ручные пути получают его как раньше.
        let build_explanation_now = || {
            build_explanation(
                trimmed,
                baseline_layout.clone(),
                baseline,
                &candidates,
                improvement,
                tiny_model_explanation(&tiny_inference, delta_ru, delta_en, &self.config.tiny_nn),
                vec![format!(
                    "baseline active_layout={}",
                    context.active_layout.clone().as_code()
                )],
            )
        };

        // Ручная конвертация последнего слова (DoubleShift-
        // обработчик и hotkey-путь trigger_last_word_conversion ставят
        // force_relayout) — ЧИСТОЕ переложение в противоположную от baseline
        // раскладку: запрос пользователя перекладывает слово, даже если это
        // валидное слово своей раскладки (иначе DoubleShift не переводит его
        // обратно: оукл → jerk → оукл). Опечатки в этом режиме не правятся
        // (см. [`Self::build_candidate`]), поэтому лучший кандидат — либо
        // исходное слово, либо его чистое переложение; порог скоринга и выход
        // AlreadyBestCandidate обходятся в обоих случаях (словоформа без
        // словарного веса иначе получала LowConfidence, и DoubleShift молча
        // не срабатывал). remap невозможен (символы вне KEYMAP, перекладывать
        // нечего) — обычный конвейер. ConvertSelection флаг не ставит: его
        // семантика не меняется.
        if context.manual && context.force_relayout {
            if let Some(decision) =
                self.forced_remap_decision(trimmed, baseline_layout.clone(), build_explanation_now())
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
            if !skip_keep_explanation {
                decision.explanation = Some(build_explanation_now());
            }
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
            let mut decision = Decision::keep(
                DecisionReason::TinyModelVeto,
                format!(
                    "tiny model rejected borderline replace (keep={keep_probability:.2}, replace={replace_probability:.2})"
                ),
            );
            if !skip_keep_explanation {
                let mut explanation = build_explanation_now();
                explanation.notes.push(format!(
                    "tiny model veto: keep={keep_probability:.2}, replace={replace_probability:.2}"
                ));
                decision.explanation = Some(explanation);
            }
            return decision;
        }

        if (best.adjusted_score.total < self.config.correction_threshold
            || (!context.manual
                && improvement < self.config.confidence_margin
                && !normalization_only
                && !is_common_single_char(trimmed)))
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
            if !skip_keep_explanation {
                decision.explanation = Some(build_explanation_now());
            }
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
        // K14 (длинные слова): переложение длинного токена (>= порога,
        // `auto_long_mapped_min_len > 0`) не обязано быть словарным — опечатка
        // перекладывается буква-в-букву и сохраняется, поэтому обход гейта
        // безопасен. Длина считается по исходному токену: осколки с
        // пунктуацией, разворачивающейся в дополнительные буквы («h,jctfq.» —
        // 6 букв → 8-буквенный remap), не должны проходить порог длинного
        // слова (K2/C33). C3: обход разрешён только когда remapped-target
        // (best.normalized) — цельное буквенное слово (`is_single_word`):
        // «обратись» → «j,hfnbcm» или «дребезжания» → «lht,tp;fybz» содержат
        // пунктуацию, созданную самим переложением, и bypass не получают
        // (Keep/LowConfidence). M3: цель обязана состоять только из букв, а
        // исходник быть чистым переложением одного скрипта (не mixed-script и
        // все символы — клавиши целевой раскладки, включая `, . ; [ ] ' \``):
        // иначе неизвестные смешанные («приветworld») или пунктуационные
        // («ghbdtn-hello») токены конвертировались бы мимо словарного гейта.
        // T4-опечатка «Hf,jnjcgjcj,yjcnm» проходит: это чистый латинский
        // ввод с клавишами-буквами RU, output — одно кириллическое слово.
        // Помечаем обход DecisionReason::LayoutMappedLong (наблюдаемость) и
        // не учим его.
        let clean_relayout_source = !keyboard::has_mixed_script(trimmed)
            && trimmed
                .chars()
                .all(|ch| keyboard::map_char(ch, best.layout.clone()) != ch);
        let alphabetic_output = best.normalized.chars().all(char::is_alphabetic);
        let long_mapped_bypass = !context.manual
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
            && lexicon::is_single_word(&best.normalized)
            && alphabetic_output
            && clean_relayout_source
            && self.config.auto_long_mapped_min_len > 0
            && keyboard::alphabetic_len(trimmed) >= self.config.auto_long_mapped_min_len;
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
            && !long_mapped_bypass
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
            if !skip_keep_explanation {
                decision.explanation = Some(build_explanation_now());
            }
            return decision;
        }

        let mut reasons = best.reasons.clone();
        if long_mapped_bypass {
            reasons.push(DecisionReason::LayoutMappedLong);
        }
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
            best.output.clone(),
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
        // Replace сохраняет объяснение всегда: tiny_model.features нужны
        // обучению (decision_tiny_features), а CLI/IPC JSON — как раньше.
        decision.explanation = Some(build_explanation_now());
        decision
    }

    /// Направленный lookup парного словаря с гейтом по раскладке токена:
    /// латинский токен ищется среди en-полей (замена ru-полем), кириллический
    /// — среди ru-полей (замена en-полем). Guard: ЦЕЛЬНЫЙ токен (один
    /// буквенный сегмент), имеющий вес в словаре собственной раскладки, парой
    /// не заменяется — иначе strict-режим ломал бы нормальный набор
    /// (hello → руддщ, привет → ghbdtn). Токен, распавшийся на несколько
    /// сегментов («f,f;eh» = f+f+eh), под гард не попадает: это осколок
    /// набора в чужой раскладке, а не правильно набранное
    /// слово — правильно набранный текст с запятой режется границей слова
    /// до движка и в токен целиком не попадает.
    fn pair_dictionary_hit(&self, trimmed: &str, normalized_token: &str) -> Option<PairHit> {
        let dictionary = pair_dictionary::global()?;
        let direction = match keyboard::dominant_layout(trimmed)? {
            Layout::EnUs => PairDirection::EnToRu,
            Layout::Ru => PairDirection::RuToEn,
            Layout::Other(_) => return None,
        };
        // Guard от пустого лексикона — теперь по языку направления: при
        // незагруженном внешнем словаре исходной раскладки word_weight
        // возвращает 0 для всего, включая валидно набранные слова, — гард
        // «не трогай валидное слово» ниже молчит, и каждая пара заменяет
        // нормальный текст. Направление без реальных данных отключается
        // (консервативное поведение Caramba); соседнее направление, чей
        // словарь загружен, продолжает работать.
        let source_layout = match direction {
            PairDirection::EnToRu => Layout::EnUs,
            PairDirection::RuToEn => Layout::Ru,
        };
        if !lexicon::is_dictionary_loaded_for(source_layout.clone()) {
            return None;
        }
        let key = pair_dictionary::normalize_key(trimmed);
        let entry = match direction {
            PairDirection::EnToRu => dictionary.lookup_by_en(&key)?,
            PairDirection::RuToEn => dictionary.lookup_by_ru(&key)?,
        };

        // G1: гард «не трогай валидное слово своей раскладки» применяется
        // только к токенам из слово-символов (буквы, апостроф, дефис).
        // Запятая/точка/точка с запятой/скобка в чужой раскладке — это буквы
        // б/ю/ж/х: токен вроде «[kt,», «le,» или «f;» распадается на
        // сегменты, которые случайно оказываются английскими словами
        // (kt/le/pe/f/j), но валидно набранным словом не является.
        let pure_word_chars = normalized_token
            .chars()
            .all(|ch| ch.is_alphabetic() || ch == '\'' || ch == '-');
        if pure_word_chars
            && lexicon::is_single_word(normalized_token)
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

    /// T3: обратная проверка пары для обхода ShortToken-гейта. Прямой
    /// lookup (`pair_dictionary_hit`) уже нашёл пару; здесь та же пара
    /// подтверждается встречным индексом (`lookup_by_ru` для en→ru и
    /// `lookup_by_en` для ru→en): обратная запись обязана указывать тот же
    /// исходный токен (с той же нормализацией ключа).
    fn short_pair_reverse_confirms(&self, trimmed: &str, hit: &PairHit) -> bool {
        let Some(dictionary) = pair_dictionary::global() else {
            return false;
        };
        let key = pair_dictionary::normalize_key(trimmed);
        let output_key = pair_dictionary::normalize_key(&hit.output);
        match keyboard::dominant_layout(trimmed) {
            Some(Layout::EnUs) => dictionary
                .lookup_by_ru(&output_key)
                .is_some_and(|entry| pair_dictionary::normalize_key(&entry.en) == key),
            Some(Layout::Ru) => dictionary
                .lookup_by_en(&output_key)
                .is_some_and(|entry| pair_dictionary::normalize_key(&entry.ru) == key),
            _ => false,
        }
    }

    /// обход ShortToken-гейта для двухбуквенной точной пары (например,
    /// «yt» → «не»). Гейт `min_auto_len` не действует только при включённом
    /// `engine.allow_short_pair_conversions`, включённом парном словаре,
    /// чистом буквенном токене ровно из 2 буквенных символов, отсутствии
    /// исходника в словаре своей раскладки, достаточной уверенности пары
    /// (вес >= [`SHORT_PAIR_MIN_WEIGHT`]) и точном попадании пары с обратным
    /// подтверждением. Guard валидного исходного слова внутри
    /// [`Self::pair_dictionary_hit`] остаётся в силе (it/on/to — слова своей
    /// раскладки → `None`). M2: без порога уверенности англ. сокращения вне
    /// en_dict («fd»→«ав», «hz»→«ря») авто-конвертировались.
    fn short_pair_gate_bypassed(&self, trimmed: &str, normalized_token: &str) -> bool {
        if !self.config.allow_short_pair_conversions
            || !self.config.pair_dictionary.enabled
            || keyboard::layout_letter_len(trimmed) != 2
        {
            return false;
        }
        let source_layout = match keyboard::dominant_layout(trimmed) {
            Some(Layout::EnUs) => Layout::EnUs,
            Some(Layout::Ru) => Layout::Ru,
            _ => return false,
        };
        // Явная проверка отсутствия исходника в его словаре (дублирует
        // guard парного lookup'а, но фиксирует требование M2 здесь).
        if lexicon::word_weight(source_layout, normalized_token) > 0.0 {
            return false;
        }
        let Some(hit) = self.pair_dictionary_hit(trimmed, normalized_token) else {
            return false;
        };
        if hit.weight < SHORT_PAIR_MIN_WEIGHT {
            return false;
        }
        self.short_pair_reverse_confirms(trimmed, &hit)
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
            skip_keep_explanation_for(context),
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
        // Confidence здесь только наблюдается (решение возвращается без
        // порогов), но mapped-флаг передаётся как для любого mapped-сида:
        // нецельный однотокенный remap-output не получает сегментный
        // словарный бонус (C1).
        let confidence = scorer::score_token(
            &remapped.to_lowercase(),
            target_layout.clone(),
            &self.learning,
            self.config.learning_enabled,
            true,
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

    /// Политика правки опечаток точной курируемой таблицей
    /// ([`typo::fix_typo`]).
    ///
    /// L1: гейт РАЗДЕЛЁН на два — таблица и дистанция-1
    /// ([`Self::distance1_typo_allowed`]). Таблица работает точными токенами
    /// и не путается со словоформами, поэтому остаётся включённой и в
    /// авто-режиме («превет»→«привет», «ждля»→«для» сохраняются).
    ///
    /// На mapped-сидах — только чистое переложение (правило (b);
    /// закреплено тестами): словарь лемматизирован, валидные словоформы
    /// проходят гейт «неизвестен везде», и правки портили их.
    ///
    /// `force_relayout` (ручная конвертация последнего слова) — семантика
    /// одиночного тапа Shift: буквы не переписываются и на исходных сидах
    /// («hert» больше не превращается в «herr» вместо «руке»).
    fn curated_typo_allowed(mapped: bool, force_relayout: bool) -> bool {
        if force_relayout {
            return false;
        }
        !mapped
    }

    /// Политика автокоррекции дистанции-1 Левенштейна
    /// ([`typo::autocorrect_suggestion`]).
    ///
    /// Только ручной запрос (`manual`) без force: словарь лемматизирован,
    /// валидные словоформы («года», «проблем», «слова») имеют нулевой вес и
    /// проходят гейт «неизвестен везде», после чего дистанция-1 в АВТО
    /// молча переписывала их в ДРУГОЕ слово («года»→«ода»,
    /// «проблем»→«проблема»). Ручной запрос — явное действие пользователя,
    /// дистанция-1 для него сохранена.
    fn distance1_typo_allowed(mapped: bool, manual: bool, force_relayout: bool) -> bool {
        !mapped && manual && !force_relayout
    }

    /// `manual` / `force_relayout` — режимы запроса из [`DecisionContext`]:
    /// политика правки опечаток описана в [`Self::curated_typo_allowed`] и
    /// [`Self::distance1_typo_allowed`].
    fn build_candidate(
        &self,
        original_input: &str,
        seed: &str,
        layout: Layout,
        mapped: bool,
        manual: bool,
        force_relayout: bool,
    ) -> Candidate {
        let mut normalized = seed.to_lowercase();
        let mut reasons = Vec::new();

        if mapped {
            reasons.push(DecisionReason::LayoutMapped);
        }

        // ёфикация прогоняется ДО автокоррекции. Если у токена
        // есть общеизвестный ё-вариант, он и есть правильное слово —
        // дистанция-1 автокоррект к нему не применяется (иначе «меда»
        // успевала переписываться в «мера» до ёфикации: у соседних лемм
        // словарный вес выше, чем у отсутствующих в словаре е-форм).
        // Гейт D3: ёфикация — только для несвязанных (unmapped) и
        // непринудительных (не force_relayout) сидов.
        // Mapped-сид словарно-валидной е-формы не переписывается сверх
        // переложения раскладки; force_relayout воспроизводит набор
        // пользователя в другой раскладке и букв не переписывает никогда
        // («меда» остаётся «меда», а не «мёда»).
        let mut yofied = false;
        if self.config.enable_yofication && layout == Layout::Ru && !mapped && !force_relayout {
            if let Some(fixed) = yo::yoficate(&normalized) {
                normalized = fixed;
                reasons.push(DecisionReason::Yofied);
                yofied = true;
            }
        }

        if self.config.enable_typo_fix
            && !yofied
            && Self::curated_typo_allowed(mapped, force_relayout)
        {
            // T2.5: сначала точная таблица опечаток (перестановки и
            // частотные ошибки), затем автокоррекция на расстоянии
            // Левенштейна ≤1 — только для токенов, не найденных ни в одном
            // словаре (en/ru/pair); у кандидатов словарный вес ≥ 6.0,
            // приоритет у замен соседних клавиш. Дистанция-1 — только в
            // ручном запросе без force (L1): в авто-режиме она переписывала
            // валидные словоформы-неизвестные. Регистр переносится ниже
            // case_fix'ом.
            if let Some(fixed) = typo::fix_typo(&normalized, layout.clone()) {
                normalized = fixed.to_string();
                reasons.push(DecisionReason::TypoFixed);
            } else if Self::distance1_typo_allowed(mapped, manual, force_relayout) {
                if let Some(suggestion) =
                    typo::autocorrect_suggestion(&normalized, layout.clone(), manual)
                {
                    normalized = suggestion.word;
                    reasons.push(DecisionReason::TypoFixed);
                }
            }
        }

        let output = if self.config.enable_case_fix {
            let output = casing::apply_case_pattern(original_input, &normalized);
            if casing::case_changed(seed, &output) || casing::case_changed(original_input, &output)
            {
                reasons.push(DecisionReason::CaseFixed);
            }
            output
        } else {
            // D4: выключенный case_fix не должен молча приводить токен к
            // нижнему регистру («ПрИвЕт» → «привет»): регистр исходника
            // сохраняется по правилам [`preserve_input_case`],
            // причина CaseFixed при выключенном флаге не выставляется.
            preserve_input_case(original_input, &normalized)
        };

        let output_changed = output != original_input;
        // C1: mapped-флаг передаётся в скоринг для любого mapped-кандидата
        // (независимо от длины и ручного/selection-режима); scorer::score_token
        // обнуляет сегментную lexicon-компоненту нецельного однотокенного
        // mapped-осколка (например «lf,k»). Явное документированное исключение —
        // авто-режим с выключенным словарным гейтом
        // (`auto_requires_dict_output=false`): он сохраняет прежний
        // plain-scoring и существующий пин `auto_remap_gate_disabled_restores_
        // plain_scoring`; manual/selection при этом всё равно получает C1.
        let mapped_scoring = mapped && (self.config.auto_requires_dict_output || manual);
        let raw_score = scorer::score_token(
            &normalized,
            layout.clone(),
            &self.learning,
            self.config.learning_enabled,
            mapped_scoring,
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

    #[allow(clippy::too_many_arguments)]
    fn blocked_decision(
        &self,
        mut decision: Decision,
        token: &str,
        baseline_layout: Layout,
        baseline_score: ScoreBreakdown,
        hard_blocked: bool,
        notes: Vec<String>,
        skip_keep_explanation: bool,
    ) -> Decision {
        // CW2-B5: на автоматической границе Keep-решение (включая ранние
        // гейты) не собирает объяснение; Bypass его сохраняет.
        if !(skip_keep_explanation && matches!(decision.action, DecisionAction::Keep)) {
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
        }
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

/// K14/L1: решение с причиной `LayoutMappedLong` не должно попадать в обучение
/// (ни в `LearningStore`, ни в tiny-модель). L1: принудительное переложение
/// (`ManualRequest` + `LayoutMapped`: DoubleShift/hotkey relayout, а также
/// mapped-ConvertSelection) — жест пользователя, а не факт предпочтения;
/// такие решения тоже не учатся. Обычные ручные правки без `LayoutMapped`
/// (typo-fix и т.п.) и авто-решения кормят обучение как раньше.
fn decision_feeds_learning(decision: Option<&Decision>) -> bool {
    match decision {
        None => true,
        Some(item) => {
            if item.reasons.contains(&DecisionReason::LayoutMappedLong) {
                return false;
            }
            !(item.reasons.contains(&DecisionReason::ManualRequest)
                && item.reasons.contains(&DecisionReason::LayoutMapped))
        }
    }
}

fn decision_tiny_features(decision: Option<&Decision>) -> Option<TinyFeatureVector> {
    if !decision_feeds_learning(decision) {
        return None;
    }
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
        // Тесты движка идут на детерминированной
        // фикстуре лексикона, а не на поставленных словарях; установка
        // идемпотентна и должна предшествовать первому запросу к лексикону.
        crate::lexicon::install_test_lexicon();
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
    fn pair_dictionary_converts_and_spares_words() {
        let decision = engine().decide("ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        // T2.1: замена сделана парным кандидатом с бонусом.
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));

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

        // Ё-пары: «зелёный» набрано в EN-раскладке как «ptk`ysq» (клавиша ё).
        // Пара {ru: зелёный, en: ptk`ysq} в словаре есть;
        // candidate.normalized сохраняет ё («зелёный»), а hit.output
        // нормализуется ё→е («зеленый») — без нормализации обеих сторон
        // бонус + причина PairDictionaryMatch никогда не выставлялись для
        // ё-слов.
        let decision = engine().decide("ptk`ysq", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("зелёный"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));

        let decision = engine().decide("hello", &DecisionContext::default());
        assert_ne!(decision.replacement.as_deref(), Some("руддщ"));
        assert!(!has_reason(&decision, DecisionReason::PairDictionaryMatch));
    }

    #[test]
    fn strict_mode_replace_keep_and_guard() {
        let strict = strict_engine();

        let decision = strict.decide("ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));

        let decision = strict.decide(
            "руддщ",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.replacement.as_deref(), Some("hello"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));

        // Фраза не является точной парой (ключи словаря — одиночные слова),
        // в strict-режиме замен нет, обычный скоринг не применяется.
        let decision = strict_engine().decide("ghbdtn vbh", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMiss));

        // Нестрогий режим тот же токен переложит через обычный конвейер.
        let decision = engine().decide("ghbdtn vbh", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет мир"));

        // hello и привет — поля пар, но у них есть вес в словаре своей
        // раскладки: guard запрещает замену правильно набранных слов.
        let strict = strict_engine();

        let decision = strict.decide("hello", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert_eq!(decision.replacement.as_deref(), None);

        let decision = strict.decide(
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
        crate::lexicon::install_test_lexicon();
        let engine = DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default());

        // Обычный скоринг всё ещё перелагает ghbdtn -> привет, но без
        // парного бонуса и без причины PairDictionaryMatch.
        let decision = engine.decide("ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert!(!has_reason(&decision, DecisionReason::PairDictionaryMatch));
    }

    #[test]
    fn pair_guard_reaches_multi_segment_shards() {
        // Гард по цельным словам: «f,f;eh» — «абажур»,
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
        // strict_mode_replace_keep_and_guard): hello и привет —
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
    fn case_fix_and_yofication_matrix() {
        let decision = engine().decide("Ghbdtn", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("Привет"));

        // Е-форма в нижнем регистре: ёфикатор меняет normalized, регистр не трогается.
        let candidate = engine().build_candidate("еще", "еще", Layout::Ru, false, false, false);
        assert_eq!(candidate.normalized, "ещё");
        assert_eq!(candidate.output, "ещё");
        assert!(candidate.reasons.contains(&DecisionReason::Yofied));

        // CAPS-исходник: ё-вариант проходит через case-fix и сохраняет
        // верхний регистр — значит, case_fix применяется после ёфикации.
        // (Флага CaseFixed при этом нет: casing::case_changed видит только
        // чистую смену регистра, а здесь вместе с регистром меняется е→ё.
        // Слово без грамматической омонимии: «все» исключено из словаря
        // ёфикатора как форма мн. ч. «весь», см. yo::skips_grammatical_homonyms.)
        let candidate = engine().build_candidate("ПОПЕРЕК", "поперек", Layout::Ru, false, false, false);
        assert_eq!(candidate.normalized, "поперёк");
        assert_eq!(candidate.output, "ПОПЕРЁК");
        assert!(candidate.reasons.contains(&DecisionReason::Yofied));
        assert!(!candidate.reasons.contains(&DecisionReason::CaseFixed));

        // Title Case аналогично.
        let candidate = engine().build_candidate("Еще", "еще", Layout::Ru, false, false, false);
        assert_eq!(candidate.output, "Ещё");

        let engine = engine();
        // Включённый case_fix по-прежнему использует apply_case_pattern.
        let candidate = engine.build_candidate("Ghbdtn", "Привет", Layout::Ru, true, false, false);
        assert_eq!(candidate.output, "Привет");
        assert_eq!(
            engine
                .decide("Ghbdtn", &DecisionContext::default())
                .replacement
                .as_deref(),
            Some("Привет")
        );
        // CAPS + ёфикация: регистр переносится после ёфикации, CaseFixed нет.
        let candidate = engine.build_candidate("ПОПЕРЕК", "поперек", Layout::Ru, false, false, false);
        assert_eq!(candidate.output, "ПОПЕРЁК");
        assert!(candidate.reasons.contains(&DecisionReason::Yofied));
        assert!(!candidate.reasons.contains(&DecisionReason::CaseFixed));
        // Title + ёфикация.
        let candidate = engine.build_candidate("Еще", "еще", Layout::Ru, false, false, false);
        assert_eq!(candidate.output, "Ещё");
        // Табличная опечатка переносит Title как раньше.
        assert_eq!(
            engine
                .decide("Ждля", &DecisionContext::default())
                .replacement
                .as_deref(),
            Some("Для")
        );
    }

    fn case_fix_off_engine() -> DecisionEngine {
        let mut engine = engine();
        engine.config.enable_case_fix = false;
        engine
    }

    #[test]
    fn case_fix_off_mixed_same_length_keeps_exact_casing() {
        let engine = case_fix_off_engine();
        // D4: Mixed-токен той же длины не приводится к нижнему регистру —
        // флаги верхнего регистра исходника копируются позиционно.
        let candidate = engine.build_candidate("ПрИвЕт", "ПрИвЕт", Layout::Ru, false, true, false);
        assert_eq!(candidate.normalized, "привет");
        assert_eq!(candidate.output, "ПрИвЕт");
        assert!(!candidate.reasons.contains(&DecisionReason::CaseFixed));

        // Ручной запрос (probe): «ПрИвЕт» больше не превращается в «привет».
        let decision = engine.decide(
            "ПрИвЕт",
            &DecisionContext {
                manual: true,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.replacement.as_deref(), None);
        assert!(!has_reason(&decision, DecisionReason::CaseFixed));
    }

    #[test]
    fn case_fix_off_title_and_diff_length_matrix() {
        let engine = case_fix_off_engine();
        // Mixed при смене длины: отображение не изобретается, кандидат
        // остаётся в своём естественном регистре.
        let candidate = engine.build_candidate("ЖдЛя", "ЖдЛя", Layout::Ru, false, false, false);
        assert_eq!(candidate.normalized, "для");
        assert_eq!(candidate.output, "для");
        assert!(!candidate.reasons.contains(&DecisionReason::CaseFixed));

        // Title-кандидат и вход одной длины: посимвольный оверлей сохраняет
        // ровно «Привет».
        let candidate = engine.build_candidate("Привет", "привет", Layout::Ru, false, false, false);
        assert_eq!(candidate.output, "Привет");
        assert!(!candidate.reasons.contains(&DecisionReason::CaseFixed));

        // Mapped-токен: заголовки исходника «Ghbdtn» переносятся на
        // нормализованный кандидат «привет» позиционно.
        let candidate = engine.build_candidate("Ghbdtn", "Привет", Layout::Ru, true, false, false);
        assert_eq!(candidate.normalized, "привет");
        assert_eq!(candidate.output, "Привет");
        assert!(!candidate.reasons.contains(&DecisionReason::CaseFixed));
        assert_eq!(
            engine
                .decide("Ghbdtn", &DecisionContext::default())
                .replacement
                .as_deref(),
            Some("Привет")
        );

        // «Ждля» (Title, 4 символа) → «для» (3 символа): длина разная,
        // переносится только цельнословный класс Title.
        let candidate = engine.build_candidate("Ждля", "Ждля", Layout::Ru, false, false, false);
        assert_eq!(candidate.normalized, "для");
        assert_eq!(candidate.output, "Для");
        assert!(!candidate.reasons.contains(&DecisionReason::CaseFixed));

        let decision = engine.decide("Ждля", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("Для"));
        assert!(!has_reason(&decision, DecisionReason::CaseFixed));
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
        crate::lexicon::install_test_lexicon();
        let engine = DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default());

        let candidate = engine.build_candidate("еще", "еще", Layout::Ru, false, false, false);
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

        crate::lexicon::install_test_lexicon();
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
        crate::lexicon::install_test_lexicon();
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
    fn noise_gate_pipeline_matrix() {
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

        // Класс [a-z]+: длинный кириллический токен с латинской вставкой —
        // шум; технический классификатор его не перехватывает (нет цифр и
        // служебных символов).
        let decision = engine().decide("проверкаhello", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert!(has_reason(&decision, DecisionReason::NoiseGate));

        let mut disabled = engine();
        disabled.config.noise_gate.enabled = false;
        let decision = disabled.decide("проверкаhello", &DecisionContext::default());
        assert!(!has_reason(&decision, DecisionReason::NoiseGate));

        // Обычное кириллическое слово (даже длинное) не гейтится и проходит
        // дальше по конвейеру.
        let decision = engine().decide("проверкапроходит", &DecisionContext::default());
        assert!(!has_reason(&decision, DecisionReason::NoiseGate));
    }

    #[test]
    fn noise_gate_allows_punctuated_cyrillic_in_auto_manual_and_selection() {
        // M4: валидные длинные кириллические токены с дефисом/пунктуацией не
        // должны получать Keep/NoiseGate ни в авто, ни в manual/selection.
        let engine = engine();
        let auto = DecisionContext::default();
        let selection = DecisionContext {
            manual: true,
            ..DecisionContext::default()
        };
        let force = DecisionContext {
            manual: true,
            force_relayout: true,
            ..DecisionContext::default()
        };
        for token in ["по-русски", "что-нибудь", "привет, мир"] {
            for (mode, context) in [
                ("auto", &auto),
                ("manual", &selection),
                ("force", &force),
            ] {
                let decision = engine.decide(token, context);
                assert!(
                    !has_reason(&decision, DecisionReason::NoiseGate),
                    "{token} in {mode}: {decision:?}"
                );
            }
        }

        // Шумные смеси и серии пунктуации по-прежнему гейтятся и в ручном
        // режиме.
        for token in ["проверка123", "проверка..."] {
            let decision = engine.decide(token, &selection);
            assert_eq!(
                decision.action,
                crate::DecisionAction::Keep,
                "{token}: {decision:?}"
            );
            assert!(
                has_reason(&decision, DecisionReason::NoiseGate),
                "{token}: {decision:?}"
            );
        }
    }

    // T2.3: словарь пользователя.

    fn engine_with_rule(word: &str, target: UserRuleTarget) -> DecisionEngine {
        let mut engine = engine();
        engine.user_rules.add(word, target, 1_700_000_000);
        engine
    }

    #[test]
    fn same_script_user_rule_yields_no_replace() {
        // Фантом: правило «hello»→en на токен «hello» перекладывает в тот же
        // текст. Раньше это был Replace с уверенностью 1.0 (нуль бэкспейсов,
        // но флип раскладки и подсчёт коррекции); теперь токен идёт обычным
        // конвейером — валидное английское слово остаётся как есть.
        let decision = engine_with_rule("hello", UserRuleTarget::En)
            .decide("hello", &DecisionContext::default());
        assert_ne!(decision.action, crate::DecisionAction::Replace);
        assert!(!has_reason(&decision, DecisionReason::UserRule));
        assert_eq!(decision.replacement.as_deref(), None);

        // То же для кириллического правила в ru и для другого регистра.
        let decision = engine_with_rule("привет", UserRuleTarget::Ru).decide(
            "Привет",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..DecisionContext::default()
            },
        );
        assert_ne!(decision.action, crate::DecisionAction::Replace);
        assert!(!has_reason(&decision, DecisionReason::UserRule));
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
    fn typo_table_and_autocorrect_full_pipeline() {
        let decision = engine().decide("teh", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("the"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));

        let decision = engine().decide("превет", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("привет"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));

        // ждля → для: лишняя клавиша, «для» есть в словаре с весом ≥ 6.0.
        let decision = engine().decide("ждля", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("для"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn auto_mode_does_not_autocorrect_layout_mapped_seed_interim() {
        // Правило (b): «руддш» = «hello» с
        // одним промахом (ш вместо щ): после переложения получается «helli».
        // Раньше автокоррекция mapped-сида поднимала его до «hello» — но тем
        // же механизмом валидные словоформы («года», «доме») переписывались в
        // другие слова («ода», «домен»). До словаря словоформ (D3) mapped-сид
        // — только чистое переложение: «helli» словарным output не является,
        // авто-режим оставляет токен (пользователь поправит вручную).
        let decision = engine().decide(
            "руддш",
            &DecisionContext {
                active_layout: Layout::Ru,
                ..DecisionContext::default()
            },
        );
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert_eq!(decision.replacement.as_deref(), None);
        assert!(!has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn auto_mode_never_rewrites_word_forms_on_mapped_seeds() {
        // Измерено на 215 словоформах, набранных в US-раскладке:
        // 16 из 41 авто-замены давали другое слово. Все измеренные случаи
        // закреплены для Ru-цели: чужая замена не появляется, TypoFixed нет.
        // «dyerf» («внука») в AUTO получает английскую правку исходного сида
        // («dyer», цель EnUs) — известный остаток до словаря словоформ (D3),
        // к mapped-сиду отношения не имеет; EnUs-цель с TypoFixed на
        // исходном сиде разрешена.
        let engine = engine();
        assert_eq!(lexicon::word_weight(Layout::Ru, "слова"), 0.0);
        let corrupted = [
            // (набрано в US-раскладке, слово, которое подставлял автокоррект)
            ("uflf", "ода"),       // года
            ("ljvt", "домен"),     // доме
            ("cntyt", "стен"),     // стене
            ("ujhe", "гру"),       // гору
            ("dtrf", "век"),       // века
            ("dyerf", "внук"),     // внука
            ("cbyt", "сын"),       // сыне
            ("hnjv", "том"),       // ртом
            ("yfcbwbkybrf", "начальник"), // начальника
            ("xtcybrf", "человек"),       // человека
            ("cnjkt", "столп"),    // столе
            ("ytltkb", "нежели"),  // недели
            ("gkfyt", "планк"),    // плане
            ("vjhz", "моня"),      // моря
        ];
        for (typed, wrong_word) in corrupted {
            let decision = engine.decide(typed, &DecisionContext::default());
            assert_ne!(
                decision.replacement.as_deref(),
                Some(wrong_word),
                "{typed} must not be rewritten to {wrong_word}"
            );
            // Ru-цель — только чистое переложение (mapped-сид, до D3) и
            // никогда с TypoFixed; EnUs-правка исходного сида допустима.
            if decision.target_layout == Some(Layout::Ru) {
                let expected_relayout = keyboard::remap_token(typed, Layout::Ru);
                assert_eq!(
                    decision.replacement.as_deref(),
                    Some(expected_relayout.as_str()),
                    "{typed} Ru-target replacement must be a pure relayout"
                );
                assert!(
                    !has_reason(&decision, DecisionReason::TypoFixed),
                    "{typed} Ru-target replacement must not carry TypoFixed"
                );
            }
        }
    }

    #[test]
    fn typo_policy_truth_table() {
        // точная таблица — авто и ConvertSelection правят,
        // force и mapped-сиды — нет.
        assert!(DecisionEngine::curated_typo_allowed(false, false));
        assert!(!DecisionEngine::curated_typo_allowed(false, true));
        assert!(!DecisionEngine::curated_typo_allowed(true, false));
        assert!(!DecisionEngine::curated_typo_allowed(true, true));
        // Дистанция-1 — только manual без force (авто больше не переписывает
        // валидные словоформы-неизвестные: «года»→«ода» закрыто).
        assert!(DecisionEngine::distance1_typo_allowed(false, true, false));
        assert!(!DecisionEngine::distance1_typo_allowed(false, false, false));
        assert!(!DecisionEngine::distance1_typo_allowed(false, true, true));
        assert!(!DecisionEngine::distance1_typo_allowed(true, true, false));
    }

    #[test]
    fn l1_auto_keeps_unknown_wordforms_damoy_leaves_table() {
        // Авто-режим не переписывает валидные
        // словоформы-неизвестные; «дамой» (словоформа «дамы», словарный вес 0)
        // удалён из курируемой таблицы и больше не переписывается в «домой».
        let engine = engine();
        let auto = DecisionContext {
            active_layout: Layout::Ru,
            ..DecisionContext::default()
        };
        for token in ["дамой", "года", "проблем", "слова", "ckjdf"] {
            let decision = engine.decide(token, &auto);
            assert_eq!(
                decision.action,
                crate::DecisionAction::Keep,
                "auto must keep unknown wordform {token}"
            );
        }
        // Ручной запрос дистанцию-1 сохраняет (L1 правил только авто).
        let manual = DecisionContext {
            active_layout: Layout::Ru,
            manual: true,
            ..DecisionContext::default()
        };
        let year = engine.decide("года", &manual);
        assert_eq!(
            year.replacement.as_deref(),
            Some("год"),
            "manual distance-1 must stay enabled"
        );
        // Таблица без «дамой».
        assert_eq!(
            typo::fix_typo("дамой", Layout::Ru),
            None,
            "D5: дамой must be gone from the curated table"
        );
    }

    #[test]
    fn autocorrect_transfers_case_of_source_token() {
        // Таблица («ждля») работает и в авто — регистр переносится.
        let decision = engine().decide("Ждля", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("Для"));

        // Минимальная длина автокоррекции теперь 4: не «tge», а 4-символьный
        // токен с соседней заменой (p→o — qwerty-соседи).
        // Дистанция-1 осталась в ручном запросе.
        let manual = DecisionContext {
            manual: true,
            ..DecisionContext::default()
        };
        let decision = engine().decide("Wprd", &manual);
        assert_eq!(decision.replacement.as_deref(), Some("Word"));
    }

    // дистанция-1 автокоррект в auto-режиме — только для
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
        // «гит» — 3 символа (ниже нового минимума 4), и сосед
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
    fn manual_mode_replaces_adjacent_substitution() {
        // hellp → hello: p→o — qwerty-соседи, механическая правка → Replace
        // в ручном запросе. Дистанция-1 осталась только в
        // manual — в авто она молча переписывала валидные
        // словоформы-неизвестные («года»→«ода»), и механическое исключение
        // K3/K5 снято вместе с ними.
        let manual = DecisionContext {
            manual: true,
            ..DecisionContext::default()
        };
        let decision = engine().decide("hellp", &manual);
        assert_eq!(decision.replacement.as_deref(), Some("hello"));
        assert_eq!(decision.target_layout, Some(Layout::EnUs));
        assert!(has_reason(&decision, DecisionReason::TypoFixed));
        // Авто теперь Keep: правка расстояния-1 недоступна даже механическая.
        let decision = engine().decide("hellp", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
    }

    #[test]
    fn yofication_beats_autocorrect_for_yo_words() {
        // «меда» — е-форма ё-слова. Ёфикация прогоняется ДО
        // автокоррекции: даёт «мёда», и дистанция-1 автокоррект не
        // применяется — до ёфикации автокоррект переписывал «меда» в «мера»
        // (вес «мера» 8.98, у е-форм «меда»/«мёда» вес 0 в лемматизированном
        // ru_dict). Ё-приоритет работает в обоих режимах.
        let candidate = engine().build_candidate("меда", "меда", Layout::Ru, false, false, false);
        assert_eq!(candidate.normalized, "мёда");
        assert!(candidate.reasons.contains(&DecisionReason::Yofied));
        assert!(!candidate.reasons.contains(&DecisionReason::TypoFixed));

        let candidate = engine().build_candidate("меда", "меда", Layout::Ru, false, true, false);
        assert_eq!(candidate.normalized, "мёда");
        assert!(!candidate.reasons.contains(&DecisionReason::TypoFixed));

        // принудительное переложение mapped-сида букв не переписывает.
        let candidate = engine().build_candidate("vulf", "меда", Layout::Ru, true, true, true);
        assert_eq!(candidate.normalized, "меда");
        assert!(!candidate.reasons.contains(&DecisionReason::Yofied));
        assert!(!candidate.reasons.contains(&DecisionReason::TypoFixed));

        // Полный конвейер: «мера» не появляется ни в каком виде; TypoFixed
        // нет. Само решение — Keep (LowConfidence: «меда»/«мёда» отсутствуют
        // в словаре, вес считается по n-граммам; Replace появится после
        // синхронизации данных ru_dict).
        let decision = engine().decide("меда", &DecisionContext::default());
        assert_ne!(decision.replacement.as_deref(), Some("мера"));
        assert!(!has_reason(&decision, DecisionReason::TypoFixed));
    }

    #[test]
    fn mapped_dict_valid_e_form_not_yofied_auto() {
        // D3: mapped-сид словарно-валидной е-формы («еще» — вес 9.0 в
        // ru_dict, «tot» → «еще» переложением En→Ru) в авто-режиме не
        // ёфицируется: слово не переписывается сверх переложения.
        let candidate = engine().build_candidate("tot", "еще", Layout::Ru, true, false, false);
        assert_eq!(candidate.normalized, "еще");
        assert_eq!(candidate.output, "еще");
        assert!(!candidate.reasons.contains(&DecisionReason::Yofied));
    }

    #[test]
    fn mapped_dict_valid_e_form_not_yofied_manual() {
        // D3: то же в ручном запросе — mapped-сид е-формы остаётся «еще».
        let candidate = engine().build_candidate("tot", "еще", Layout::Ru, true, true, false);
        assert_eq!(candidate.normalized, "еще");
        assert_eq!(candidate.output, "еще");
        assert!(!candidate.reasons.contains(&DecisionReason::Yofied));
    }

    #[test]
    fn force_yo_eligible_form_unchanged() {
        // D3: force_relayout букв не переписывает и на unmapped-сиде:
        // ё-пригодная е-форма «еще» остаётся «еще» в авто и ручном режиме.
        let candidate = engine().build_candidate("еще", "еще", Layout::Ru, false, false, true);
        assert_eq!(candidate.normalized, "еще");
        assert_eq!(candidate.output, "еще");
        assert!(!candidate.reasons.contains(&DecisionReason::Yofied));

        let candidate = engine().build_candidate("еще", "еще", Layout::Ru, false, true, true);
        assert_eq!(candidate.normalized, "еще");
        assert_eq!(candidate.output, "еще");
        assert!(!candidate.reasons.contains(&DecisionReason::Yofied));
    }

    #[test]
    fn yo_homonym_wordform_stays_untouched() {
        // «села» — грамматический омоним («она села»), исключён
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
        crate::lexicon::install_test_lexicon();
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
        // LayoutMapped). С C1 сегментный словарный бонус «lf,k» обнулён,
        // поэтому mapped-осколок проигрывает baseline-кандидату ещё до
        // словарного гейта: Keep/AlreadyBestCandidate (поведение Keep
        // сохранено, причина стала точнее).
        let decision = engine().decide("дабл", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert_eq!(decision.replacement.as_deref(), None);
        assert!(has_reason(&decision, DecisionReason::AlreadyBestCandidate));
        assert!(!has_reason(&decision, DecisionReason::LayoutMapped));
    }

    #[test]
    fn auto_remap_gate_disabled_restores_plain_scoring() {
        // engine.auto_requires_dict_output=false — прежнее поведение:
        // remap-кандидат заменяет без словарного веса.
        let config = EngineConfig {
            auto_requires_dict_output: false,
            ..EngineConfig::default()
        };
        crate::lexicon::install_test_lexicon();
        let engine = DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default());
        // Документированное исключение C1 (сохранение прежнего пина
        // plain-scoring): выключенный словарный гейт в авто-режиме оставляет
        // сегментный вес mapped-осколка и прежнее Replace.
        let decision = engine.decide("дабл", &DecisionContext::default());
        assert_eq!(decision.replacement.as_deref(), Some("lf,k"));
        assert!(has_reason(&decision, DecisionReason::LayoutMapped));
        let mapped_candidate = engine.build_candidate("дабл", "lf,k", Layout::EnUs, true, false, false);
        assert!(
            mapped_candidate.raw_score.lexicon > 0.0,
            "gate-disabled auto plain scoring keeps legacy lexicon weight"
        );
        // Ручной/selection-режим при том же выключенном гейте C1 соблюдает:
        // mapped-флаг передаётся, сегментный бонус обнулён.
        let manual_candidate = engine.build_candidate("дабл", "lf,k", Layout::EnUs, true, true, false);
        assert_eq!(
            manual_candidate.raw_score.lexicon, 0.0,
            "manual mapped fragment must have zero lexicon even with gate disabled"
        );
    }

    #[test]
    fn short_mapped_multi_segment_candidate_has_zero_lexicon() {
        // C1 medium-fix: инвариант «mapped non-single-word candidate lexicon
        // component == 0.0» действует не только для длинных (>= 8) токенов,
        // но и для коротких mapped-осколков вроде «дабл» -> «lf,k», включая
        // ручной/selection-режим. Словарный вес осколка при этом ненулевой
        // (precondition), так что проверка не вырождена.
        crate::lexicon::install_test_lexicon();
        let engine = engine();
        assert!(
            lexicon::word_weight(Layout::EnUs, "lf,k") > 0.0,
            "precondition: fixture gives «lf,k» segment weight"
        );
        assert!(!lexicon::is_single_word("lf,k"));

        let auto_short = engine.build_candidate("дабл", "lf,k", Layout::EnUs, true, false, false);
        assert_eq!(
            auto_short.raw_score.lexicon, 0.0,
            "short auto mapped punctuated candidate must have zero lexicon component"
        );
        assert_eq!(
            auto_short.adjusted_score.lexicon, 0.0,
            "ScoreBreakdown lexicon must be zero"
        );

        let manual_short = engine.build_candidate("дабл", "lf,k", Layout::EnUs, true, true, false);
        assert_eq!(
            manual_short.raw_score.lexicon, 0.0,
            "manual/selection mapped punctuated candidate must have zero lexicon component"
        );
        let force_short = engine.build_candidate("дабл", "lf,k", Layout::EnUs, true, true, true);
        assert_eq!(
            force_short.raw_score.lexicon, 0.0,
            "force-relayout mapped punctuated candidate must have zero lexicon component"
        );

        // Unmapped-сид сохраняет прежний сегментный вес; цельное mapped-слово
        // и пробельная mapped-фраза тоже (C2 отложен к D3).
        let unmapped = engine.build_candidate("lf,k", "lf,k", Layout::EnUs, false, false, false);
        assert_eq!(unmapped.raw_score.lexicon, lexicon::word_weight(Layout::EnUs, "lf,k"));
        assert!(unmapped.raw_score.lexicon > 0.0);
        let mapped_single = engine.build_candidate("hello", "hello", Layout::EnUs, true, false, false);
        assert!(mapped_single.raw_score.lexicon > 0.0);
        let mapped_phrase = engine.build_candidate("ghbdtn vbh", "привет мир", Layout::Ru, true, false, false);
        assert!(mapped_phrase.raw_score.lexicon > 0.0);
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
    fn auto_long_mapped_converts_without_dict_output() {
        // Наблюдавшийся граничный случай — длинное слово с опечаткой
        // перекладывается без словарного output (порог 8 букв).
        let mut engine = engine();
        // Парный словарь выключен: проверяем именно mapped-путь K14, а не
        // точное попадание пары (в поставленном словаре слово есть).
        engine.config.pair_dictionary.enabled = false;
        assert!(
            lexicon::word_weight(Layout::Ru, "работоспособность") <= 0.0,
            "precondition: long word has no weight in test ru_dict"
        );
        let decision = engine.decide("Hf,jnjcgjcj,yjcnm", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Replace, "{decision:?}");
        assert_eq!(decision.replacement.as_deref(), Some("Работоспособность"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::LayoutMapped), "{decision:?}");
        assert!(
            has_reason(&decision, DecisionReason::LayoutMappedLong),
            "{decision:?}"
        );
    }

    #[test]
    fn long_mapped_bypass_requires_single_word_output() {
        // C3: длинный mapped-кандидат с НЕ цельным output (пробел/пунктуация
        // от переложения) не получает bypass словарного гейта и остаётся
        // Keep/LowConfidence. Фраза «ghbdtn vbhx» → «привет мирч» (второе
        // слово неизвестно) сохраняет высокий скор mapped-кандидата, но
        // bypass запрещён, потому что output не is_single_word.
        let mut engine = engine();
        engine.config.pair_dictionary.enabled = false;
        let typed = "ghbdtn vbhx";
        assert!(
            keyboard::alphabetic_len(typed) >= engine.config.auto_long_mapped_min_len,
            "precondition: long mapped source"
        );
        assert!(!lexicon::is_single_word("привет мирч"));
        let decision = engine.decide(typed, &DecisionContext::default());
        assert_eq!(
            decision.action,
            crate::DecisionAction::Keep,
            "{decision:?}"
        );
        assert_eq!(decision.replacement.as_deref(), None);
        assert!(
            has_reason(&decision, DecisionReason::LowConfidence),
            "{decision:?}"
        );
        assert!(
            decision
                .details
                .contains("auto replace requires dictionary output"),
            "{decision:?}"
        );
        assert!(
            !has_reason(&decision, DecisionReason::LayoutMappedLong),
            "{decision:?}"
        );

        // Класс наблюдавшихся граничных случаев: mapped-outputs с запятой/точкой с запятой
        // от «б»/«ж» не цельные слова — bypass заблокирован, авто Keep.
        for token in ["обратись", "дребезжания"] {
            assert!(
                keyboard::alphabetic_len(token) >= engine.config.auto_long_mapped_min_len,
                "{token}: precondition long source"
            );
            let decision = engine.decide(token, &DecisionContext::default());
            assert_eq!(
                decision.action,
                crate::DecisionAction::Keep,
                "{token}: {decision:?}"
            );
            assert!(
                !has_reason(&decision, DecisionReason::LayoutMappedLong),
                "{token}: {decision:?}"
            );
        }

        // Одиночное длинное mapped-слово (T4-пин) по-прежнему получает
        // bypass: remapped-output «Работоспособность» — цельное слово.
        assert!(lexicon::is_single_word("Работоспособность"));
        let single = engine.decide("Hf,jnjcgjcj,yjcnm", &DecisionContext::default());
        assert_eq!(
            single.action,
            crate::DecisionAction::Replace,
            "{single:?}"
        );
        assert_eq!(single.replacement.as_deref(), Some("Работоспособность"));
        assert!(
            has_reason(&single, DecisionReason::LayoutMappedLong),
            "{single:?}"
        );
    }

    #[test]
    fn long_mapped_bypass_rejects_mixed_script_and_punctuated_sources() {
        // M3: bypass длинного mapped-кандидата не должен пропускать
        // смешанный скрипт или пунктуацию вне клавиш переложения, даже если
        // remap-output выглядит цельным словом.
        let mut engine = engine();
        engine.config.pair_dictionary.enabled = false;

        let mixed = "приветworld";
        assert!(keyboard::has_mixed_script(mixed));
        let mapped_mixed = keyboard::remap_token(mixed, Layout::Ru);
        assert!(lexicon::is_single_word(&mapped_mixed));
        assert!(mapped_mixed.chars().all(char::is_alphabetic));
        let decision = engine.decide(mixed, &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep, "{decision:?}");
        assert!(!has_reason(&decision, DecisionReason::LayoutMappedLong), "{decision:?}");

        let hyphenated = "ghbdtn-hello";
        assert!(
            keyboard::alphabetic_len(hyphenated) >= engine.config.auto_long_mapped_min_len
        );
        assert!(lexicon::is_single_word(&keyboard::remap_token(hyphenated, Layout::Ru)));
        let decision = engine.decide(hyphenated, &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep, "{decision:?}");
        assert!(!has_reason(&decision, DecisionReason::LayoutMappedLong), "{decision:?}");

        // T4-пин (чистое длинное переложение с опечаткой) не сломан.
        let single = engine.decide("Hf,jnjcgjcj,yjcnm", &DecisionContext::default());
        assert_eq!(single.action, crate::DecisionAction::Replace, "{single:?}");
        assert_eq!(single.replacement.as_deref(), Some("Работоспособность"));
        assert!(
            has_reason(&single, DecisionReason::LayoutMappedLong),
            "{single:?}"
        );
    }

    #[test]
    fn auto_short_mapped_still_requires_dict() {
        // K14: короткое переложенное слово (4 буквы < порога 8) по-прежнему
        // требует словарного output — оригинальный случай «lf,k».
        let mut engine = engine();
        engine.config.pair_dictionary.enabled = false;
        let decision = engine.decide("lf,k", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep, "{decision:?}");
        assert_eq!(decision.replacement.as_deref(), None);
        assert!(!has_reason(&decision, DecisionReason::LayoutMappedLong));
        assert!(!has_reason(&decision, DecisionReason::LayoutMapped));
    }

    #[test]
    fn long_mapped_preserves_typo_letters() {
        // Mapped-сид — чистое переложение: выходные буквы совпадают с remap
        // входа, typo-таблицы/дистанция-1/ёфикация не правят опечатку.
        let mut engine = engine();
        engine.config.pair_dictionary.enabled = false;
        let typed = "Hf,jnjcgjcj,yjcnm";
        let decision = engine.decide(typed, &DecisionContext::default());
        let output = decision
            .replacement
            .as_ref()
            .expect("long mapped token must be replaced");
        let output_letters: String = output
            .to_lowercase()
            .chars()
            .filter(|ch| ch.is_alphabetic())
            .collect();
        let expected_letters: String = keyboard::remap_token(typed, Layout::Ru)
            .to_lowercase()
            .chars()
            .filter(|ch| ch.is_alphabetic())
            .collect();
        assert_eq!(output_letters, expected_letters);
        assert!(!has_reason(&decision, DecisionReason::TypoFixed));
        assert!(!has_reason(&decision, DecisionReason::Yofied));
    }

    #[test]
    fn long_mapped_not_learned() {
        // LayoutMappedLong не должен кормить обучение: ни LearningStore, ни
        // tiny-модель (decision_tiny_features возвращает None для него).
        let mut engine = engine();
        engine.config.pair_dictionary.enabled = false;
        engine.config.tiny_nn.min_samples_before_influence = 1;
        let decision = engine.decide("Hf,jnjcgjcj,yjcnm", &DecisionContext::default());
        assert!(
            has_reason(&decision, DecisionReason::LayoutMappedLong),
            "{decision:?}"
        );
        let replacement = decision
            .replacement
            .clone()
            .expect("long mapped replacement must be present");

        engine.observe_user_choice(
            "Hf,jnjcgjcj,yjcnm",
            &replacement,
            Layout::Ru,
            Some(&decision),
        );
        assert!(
            engine.learning.entries.is_empty(),
            "LayoutMappedLong must not add a LearningStore entry"
        );
        assert!(
            engine.tiny_assistant.pending_feedback.is_empty(),
            "LayoutMappedLong must not feed tiny-model learning"
        );
        assert!(decision_tiny_features(Some(&decision)).is_none());
    }

    #[test]
    fn force_relayout_decision_does_not_feed_learning() {
        // L1: force-переложение (DoubleShift/hotkey) имеет причины
        // [ManualRequest, LayoutMapped] и не должно добавлять ни
        // LearningEntry, ни tiny-feedback.
        let mut engine = engine();
        engine.config.pair_dictionary.enabled = false;
        engine.config.tiny_nn.min_samples_before_influence = 1;

        let force = engine.decide("jerk", &manual_force_context());
        assert_eq!(force.action, crate::DecisionAction::Replace, "{force:?}");
        assert_eq!(force.replacement.as_deref(), Some("оукл"));
        assert!(
            has_reason(&force, DecisionReason::ManualRequest),
            "{force:?}"
        );
        assert!(
            has_reason(&force, DecisionReason::LayoutMapped),
            "{force:?}"
        );
        assert!(decision_tiny_features(Some(&force)).is_none());

        engine.observe_user_choice(
            "jerk",
            force.replacement.as_deref().unwrap_or_default(),
            Layout::Ru,
            Some(&force),
        );
        assert!(
            engine.learning.entries.is_empty(),
            "force relayout must not add a LearningStore entry"
        );
        assert!(
            engine.tiny_assistant.pending_feedback.is_empty(),
            "force relayout must not feed tiny-model learning"
        );

        // mapped-ConvertSelection (manual без force, mapped-замена) — тот же
        // жест [ManualRequest, LayoutMapped]: тоже не учится.
        let selection_context = DecisionContext {
            manual: true,
            ..DecisionContext::default()
        };
        let selection = engine.decide("ckjdf", &selection_context);
        assert_eq!(
            selection.action,
            crate::DecisionAction::Replace,
            "{selection:?}"
        );
        assert_eq!(selection.replacement.as_deref(), Some("слова"));
        assert!(
            has_reason(&selection, DecisionReason::ManualRequest),
            "{selection:?}"
        );
        assert!(
            has_reason(&selection, DecisionReason::LayoutMapped),
            "{selection:?}"
        );
        engine.observe_user_choice(
            "ckjdf",
            selection.replacement.as_deref().unwrap_or_default(),
            Layout::Ru,
            Some(&selection),
        );
        engine.observe_false_positive("ckjdf", &selection);
        assert!(
            engine.learning.entries.is_empty(),
            "mapped ConvertSelection must not add a LearningStore entry"
        );
        assert!(
            engine.tiny_assistant.pending_feedback.is_empty(),
            "mapped ConvertSelection must not feed tiny-model learning"
        );

        // Обычная ручная правка БЕЗ LayoutMapped (typo fix) учит как раньше:
        // и LearningStore, и tiny-feedback.
        let manual = engine.decide("hellp", &selection_context);
        assert_eq!(
            manual.action,
            crate::DecisionAction::Replace,
            "{manual:?}"
        );
        assert_eq!(manual.replacement.as_deref(), Some("hello"));
        assert!(
            has_reason(&manual, DecisionReason::ManualRequest),
            "{manual:?}"
        );
        assert!(
            !has_reason(&manual, DecisionReason::LayoutMapped),
            "{manual:?}"
        );
        assert!(decision_tiny_features(Some(&manual)).is_some());
        engine.observe_user_choice("hellp", "hello", Layout::EnUs, Some(&manual));
        assert_eq!(engine.learning.entries.len(), 1);
        assert_eq!(
            engine.learning.entries[0].corrected, "hello",
            "ordinary manual correction must still be learned"
        );
        assert_eq!(
            engine.tiny_assistant.pending_feedback.len(),
            1,
            "ordinary manual correction must still feed tiny-model learning"
        );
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
        // Дистанция-1 в авто выключена, typo-замена проверяется
        // в ручном запросе: кандидат не remap (родная раскладка), output
        // «hello» словарный — Replace как раньше, K14-гейт её не трогает.
        let manual = DecisionContext {
            manual: true,
            ..DecisionContext::default()
        };
        let decision = engine().decide("hellp", &manual);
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

    // DoubleShift — ЧИСТОЕ переложение.

    #[test]
    fn manual_force_relayout_is_faithful_for_word_forms() {
        // Измерено на 215 словоформах: 66% DoubleShift-конвертаций давали
        // другое слово — автокоррект mapped-сида превращал форму без
        // словарного веса в соседнюю лемму.
        let engine = engine();
        assert_eq!(lexicon::word_weight(Layout::Ru, "слова"), 0.0);
        let cases = [
            // (набрано в US-раскладке, слово, ожидание, что подставлялось)
            ("ckjdf", "слова", "слово"),
            ("ujhjlt", "городе", "городок"),
            ("vfnthb", "матери", "материя"),
            ("jnwf", "отца", "овца"),
        ];
        for (typed, word, was) in cases {
            let decision = engine.decide(typed, &manual_force_context());
            assert_eq!(
                decision.action,
                crate::DecisionAction::Replace,
                "{typed} must be converted"
            );
            assert_eq!(decision.replacement.as_deref(), Some(word), "{typed}");
            assert_ne!(decision.replacement.as_deref(), Some(was), "{typed}");
            assert_eq!(decision.target_layout, Some(Layout::Ru), "{typed}");
            assert!(!has_reason(&decision, DecisionReason::TypoFixed), "{typed}");
            assert!(!has_reason(&decision, DecisionReason::Yofied), "{typed}");
        }
    }

    #[test]
    fn manual_force_relayout_does_not_fix_typos_on_source_seed() {
        // A1: «hert» — «руке», набранное в US-раскладке. Исходный сид
        // (латиница) проходил ручную дистанцию-1 до «herr» и выигрывал.
        for (typed, word, was) in [("hert", "руке", "herr"), ("genb", "пути", "gen")] {
            let decision = engine().decide(typed, &manual_force_context());
            assert_eq!(decision.action, crate::DecisionAction::Replace, "{typed}");
            assert_eq!(decision.replacement.as_deref(), Some(word), "{typed}");
            assert_ne!(decision.replacement.as_deref(), Some(was), "{typed}");
        }
    }

    #[test]
    fn manual_force_relayout_round_trips_word_forms() {
        // X2 на уровне движка: слова → ckjdf → слова — повторный запрос
        // возвращает исходное набранное слово, а не лемму.
        let engine = engine();
        let forward = engine.decide("ckjdf", &manual_force_context());
        let typed = forward.replacement.as_deref().expect("must convert");
        let back = engine.decide(
            typed,
            &DecisionContext {
                active_layout: Layout::Ru,
                ..manual_force_context()
            },
        );
        assert_eq!(back.replacement.as_deref(), Some("ckjdf"));
        assert_eq!(back.target_layout, Some(Layout::EnUs));
    }

    #[test]
    fn single_cyrillic_char_passes_gate() {
        // Кириллическая «я» — два байта UTF-8; гейт обязан считать символы,
        // иначе кириллические односимвольные ветки были мёртвым кодом.
        for token in ["я", "Я", "о", "О", "ы", "Ы"] {
            assert!(is_common_single_char(token), "{token}");
        }
        assert!(!is_common_single_char("б"));
    }

    #[test]
    fn single_latin_char_passes_gate() {
        for token in ["z", "Z", "a", "A", "i", "I"] {
            assert!(is_common_single_char(token), "{token}");
        }
        assert!(!is_common_single_char("b"));
    }

    #[test]
    fn two_char_token_fails_gate() {
        for token in ["на", "ab", "яя", "zz", "ыы"] {
            assert!(!is_common_single_char(token), "{token}");
        }
    }

    #[test]
    fn manual_force_relayout_converts_short_words() {
        // X3: min_auto_len — порог авто-замены; двухбуквенные слова
        // («на», «по», «из») ручная конвертация переводит.
        let engine = engine();
        for (typed, word) in [("yf", "на"), ("gj", "по"), ("bp", "из")] {
            let decision = engine.decide(typed, &manual_force_context());
            assert_eq!(decision.action, crate::DecisionAction::Replace, "{typed}");
            assert_eq!(decision.replacement.as_deref(), Some(word), "{typed}");
        }
    }

    #[test]
    fn auto_unpaired_short_words_keep() {
        // X3/T3: непарный двухбуквенный токен в авто-режиме по-прежнему
        // режется гейтом min_auto_len (ShortToken → Keep). «xx» отсутствует
        // в pairs_ru_en.bin (в отличие от «zz» — пара яя↔zz).
        let decision = engine().decide("xx", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep);
        assert_eq!(decision.replacement.as_deref(), None);
        assert!(has_reason(&decision, DecisionReason::ShortToken));
    }

    #[test]
    fn auto_paired_short_words_convert() {
        // Точная двухбуквенная пара «yt» → «не»
        // обходит ShortToken-гейт в авто-режиме — Replace парным кандидатом
        // с причиной PairDictionaryMatch.
        let decision = engine().decide("yt", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Replace);
        assert_eq!(decision.replacement.as_deref(), Some("не"));
        assert_eq!(decision.target_layout, Some(Layout::Ru));
        assert!(has_reason(&decision, DecisionReason::PairDictionaryMatch));

        // engine.allow_short_pair_conversions=false — прежнее поведение:
        // короткий токен остаётся Keep/ShortToken.
        let config = EngineConfig {
            allow_short_pair_conversions: false,
            ..EngineConfig::default()
        };
        crate::lexicon::install_test_lexicon();
        let disabled =
            DecisionEngine::new(config, ExceptionSet::default(), LearningStore::default());
        let kept = disabled.decide("yt", &DecisionContext::default());
        assert_eq!(kept.action, crate::DecisionAction::Keep);
        assert!(has_reason(&kept, DecisionReason::ShortToken));
    }

    #[test]
    fn auto_short_pair_bypass_rejects_abbreviations() {
        // M2: двухбуквенные пары-сокращения вне en_dict не обходят
        // ShortToken-гейт («fd»→«ав», «hz»→«ря»); guard исходного слова и
        // порог уверенности пары оставляют частотные пары.
        let engine = engine();
        for (token, converted) in [("fd", "ав"), ("hz", "ря")] {
            let decision = engine.decide(token, &DecisionContext::default());
            assert_eq!(
                decision.action,
                crate::DecisionAction::Keep,
                "{token}: {decision:?}"
            );
            assert_eq!(decision.replacement.as_deref(), None, "{token}");
            assert_ne!(decision.replacement.as_deref(), Some(converted));
            assert!(
                has_reason(&decision, DecisionReason::ShortToken),
                "{token}: {decision:?}"
            );
        }

        // «pr» есть в en_dict (точный вес 8.48 в фикстуре): source-guard
        // отклоняет пару, токен остаётся ShortToken.
        let decision = engine.decide("pr", &DecisionContext::default());
        assert_eq!(decision.action, crate::DecisionAction::Keep, "{decision:?}");
        assert!(has_reason(&decision, DecisionReason::ShortToken), "{decision:?}");
    }

    #[test]
    fn manual_selection_without_force_keeps_source_seed_corrections() {
        // A2: ConvertSelection (manual без force) на исходных сидах
        // дистанцию-1 принимает как раньше, а mapped-сид не правит.
        let engine = engine();
        let selection = DecisionContext {
            manual: true,
            ..DecisionContext::default()
        };
        assert_eq!(
            engine.decide("слова", &selection).replacement.as_deref(),
            Some("слово")
        );
        let mapped = engine.decide("ckjdf", &selection);
        assert!(!has_reason(&mapped, DecisionReason::TypoFixed));
    }

    // CW2-B5: Keep-решения на автоматической границе демона не собирают
    // DecisionExplanation (и не клонируют кандидатов ради неё); ручные,
    // CLI/IPC-пути и Replace-решения сохраняют объяснение как раньше.

    #[test]
    fn b5_cli_manual_keep_still_has_explanation() {
        let engine = engine();
        let manual = DecisionContext {
            manual: true,
            ..DecisionContext::default()
        };
        let normal = engine.decide("гит", &manual);
        assert_eq!(normal.action, DecisionAction::Keep);
        assert!(
            normal.explanation.is_some(),
            "manual Keep must keep DecisionExplanation"
        );
        // Ручной контекст сохраняет объяснение даже внутри скоупа границы.
        let under_scope =
            with_auto_keep_explanation_skipped(|| engine.decide("гит", &manual));
        assert_eq!(under_scope.action, normal.action);
        assert_eq!(under_scope.replacement, normal.replacement);
        assert_eq!(under_scope.reasons, normal.reasons);
        assert!(
            under_scope.explanation.is_some(),
            "manual Keep inside boundary scope must still explain"
        );
    }

    #[test]
    fn b5_daemon_auto_keep_skips_explanation() {
        let engine = engine();
        let context = DecisionContext::default();
        // Корпус: основной конвейер Keep («слова») и ранний гейт Keep
        // («xx» — короче min_auto_len и не пара парного словаря; «pr» есть
        // в en_dict и отклоняется source-guard'ом парного словаря).
        for token in ["слова", "xx"] {
            let normal = engine.decide(token, &context);
            assert_eq!(normal.action, DecisionAction::Keep, "{token}");
            assert!(
                normal.explanation.is_some(),
                "{token}: default path must explain"
            );
            let skipped =
                with_auto_keep_explanation_skipped(|| engine.decide(token, &context));
            assert_eq!(skipped.action, normal.action, "{token}");
            assert_eq!(skipped.replacement, normal.replacement, "{token}");
            assert_eq!(skipped.reasons, normal.reasons, "{token}");
            assert_eq!(skipped.details, normal.details, "{token}");
            assert_eq!(skipped.target_layout, normal.target_layout, "{token}");
            assert_eq!(skipped.confidence, normal.confidence, "{token}");
            assert!(
                skipped.explanation.is_none(),
                "{token}: auto-boundary Keep must skip DecisionExplanation"
            );
        }
    }

    #[test]
    fn b5_replace_still_feeds_learning() {
        let mut engine = engine();
        engine.config.tiny_nn.min_samples_before_influence = 1;
        let context = DecisionContext::default();
        let decision =
            with_auto_keep_explanation_skipped(|| engine.decide("ghbdtn", &context));
        assert_eq!(decision.action, DecisionAction::Replace);
        let explanation = decision
            .explanation
            .as_ref()
            .expect("Replace must keep DecisionExplanation");
        assert!(
            explanation.tiny_model.is_some(),
            "Replace explanation must carry tiny_model features for learning"
        );

        engine.observe_user_choice("ghbdtn", "привет", Layout::Ru, Some(&decision));
        assert_eq!(
            engine.tiny_assistant.pending_feedback.len(),
            1,
            "Replace explanation must feed manual tiny-model learning"
        );
        engine.train_pending_feedback();
        assert!(engine.tiny_assistant.trained_samples >= 1);
    }
}
