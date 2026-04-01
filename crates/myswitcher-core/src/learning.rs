use serde::{Deserialize, Serialize};

use crate::models::Layout;

const MAX_LEARNING_ENTRIES: usize = 2048;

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
}

impl LearningStore {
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

        self.enforce_limit(MAX_LEARNING_ENTRIES);
    }

    pub fn enforce_limit(&mut self, max_entries: usize) {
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
}
