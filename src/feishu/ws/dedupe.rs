//! Bounded event-id dedupe for Feishu's at-least-once delivery.

use std::collections::{HashSet, VecDeque};

/// Capped so the set cannot grow without bound; on overflow the oldest id is
/// evicted so a recently dispatched gap-recovered event still dedupes its retry.
pub(super) struct DedupeSet {
    events: HashSet<String>,
    order: VecDeque<String>,
    cap: usize,
}

impl DedupeSet {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            events: HashSet::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    /// Insert `id`, returning true when it was already present (a re-delivery
    /// that must not be dispatched again).
    pub(super) fn check_and_insert(&mut self, id: &str) -> bool {
        if self.events.contains(id) {
            return true;
        }
        if self.events.len() >= self.cap
            && let Some(oldest) = self.order.pop_front()
        {
            self.events.remove(&oldest);
        }
        self.events.insert(id.to_string());
        self.order.push_back(id.to_string());
        false
    }

    /// Forget an id whose dispatch could not be queued, so the replayed event
    /// is not treated as a duplicate after the reconnect.
    pub(super) fn remove(&mut self, id: &str) {
        if self.events.remove(id) {
            self.order.retain(|queued| queued != id);
        }
    }
}
