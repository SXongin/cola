//! Process-local registry for oversized picker callbacks (`/model`, `/agent`)
//! and tracked multi-card model page sets.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use crate::config::ThreadKey;
use crate::feishu::card::picker::{PickerChoiceTarget, PickerChoices};

const MAX_TRACKED_PICKER_SETS: usize = 256;
const MAX_TRACKED_PAGE_SETS: usize = 128;

struct StoredPickerSet {
    owner: ThreadKey,
    choices: HashMap<String, PickerChoiceTarget>,
}

/// The lifecycle of one model page slot: `Missing` is retryable, `InFlight`
/// is reserved by one action, `Ambiguous` may have landed and must not be
/// reposted, and `Written` carries the exact sent message id for that page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PickerPageSlot {
    Missing,
    InFlight,
    Ambiguous,
    Written(String),
}

impl PickerPageSlot {
    pub(crate) fn written_id(&self) -> Option<&str> {
        match self {
            Self::Written(id) => Some(id),
            _ => None,
        }
    }
}

struct StoredPickerPages {
    owner: ThreadKey,
    slots: Vec<PickerPageSlot>,
    latest_action: u64,
    /// Rebuilt cards of the latest refresh for this page set, so a superseded
    /// action finishing a reserved growth send still uses the newest content.
    latest_cards: Option<Vec<serde_json::Value>>,
    lock: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct State {
    sets: HashMap<String, StoredPickerSet>,
    order: VecDeque<String>,
    pages: HashMap<String, StoredPickerPages>,
    page_order: VecDeque<String>,
    next_action: u64,
}

#[derive(Default)]
pub(crate) struct PickerChoiceStore {
    state: Mutex<State>,
}

pub(crate) struct ModelPageClaim {
    pub(crate) token: Option<String>,
    pub(crate) action_seq: u64,
    /// Page indices this action reserved `InFlight` from `Missing` and must
    /// post or retry. Existing `InFlight` reservations belong to an earlier
    /// action and are never claimed twice.
    pub(crate) growth_pages: Vec<usize>,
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

    fn prune_pages(state: &mut State) {
        while state.page_order.len() > MAX_TRACKED_PAGE_SETS {
            if let Some(evicted) = state.page_order.pop_front() {
                state.pages.remove(&evicted);
            }
        }
    }

    /// Register one multi-card model page set before its pages are sent. All
    /// slots start reserved `InFlight` and complete as each page lands.
    pub(crate) fn register_pages(&self, owner: &ThreadKey, token: &str, page_count: usize) {
        let mut state = self.state.lock().expect("picker choices");
        if !state.pages.contains_key(token) {
            state.page_order.push_back(token.to_string());
        }
        state.pages.insert(
            token.to_string(),
            StoredPickerPages {
                owner: owner.clone(),
                slots: vec![PickerPageSlot::InFlight; page_count],
                latest_action: 0,
                latest_cards: None,
                lock: Arc::new(tokio::sync::Mutex::new(())),
            },
        );
        Self::prune_pages(&mut state);
    }

