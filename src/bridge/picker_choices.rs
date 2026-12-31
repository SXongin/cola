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

struct StoredPickerSet {
    owner: ThreadKey,
    choices: HashMap<String, PickerChoiceTarget>,
}

#[derive(Default)]
struct State {
    sets: HashMap<String, StoredPickerSet>,
    order: VecDeque<String>,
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
}
