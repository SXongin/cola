//! Batch registration and persistence for `session/list` rows.

use super::*;

fn active_listed_neutral(
    state: &StoreState,
    staged_new: &HashMap<String, AcpSession>,
    wire_id: &str,
) -> Option<String> {
    state
        .sessions
        .values()
        .find(|session| session.wire_id == wire_id && session.child.is_none() && session.lost.is_none())
        .map(|session| session.id.clone())
        .or_else(|| {
            staged_new
                .values()
                .find(|session| {
                    session.wire_id == wire_id && session.child.is_none() && session.lost.is_none()
                })
                .map(|session| session.id.clone())
        })
}

#[derive(Default)]
struct StagedListedSession {
    cwd: String,
    title: Option<String>,
    updated_ms: i64,
    title_updated_ms: Option<i64>,
}

/// Apply one listed row's display metadata to a session's current values.
fn next_listed_metadata(
    cwd: String,
    title: Option<String>,
    updated_ms: Option<i64>,
    current_cwd: &str,
    current_title: Option<&str>,
    current_updated: i64,
    current_title_updated_ms: Option<i64>,
) -> (String, Option<String>, i64, Option<i64>) {
    let listed_is_current = updated_ms.is_none_or(|ms| ms >= current_updated);
    let next_cwd = if cwd.is_empty() || !listed_is_current {
        current_cwd.to_string()
    } else {
        cwd
    };
    let (next_title, next_title_updated_ms) = match updated_ms {
        Some(ms) if ms >= current_updated => match title {
            Some(title) => (Some(title), Some(ms)),
            None => (current_title.map(str::to_string), current_title_updated_ms),
        },
        Some(_) => (current_title.map(str::to_string), current_title_updated_ms),
        None if current_title.is_some() => (current_title.map(str::to_string), current_title_updated_ms),
        None => (title, current_title_updated_ms),
    };
    let next_updated = updated_ms
        .map(|ms| current_updated.max(ms))
        .unwrap_or(current_updated);
    (next_cwd, next_title, next_updated, next_title_updated_ms)
}

struct ListedBatch<'a> {
    store: &'a AcpSessionStore,
    state: &'a mut StoreState,
    persisted: ClientScoped<PersistedAcpSession>,
    staged_new: HashMap<String, AcpSession>,
    staged_updates: HashMap<String, StagedListedSession>,
    routes: Vec<((u64, String), String)>,
    results: Vec<Option<String>>,
    generation: u64,
}

