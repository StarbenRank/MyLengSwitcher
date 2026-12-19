//! T5b: mid-word grab-mode revision planner and prefix gate (shadow-first).
//!
//! Реализует чистую логику T5: флаги активации mid-word, перекладывание
//! префикса слова в противоположную раскладку с гейтом по словарю
//! (`target_prefix_exists && !source_prefix_exists`) и защиту от повторной
//! попытки ревизии на одно физическое нажатие. Флаги
//! `features.midword_enabled` / `midword_shadow` по умолчанию выключены;
//! shadow-режим только логирует метаданные и ничего не эмитит.

use myswitcher_config::FeaturesConfig;
use myswitcher_core::{
    keyboard::{map_char, remap_token},
    Layout,
};

/// Минимальная длина префикса слова (в буквах) для mid-word ревизии.
pub const MIDWORD_MIN_PREFIX_CHARS: usize = 2;

/// Активен ли mid-word контур: только в grab-режиме и только при одном из
/// флагов. В passive-режиме поведение полностью прежнее.
pub fn midword_active(passive_capture: bool, features: &FeaturesConfig) -> bool {
    !passive_capture && (features.midword_enabled || features.midword_shadow)
}

/// Разрешена ли реальная эмиссия ревизии. Shadow сильнее enabled: если
/// включены оба флага, работает только shadow.
pub fn midword_emit_enabled(features: &FeaturesConfig) -> bool {
    features.midword_enabled && !features.midword_shadow
}

/// Включён ли shadow-режим (вычисление/лог без эмиссии и смены раскладки).
pub fn midword_shadow_only(features: &FeaturesConfig) -> bool {
    features.midword_shadow
}

/// Противоположная раскладка для пары EnUs <-> Ru; для прочих раскладок
/// mid-word ревизия не поддерживается.
pub fn opposite_layout(layout: &Layout) -> Option<Layout> {
    match layout {
        Layout::EnUs => Some(Layout::Ru),
        Layout::Ru => Some(Layout::EnUs),
        Layout::Other(_) => None,
    }
}

/// Кандидат на mid-word ревизию: исходный токен в исходной раскладке и его
/// перекладывание в целевую раскладку.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MidwordCandidate {
    pub source_token: String,
    pub source_layout: Layout,
    pub mapped: String,
    pub target_layout: Layout,
}

/// Клавиша считается буквенной, если она буква сама по себе или даёт букву
/// при перекладке хотя бы в одну из поддерживаемых раскладок (`[`→х, `,`→б,
/// `.`→ю, `;`→ж, `]`→ъ, `'`→э, `` ` ``→ё).
fn is_layout_letter(ch: char) -> bool {
    ch.is_alphabetic()
        || map_char(ch, Layout::Ru).is_alphabetic()
        || map_char(ch, Layout::EnUs).is_alphabetic()
}

/// Гейт mid-word ревизии по префиксу слова.
///
/// Кандидат принимается, только если:
/// - раскладка токена — EnUs или Ru;
/// - токен непустой, содержит хотя бы одну обычную букву и состоит только из
///   букв (включая клавиши пунктуации, дающие буквы при перекладке), которых
///   не меньше [`MIDWORD_MIN_PREFIX_CHARS`];
/// - перекладывание в противоположную раскладку действительно меняет токен;
/// - в целевой раскладке префикс существует, а в исходной — НЕ существует
///   (иначе ранний флип происходит, когда валидны оба варианта).
///
/// Предикат существования префикса вызывается со строчными строками.
pub fn prefix_gate(
    token: &str,
    token_layout: &Layout,
    has_prefix: impl Fn(Layout, &str) -> bool,
) -> Option<MidwordCandidate> {
    if token.is_empty() {
        return None;
    }
    if !matches!(token_layout, Layout::EnUs | Layout::Ru) {
        return None;
    }
    // Токен из одних клавиш-пунктуации (",," / "..." / ";;;") не является
    // словом, даже если при перекладке даёт буквы.
    if !token.chars().any(char::is_alphabetic) {
        return None;
    }
    if !token.chars().all(is_layout_letter) {
        return None;
    }
    let token_chars = token.chars().count();
    if token_chars < MIDWORD_MIN_PREFIX_CHARS {
        return None;
    }

    let target_layout = opposite_layout(token_layout)?;
    let mapped = remap_token(token, target_layout.clone());
    if mapped == token {
        return None;
    }

    let token_lower = token.to_lowercase();
    let mapped_lower = mapped.to_lowercase();
    let target_has_prefix = has_prefix(target_layout.clone(), &mapped_lower);
    if !target_has_prefix {
        return None;
    }
    if has_prefix(token_layout.clone(), &token_lower) {
        return None;
    }

    Some(MidwordCandidate {
        source_token: token.to_string(),
        source_layout: token_layout.clone(),
        mapped,
        target_layout,
    })
}