    /// Begin one model refresh for an owner. The clicked card's own page token
    /// is the deck identity: a refresh of an older deck never merges into or
    /// displaces a newer deck. A click without a page token starts a fresh deck
    /// from the build token instead of borrowing some other deck. Within one
    /// deck, overlapping clicks reuse that token and inherit its slot states
    /// (including `InFlight` and `Ambiguous` reservations); every retryable
    /// missing page is reserved `InFlight` so overlapping clicks never claim
    /// the same growth page twice.
    pub(crate) fn claim_model_refresh(
        &self,
        owner: &ThreadKey,
        requested_token: Option<&str>,
        clicked_token: Option<&str>,
        open_message_id: Option<&str>,
        clicked_page: usize,
        card_count: usize,
    ) -> ModelPageClaim {
        let mut state = self.state.lock().expect("picker choices");
        state.next_action += 1;
        let action_seq = state.next_action;
        let clicked = clicked_token
            .filter(|token| state.pages.get(*token).is_some_and(|pages| pages.owner == *owner))
            .map(str::to_string);
        let token = if clicked_token.is_some() {
            let Some(clicked) = clicked else {
                return ModelPageClaim {
                    token: None,
                    action_seq,
                    growth_pages: Vec::new(),
                };
            };
            Some(clicked)
        } else {
            (card_count > 1)
                .then(|| requested_token.map(str::to_string))
                .flatten()
        };
        let Some(token) = token else {
            return ModelPageClaim {
                token: None,
                action_seq,
                growth_pages: Vec::new(),
            };
        };
        if !state.pages.contains_key(&token) {
            state.page_order.push_back(token.clone());
            state.pages.insert(
                token.clone(),
                StoredPickerPages {
                    owner: owner.clone(),
                    slots: Vec::new(),
                    latest_action: 0,
                    latest_cards: None,
                    lock: Arc::new(tokio::sync::Mutex::new(())),
                },
            );
        }
        let old_slots = state
            .pages
            .get(&token)
            .map(|pages| pages.slots.clone())
            .unwrap_or_default();
        let slot_len = old_slots.len().max(card_count);
        let mut slots = vec![PickerPageSlot::Missing; slot_len];
        for (index, slot) in old_slots.into_iter().enumerate() {
            slots[index] = slot;
        }
        if let Some(id) = open_message_id {
            let tracked = slots.iter().any(|slot| slot.written_id() == Some(id));
            if clicked_token.is_some() && !tracked {
                // A token-bearing click must name a message already belonging
                // to that deck; never displace another slot's written id.
                return ModelPageClaim {
                    token: None,
                    action_seq,
                    growth_pages: Vec::new(),
                };
            }
            if !tracked && clicked_page < slot_len && matches!(slots[clicked_page], PickerPageSlot::Missing) {
                slots[clicked_page] = PickerPageSlot::Written(id.to_string());
            }
        }
        let mut growth_pages = Vec::new();
        for (index, slot) in slots.iter_mut().enumerate().take(card_count) {
            if matches!(slot, PickerPageSlot::Missing) {
                *slot = PickerPageSlot::InFlight;
                growth_pages.push(index);
            }
        }
        let pages = state.pages.get_mut(&token).expect("page set ensured");
        pages.owner = owner.clone();
        pages.slots = slots;
        pages.latest_action = action_seq;
        pages.latest_cards = None;
        Self::prune_pages(&mut state);
        ModelPageClaim {
            token: Some(token),
            action_seq,
            growth_pages,
        }
    }

    /// Publish the latest rebuilt cards for a page set while `action_seq` is
    /// still its newest refresh.
    pub(crate) fn set_latest_model_cards(
        &self,
        owner: &ThreadKey,
        token: &str,
        action_seq: u64,
        cards: Vec<serde_json::Value>,
    ) -> bool {
        let mut state = self.state.lock().expect("picker choices");
        let Some(set) = state.pages.get_mut(token) else {
            return false;
        };
        if set.owner != *owner || set.latest_action != action_seq {
            return false;
        }
        set.latest_cards = Some(cards);
        true
    }

    /// The latest rebuilt card for one page index, if a newer render exists.
    pub(crate) fn latest_model_page(
        &self,
        owner: &ThreadKey,
        token: &str,
        index: usize,
    ) -> Option<serde_json::Value> {
        let state = self.state.lock().expect("picker choices");
        let set = state.pages.get(token)?;
        (set.owner == *owner)
            .then(|| set.latest_cards.as_ref()?.get(index).cloned())
            .flatten()
    }

    /// How many pages the latest rebuilt render has for a tracked page set.
    pub(crate) fn latest_model_page_count(&self, owner: &ThreadKey, token: &str) -> Option<usize> {
        let state = self.state.lock().expect("picker choices");
        let set = state.pages.get(token)?;
        (set.owner == *owner)
            .then(|| set.latest_cards.as_ref().map(Vec::len))
            .flatten()
    }

