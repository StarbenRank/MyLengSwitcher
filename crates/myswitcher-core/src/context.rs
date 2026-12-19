use crate::{
    casing::{self, CasePattern},
    models::{DecisionContext, DecisionReason, FieldKind},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Natural,
    Url,
    Email,
    FilePath,
    Flag,
    Identifier,
    Mixed,
}

pub fn classify_token(token: &str) -> TokenKind {
    // P1 FIX: Токены с пробелами больше не блокируются как технические
    // Пробелы допустимы в естественном тексте (например, фразы)
    if token.contains("://") || token.starts_with("www.") {
        return TokenKind::Url;
    }

    if token.contains('@') && token.contains('.') {
        return TokenKind::Email;
    }

    if token.starts_with('-') && token.len() > 1 {
        return TokenKind::Flag;
    }

    if token.contains('/') || token.contains('\\') || token.starts_with("~/") {
        return TokenKind::FilePath;
    }

    // P1 FIX: Убрали пробел из критериев technical
    // Оставляем только _ и special chars для Identifier
    if token.contains('_')
        || token.chars().any(|ch| ch.is_ascii_digit())
        || token
            .chars()
            .any(|ch| matches!(ch, '=' | ':' | '$' | '{' | '}' | '#'))
    {
        return TokenKind::Identifier;
    }

    if token.chars().any(char::is_whitespace) {
        let has_mixed_word = token
            .split_whitespace()
            .filter(|item| !item.is_empty())
            .any(|item| matches!(casing::detect_pattern(item), CasePattern::Mixed));

        if has_mixed_word {
            return TokenKind::Mixed;
        }

        return TokenKind::Natural;
    }

    if matches!(casing::detect_pattern(token), CasePattern::Mixed) {
        return TokenKind::Mixed;
    }

    TokenKind::Natural
}

pub fn looks_technical(token: &str) -> bool {
    !matches!(classify_token(token), TokenKind::Natural)
}

pub fn unsafe_for_auto(context: &DecisionContext) -> bool {
    matches!(
        context.field_kind,
        FieldKind::Terminal | FieldKind::CodeEditor | FieldKind::Password
    )
}

pub fn unsafe_even_for_manual(context: &DecisionContext) -> bool {
    matches!(context.field_kind, FieldKind::Password)
}

pub fn technical_penalty(token: &str) -> f32 {
    match classify_token(token) {
        TokenKind::Natural => 0.0,
        TokenKind::Mixed => -0.9,
        TokenKind::Identifier => -2.2,
        TokenKind::Flag => -2.6,
        TokenKind::FilePath => -3.0,
        TokenKind::Url => -3.4,
        TokenKind::Email => -3.4,
    }
}

pub fn technical_reason(token: &str) -> DecisionReason {
    match classify_token(token) {
        TokenKind::Url => DecisionReason::UrlLike,
        TokenKind::Email => DecisionReason::EmailLike,
        TokenKind::FilePath => DecisionReason::FilePathLike,
        TokenKind::Flag | TokenKind::Identifier => DecisionReason::IdentifierLike,
        TokenKind::Mixed => DecisionReason::MixedScript,
        TokenKind::Natural => DecisionReason::TechnicalToken,
    }
}
