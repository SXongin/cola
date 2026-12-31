//! Process-local tracking of the Feishu message ids belonging to one
//! `/settings` card page set. Card payloads carry only a short page token and
//! page index, so card bytes stay bounded and tracked page ids never inflate
//! every button's callback payload. Tokens are random nonces and each page set
//! is bound to the owning Chat/Topic and Session.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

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
}

struct TrackedPages {
    owner: SettingsPageOwner,
    ids: Vec<Option<String>>,
}

#[derive(Default)]
struct State {
    next_action: u64,
    pages: HashMap<String, TrackedPages>,
    latest_action: HashMap<String, u64>,
    locks: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
    order: VecDeque<String>,
}

fn prune(state: &mut State) {
    while state.order.len() > MAX_TRACKED_PAGE_SETS {
        if let Some(evicted) = state.order.pop_front() {
            state.pages.remove(&evicted);
            state.latest_action.remove(&evicted);
            state.locks.remove(&evicted);
        }
    }
}

#[derive(Default)]
pub(crate) struct SettingsPageStore {
    state: Mutex<State>,
}

impl SettingsPageStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Allocate a process-unique random token for one `/settings` page set.
    pub(crate) fn allocate_token(&self) -> String {
        let state = self.state.lock().expect("settings pages");
        loop {
            let candidate = uuid::Uuid::new_v4().simple().to_string();
            let token = candidate[..16].to_string();
            if !state.pages.contains_key(&token) {
                return token;
            }
        }
    }

    pub(crate) fn set_pages(&self, token: &str, owner: SettingsPageOwner, ids: Vec<String>) {
        let mut state = self.state.lock().expect("settings pages");
        if !state.pages.contains_key(token) {
            state.order.push_back(token.to_string());
        }
        state.pages.insert(
            token.to_string(),
            TrackedPages {
                owner,
                ids: ids.into_iter().map(Some).collect(),
            },
        );
        state.latest_action.entry(token.to_string()).or_insert(0);
        state
            .locks
            .entry(token.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())));
        prune(&mut state);
    }

    /// Look up a tracked page set only for its owning Chat/Topic and Session.
    pub(crate) fn lookup(
        &self,
        token: &str,
        owner: &SettingsPageOwner,
    ) -> Result<Vec<Option<String>>, PageTokenError> {
        let state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get(token) else {
            return Err(PageTokenError::Unknown);
        };
        if tracked.owner != *owner {
            return Err(PageTokenError::WrongOwner);
        }
        Ok(tracked.ids.clone())
    }

    /// Mark the start of one click action on an existing, owned page set.
    pub(crate) fn begin_action(&self, token: &str, owner: &SettingsPageOwner) -> Result<u64, PageTokenError> {
        let mut state = self.state.lock().expect("settings pages");
        let Some(tracked) = state.pages.get(token) else {
            return Err(PageTokenError::Unknown);
        };
        if tracked.owner != *owner {
            return Err(PageTokenError::WrongOwner);
        }
        state.next_action += 1;
        let seq = state.next_action;
        state.latest_action.insert(token.to_string(), seq);
        Ok(seq)
    }

    pub(crate) fn is_latest_action(&self, token: &str, seq: u64) -> bool {
        self.state
            .lock()
            .expect("settings pages")
            .latest_action
            .get(token)
            .is_some_and(|latest| *latest == seq)
    }

    pub(crate) fn action_lock(&self, token: &str) -> Option<Arc<tokio::sync::Mutex<()>>> {
        self.state
            .lock()
            .expect("settings pages")
            .locks
            .get(token)
            .cloned()
    }

    /// Record a newly sent growth page at its exact page index, only while the
    /// action that sent it is still current. No mapping is created for an
    /// unknown or evicted token.
    pub(crate) fn set_page_slot_if_latest(
        &self,
        token: &str,
        action_seq: u64,
        index: usize,
        message_id: String,
    ) -> bool {
        let mut state = self.state.lock().expect("settings pages");
        if state.latest_action.get(token) != Some(&action_seq) {
            return false;
        }
        let Some(tracked) = state.pages.get_mut(token) else {
            return false;
        };
        if tracked.ids.len() <= index {
            tracked.ids.resize(index + 1, None);
        }
        if tracked.ids[index].is_some() {
            return false;
        }
        tracked.ids[index] = Some(message_id);
        true
    }
}
