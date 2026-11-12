//! Словарь пользователя (задача T2.3, паритет Caramba `user_rules(word,
//! language_pair)`): принудительные замены, заданные пользователем.
//!
//! Хранилище — `user_rules.json` в data_dir, массив записей
//! `[{word, target: "ru"|"en", created_at_unix}]`. Совпадение — точное,
//! без учёта регистра; регистр исходного токена переносится на замену
//! (`Vbh` → `Мир` при правиле `vbh` → ru). Движок применяет правило до
//! порогов скоринга и выше словарных исключений; блокировки ExceptionApp
//! и небезопасных полей (пароль/терминал) остаются выше правила.

use serde::{Deserialize, Serialize};

use crate::models::Layout;

/// Целевая раскладка правила: `"ru"` или `"en"` в JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserRuleTarget {
    Ru,
    En,
}

impl UserRuleTarget {
    /// Раскладка движка, в которую правило принудительно заменяет токен.
    pub fn layout(self) -> Layout {
        match self {
            Self::Ru => Layout::Ru,
            Self::En => Layout::EnUs,
        }
    }

    /// Каноническое имя (`"ru"`/`"en"`) — формат поля `target` в JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ru => "ru",
            Self::En => "en",
        }
    }

    /// Разбор пользовательской строки (`ru`/`en`/`ru_RU`/`en_US`, регистр
    /// свободный) — для CLI и GUI.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ru" | "ru_ru" | "russian" => Some(Self::Ru),
            "en" | "en_us" | "english" => Some(Self::En),
            _ => None,
        }
    }
}

/// Одно правило пользователя: слово-триггер и раскладка-цель.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRule {
    /// Слово-триггер (как его ввёл пользователь; сравнение без регистра).
    pub word: String,
    /// Целевая раскладка принудительной замены.
    pub target: UserRuleTarget,
    /// Unix-время создания правила, секунды.
    pub created_at_unix: u64,
}

/// Хранилище правил пользователя. Сериализуется как голый массив
/// `[{word, target, created_at_unix}]` — формат из задачи T2.3.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UserRuleStore {
    rules: Vec<UserRule>,
}

impl UserRuleStore {
    /// Добавляет правило (upsert по слову без учёта регистра: повторное
    /// добавление обновляет target/created_at, дублей не создаёт — как
    /// идемпотентный INSERT Caramba). Пустые/пробельные слова отклоняются.
    pub fn add(&mut self, word: &str, target: UserRuleTarget, created_at_unix: u64) -> bool {
        let word = word.trim();
        if word.is_empty() {
            return false;
        }
        let key = word.to_lowercase();
        if let Some(existing) = self
            .rules
            .iter_mut()
            .find(|rule| rule.word.to_lowercase() == key)
        {
            existing.word = word.to_string();
            existing.target = target;
            existing.created_at_unix = created_at_unix;
        } else {
            self.rules.push(UserRule {
                word: word.to_string(),
                target,
                created_at_unix,
            });
        }
        true
    }

    /// Удаляет правило по слову без учёта регистра; `true`, если удалено.
    pub fn remove(&mut self, word: &str) -> bool {
        let key = word.trim().to_lowercase();
        let before = self.rules.len();
        self.rules.retain(|rule| rule.word.to_lowercase() != key);
        self.rules.len() != before
    }

    /// Точное совпадение токена с правилом без учёта регистра.
    pub fn lookup(&self, token: &str) -> Option<&UserRule> {
        let key = token.to_lowercase();
        self.rules
            .iter()
            .find(|rule| rule.word.to_lowercase() == key)
    }

    /// Все правила в порядке добавления.
    pub fn rules(&self) -> &[UserRule] {
        &self.rules
    }

    /// Число правил.
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{UserRuleStore, UserRuleTarget};

    #[test]
    fn add_lookup_and_remove_are_case_insensitive() {
        let mut store = UserRuleStore::default();
        assert!(store.add("Vbh", UserRuleTarget::Ru, 100));
        assert_eq!(store.len(), 1);

        let rule = store.lookup("VBH").expect("case-insensitive lookup");
        assert_eq!(rule.word, "Vbh");
        assert_eq!(rule.target, UserRuleTarget::Ru);
        assert_eq!(rule.created_at_unix, 100);
        assert!(store.lookup("vbh").is_some());

        assert!(store.remove("vBh"));
        assert!(store.is_empty());
        assert!(!store.remove("vbh"));
    }

    #[test]
    fn add_is_an_upsert_without_duplicates() {
        let mut store = UserRuleStore::default();
        assert!(store.add("vbh", UserRuleTarget::Ru, 1));
        assert!(store.add("VBH", UserRuleTarget::En, 2));

        assert_eq!(store.len(), 1, "re-adding must update, not duplicate");
        let rule = store.lookup("vbh").unwrap();
        assert_eq!(rule.target, UserRuleTarget::En, "target must be updated");
        assert_eq!(rule.created_at_unix, 2);
        assert_eq!(rule.word, "VBH", "latest spelling wins");
    }

    #[test]
    fn add_rejects_blank_words() {
        let mut store = UserRuleStore::default();
        assert!(!store.add("   ", UserRuleTarget::Ru, 1));
        assert!(!store.add("", UserRuleTarget::En, 1));
        assert!(store.is_empty());
    }

    #[test]
    fn json_is_a_bare_array_with_snake_case_fields() {
        let mut store = UserRuleStore::default();
        store.add("vbh", UserRuleTarget::Ru, 1700000000);
        store.add("руддщ", UserRuleTarget::En, 1700000001);

        let json = serde_json::to_string(&store).unwrap();
        assert_eq!(
            json,
            "[{\"word\":\"vbh\",\"target\":\"ru\",\"created_at_unix\":1700000000},\
              {\"word\":\"руддщ\",\"target\":\"en\",\"created_at_unix\":1700000001}]"
                .replace(" ", "")
        );

        let parsed: UserRuleStore = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.rules(), store.rules());
    }

    #[test]
    fn target_parses_layout_strings() {
        assert_eq!(UserRuleTarget::parse("ru"), Some(UserRuleTarget::Ru));
        assert_eq!(UserRuleTarget::parse(" EN_US "), Some(UserRuleTarget::En));
        assert_eq!(UserRuleTarget::parse("de"), None);
        assert_eq!(UserRuleTarget::Ru.layout(), crate::models::Layout::Ru);
        assert_eq!(UserRuleTarget::En.layout(), crate::models::Layout::EnUs);
        assert_eq!(UserRuleTarget::Ru.as_str(), "ru");
    }

    #[test]
    fn empty_store_defaults_from_missing_file_payload() {
        let parsed: UserRuleStore = serde_json::from_str("[]").unwrap();
        assert!(parsed.is_empty());
        assert_eq!(parsed.lookup("vbh"), None);
    }
}
