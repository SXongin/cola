//! Process-local registry for oversized picker callbacks (`/model`, `/agent`).
//!
//! Normal bounded option values stay inline in the button payload. An
//! agent-supplied option value or level that would exceed the card budget is
//! stored here under a short per-build token and choice key, so the card can
//! stay tiny while a click still resolves the exact original target.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use crate::config::ThreadKey;
use crate::feishu::card::picker::{PickerChoiceTarget, PickerChoices};

const MAX_TRACKED_PICKER_SETS: usize = 256;
const MAX_TRACKED_PAGE_SETS: usize = 128;

struct StoredPickerSet {
    owner: ThreadKey,
    choices: HashMap<String, PickerChoiceTarget>,
}

struct StoredPickerPages {
    owner: ThreadKey,
    slots: Vec<Option<String>>,
}

#[derive(Default)]
struct State {
    sets: HashMap<String, StoredPickerSet>,
    order: VecDeque<String>,
    pages: HashMap<String, StoredPickerPages>,
    page_order: VecDeque<String>,
}

#[derive(Default)]
pub(crate) struct PickerChoiceStore {
    state: Mutex<State>,
}

impl PickerChoiceStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Register one card build's oversized choices, bound to the Chat/Topic
    /// that built it. A build with only inline callbacks registers nothing.
    pub(crate) fn register(&self, owner: &ThreadKey, choices: PickerChoices) {
        let Some(token) = choices.token else {
            return;
        };
        if choices.entries.is_empty() {
            return;
        }
        let mut state = self.state.lock().expect("picker choices");
        if !state.sets.contains_key(&token) {
            state.order.push_back(token.clone());
        }
        state.sets.insert(
            token,
            StoredPickerSet {
                owner: owner.clone(),
                choices: choices.entries.into_iter().collect(),
            },
        );
        while state.order.len() > MAX_TRACKED_PICKER_SETS {
            if let Some(evicted) = state.order.pop_front() {
                state.sets.remove(&evicted);
            }
        }
    }

    /// Resolve a click's registered target only for its owning Chat/Topic.
    /// Unknown/evicted tokens, wrong owners and unknown keys fail closed.
    pub(crate) fn resolve(
        &self,
        token: &str,
        owner: &ThreadKey,
        choice_key: &str,
    ) -> Option<PickerChoiceTarget> {
        let state = self.state.lock().expect("picker choices");
        let set = state.sets.get(token)?;
        if set.owner != *owner {
            return None;
        }
        set.choices.get(choice_key).cloned()
    }

    /// Register one multi-card model page set before its pages are sent.
    pub(crate) fn register_pages(&self, owner: &ThreadKey, token: &str, page_count: usize) {
        let mut state = self.state.lock().expect("picker choices");
        if !state.pages.contains_key(token) {
            state.page_order.push_back(token.to_string());
        }
        state.pages.insert(
            token.to_string(),
            StoredPickerPages {
                owner: owner.clone(),
                slots: vec![None; page_count],
            },
        );
        while state.page_order.len() > MAX_TRACKED_PAGE_SETS {
            if let Some(evicted) = state.page_order.pop_front() {
                state.pages.remove(&evicted);
            }
        }
    }

    /// Register a rebuilt page set against already-tracked existing messages,
    /// so patched cards carry the new token and later clicks patch the right
    /// pages without new posts.
    pub(crate) fn register_page_slots(&self, owner: &ThreadKey, token: &str, slots: Vec<Option<String>>) {
        let mut state = self.state.lock().expect("picker choices");
        if !state.pages.contains_key(token) {
            state.page_order.push_back(token.to_string());
        }
        state.pages.insert(
            token.to_string(),
            StoredPickerPages {
                owner: owner.clone(),
                slots,
            },
        );
        while state.page_order.len() > MAX_TRACKED_PAGE_SETS {
            if let Some(evicted) = state.page_order.pop_front() {
                state.pages.remove(&evicted);
            }
        }
    }

    /// Record one sent page's message id at its page index.
    pub(crate) fn complete_page(
        &self,
        owner: &ThreadKey,
        token: &str,
        index: usize,
        message_id: String,
    ) -> bool {
        let mut state = self.state.lock().expect("picker choices");
        let Some(set) = state.pages.get_mut(token) else {
            return false;
        };
        if set.owner != *owner {
            return false;
        }
        if set.slots.len() <= index {
            set.slots.resize(index + 1, None);
        }
        if set.slots[index].is_some() {
            return false;
        }
        set.slots[index] = Some(message_id);
        true
    }

    /// The tracked message ids for a model page token, only for its owner.
    pub(crate) fn page_slots(&self, owner: &ThreadKey, token: &str) -> Option<Vec<Option<String>>> {
        let state = self.state.lock().expect("picker choices");
        let set = state.pages.get(token)?;
        if set.owner != *owner {
            return None;
        }
        Some(set.slots.clone())
    }
}
