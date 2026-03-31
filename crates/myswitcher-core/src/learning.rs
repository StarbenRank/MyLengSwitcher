use serde::{Deserialize, Serialize};

use crate::models::Layout;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningEntry {
    pub typed: String,
    pub corrected: String,
    pub layout: Layout,
    pub count: u32,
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
        if let Some(entry) = self.entries.iter_mut().find(|entry| {
            entry.typed == typed && entry.corrected == corrected && entry.layout == layout
        }) {
            entry.count = entry.count.saturating_add(1);
            return;
        }

        self.entries.push(LearningEntry {
            typed: typed.to_string(),
            corrected: corrected.to_string(),
            layout,
            count: 1,
        });
    }
}
