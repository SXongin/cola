//! The record of turns **cola started**, on a client that assigns its own ids
//! (ADR-0090's authorship consequence, ADR-0092).
//!
//! ADR-0026 tells cola's own messages apart by the `msg_cola_` id cola chose at
//! send time. Codex assigns every turn and item id itself, so that signal does
//! not exist there: the adapter instead records the turns it started and
//! answers the External Message question from that record
//! ([`crate::backend::Backend::is_cola_authored`]).
//!
//! The record has to survive a restart — otherwise the process that comes back
//! would read its own earlier turn as somebody else's and notify the user about
//! their own message. It is therefore a durable sidecar beside `sessions.json`,
//! client-scoped and versioned exactly like every other state file (ADR-0091):
//!
//! ```json
//! {
//!   "version": 1,
//!   "turns":   { "<client id>": { "<thread id>": ["turn-1"] } },
//!   "pending": { "<client id>": { "<thread id>": [
//!       { "id": "msg_cola_…", "at_ms": 1700000000000 }
//!   ] } }
//! }
//! ```
//!
//! **Provenance ordering.** A turn id only arrives in the `turn/start` response,
//! but the server can emit the turn's user item to the subscription before that
//! response is processed, and the response itself can be lost (the connection
//! closes after the server accepted the request). A prompt therefore records
//! its **chosen submission id** (`clientUserMessageId`, a `msg_cola_…` value)
//! durably *before* the request goes out. Until the turn is bound, the answer
//! for that submission's user item is "cola's":
//!
//! - the item the server persisted carries the chosen id as `userMessage.clientId`,
//!   so an item whose client id is a pending submission is cola's; and
//! - an item with no client id while a submission is in flight is cola's when
//!   it belongs to the thread's live turn.
//!
//! The next history read binds the pending id to the turn it landed in
//! ([`Self::bind_submission`]), which is what makes an accepted-but-unanswered
//! prompt survive a restart. A **definitely refused** request (the server
//! answered with a JSON-RPC error) clears its marker; an ambiguous one (a
//! closed connection, a lost response) keeps it, because the turn may exist.
//!
//! **The record is a precondition, not a best effort.** A prompt whose chosen
//! id cannot be made durable is **refused** ([`Self::begin`] returns an error
//! and the adapter sends nothing): a send the record did not learn about is
//! exactly the turn a restart would report as external. An unresolved
//! submission is never silently evicted to make room: at the per-thread cap the
//! next prompt is refused instead, because dropping an older unresolved id is
//! the same loss. Two windows bound the record:
//!
//! - the **id-less, thread-wide fallback** stops vouching after
//!   [`PENDING_FALLBACK_TTL_MS`], so a request that never reached the server
//!   cannot make a later foreign turn look cola's; and
//! - a recorded id that never resolves is pruned after
//!   [`PENDING_ID_TTL_MS`] (an hour), the safety valve for a marker whose
//!   response and item both never came. Until then the per-thread cap refuses
//!   new prompts rather than forgetting an outstanding id.
//!
//! The **precise** id match itself is never bounded by the fallback window: a
//! chosen id stays reconcilable for as long as it is recorded, so a lost
//! response that surfaces late still binds. Only a recorded id may vouch for a
//! turn — never the shape of the id a peer sent, because a peer chooses its own
//! `clientUserMessageId`.
//!
//! **Degrading safely.** This file is the only evidence of who wrote a turn, so
//! it fails **closed**: a corrupt, unreadable or unwritable record marks the
//! whole record untrusted, and every message is then answered as cola-authored
//! (with an error logged) until a human inspects the file. A prompt on an
//! untrusted record is refused rather than sent unrecorded. Silently answering
//! "external" would notify the user about cola's own turns.
//!
//! What is *not* this file's problem: a message from another client that was
//! folded into a turn cola started belongs to that turn, and is therefore
//! reported as cola-authored too. Codex's `turn/steer` and the fold of a
//! second `turn/start` both put a user message inside the active turn, and the
//! protocol carries no per-message author; the turn is the finest granularity
//! either id space offers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::bridge::sidecar::{self, VersionedRead};
use crate::state::ClientScoped;

/// How many cola-started turns are remembered per thread. The External Message
/// question is asked about the **newest** user message, so a bounded tail is
/// plenty; the cap keeps a long-lived thread's file from growing forever.
const MAX_TURNS_PER_THREAD: usize = 128;

/// How many unresolved submissions one thread may carry. Reaching it **refuses**
/// the next prompt instead of evicting the oldest: an unresolved id is a
/// provenance record that may still be owed, and dropping it would make the
/// turn it names look external after a restart.
const MAX_PENDING_PER_THREAD: usize = 32;

/// How long an unresolved submission vouches for the thread-wide (id-less)
/// fallback. A lost response reconciles as soon as its item appears, normally
/// well inside this window; a request that never reached the server must stop
/// making a later external turn look cola's. The precise id match is not
/// bounded by this.
#[cfg(not(test))]
pub(crate) const PENDING_FALLBACK_TTL_MS: i64 = 5 * 60 * 1000;
#[cfg(test)]
pub(crate) const PENDING_FALLBACK_TTL_MS: i64 = 50;

/// How many resolved **steer** ids one thread keeps for precise recognition.
/// They never count toward the unresolved cap (their prompt can proceed), so
/// this tail bounds them instead; a supplement older than the tail is no longer
/// recognised by id, which is safe — its own card has long been settled.
const MAX_RESOLVED_STEERS_PER_THREAD: usize = 256;

/// The safety valve for a recorded submission that never resolves: after an
/// hour it leaves the file. Nothing about the id's *shape* makes it ours, so
/// the record cannot keep it forever; an hour is far longer than any accepted
/// turn takes to surface, and the per-thread cap refuses new prompts until then.
#[cfg(not(test))]
pub(crate) const PENDING_ID_TTL_MS: i64 = 60 * 60 * 1000;
#[cfg(test)]
pub(crate) const PENDING_ID_TTL_MS: i64 = 2_000;

