use serde::{Deserialize, Serialize};

use crate::models::Layout;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningEntry {
    pub typed: String,
    pub corrected: String,
    pub layout: Layout,
    pub count: u32,
    #[serde(default)]
    pub last_updated_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LearningStore {
    pub entries: Vec<LearningEntry>,
    /// Лимит записей из `learning.max_entries`, хранящийся в самом сторе:
    /// observe сам держит размер в его пределах. `None` — лимит не задан
    /// (старые learning.json без поля, сторы в тестах); конфиг синхронизирует
    /// его через `enforce_limit` при загрузке и ReloadConfig.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_entries: Option<usize>,
}

impl LearningStore {
    /// Стор с лимитом из конфига: observe сам обрезает лишнее.
    pub fn with_limit(max_entries: usize) -> Self {
        Self {
            entries: Vec::new(),
            max_entries: Some(max_entries),
        }
    }

    pub fn boost_for(&self, token: &str, layout: Layout) -> f32 {
        self.entries
            .iter()
            .filter(|entry| entry.corrected == token && entry.layout == layout)
            .map(|entry| (entry.count.min(10) as f32) * 0.25)
            .sum::<f32>()
            .min(2.5)
    }

    pub fn observe(&mut self, typed: &str, corrected: &str, layout: Layout) {
        let now = unix_time_ms();
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.typed == typed && entry.corrected == corrected && entry.layout == layout
        }) {
            entry.count = entry.count.saturating_add(1);
            entry.last_updated_ms = now;
            return;
        }

        self.entries.push(LearningEntry {
            typed: typed.to_string(),
            corrected: corrected.to_string(),
            layout,
            count: 1,
            last_updated_ms: now,
        });

        if let Some(limit) = self.max_entries {
            self.enforce_limit(limit);
        }
    }

    /// Обрезает стор до `max_entries`, оставляя самые частые/свежие записи,
    /// и сохраняет лимит в сторе: значение конфига становится действующим
    /// для последующих `observe`.
    pub fn enforce_limit(&mut self, max_entries: usize) {
        self.max_entries = Some(max_entries);
        if self.entries.len() <= max_entries {
            return;
        }

        self.entries.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then(right.last_updated_ms.cmp(&left.last_updated_ms))
        });
        self.entries.truncate(max_entries);
    }
}

fn unix_time_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::LearningStore;
    use crate::Layout;

    #[test]
    fn enforce_limit_keeps_strongest_entries() {
        let mut store = LearningStore::default();
        for index in 0..5 {
            store.observe(
                &format!("typed-{index}"),
                &format!("corrected-{index}"),
                Layout::Ru,
            );
        }

        store.observe("important", "important-fixed", Layout::Ru);
        store.observe("important", "important-fixed", Layout::Ru);
        store.observe("important", "important-fixed", Layout::Ru);
        store.enforce_limit(3);

        assert_eq!(store.entries.len(), 3);
        assert!(store
            .entries
            .iter()
            .any(|entry| entry.corrected == "important-fixed"));
    }

    #[test]
    fn with_limit_keeps_observe_within_configured_limit() {
        // Лимит из конфига живёт в сторе (with_limit): observe сам обрезает
        // лишнее — жёсткой константы в коде больше нет.
        let mut store = LearningStore::with_limit(3);
        assert_eq!(store.max_entries, Some(3));

        // Частая запись переживает вытеснение потоком новых добавлений
        // (enforce_limit оставляет самые частые/свежие).
        store.observe("typed-freq", "corrected-freq", Layout::Ru);
        store.observe("typed-freq", "corrected-freq", Layout::Ru);

        for index in 0..10 {
            store.observe(
                &format!("typed-{index}"),
                &format!("corrected-{index}"),
                Layout::Ru,
            );
            assert!(
                store.entries.len() <= 3,
                "observe must keep the store within the stored limit"
            );
        }

        assert_eq!(store.entries.len(), 3);
        assert!(store
            .entries
            .iter()
            .any(|entry| entry.corrected == "corrected-freq"));
    }

    #[test]
    fn observe_without_limit_keeps_all_entries() {
        // Старый learning.json без поля лимита (max_entries = None): observe
        // ничего не обрезает — лимит приходит из конфига через enforce_limit.
        let mut store = LearningStore::default();
        for index in 0..10 {
            store.observe(
                &format!("typed-{index}"),
                &format!("corrected-{index}"),
                Layout::Ru,
            );
        }

        assert_eq!(store.entries.len(), 10);
        assert_eq!(store.max_entries, None);
    }

    #[test]
    fn enforce_limit_stores_configured_limit_for_later_observes() {
        // enforce_limit из конфига «работает как заявлено»: сохранённый лимит
        // действует и для последующих observe (стор, загруженный из старого
        // файла без лимита, после загрузки демоном обрезается сам).
        let mut store = LearningStore::default();
        store.observe("typed", "corrected", Layout::Ru);
        store.enforce_limit(2);
        assert_eq!(store.max_entries, Some(2));

        for index in 0..5 {
            store.observe(
                &format!("typed-{index}"),
                &format!("corrected-{index}"),
                Layout::Ru,
            );
        }
        assert!(store.entries.len() <= 2);
    }
}