    /// Record one sent page's message id at its exact page index. A settled
    /// `Ambiguous` slot is never overwritten.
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
            set.slots.resize(index + 1, PickerPageSlot::Missing);
        }
        if matches!(
            set.slots[index],
            PickerPageSlot::Written(_) | PickerPageSlot::Ambiguous
        ) {
            return false;
        }
        set.slots[index] = PickerPageSlot::Written(message_id);
        true
    }

    /// Clear an `InFlight` growth reservation after a definite non-delivery so
    /// a later click retries that exact page.
    pub(crate) fn mark_page_missing(&self, owner: &ThreadKey, token: &str, index: usize) -> bool {
        let mut state = self.state.lock().expect("picker choices");
        let Some(set) = state.pages.get_mut(token) else {
            return false;
        };
        if set.owner != *owner || index >= set.slots.len() {
            return false;
        }
        if !matches!(
            set.slots[index],
            PickerPageSlot::InFlight | PickerPageSlot::Missing
        ) {
            return false;
        }
        set.slots[index] = PickerPageSlot::Missing;
        true
    }

    /// Mark an `InFlight` send as accepted-but-lost/ambiguous so it is neither
    /// reposted nor silently treated as written.
    pub(crate) fn mark_page_ambiguous(&self, owner: &ThreadKey, token: &str, index: usize) -> bool {
        let mut state = self.state.lock().expect("picker choices");
        let Some(set) = state.pages.get_mut(token) else {
            return false;
        };
        if set.owner != *owner || index >= set.slots.len() {
            return false;
        }
        if !matches!(set.slots[index], PickerPageSlot::InFlight) {
            return false;
        }
        set.slots[index] = PickerPageSlot::Ambiguous;
        true
    }

    /// Record a failed page send: a definite non-delivery (including the
    /// frequency limit) clears the reservation back to retryable `Missing`,
    /// while an accepted-but-lost/ambiguous outcome settles as `Ambiguous`.
    pub(crate) fn fail_page_send(
        &self,
        owner: &ThreadKey,
        token: &str,
        index: usize,
        error: &crate::error::BridgeError,
    ) {
        if error.is_definite_non_delivery() || error.is_rate_limited() {
            self.mark_page_missing(owner, token, index);
        } else {
            self.mark_page_ambiguous(owner, token, index);
        }
    }

    /// Mark every still-reserved page from `from_index` onward as unsent and
    /// retryable after an earlier initial/drilldown page failed.
    pub(crate) fn abort_unsent_pages(&self, owner: &ThreadKey, token: &str, from_index: usize) {
        let mut state = self.state.lock().expect("picker choices");
        let Some(set) = state.pages.get_mut(token) else {
            return;
        };
        if set.owner != *owner {
            return;
        }
        for slot in set.slots.iter_mut().skip(from_index) {
            if matches!(slot, PickerPageSlot::InFlight) {
                *slot = PickerPageSlot::Missing;
            }
        }
    }

    /// The tracked slots for a model page token, only for its owner.
    pub(crate) fn page_slots(&self, owner: &ThreadKey, token: &str) -> Option<Vec<PickerPageSlot>> {
        let state = self.state.lock().expect("picker choices");
        let set = state.pages.get(token)?;
        if set.owner != *owner {
            return None;
        }
        Some(set.slots.clone())
    }

    /// The per-page-set serialization point for refresh application.
    pub(crate) fn refresh_lock(&self, owner: &ThreadKey, token: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        let state = self.state.lock().expect("picker choices");
        let set = state.pages.get(token)?;
        (set.owner == *owner).then(|| Arc::clone(&set.lock))
    }

    /// Whether `action_seq` is still the newest refresh for this deck token.
    pub(crate) fn is_latest_action(&self, owner: &ThreadKey, token: &str, action_seq: u64) -> bool {
        let state = self.state.lock().expect("picker choices");
        state
            .pages
            .get(token)
            .is_some_and(|set| set.owner == *owner && set.latest_action == action_seq)
    }
}