/// The version-1 (ADR-0091) file.
#[derive(Debug, Serialize, Deserialize)]
struct AuthorshipFile {
    /// A version-0 body is the shape this file had before it was ever written
    /// by a release (there is none) — it still parses, and ADR-0091 §4's
    /// migrate-on-load rule rewrites it once.
    #[serde(default)]
    version: u32,
    #[serde(default)]
    turns: ClientScoped<Vec<String>>,
    #[serde(default)]
    pending: ClientScoped<Vec<PendingSubmission>>,
}

/// What a recorded submission id authorises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SubmissionKind {
    /// A prompt: until it resolves, an id-less item in the thread's **live**
    /// turn is cola's too (the pre-response window). Once bound, the whole turn
    /// is cola's.
    #[default]
    Prompt,
    /// A supplement steered into a turn cola did not start: only the item
    /// carrying this exact id is cola's. The turn and its other items are not,
    /// and an id-less item in it must stay external.
    Steer,
}

/// One recorded submission: the id cola chose, what it authorises, when it was
/// recorded, and whether its item has already been accounted for.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingSubmission {
    id: String,
    /// Epoch milliseconds, cola's own clock — the server never sees this
    /// record. It bounds the thread-wide fallback
    /// ([`PENDING_FALLBACK_TTL_MS`]) and, eventually, the submission itself
    /// ([`PENDING_ID_TTL_MS`]).
    at_ms: i64,
    /// Defaults to [`SubmissionKind::Prompt`] so a record written before this
    /// distinction existed keeps its prompt semantics.
    #[serde(default)]
    kind: SubmissionKind,
    /// A steer whose item has been accounted for. It stays recorded for precise
    /// recognition, but no longer counts as unresolved.
    #[serde(default)]
    resolved: bool,
}

#[derive(Default)]
struct State {
    turns: ClientScoped<Vec<String>>,
    /// Durable, unresolved submissions per client and thread: the id cola chose
    /// for a prompt whose `turn/start` may have been accepted without a usable
    /// answer. A chosen id (not a count): the user item the server persisted
    /// carries exactly this id, so a later read can bind the turn precisely.
    pending: ClientScoped<Vec<PendingSubmission>>,
    /// In-memory markers for a prompt with no chosen id (the bridge always
    /// passes one, so this is a defensive path): a count per thread, since an
    /// anonymous submission has nothing to match a later item against anyway.
    anonymous: HashMap<String, usize>,
    /// The record could not be read (or a write failed): the adapter can no
    /// longer tell who wrote a turn, so it answers every message as cola's.
    untrusted: bool,
}

/// One process's record of the turns it started, with the durable file it
/// mirrors when it has one. Cloned through an `Arc`.
pub(crate) struct Authorship {
    /// `None` for an in-memory record (a test client with no state directory).
    path: Option<PathBuf>,
    /// The Agent Client this process is attached to (ADR-0091).
    client_id: String,
    state: Mutex<State>,
}

impl std::fmt::Debug for Authorship {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().expect("authorship record");
        formatter
            .debug_struct("Authorship")
            .field("path", &self.path)
            .field("client_id", &self.client_id)
            .field("pending", &state.pending)
            .field("anonymous", &state.anonymous)
            .field("untrusted", &state.untrusted)
            .finish_non_exhaustive()
    }
}

impl Authorship {
    /// A process-lifetime record with no file: a client constructed without a
    /// state layout still answers authorship correctly for the turns it starts
    /// itself. A restart loses it, which is exactly why the daemon wires the
    /// durable [`Self::open`] form.
    pub(crate) fn in_memory() -> Arc<Self> {
        Arc::new(Self {
            path: None,
            client_id: crate::config::DEFAULT_CLIENT_ID.to_string(),
            state: Mutex::new(State::default()),
        })
    }

    /// Load the durable record at `path` for `client_id`.
    ///
    /// A missing file is a fresh install: an empty, trusted record. A file that
    /// cannot be read or parsed marks the record **untrusted** (every message
    /// answers as cola's) and leaves its bytes untouched for a human. A
    /// version-0 body parses and is rewritten once in the current form
    /// (ADR-0091 §4); a declared version this build does not write is refused
    /// (ADR-0091 §5), the same rule every startup store follows.
    pub(crate) fn open(path: PathBuf, client_id: &str) -> anyhow::Result<Arc<Self>> {
        let mut state = State::default();
        let mut migrate = false;
        match sidecar::read_versioned(&path, "authored-turn record") {
            VersionedRead::Missing => {}
            VersionedRead::Unsupported(version) => {
                anyhow::bail!(
                    "{} declares unsupported format version {version} (this build writes {}); \
                     refusing to read it as version 0",
                    path.display(),
                    crate::state::STATE_FORMAT_VERSION
                );
            }
            VersionedRead::Unreadable | VersionedRead::Corrupt => {
                untrusted(&path, "the file could not be read as JSON");
                state.untrusted = true;
            }
            VersionedRead::Legacy(raw) => {
                match serde_json::from_str::<AuthorshipFile>(&raw) {
                    Ok(file) => {
                        state.turns = file.turns;
                        state.pending = file.pending;
                        // ADR-0091 §4: a parsed version-0 body is rewritten
                        // once, at load.
                        migrate = true;
                    }
                    Err(error) => {
                        untrusted(&path, &format!("the record did not parse: {error}"));
                        state.untrusted = true;
                    }
                }
            }
            VersionedRead::Current(raw) => match serde_json::from_str::<AuthorshipFile>(&raw) {
                Ok(file) => {
                    state.turns = file.turns;
                    state.pending = file.pending;
                }
                Err(error) => {
                    untrusted(&path, &format!("the record did not parse: {error}"));
                    state.untrusted = true;
                }
            },
            // A file one version behind this build's (ADR-0091): its shape is
            // the current one minus whatever the bump added, which `serde`
            // defaults, so it parses as current and is rewritten once.
            VersionedRead::Previous(raw) => match serde_json::from_str::<AuthorshipFile>(&raw) {
                Ok(file) => {
                    state.turns = file.turns;
                    state.pending = file.pending;
                    migrate = true;
                }
                Err(error) => {
                    untrusted(&path, &format!("the record did not parse: {error}"));
                    state.untrusted = true;
                }
            },
        }
        let record = Arc::new(Self {
            path: Some(path),
            client_id: client_id.to_string(),
            state: Mutex::new(state),
        });
        if migrate {
            let mut state = record.state.lock().expect("authorship record");
            record.persist_or_untrust(&mut state);
        }
        Ok(record)
    }

