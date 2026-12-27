//! Pure bounded icon-cache recency bookkeeping (`IconLru.h`).

use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct IconLru {
    stamps: BTreeMap<String, u64>,
    clock: u64,
}

impl IconLru {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn touch(&mut self, key: &str) {
        self.clock = self.clock.saturating_add(1);
        self.stamps.insert(key.to_owned(), self.clock);
    }

    pub fn clear(&mut self) {
        self.stamps.clear();
        self.clock = 0;
    }

    #[must_use]
    pub fn trim_to(&mut self, maximum: usize) -> Vec<String> {
        let mut evicted = Vec::new();
        while self.stamps.len() > maximum {
            let Some(oldest_key) = self
                .stamps
                .iter()
                .min_by_key(|(_, stamp)| *stamp)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.stamps.remove(&oldest_key);
            evicted.push(oldest_key);
        }
        evicted
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.stamps.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stamps.is_empty()
    }
}