impl ListedBatch<'_> {
    fn known_child(&self, wire_id: &str) -> bool {
        self.state.known_child_wires.contains(wire_id)
            || self
                .state
                .sessions
                .values()
                .any(|session| session.wire_id == wire_id && session.child.is_some())
            || self
                .persisted
                .iter_client(&self.store.client_id)
                .any(|(_, record)| record.wire_id == wire_id && record.parent_id.is_some())
    }

    fn push_success(&mut self, wire_id: String, neutral: String) {
        self.routes.push(((self.generation, wire_id), neutral.clone()));
        self.results.push(Some(neutral));
    }

    fn push(&mut self, row: ListedAcpSession) {
        let ListedAcpSession {
            wire_id,
            cwd,
            title,
            updated_ms,
        } = row;
        if self.known_child(&wire_id) {
            self.results.push(None);
            return;
        }
        if let Some(neutral) = active_listed_neutral(self.state, &self.staged_new, &wire_id) {
            self.stage_existing(neutral, wire_id, cwd, title, updated_ms);
            return;
        }
        let neutral = allocate_neutral_in(&wire_id, self.generation, |candidate| {
            self.state.sessions.contains_key(candidate) || self.staged_new.contains_key(candidate)
        });
        let session = AcpSession::new_listed(neutral.clone(), wire_id.clone(), cwd, title, updated_ms);
        self.persisted.insert(
            &self.store.client_id,
            &neutral,
            PersistedAcpSession::from_session(&session),
        );
        self.staged_new.insert(neutral.clone(), session);
        self.push_success(wire_id, neutral);
    }

    fn current_listed(&self, neutral: &str) -> Option<(String, Option<String>, i64, Option<i64>)> {
        if let Some(session) = self.staged_new.get(neutral) {
            return Some((
                session.cwd.clone(),
                session.title.clone(),
                session.updated_ms,
                session.title_updated_ms,
            ));
        }
        if let Some(update) = self.staged_updates.get(neutral) {
            return Some((
                update.cwd.clone(),
                update.title.clone(),
                update.updated_ms,
                update.title_updated_ms,
            ));
        }
        self.state.sessions.get(neutral).map(|session| {
            (
                session.cwd.clone(),
                session.title.clone(),
                session.updated_ms,
                session.title_updated_ms,
            )
        })
    }

    fn base_record(&self, neutral: &str, wire_id: &str) -> PersistedAcpSession {
        self.persisted
            .get(&self.store.client_id, neutral)
            .cloned()
            .or_else(|| {
                self.staged_new
                    .get(neutral)
                    .or_else(|| self.state.sessions.get(neutral))
                    .map(PersistedAcpSession::from_session)
            })
            .unwrap_or_else(|| PersistedAcpSession {
                wire_id: wire_id.to_string(),
                cwd: String::new(),
                title: None,
                title_updated_ms: None,
                created_ms: 0,
                updated_ms: 0,
                lost: None,
                default_mode: None,
                parent_id: None,
            })
    }

    fn stage_existing(
        &mut self,
        neutral: String,
        wire_id: String,
        cwd: String,
        title: Option<String>,
        updated_ms: Option<i64>,
    ) {
        let Some((current_cwd, current_title, current_updated, current_title_updated_ms)) =
            self.current_listed(&neutral)
        else {
            self.push_success(wire_id, neutral);
            return;
        };
        let (next_cwd, next_title, next_updated, next_title_updated_ms) = next_listed_metadata(
            cwd,
            title,
            updated_ms,
            &current_cwd,
            current_title.as_deref(),
            current_updated,
            current_title_updated_ms,
        );
        let mut record = self.base_record(&neutral, &wire_id);
        record.cwd = next_cwd.clone();
        record.title = next_title.clone();
        record.title_updated_ms = next_title_updated_ms;
        record.updated_ms = next_updated;
        record.lost = None;
        self.persisted.insert(&self.store.client_id, &neutral, record);
        if let Some(session) = self.staged_new.get_mut(&neutral) {
            session.cwd = next_cwd;
            session.title = next_title;
            session.title_updated_ms = next_title_updated_ms;
            session.updated_ms = next_updated;
            session.last_time_ms = session.last_time_ms.max(next_updated);
        } else {
            self.staged_updates.insert(
                neutral.clone(),
                StagedListedSession {
                    cwd: next_cwd,
                    title: next_title,
                    updated_ms: next_updated,
                    title_updated_ms: next_title_updated_ms,
                },
            );
        }
        self.push_success(wire_id, neutral);
    }

    fn finish(mut self) -> BridgeResult<Vec<Option<String>>> {
        if self.persisted != self.state.persisted {
            self.store.persist_records(&self.persisted)?;
        }
        for session in std::mem::take(&mut self.staged_new).into_values() {
            self.state.sessions.insert(session.id.clone(), session);
        }
        for (neutral, update) in std::mem::take(&mut self.staged_updates) {
            if let Some(session) = self.state.sessions.get_mut(&neutral) {
                session.cwd = update.cwd;
                session.title = update.title;
                session.title_updated_ms = update.title_updated_ms;
                session.updated_ms = update.updated_ms;
                session.last_time_ms = session.last_time_ms.max(update.updated_ms);
            }
        }
        for (route, neutral) in std::mem::take(&mut self.routes) {
            self.state.routes.insert(route, neutral);
        }
        self.state.persisted = std::mem::take(&mut self.persisted);
        Ok(std::mem::take(&mut self.results))
    }
}

impl AcpSessionStore {
    /// Register or refresh one page of `session/list` rows under one state
    /// lock. The metadata sidecar is written at most once for the whole batch
    /// (and not at all when no record changed); persistence is staged before
    /// any in-memory state changes so a failed write leaves memory and disk
    /// consistent. Returns the neutral id for each row in input order, with
    /// `None` for a wire id known as a subagent child.
    pub(crate) fn upsert_listed_batch(
        &self,
        listed: Vec<ListedAcpSession>,
        generation: u64,
    ) -> BridgeResult<Vec<Option<String>>> {
        let mut state = self.state.lock().expect("acp sessions");
        let persisted = state.persisted.clone();
        let capacity = listed.len();
        let mut batch = ListedBatch {
            store: self,
            state: &mut state,
            persisted,
            staged_new: HashMap::new(),
            staged_updates: HashMap::new(),
            routes: Vec::with_capacity(capacity),
            results: Vec::with_capacity(capacity),
            generation,
        };
        for row in listed {
            batch.push(row);
        }
        batch.finish()
    }
}