    /// Mark a cola prompt as in flight for `thread` **before** it is sent, and
    /// fail when that marker cannot be made durable. The adapter must not send
    /// a prompt the record did not learn about: a restart would then report the
    /// accepted turn as external.
    ///
    /// `submission` is the id cola chose (`clientUserMessageId`); `None` is the
    /// defensive anonymous path, which has nothing a later read could match and
    /// so lives only in memory. `kind` decides what the id authorises: a prompt
    /// also vouches for an id-less item in the live turn, a steer for its own
    /// item only.
    pub(crate) fn begin(&self, thread: &str, submission: Option<&str>) -> Result<(), String> {
        self.begin_submission(thread, submission, SubmissionKind::Prompt)
    }

    /// Record a **steer** submission: only the item carrying this exact id is
    /// cola's. The turn was started by somebody else, so neither it nor its
    /// other items are claimed.
    pub(crate) fn begin_steer(&self, thread: &str, submission: Option<&str>) -> Result<(), String> {
        self.begin_submission(thread, submission, SubmissionKind::Steer)
    }

    fn begin_submission(
        &self,
        thread: &str,
        submission: Option<&str>,
        kind: SubmissionKind,
    ) -> Result<(), String> {
        let mut state = self.state.lock().expect("authorship record");
        let Some(submission) = submission else {
            if kind == SubmissionKind::Prompt {
                *state.anonymous.entry(thread.to_string()).or_default() += 1;
            }
            return Ok(());
        };
        let now = now_ms();
        drop_expired(&mut state, &self.client_id, thread, now);
        if self.path.is_some() && state.untrusted {
            return Err(format!(
                "the authored-turn record is unusable; refusing to submit `{submission}` \
                 without a durable provenance record"
            ));
        }
        // The entry this call replaces, if any: a failed write must restore it,
        // not lose a marker an earlier prompt may still owe.
        let previous = state
            .pending
            .get(&self.client_id, thread)
            .and_then(|pending| pending.iter().find(|known| known.id == submission))
            .cloned();
        let at_capacity = {
            let pending = state.pending.entry_mut(&self.client_id, thread);
            if let Some(index) = pending.iter().position(|known| known.id == submission) {
                // A retry re-sends the same chosen id: refresh its window rather
                // than adding a second marker (and keep its resolved state: the
                // id is already recognisable).
                pending[index].at_ms = now;
                false
            } else if pending.iter().filter(|known| !known.resolved).count() >= MAX_PENDING_PER_THREAD {
                true
            } else {
                pending.push(PendingSubmission {
                    id: submission.to_string(),
                    at_ms: now,
                    kind,
                    resolved: false,
                });
                false
            }
        };
        if at_capacity {
            return Err(format!(
                "the authored-turn record already holds {MAX_PENDING_PER_THREAD} unresolved \
                 submissions for this thread; inspect `authored_turns.json` before submitting again"
            ));
        }
        if self.path.is_none() {
            return Ok(());
        }
        if let Err(error) = self.persist(&state) {
            // Roll the marker back: the prompt is refused, and a later read
            // must not treat it as in flight. A retry that refreshed an
            // existing entry restores it — that earlier submission may still
            // be owed, and losing its marker is the provenance loss this
            // record exists to prevent.
            if let Some(pending) = state.pending.get_mut(&self.client_id, thread) {
                pending.retain(|known| known.id != submission);
                if let Some(previous) = previous {
                    pending.push(previous);
                }
            }
            prune_pending(&mut state.pending, &self.client_id, thread);
            return Err(format!(
                "the authored-turn record could not be persisted: {error}"
            ));
        }
        Ok(())
    }

