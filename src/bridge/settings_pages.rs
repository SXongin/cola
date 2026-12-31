//! Process-local tracking of the Feishu message ids belonging to one
//! `/settings` card page set. Card payloads carry only a short page token and
//! page index, so card bytes stay bounded and tracked page ids never inflate
//! every button's callback payload. Tokens are random nonces and each page set
//! is bound to the owning Chat/Topic and Session.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};

const MAX_TRACKED_PAGE_SETS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettingsPageOwner {
    pub(crate) chat_id: String,
    pub(crate) thread_id: String,
    pub(crate) session_id: String,
}

impl SettingsPageOwner {
    pub(crate) fn new(thread_key: &crate::config::ThreadKey, session_id: &str) -> Self {
        Self {
            chat_id: thread_key.chat_id.clone(),
            thread_id: thread_key.thread_id.clone(),
            session_id: session_id.to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageTokenError {
    Unknown,
    WrongOwner,
    StaleChoice,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PageSlot {
    Missing,
    InFlight,
    Ambiguous,
    Written(String),
}

struct TrackedPages {
    owner: Option<SettingsPageOwner>,
    slots: Vec<PageSlot>,
    /// Short callback choice key → exact `(option_id, value)` selection. The
    /// map is replaced on every card rebuild so an old button's key becomes
    /// stale instead of resolving to a different choice.
    choices: HashMap<String, (String, crate::backend::types::SessionConfigOptionValue)>,
    /// Latest rebuilt cards for a click that completed while initial page
    /// sends were still in flight.
    latest_render: Option<(u64, Vec<serde_json::Value>)>,
}

#[derive(Default)]
struct State {
    next_action: u64,
    pages: HashMap<String, TrackedPages>,
    latest_action: HashMap<String, u64>,
    /// Monotonic latest settings selection per Session across every page token
    /// (two `/settings` cards for one Session share this ordering).
    latest_session_action: HashMap<String, u64>,
    locks: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    order: VecDeque<String>,
}

fn prune(state: &mut State) {
    while state.order.len() > MAX_TRACKED_PAGE_SETS {
        if let Some(evicted) = state.order.pop_front() {
            let session_id = state
                .pages
                .get(&evicted)
                .and_then(|tracked| tracked.owner.as_ref())
                .map(|owner| owner.session_id.clone());
            state.pages.remove(&evicted);
            state.latest_action.remove(&evicted);
            state.locks.remove(&evicted);
            if let Some(session_id) = session_id
                && !state.pages.values().any(|tracked| {
                    tracked
                        .owner
                        .as_ref()
                        .is_some_and(|owner| owner.session_id == session_id)
                })
            {
                state.latest_session_action.remove(&session_id);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct SettingsPageStore {
    state: Mutex<State>,
    /// Per-session write serialization for `/settings` config-option changes.
    /// Weak references keep only live gates; a writer holds an `Arc` while it
    /// waits and writes, so concurrent clicks for one Session cannot land out
    /// of click order or overwrite a newer value with an older one.
    write_locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl SettingsPageStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Allocate a process-unique random token for one `/settings` page set.
    pub(crate) fn allocate_token(&self) -> String {
        let mut state = self.state.lock().expect("settings pages");
        loop {
            let candidate = uuid::Uuid::new_v4().simple().to_string();
            let token = candidate[..16].to_string();
            if !state.pages.contains_key(&token) {
                state.order.push_back(token.clone());
                state.pages.insert(
                    token.clone(),
                    TrackedPages {
                        owner: None,
                        slots: Vec::new(),
                        choices: HashMap::new(),
                        latest_render: None,
                    },
                );
                prune(&mut state);
                return token;
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn set_pages(&self, token: &str, owner: SettingsPageOwner, ids: Vec<String>) {
        let mut state = self.state.lock().expect("settings pages");
        if !state.pages.contains_key(token) {
            state.order.push_back(token.to_string());
            state.pages.insert(
                token.to_string(),
                TrackedPages {
                    owner: None,
                    slots: Vec::new(),
                    choices: HashMap::new(),
                    latest_render: None,
                },
            );
        }
        if let Some(tracked) = state.pages.get_mut(token) {
            tracked.owner = Some(owner);
            tracked.slots = ids.into_iter().map(PageSlot::Written).collect();
            tracked.latest_render = None;
        }
        state.latest_action.entry(token.to_string()).or_insert(0);
        state
            .locks
            .entry(token.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
        prune(&mut state);
    }

    /// Bind the owning Chat/Topic/Session and reserve every page slot as
    /// `InFlight` before the initial send loop, so a click on an already-sent
    /// page resolves while later pages are still being sent.
    pub(crate) fn begin_send_pages(&self, token: &str, owner: SettingsPageOwner, page_count: usize) -> bool {
        let mut state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get_mut(token) else {
            return false;
        };
        tracked.owner = Some(owner);
        tracked.slots = vec![PageSlot::InFlight; page_count];
        tracked.latest_render = None;
        state.latest_action.entry(token.to_string()).or_insert(0);
        state
            .locks
            .entry(token.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
        true
    }

    /// Classify one failed initial page send like growth sends: a definite
    /// non-delivery or rate-limit refusal clears the failed slot back to
    /// retryable `Missing`, while an accepted-but-lost/ambiguous outcome
    /// settles as `Ambiguous` so it is never reposted. Every later unsent slot
    /// becomes `Missing` (never `InFlight`); already-sent pages stay `Written`.
    pub(crate) fn record_initial_send_failure(
        &self,
        token: &str,
        index: usize,
        error: &crate::error::BridgeError,
    ) {
        let failed = if error.is_definite_non_delivery() || error.is_rate_limited() {
            PageSlot::Missing
        } else {
            PageSlot::Ambiguous
        };
        let mut state = self.state.lock().expect("settings pages");
        if let Some(tracked) = state.pages.get_mut(token) {
            if let Some(slot) = tracked.slots.get_mut(index)
                && matches!(slot, PageSlot::InFlight)
            {
                *slot = failed;
            }
            for slot in tracked.slots.iter_mut().skip(index + 1) {
                if matches!(slot, PageSlot::InFlight) {
                    *slot = PageSlot::Missing;
                }
            }
        }
    }

    /// Store the latest rebuilt cards for a still-latest action; the initial
    /// send reconciliation patches pages that were in flight when the click
    /// completed.
    pub(crate) fn set_render_if_latest(
        &self,
        token: &str,
        action_seq: u64,
        cards: Vec<serde_json::Value>,
    ) -> bool {
        let mut state = self.state.lock().expect("settings pages");
        let Some(session_id) = state
            .pages
            .get(token)
            .and_then(|tracked| tracked.owner.as_ref())
            .map(|owner| owner.session_id.clone())
        else {
            return false;
        };
        if state.latest_action.get(token) != Some(&action_seq)
            || state.latest_session_action.get(&session_id) != Some(&action_seq)
        {
            return false;
        }
        let Some(tracked) = state.pages.get_mut(token) else {
            return false;
        };
        tracked.latest_render = Some((action_seq, cards));
        true
    }

    /// The latest rebuilt cards and current slots when that render is still
    /// the latest action, for the initial-send reconciliation.
    pub(crate) fn current_render(
        &self,
        token: &str,
        owner: &SettingsPageOwner,
    ) -> Option<(Vec<serde_json::Value>, Vec<PageSlot>)> {
        let state = self.state.lock().expect("settings pages");
        let tracked = state.pages.get(token)?;
        if tracked.owner.as_ref() != Some(owner) {
            return None;
        }
        let (seq, cards) = tracked.latest_render.as_ref()?;
        if state.latest_action.get(token) != Some(seq)
            || state.latest_session_action.get(&owner.session_id) != Some(seq)
        {
            return None;
        }
        Some((cards.clone(), tracked.slots.clone()))
    }

    /// Register the exact `(option_id, value)` targets for every choice key on
    /// the cards just built for `token`, replacing any earlier snapshot.
    pub(crate) fn set_choices(
        &self,
        token: &str,
        choices: Vec<(String, String, crate::backend::types::SessionConfigOptionValue)>,
    ) -> bool {
        let mut state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get_mut(token) else {
            return false;
        };
        tracked.choices = choices
            .into_iter()
            .map(|(key, option_id, value)| (key, (option_id, value)))
            .collect();
        true
    }

    /// Replace the choice snapshot only while `action_seq` is still the latest
    /// click on this token; a superseded rebuild cannot clobber newer choices.
    pub(crate) fn set_choices_if_latest(
        &self,
        token: &str,
        action_seq: u64,
        choices: Vec<(String, String, crate::backend::types::SessionConfigOptionValue)>,
    ) -> bool {
        let mut state = self.state.lock().expect("settings pages");
        let Some(session_id) = state
            .pages
            .get(token)
            .and_then(|tracked| tracked.owner.as_ref())
            .map(|owner| owner.session_id.clone())
        else {
            return false;
        };
        if state.latest_action.get(token) != Some(&action_seq)
            || state.latest_session_action.get(&session_id) != Some(&action_seq)
        {
            return false;
        }
        let Some(tracked) = state.pages.get_mut(token) else {
            return false;
        };
        tracked.choices = choices
            .into_iter()
            .map(|(key, option_id, value)| (key, (option_id, value)))
            .collect();
        true
    }

    /// Remove an allocated token that never produced a sent page set.
    pub(crate) fn discard_token(&self, token: &str) {
        let mut state = self.state.lock().expect("settings pages");
        state.pages.remove(token);
        state.latest_action.remove(token);
        state.locks.remove(token);
        state.order.retain(|entry| entry != token);
    }

    /// Look up a tracked page set only for its owning Chat/Topic and Session.
    pub(crate) fn lookup(
        &self,
        token: &str,
        owner: &SettingsPageOwner,
    ) -> Result<Vec<PageSlot>, PageTokenError> {
        let state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get(token) else {
            return Err(PageTokenError::Unknown);
        };
        let Some(stored_owner) = tracked.owner.as_ref() else {
            return Err(PageTokenError::Unknown);
        };
        if stored_owner != owner {
            return Err(PageTokenError::WrongOwner);
        }
        Ok(tracked.slots.clone())
    }

    /// Resolve a click whose payload carries only the Chat/Topic, token and a
    /// short choice key. The owning Session, exact option id and exact value
    /// all come from server-side state; a wrong Chat/Topic is refused and a
    /// stale/unknown choice key fails closed without starting an action.
    pub(crate) fn begin_action_click(
        &self,
        token: &str,
        thread_key: &crate::config::ThreadKey,
        choice_key: &str,
    ) -> Result<
        (
            u64,
            SettingsPageOwner,
            String,
            crate::backend::types::SessionConfigOptionValue,
        ),
        PageTokenError,
    > {
        let mut state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get(token) else {
            return Err(PageTokenError::Unknown);
        };
        let Some(owner) = tracked.owner.clone() else {
            return Err(PageTokenError::Unknown);
        };
        if owner.chat_id != thread_key.chat_id || owner.thread_id != thread_key.thread_id {
            return Err(PageTokenError::WrongOwner);
        }
        let Some((option_id, value)) = tracked.choices.get(choice_key).cloned() else {
            return Err(PageTokenError::StaleChoice);
        };
        state.next_action += 1;
        let seq = state.next_action;
        state.latest_action.insert(token.to_string(), seq);
        state.latest_session_action.insert(owner.session_id.clone(), seq);
        Ok((seq, owner, option_id, value))
    }

    /// Whether `seq` is still the latest click on its page token **and** the
    /// latest settings selection for the owning Session across all page tokens.
    pub(crate) fn is_latest_action(&self, token: &str, seq: u64) -> bool {
        let state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get(token) else {
            return false;
        };
        let Some(owner) = tracked.owner.as_ref() else {
            return false;
        };
        state.latest_action.get(token) == Some(&seq)
            && state.latest_session_action.get(&owner.session_id) == Some(&seq)
    }

    pub(crate) fn action_lock(&self, token: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        self.state
            .lock()
            .expect("settings pages")
            .locks
            .get(token)
            .cloned()
    }

    /// The per-session serialization point for settings writes. Two clicks on
    /// the same Session order their writes through this lock; the loser then
    /// re-checks its action sequence and skips a superseded write.
    pub(crate) fn session_write_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.write_locks.lock().expect("settings write locks");
        if let Some(lock) = locks.get(session_id).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(session_id.to_string(), Arc::downgrade(&lock));
        lock
    }

    /// Reserve one growth page slot before its create starts, so no second
    /// patch can send the same page while this one is in flight.
    pub(crate) fn reserve_page_slot(&self, token: &str, index: usize) -> bool {
        let mut state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get_mut(token) else {
            return false;
        };
        if tracked.slots.len() <= index {
            tracked.slots.resize(index + 1, PageSlot::Missing);
        }
        if !matches!(tracked.slots[index], PageSlot::Missing) {
            return false;
        }
        tracked.slots[index] = PageSlot::InFlight;
        true
    }

    /// Resolve a reserved growth page at its exact index. Recording is not
    /// conditioned on being the latest action: a page whose create already
    /// produced a message must stay tracked even if a newer click superseded
    /// this patch, or the next patch would create a duplicate.
    pub(crate) fn complete_page_slot(&self, token: &str, index: usize, slot: PageSlot) -> bool {
        let mut state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get_mut(token) else {
            return false;
        };
        if tracked.slots.len() <= index {
            tracked.slots.resize(index + 1, PageSlot::Missing);
        }
        tracked.slots[index] = slot;
        true
    }
}
