//! Process-local tracking of the Feishu message ids belonging to one
//! `/settings` card page set. Card payloads carry only a short page token and
//! page index, so card bytes stay bounded and tracked page ids never inflate
//! every button's callback payload.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

const MAX_TRACKED_PAGE_SETS: usize = 128;

#[derive(Default)]
struct State {
    next_token: u64,
    next_action: u64,
    pages: HashMap<String, Vec<String>>,
    latest_action: HashMap<String, u64>,
    order: VecDeque<String>,
}

#[derive(Default)]
pub(crate) struct SettingsPageStore {
    state: Mutex<State>,
}

impl SettingsPageStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Allocate a fresh short token for one `/settings` page set.
    pub(crate) fn allocate_token(&self) -> String {
        let mut state = self.state.lock().expect("settings pages");
        state.next_token += 1;
        state.next_token.to_string()
    }

    pub(crate) fn set_pages(&self, token: &str, ids: Vec<String>) {
        let mut state = self.state.lock().expect("settings pages");
        if !state.pages.contains_key(token) {
            state.order.push_back(token.to_string());
        }
        state.pages.insert(token.to_string(), ids);
        state.latest_action.entry(token.to_string()).or_insert(0);
        while state.order.len() > MAX_TRACKED_PAGE_SETS {
            if let Some(evicted) = state.order.pop_front() {
                state.pages.remove(&evicted);
                state.latest_action.remove(&evicted);
            }
        }
    }

    pub(crate) fn pages(&self, token: &str) -> Vec<String> {
        self.state
            .lock()
            .expect("settings pages")
            .pages
            .get(token)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn extend_pages(&self, token: &str, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let mut state = self.state.lock().expect("settings pages");
        if !state.pages.contains_key(token) {
            state.order.push_back(token.to_string());
        }
        state
            .pages
            .entry(token.to_string())
            .or_default()
            .extend(ids.iter().cloned());
    }

    /// Mark the start of one click action on this page set; only the latest
    /// action may patch its pages, so out-of-order slow completions cannot
    /// overwrite a newer click's result.
    pub(crate) fn begin_action(&self, token: &str) -> u64 {
        let mut state = self.state.lock().expect("settings pages");
        state.next_action += 1;
        let seq = state.next_action;
        if !state.pages.contains_key(token) {
            state.order.push_back(token.to_string());
            state.pages.entry(token.to_string()).or_default();
        }
        state.latest_action.insert(token.to_string(), seq);
        seq
    }

    pub(crate) fn is_latest_action(&self, token: &str, seq: u64) -> bool {
        self.state
            .lock()
            .expect("settings pages")
            .latest_action
            .get(token)
            .is_some_and(|latest| *latest == seq)
    }
}