    /// A prompt the server **definitely refused** (it answered an error): drop
    /// that submission's marker. Another prompt's marker on the same thread is
    /// left alone — a retry racing its predecessor must not clear it.
    pub(crate) fn abandon(&self, thread: &str, submission: Option<&str>) {
        let mut state = self.state.lock().expect("authorship record");
        let Some(submission) = submission else {
            if let Some(count) = state.anonymous.get_mut(thread) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.anonymous.remove(thread);
                }
            }
            return;
        };
        let removed = state
            .pending
            .get_mut(&self.client_id, thread)
            .is_some_and(|pending| {
                let before = pending.len();
                pending.retain(|known| known.id != submission);
                pending.len() != before
            });
        prune_pending(&mut state.pending, &self.client_id, thread);
        if removed {
            self.persist_or_untrust(&mut state);
        }
    }

    /// Bind the turn the server returned for `thread`'s pending prompt and
    /// persist it **before the caller sees the prompt succeed**, so no answer
    /// can be classified before the record exists.
    pub(crate) fn bind(&self, thread: &str, turn: &str, submission: Option<&str>) {
        let mut state = self.state.lock().expect("authorship record");
        match submission {
            Some(submission) => {
                if let Some(pending) = state.pending.get_mut(&self.client_id, thread) {
                    pending.retain(|known| known.id != submission);
                }
                prune_pending(&mut state.pending, &self.client_id, thread);
            }
            None => {
                if let Some(count) = state.anonymous.get_mut(thread) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        state.anonymous.remove(thread);
                    }
                }
            }
        }
        record_turn(&mut state, &self.client_id, thread, turn);
        self.persist_or_untrust(&mut state);
    }

    /// Bind a **prompt** submission to the turn its user item landed in. The
    /// history read that sees `userMessage.clientId == submission` is what
    /// resolves a lost `turn/start` response, across a restart included. A
    /// steer's marker is never bound this way: it must not claim the turn, so
    /// [`Self::resolve_steer`] handles it instead.
    pub(crate) fn bind_submission(&self, thread: &str, submission: &str, turn: &str) {
        let mut state = self.state.lock().expect("authorship record");
        if self.pending_kind_locked(&state, thread, submission) != Some(SubmissionKind::Prompt) {
            return;
        }
        let mut changed = state
            .pending
            .get_mut(&self.client_id, thread)
            .is_some_and(|pending| {
                let before = pending.len();
                pending.retain(|known| known.id != submission);
                pending.len() != before
            });
        prune_pending(&mut state.pending, &self.client_id, thread);
        changed |= record_turn(&mut state, &self.client_id, thread, turn);
        if changed {
            self.persist_or_untrust(&mut state);
        }
    }

    /// What a recorded id authorises, if it is still inside its recorded life.
    /// The client dispatches resolution on this: a prompt binds a turn, a steer
    /// only marks its own item.
    pub(crate) fn pending_kind(&self, thread: &str, submission: &str) -> Option<SubmissionKind> {
        let state = self.state.lock().expect("authorship record");
        self.pending_kind_locked(&state, thread, submission)
    }

    fn pending_kind_locked(&self, state: &State, thread: &str, submission: &str) -> Option<SubmissionKind> {
        let now = now_ms();
        state.pending.get(&self.client_id, thread).and_then(|pending| {
            pending
                .iter()
                .find(|known| known.id == submission && still_recorded(known, now))
                .map(|known| known.kind)
        })
    }

    /// Mark a steer's item as accounted for. The id stays recorded for precise
    /// recognition (and across a restart), but it no longer counts as
    /// unresolved. The turn is never recorded: it belongs to whoever started it.
    pub(crate) fn resolve_steer(&self, thread: &str, submission: &str) {
        let mut state = self.state.lock().expect("authorship record");
        let now = now_ms();
        let mut changed = false;
        if let Some(pending) = state.pending.get_mut(&self.client_id, thread)
            && let Some(entry) = pending.iter_mut().find(|known| {
                known.id == submission && known.kind == SubmissionKind::Steer && still_recorded(known, now)
            })
            && !entry.resolved
        {
            entry.resolved = true;
            changed = true;
        }
        if changed {
            bound_resolved_steers(&mut state.pending, &self.client_id, thread);
            self.persist_or_untrust(&mut state);
        }
    }

    /// Drop an expired submission from this thread's record, persisting the
    /// removal when one was due. Called by the history read, so a marker whose
    /// request never reached the server does not stay in the file forever.
    pub(crate) fn expire(&self, thread: &str) {
        let mut state = self.state.lock().expect("authorship record");
        if drop_expired(&mut state, &self.client_id, thread, now_ms()) {
            self.persist_or_untrust(&mut state);
        }
    }

    /// Forget a thread's record (the thread was deleted): nothing can ask about
    /// it again, and a recreated id must not inherit an old turn.
    pub(crate) fn forget(&self, thread: &str) {
        let mut state = self.state.lock().expect("authorship record");
        state.anonymous.remove(thread);
        state.pending.remove(&self.client_id, thread);
        state.turns.remove(&self.client_id, thread);
        self.persist_or_untrust(&mut state);
    }

    /// Whether the record is trusted. When it is not, [`Self::is_authored`]
    /// answers `true` for everything (fail closed).
    pub(crate) fn is_trusted(&self) -> bool {
        !self.state.lock().expect("authorship record").untrusted
    }

    /// Whether a **live** prompt is in flight for `thread`. The turn id is not
    /// known yet, so an item with no client id in the thread's live turn is the
    /// record's stand-in until the response (or a history read) binds it. The
    /// window is bounded by [`PENDING_FALLBACK_TTL_MS`]: a submission whose
    /// request never reached the server must stop vouching for later turns.
    pub(crate) fn is_pending(&self, thread: &str) -> bool {
        let state = self.state.lock().expect("authorship record");
        let now = now_ms();
        state.pending.get(&self.client_id, thread).is_some_and(|pending| {
            pending.iter().any(|known| {
                known.kind == SubmissionKind::Prompt && !known.resolved && is_fallback_live(known, now)
            })
        }) || state.anonymous.get(thread).copied().unwrap_or(0) > 0
    }

    /// Whether `submission` is a **recorded, unaged** unresolved chosen id.
    /// This is the precise provenance answer: the item carries exactly the id
    /// cola sent, so no other client's message can match it, and it is never
    /// inferred from the id's shape. The safety valve
    /// ([`PENDING_ID_TTL_MS`]) also bounds the answer, so an id that outlived
    /// its recorded life cannot vouch even before the next read prunes it.
    pub(crate) fn is_pending_submission(&self, thread: &str, submission: &str) -> bool {
        self.pending_kind(thread, submission).is_some()
    }

    /// Whether a message in `thread`'s turn `turn` is cola's own.
    ///
    /// `None` for `turn` asks the question before the turn id is known (the
    /// user item arrived before the `turn/start` response was processed): the
    /// pending marker answers it, so the provenance window is closed.
    pub(crate) fn is_authored(&self, thread: &str, turn: Option<&str>) -> bool {
        let state = self.state.lock().expect("authorship record");
        if state.untrusted {
            return true;
        }
        match turn {
            Some(turn) => state
                .turns
                .get(&self.client_id, thread)
                .is_some_and(|turns| turns.iter().any(|recorded| recorded == turn)),
            None => {
                let now = now_ms();
                state.pending.get(&self.client_id, thread).is_some_and(|pending| {
                    pending.iter().any(|known| {
                        known.kind == SubmissionKind::Prompt
                            && !known.resolved
                            && is_fallback_live(known, now)
                    })
                }) || state.anonymous.get(thread).copied().unwrap_or(0) > 0
            }
        }
    }

    /// Record a turn id cola itself assigned or learned, without a pending
    /// submission phase. ACP is the second client whose turns carry an id cola
    /// must vouch for (ADR-0147); it knows the id before it submits, so one
    /// durable write is enough. Refuses when the record is untrusted, exactly
    /// like [`Self::begin`], so a prompt is never sent without a provenance
    /// record.
    pub(crate) fn record_authored(&self, thread: &str, turn: &str) -> Result<(), String> {
        let mut state = self.state.lock().expect("authorship record");
        if self.path.is_some() && state.untrusted {
            return Err(format!(
                "the authored-turn record is unusable; refusing to submit `{turn}` \
                 without a durable provenance record"
            ));
        }
        if !record_turn(&mut state, &self.client_id, thread, turn) {
            return Ok(());
        }
        if self.path.is_some()
            && let Err(error) = self.persist(&state)
        {
            state.untrusted = true;
            if let Some(path) = &self.path {
                untrusted(path, &error);
            }
            return Err(format!(
                "the authored-turn record could not be persisted: {error}"
            ));
        }
        Ok(())
    }

    /// Whether `turn` is a recorded cola-authored turn under any thread of this
    /// client. ACP's `Backend::is_cola_authored` receives only the message id,
    /// not the session it belongs to, so this is the client-global lookup over
    /// the same durable record. Fails closed when the record is untrusted.
    pub(crate) fn is_authored_anywhere(&self, turn: &str) -> bool {
        let state = self.state.lock().expect("authorship record");
        if state.untrusted {
            return true;
        }
        state
            .turns
            .iter_client(&self.client_id)
            .any(|(_, turns)| turns.iter().any(|recorded| recorded == turn))
    }

    /// Write the record through the shared atomic writer, reporting a failure
    /// to the caller, which makes the record untrusted for this process: a
    /// restart would lose a turn, and answering "external" for it is the one
    /// outcome the record exists to prevent.
    fn persist(&self, state: &State) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let file = AuthorshipFile {
            version: crate::state::STATE_FORMAT_VERSION,
            turns: state.turns.clone(),
            pending: state.pending.clone(),
        };
        let data = serde_json::to_vec(&file).map_err(|error| error.to_string())?;
        sidecar::write_atomic(path, &data).map_err(|error| error.to_string())
    }

    /// Persist, or mark the record untrusted (fail closed) when the write
    /// cannot land.
    fn persist_or_untrust(&self, state: &mut State) {
        if state.untrusted {
            return;
        }
        if let Err(error) = self.persist(state) {
            state.untrusted = true;
            if let Some(path) = &self.path {
                untrusted(path, &error);
            }
        }
    }
}