/// Защита от повторной попытки ревизии на одно физическое нажатие.
///
/// Каждое физическое нажатие увеличивает generation; одну generation можно
/// пометить к попытке только один раз. Следующее нажатие снова разрешает
/// попытку (множественные флипы в пределах слова). Сброс на границе слова или
/// смене фокуса обнуляет состояние.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MidwordGuard {
    generation: u64,
    attempted_generation: Option<u64>,
}

impl MidwordGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Фиксирует новое физическое нажатие и возвращает новую generation.
    pub fn on_physical_press(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    /// Можно ли попытаться выполнить ревизию в текущей generation.
    pub fn can_attempt(&self) -> bool {
        self.attempted_generation != Some(self.generation)
    }

    /// Помечает попытку в текущей generation как использованную.
    pub fn mark_attempt(&mut self) {
        self.attempted_generation = Some(self.generation);
    }

    /// Сброс на границе слова или смене фокуса.
    pub fn reset(&mut self) {
        self.generation = 0;
        self.attempted_generation = None;
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Код раскладки для метаданных лога (без пользовательского текста).
fn layout_code(layout: &Layout) -> &'static str {
    match layout {
        Layout::EnUs => "en_US",
        Layout::Ru => "ru_RU",
        Layout::Other(_) => "other",
    }
}

/// Метаданные только для shadow-лога: длины, коды раскладок и generation.
/// Текст токена/перекладывания сюда не входит.
pub fn shadow_trace_fields(
    token: &str,
    candidate: &MidwordCandidate,
    generation: u64,
) -> (usize, usize, &'static str, &'static str, u64) {
    (
        token.chars().count(),
        candidate.mapped.chars().count(),
        layout_code(&candidate.source_layout),
        layout_code(&candidate.target_layout),
        generation,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features(midword_enabled: bool, midword_shadow: bool) -> FeaturesConfig {
        FeaturesConfig {
            midword_enabled,
            midword_shadow,
            ..FeaturesConfig::default()
        }
    }

    #[test]
    fn defaults_disable_midword() {
        let default = FeaturesConfig::default();
        assert!(!default.midword_enabled);
        assert!(!default.midword_shadow);
        assert!(!midword_active(false, &default));
        assert!(!midword_active(true, &default));
        assert!(!midword_emit_enabled(&default));
        assert!(!midword_shadow_only(&default));
    }

    #[test]
    fn activity_and_emission_truth_table() {
        let off = features(false, false);
        let shadow = features(false, true);
        let live = features(true, false);
        let both = features(true, true);

        assert!(!midword_active(false, &off));
        assert!(midword_active(false, &shadow));
        assert!(midword_active(false, &live));
        assert!(midword_active(false, &both));

        assert!(!midword_active(true, &off));
        assert!(!midword_active(true, &shadow));
        assert!(!midword_active(true, &live));
        assert!(!midword_active(true, &both));

        assert!(!midword_emit_enabled(&off));
        assert!(!midword_emit_enabled(&shadow));
        assert!(midword_emit_enabled(&live));
        assert!(!midword_emit_enabled(&both));

        assert!(!midword_shadow_only(&off));
        assert!(midword_shadow_only(&shadow));
        assert!(!midword_shadow_only(&live));
        assert!(midword_shadow_only(&both));
    }

    #[test]
    fn opposite_layout_only_for_en_and_ru() {
        assert_eq!(opposite_layout(&Layout::EnUs), Some(Layout::Ru));
        assert_eq!(opposite_layout(&Layout::Ru), Some(Layout::EnUs));
        assert_eq!(opposite_layout(&Layout::Other("de".into())), None);
        assert_eq!(opposite_layout(&Layout::Other("ru_RU".into())), None);
    }

    #[test]
    fn prefix_gate_accepts_target_only_en_to_ru() {
        let candidate = prefix_gate("ghb", &Layout::EnUs, |layout, prefix| {
            layout == Layout::Ru && prefix == "при"
        })
        .expect("target-only prefix should pass");

        assert_eq!(
            candidate,
            MidwordCandidate {
                source_token: "ghb".to_string(),
                source_layout: Layout::EnUs,
                mapped: "при".to_string(),
                target_layout: Layout::Ru,
            }
        );
    }

    #[test]
    fn prefix_gate_accepts_two_letter_prefix_ru_to_en() {
        let candidate = prefix_gate("при", &Layout::Ru, |layout, prefix| {
            layout == Layout::EnUs && prefix == "ghb"
        })
        .expect("Ru -> EnUs target-only prefix should pass");

        assert_eq!(candidate.source_token, "при");
        assert_eq!(candidate.source_layout, Layout::Ru);
        assert_eq!(candidate.mapped, "ghb");
        assert_eq!(candidate.target_layout, Layout::EnUs);

        let two = prefix_gate("пр", &Layout::Ru, |layout, prefix| {
            layout == Layout::EnUs && prefix == "gh"
        })
        .expect("two-letter prefix should pass");
        assert_eq!(two.mapped, "gh");
    }

    #[test]
    fn prefix_gate_rejects_source_only_both_or_neither() {
        // Source prefix exists, target does not.
        assert!(prefix_gate("ghb", &Layout::EnUs, |layout, prefix| {
            layout == Layout::EnUs && prefix == "ghb"
        })
        .is_none());

        // Both layouts have a valid prefix: do not flip early.
        assert!(prefix_gate("ghb", &Layout::EnUs, |_, _| true).is_none());

        // Neither layout has a valid prefix.
        assert!(prefix_gate("ghb", &Layout::EnUs, |_, _| false).is_none());
    }

    #[test]
    fn prefix_gate_rejects_short_empty_non_alpha_and_other_layout() {
        assert!(prefix_gate("", &Layout::EnUs, |_, _| true).is_none());
        assert!(prefix_gate("g", &Layout::EnUs, |_, _| true).is_none());
        assert!(prefix_gate("gh1", &Layout::EnUs, |_, _| true).is_none());
        assert!(prefix_gate("gh!", &Layout::EnUs, |_, _| true).is_none());
        assert!(prefix_gate(" gh", &Layout::EnUs, |_, _| true).is_none());
        assert!(prefix_gate("g h", &Layout::EnUs, |_, _| true).is_none());
        assert!(prefix_gate("ghb", &Layout::Other("de".into()), |_, _| true).is_none());
        assert!(prefix_gate("ghb", &Layout::Other("ru_RU".into()), |_, _| true).is_none());
        // Apostrophe is not alphabetic in the strict gate.
        assert!(prefix_gate("don't", &Layout::EnUs, |_, _| true).is_none());
    }

    #[test]
    fn prefix_gate_rejects_unchanged_mapping_even_if_predicate_true() {
        assert!(prefix_gate("üü", &Layout::EnUs, |_, _| true).is_none());
    }

    #[test]
    fn prefix_gate_lowercases_predicate_inputs_but_preserves_candidate_case() {
        let seen = std::cell::RefCell::new(Vec::new());
        let candidate = prefix_gate("GHB", &Layout::EnUs, |layout, prefix| {
            seen.borrow_mut().push((layout.clone(), prefix.to_string()));
            layout == Layout::Ru && prefix == "при"
        })
        .expect("uppercase token should be gated via lowercase predicate input");

        assert_eq!(candidate.source_token, "GHB");
        assert_eq!(candidate.mapped, "ПРИ");
        let calls = seen.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], (Layout::Ru, "при".to_string()));
        assert_eq!(calls[1], (Layout::EnUs, "ghb".to_string()));
    }

    #[test]
    fn prefix_gate_stops_after_missing_target_prefix() {
        let seen = std::cell::RefCell::new(Vec::new());
        let candidate = prefix_gate("ghb", &Layout::EnUs, |layout, prefix| {
            seen.borrow_mut().push((layout, prefix.to_string()));
            false
        });
        assert!(candidate.is_none());
        assert_eq!(seen.borrow().len(), 1);
        assert_eq!(seen.borrow()[0].0, Layout::Ru);
    }

    #[test]
    fn guard_allows_one_attempt_per_physical_press_and_multiple_flips() {
        let mut guard = MidwordGuard::new();
        assert_eq!(guard.generation(), 0);
        assert!(guard.can_attempt());

        let first = guard.on_physical_press();
        assert_eq!(first, 1);
        assert_eq!(guard.generation(), 1);
        assert!(guard.can_attempt());
        guard.mark_attempt();
        assert!(!guard.can_attempt());
        // Same generation remains blocked even if mark_attempt is called again.
        guard.mark_attempt();
        assert!(!guard.can_attempt());

        // Next physical press allows another flip within the same word.
        let second = guard.on_physical_press();
        assert_eq!(second, 2);
        assert_eq!(guard.generation(), 2);
        assert!(guard.can_attempt());
        guard.mark_attempt();
        assert!(!guard.can_attempt());
    }

    #[test]
    fn guard_reset_clears_state_for_word_boundary_and_focus_change() {
        let mut guard = MidwordGuard::default();
        assert_eq!(guard, MidwordGuard::new());

        guard.on_physical_press();
        guard.mark_attempt();
        assert!(!guard.can_attempt());

        guard.reset();
        assert_eq!(guard.generation(), 0);
        assert!(guard.can_attempt());

        let after_reset = guard.on_physical_press();
        assert_eq!(after_reset, 1);
        assert!(guard.can_attempt());
    }

    #[test]
    fn shadow_trace_fields_are_metadata_only() {
        let candidate = MidwordCandidate {
            source_token: "ghb".to_string(),
            source_layout: Layout::EnUs,
            mapped: "при".to_string(),
            target_layout: Layout::Ru,
        };
        let fields = shadow_trace_fields("ghb", &candidate, 7);
        assert_eq!(fields, (3, 3, "en_US", "ru_RU", 7));

        let other = MidwordCandidate {
            source_layout: Layout::Other("secret-token-like".into()),
            target_layout: Layout::Other("ru_RU".into()),
            ..candidate
        };
        let fields = shadow_trace_fields("ghb", &other, 8);
        assert_eq!(fields.0, 3);
        assert_eq!(fields.2, "other");
        assert_eq!(fields.3, "other");
    }
}