/// Cola's clock in epoch milliseconds (this record is never ordered against a
/// server time).
fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// Whether a submission is still inside the thread-wide (id-less) fallback's
/// window.
fn is_fallback_live(submission: &PendingSubmission, now: i64) -> bool {
    now.saturating_sub(submission.at_ms) <= PENDING_FALLBACK_TTL_MS
}

/// Whether a recorded submission is still worth keeping for a precise match:
/// only the never-resolving safety valve removes it.
fn still_recorded(submission: &PendingSubmission, now: i64) -> bool {
    now.saturating_sub(submission.at_ms) <= PENDING_ID_TTL_MS
}

/// Drop submissions past the precise-id safety valve for one thread, reporting
/// whether anything was removed (the caller persists once). The fallback window
/// is applied as a filtered view, not a deletion: a recorded id must remain
/// matchable long after the id-less fallback has stopped vouching.
fn drop_expired(state: &mut State, client: &str, thread: &str, now: i64) -> bool {
    let changed = state.pending.get_mut(client, thread).is_some_and(|pending| {
        let before = pending.len();
        pending.retain(|submission| still_recorded(submission, now));
        pending.len() != before
    });
    prune_pending(&mut state.pending, client, thread);
    changed
}

/// Record a bound turn, keeping the per-thread tail bounded. Returns whether
/// the record changed.
fn record_turn(state: &mut State, client: &str, thread: &str, turn: &str) -> bool {
    let turns = state.turns.entry_mut(client, thread);
    if turns.iter().any(|recorded| recorded == turn) {
        return false;
    }
    turns.push(turn.to_string());
    if turns.len() > MAX_TURNS_PER_THREAD {
        let excess = turns.len() - MAX_TURNS_PER_THREAD;
        turns.drain(..excess);
    }
    true
}

/// Keep the resolved-steer recognition tail bounded. Only resolved steers are
/// dropped, oldest first: an unresolved marker is never evicted.
fn bound_resolved_steers(pending: &mut ClientScoped<Vec<PendingSubmission>>, client: &str, thread: &str) {
    let Some(entries) = pending.get_mut(client, thread) else {
        return;
    };
    let mut resolved: Vec<(usize, i64)> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.kind == SubmissionKind::Steer && entry.resolved)
        .map(|(index, entry)| (index, entry.at_ms))
        .collect();
    if resolved.len() <= MAX_RESOLVED_STEERS_PER_THREAD {
        return;
    }
    resolved.sort_by_key(|(_, at_ms)| *at_ms);
    let excess = resolved.len() - MAX_RESOLVED_STEERS_PER_THREAD;
    let dropped: std::collections::HashSet<usize> = resolved
        .into_iter()
        .take(excess)
        .map(|(index, _)| index)
        .collect();
    let mut index = 0;
    entries.retain(|_| {
        let keep = !dropped.contains(&index);
        index += 1;
        keep
    });
}

/// Drop a thread's pending section once its last submission resolved, so a
/// written file never carries an empty list.
fn prune_pending(pending: &mut ClientScoped<Vec<PendingSubmission>>, client: &str, thread: &str) {
    if pending
        .get(client, thread)
        .is_some_and(|submissions| submissions.is_empty())
    {
        pending.remove(client, thread);
    }
}

/// One loud line for the one failure that must never be silent.
fn untrusted(path: &std::path::Path, reason: &str) {
    tracing::error!(
        "the authored-turn record {} is unusable ({reason}); every message is treated as \
         cola-authored until the file is inspected — External Message detection is disabled, \
         not pointed at cola's own turns",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(path: &std::path::Path, client: &str, thread: &str, turns: &[&str]) -> Arc<Authorship> {
        let record = Authorship::open(path.to_path_buf(), client).expect("the record loads");
        for turn in turns {
            record
                .begin(thread, Some(&format!("msg_cola_{turn}")))
                .expect("the marker persists");
            record.bind(thread, turn, Some(&format!("msg_cola_{turn}")));
        }
        record
    }

    #[test]
    fn a_bound_turn_is_durable_and_versioned() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        let record = written(&path, "codex", "thread-1", &["turn-1", "turn-2"]);

        assert!(record.is_authored("thread-1", Some("turn-1")));
        assert!(record.is_authored("thread-1", Some("turn-2")));
        assert!(!record.is_authored("thread-1", Some("turn-9")));
        assert!(!record.is_authored("thread-2", Some("turn-1")));

        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
        assert_eq!(file["version"], crate::state::STATE_FORMAT_VERSION);
        assert_eq!(
            file["turns"]["codex"]["thread-1"],
            serde_json::json!(["turn-1", "turn-2"])
        );
        assert!(
            file["pending"].get("codex").is_none(),
            "a bound submission leaves no pending marker: {file}"
        );

        // A restarted process reads the same record: the turn is still cola's.
        let restarted = Authorship::open(path.clone(), "codex").expect("reload");
        assert!(restarted.is_authored("thread-1", Some("turn-2")));
        assert!(restarted.is_trusted());
    }

    #[test]
    fn a_record_is_client_scoped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        written(&path, "codex", "thread-1", &["turn-1"]);

        let opencode = Authorship::open(path.clone(), "default").expect("reload");
        assert!(
            !opencode.is_authored("thread-1", Some("turn-1")),
            "another client's turns are not this client's"
        );
        // Its own write preserves the other client's section verbatim.
        opencode
            .begin("thread-1", Some("msg_cola_own"))
            .expect("the marker persists");
        opencode.bind("thread-1", "turn-2", Some("msg_cola_own"));
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
        assert_eq!(file["turns"]["codex"]["thread-1"], serde_json::json!(["turn-1"]));
        assert_eq!(
            file["turns"]["default"]["thread-1"],
            serde_json::json!(["turn-2"])
        );
    }

    /// A pending submission is durable **before** its send: a process that
    /// dies before the response still knows the chosen id, and a later read can
    /// bind it to the turn the server persisted.
    #[test]
    fn a_pending_submission_survives_a_restart_and_binds_by_its_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        let first = Authorship::open(path.clone(), "codex").expect("the record opens");
        first
            .begin("thread-1", Some("msg_cola_lost"))
            .expect("the marker persists");
        assert!(first.is_pending("thread-1"));
        assert!(first.is_pending_submission("thread-1", "msg_cola_lost"));
        drop(first);

        // The restarted process still holds the submission, and the history
        // read that carries its user item binds the turn.
        let second = Authorship::open(path.clone(), "codex").expect("the record reloads");
        assert!(second.is_pending_submission("thread-1", "msg_cola_lost"));
        assert!(!second.is_authored("thread-1", Some("turn-1")));
        second.bind_submission("thread-1", "msg_cola_lost", "turn-1");
        assert!(second.is_authored("thread-1", Some("turn-1")));
        assert!(!second.is_pending("thread-1"));

        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
        assert_eq!(file["turns"]["codex"]["thread-1"], serde_json::json!(["turn-1"]));
        assert!(
            file["pending"].get("codex").is_none(),
            "the resolved submission leaves no section: {file}"
        );
    }

    /// Finding 1: a marker that cannot be made durable refuses the prompt —
    /// nothing may be sent the record did not learn about — and a failed write
    /// does not distrust the record's existing, valid contents.
    #[test]
    fn an_unwritable_marker_is_refused_and_costs_no_trust() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        let record = written(&path, "codex", "thread-1", &["turn-1"]);
        // A directory at the writer's temp path makes the atomic replace fail
        // (deterministically, as root too).
        std::fs::create_dir(path.with_extension("tmp")).expect("block the temp path");

        let error = record
            .begin("thread-1", Some("msg_cola_new"))
            .expect_err("the marker cannot be persisted");
        assert!(
            error.contains("could not be persisted"),
            "the refusal names the record: {error}"
        );
        assert!(
            !record.is_pending_submission("thread-1", "msg_cola_new"),
            "a refused marker is rolled back"
        );
        assert!(
            record.is_trusted(),
            "the valid record is still trustworthy for later reads"
        );
        assert!(
            record.is_authored("thread-1", Some("turn-1")),
            "the existing turns still answer"
        );
    }

    /// A record that could not be read cannot take a new marker either: the
    /// prompt is refused rather than sent unrecorded.
    #[test]
    fn a_corrupt_record_refuses_a_new_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        std::fs::write(&path, "{not json").expect("write");
        let record = Authorship::open(path, "codex").expect("a corrupt file loads");
        assert!(!record.is_trusted());
        let error = record
            .begin("thread-1", Some("msg_cola_1"))
            .expect_err("an unusable record refuses");
        assert!(error.contains("unusable"), "{error}");
        assert!(
            record.is_authored("thread-1", Some("any-turn")),
            "the record still fails closed for reads"
        );
    }

    /// Finding 2: at capacity an unresolved submission is never evicted; the
    /// new prompt is refused instead.
    #[test]
    fn the_pending_cap_refuses_rather_than_evicting() {
        let record = Authorship::in_memory();
        for index in 0..MAX_PENDING_PER_THREAD {
            record
                .begin("thread-1", Some(&format!("msg_cola_{index}")))
                .expect("below the cap");
        }
        let error = record
            .begin("thread-1", Some("msg_cola_over_capacity"))
            .expect_err("at the cap");
        assert!(error.contains("unresolved submissions"), "{error}");
        assert!(
            record.is_pending_submission("thread-1", "msg_cola_0"),
            "the oldest unresolved submission is still owed"
        );
        assert!(!record.is_pending_submission("thread-1", "msg_cola_over_capacity"));
    }

    /// A submission whose request never reached the server stops vouching for
    /// the thread-wide fallback once its window elapses, so a foreign live turn
    /// with no client id is external. The **precise** id stays recorded: an item
    /// that does carry it is still cola's, however late it surfaces.
    #[test]
    fn an_expired_marker_stops_vouching_for_a_live_turn() {
        let record = Authorship::in_memory();
        record
            .begin("thread-1", Some("msg_cola_never"))
            .expect("the marker is recorded");
        std::thread::sleep(std::time::Duration::from_millis(
            (PENDING_FALLBACK_TTL_MS as u64) + 30,
        ));
        assert!(!record.is_pending("thread-1"), "the fallback expired");
        assert!(
            record.is_pending_submission("thread-1", "msg_cola_never"),
            "the recorded id still matches precisely"
        );
        assert!(!record.is_authored("thread-1", None));
    }

    /// Finding 1: the recorded-id match outlives the id-less fallback window, so
    /// a lost response that surfaces late still binds; only the id-less
    /// fallback stops vouching for the thread's live turn.
    #[test]
    fn the_precise_marker_outlives_the_idless_fallback() {
        let record = Authorship::in_memory();
        record
            .begin("thread-1", Some("msg_cola_slow"))
            .expect("the marker is recorded");
        std::thread::sleep(std::time::Duration::from_millis(
            (PENDING_FALLBACK_TTL_MS as u64) + 30,
        ));
        assert!(!record.is_pending("thread-1"), "the thread-wide fallback expired");
        assert!(
            record.is_pending_submission("thread-1", "msg_cola_slow"),
            "the recorded id is still a precise match"
        );
        assert!(
            !record.is_authored("thread-1", None),
            "the id-less fallback no longer vouches"
        );
    }

    /// Only the never-resolving safety valve prunes a recorded id.
    #[test]
    fn the_precise_marker_is_pruned_only_by_the_safety_valve() {
        let mut state = State::default();
        let now = now_ms();
        state
            .pending
            .entry_mut("codex", "thread-1")
            .push(PendingSubmission {
                id: "fresh".into(),
                at_ms: now,
                kind: SubmissionKind::Prompt,
                resolved: false,
            });
        state
            .pending
            .entry_mut("codex", "thread-1")
            .push(PendingSubmission {
                id: "ancient".into(),
                at_ms: now - PENDING_ID_TTL_MS - 1,
                kind: SubmissionKind::Prompt,
                resolved: false,
            });
        assert!(drop_expired(&mut state, "codex", "thread-1", now));
        let pending = state
            .pending
            .get("codex", "thread-1")
            .expect("the fresh submission stays");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "fresh");
    }

    /// Finding 2: a retry whose write fails restores the earlier marker — the
    /// prompt is refused, but the submission that may already be in flight is
    /// still owed.
    #[test]
    fn a_failed_retry_restores_the_earlier_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        let record = Authorship::open(path.clone(), "codex").expect("the record opens");
        record
            .begin("thread-1", Some("msg_cola_retry"))
            .expect("the first marker persists");
        let blocked = path.with_extension("tmp");
        std::fs::create_dir(&blocked).expect("block the temp path");

        let error = record
            .begin("thread-1", Some("msg_cola_retry"))
            .expect_err("the retry's marker cannot be persisted");
        assert!(error.contains("could not be persisted"), "{error}");
        assert!(
            record.is_pending_submission("thread-1", "msg_cola_retry"),
            "the earlier submission's marker must survive the failed retry"
        );
        assert!(record.is_trusted());

        std::fs::remove_dir(&blocked).expect("unblock");
        record.bind("thread-1", "turn-1", Some("msg_cola_retry"));
        assert!(record.is_authored("thread-1", Some("turn-1")));
    }

    /// A steer id is a precise match only: it never drives the thread-wide
    /// fallback, so an id-less item in a turn cola did not start stays external.
    #[test]
    fn a_steer_marker_vouches_for_its_own_id_only() {
        let record = Authorship::in_memory();
        record
            .begin_steer("thread-1", Some("msg_cola_steer"))
            .expect("the steer marker is recorded");
        assert!(record.is_pending_submission("thread-1", "msg_cola_steer"));
        assert_eq!(
            record.pending_kind("thread-1", "msg_cola_steer"),
            Some(SubmissionKind::Steer)
        );
        assert!(
            !record.is_pending("thread-1"),
            "a steer must not turn on the thread-wide fallback"
        );
        assert!(!record.is_authored("thread-1", None));

        record.resolve_steer("thread-1", "msg_cola_steer");
        assert!(
            record.is_pending_submission("thread-1", "msg_cola_steer"),
            "a resolved steer stays recognisable by id"
        );
        assert!(
            !record.is_authored("thread-1", Some("turn-tui")),
            "resolving a steer never claims the turn"
        );
    }

    /// Resolved steers never count toward the unresolved cap, and their own
    /// recognition tail is bounded (oldest dropped first).
    #[test]
    fn resolved_steers_have_their_own_bounded_tail() {
        let record = Authorship::in_memory();
        for index in 0..(MAX_RESOLVED_STEERS_PER_THREAD + 5) {
            let id = format!("msg_cola_steer_{index}");
            record.begin_steer("thread-1", Some(&id)).expect("marker");
            record.resolve_steer("thread-1", &id);
        }
        assert!(
            record.is_pending_submission(
                "thread-1",
                &format!("msg_cola_steer_{}", MAX_RESOLVED_STEERS_PER_THREAD + 4)
            ),
            "the newest resolved steer is recognised"
        );
        assert!(
            !record.is_pending_submission("thread-1", "msg_cola_steer_0"),
            "the oldest resolved steer leaves the tail"
        );
        assert!(
            record.begin("thread-1", Some("msg_cola_prompt")).is_ok(),
            "resolved steers do not consume the unresolved cap"
        );
    }

    #[test]
    fn a_definite_refusal_clears_only_its_own_marker() {
        let record = Authorship::in_memory();
        record
            .begin("thread-1", Some("msg_cola_refused"))
            .expect("marker");
        record.begin("thread-1", Some("msg_cola_retry")).expect("marker");
        record.abandon("thread-1", Some("msg_cola_refused"));
        assert!(!record.is_pending_submission("thread-1", "msg_cola_refused"));
        assert!(
            record.is_pending_submission("thread-1", "msg_cola_retry"),
            "a retry's marker is not cleared by its predecessor's failure"
        );
    }

    #[test]
    fn a_pending_prompt_answers_before_its_turn_id_is_known() {
        let record = Authorship::in_memory();
        assert!(!record.is_authored("thread-1", None), "nothing in flight");
        record.begin("thread-1", Some("msg_cola_1")).expect("marker");
        assert!(
            record.is_authored("thread-1", None),
            "the provenance window before the response is cola's"
        );
        assert!(
            !record.is_authored("thread-2", None),
            "another thread's prompt does not vouch for this one"
        );
        record.bind("thread-1", "turn-1", Some("msg_cola_1"));
        assert!(
            !record.is_authored("thread-1", None),
            "the bound turn id is the record now"
        );
        assert!(record.is_authored("thread-1", Some("turn-1")));
    }

    #[test]
    fn an_abandoned_prompt_leaves_no_marker() {
        let record = Authorship::in_memory();
        record.begin("thread-1", Some("msg_cola_1")).expect("marker");
        record.abandon("thread-1", Some("msg_cola_1"));
        assert!(!record.is_authored("thread-1", None));
    }

    /// Two prompts on one thread (a retry racing its predecessor) each hold a
    /// marker; one completion must not clear the other's.
    #[test]
    fn a_pending_marker_is_counted_per_prompt() {
        let record = Authorship::in_memory();
        record.begin("thread-1", None).expect("marker");
        record.begin("thread-1", None).expect("marker");
        record.bind("thread-1", "turn-1", None);
        assert!(record.is_authored("thread-1", Some("turn-1")));
        assert!(
            record.is_authored("thread-1", None),
            "the second prompt is still in flight"
        );
        record.bind("thread-1", "turn-2", None);
        assert!(!record.is_authored("thread-1", None));
    }

    #[test]
    fn a_corrupt_record_fails_closed_and_keeps_its_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        std::fs::write(&path, "{not json").expect("write");

        let record = Authorship::open(path.clone(), "codex").expect("a corrupt file still loads");
        assert!(!record.is_trusted());
        assert!(
            record.is_authored("thread-1", Some("turn-1")),
            "cola's own turn must never be reported external"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("the bytes"),
            "{not json",
            "an unusable record is left for a human, never rewritten"
        );
    }

    #[test]
    fn a_future_version_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        std::fs::write(&path, r#"{"version":999,"turns":{}}"#).expect("write");
        let error = Authorship::open(path, "codex").expect_err("a future version is refused");
        assert!(error.to_string().contains("999"), "{error}");
    }

    /// ADR-0091 §4: a parsed version-0 body is migrated once, at load.
    #[test]
    fn a_version_zero_record_is_rewritten_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        std::fs::write(
            &path,
            format!(
                r#"{{"turns":{{"codex":{{"thread-1":["turn-1"]}}}},"pending":{{"codex":{{"thread-1":[{{"id":"msg_cola_1","at_ms":{}}}]}}}}}}"#,
                now_ms()
            ),
        )
        .expect("write");

        let record = Authorship::open(path.clone(), "codex").expect("the record loads");
        assert!(record.is_authored("thread-1", Some("turn-1")));
        assert!(record.is_pending_submission("thread-1", "msg_cola_1"));

        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
        assert_eq!(
            file["version"],
            crate::state::STATE_FORMAT_VERSION,
            "the load rewrites the version-0 body: {file}"
        );
        assert_eq!(file["turns"]["codex"]["thread-1"], serde_json::json!(["turn-1"]));
        assert_eq!(
            file["pending"]["codex"]["thread-1"][0]["id"],
            serde_json::json!("msg_cola_1")
        );
    }

    #[test]
    fn a_thread_can_be_forgotten_and_the_file_follows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("authored_turns.json");
        let record = written(&path, "codex", "thread-1", &["turn-1"]);
        record
            .begin("thread-1", Some("msg_cola_pending"))
            .expect("marker");
        record.forget("thread-1");
        assert!(!record.is_authored("thread-1", Some("turn-1")));
        assert!(!record.is_pending("thread-1"));
        let file: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the file")).expect("json");
        assert!(
            file["turns"].get("codex").is_none(),
            "no empty section is written: {file}"
        );
        assert!(file["pending"].get("codex").is_none(), "{file}");
    }

    #[test]
    fn the_per_thread_tail_is_bounded() {
        let record = Authorship::in_memory();
        for index in 0..(MAX_TURNS_PER_THREAD + 10) {
            record
                .begin("thread-1", Some(&format!("msg_cola_{index}")))
                .expect("marker");
            record.bind(
                "thread-1",
                &format!("turn-{index}"),
                Some(&format!("msg_cola_{index}")),
            );
        }
        assert!(
            record.is_authored("thread-1", Some(&format!("turn-{}", MAX_TURNS_PER_THREAD + 9))),
            "the newest turn is recorded"
        );
        assert!(
            !record.is_authored("thread-1", Some("turn-0")),
            "the cap drops the oldest bound turn, not the newest"
        );
    }
}
