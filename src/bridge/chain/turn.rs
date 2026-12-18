//! The Chain Record's session-scoped **Turn Record** (ADR-0127, issue #1282):
//! the Session's current Turn — its anchor and the **Absorbed Supplements** it
//! took — kept past the live card record's release so a Continue click decides
//! from the Turn, never from the card that showed it.
//!
//! The section lives beside the Chain Record's other session-scoped sections
//! but keeps its own code here: the record file is close to the structure
//! ratchet's size budget, and the rule (one entry per Session, a different
//! anchor replaces it, the same anchor keeps the absorbed set) is cohesive
//! enough to own a module.

use serde::{Deserialize, Serialize};

use crate::backend::runs::TaskRunRecord;
use crate::backend::{MessageId, MessageRole, SessionTranscript, TurnAnchor};
use crate::state::ClientScoped;

use super::delivered::DeliveredCompaction;
use super::records::{ChainRecord, ChainRecords, State, WakeMark};

/// The Session's current Turn: the landed user message it answers together
/// with its server time, and the submitted ids of the Supplements the Backend
/// merged into it (ADR-0127).
///
/// One entry per Session. A different anchor replaces the entry — a new Turn
/// began, and no carried Supplement belongs to it — while the same anchor (a
/// size split, a continuation, a Wake that continues the Turn) keeps the
/// absorbed set. Written at Turn start (once a read captures the anchor) and at
/// each successful steer; never at an ending, which is why LostContact, a
/// restart and every other ending path decide from the same record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TurnRecord {
    pub(crate) anchor: TurnAnchor,
    /// The ids cola submitted for the Turn's **Absorbed Supplements**, in
    /// arrival order. `submissions` resolves each to the transcript item the
    /// client landed, so a client that assigns its own ids (Codex) matches too.
    #[serde(default)]
    pub(crate) absorbed: Vec<MessageId>,
}

impl TurnRecord {
    /// Whether a Continue click anchored at `anchor` names this Turn, decided
    /// from the record and one transcript read alone (ADR-0127 §4).
    ///
    /// The click is current iff the record's anchor is the clicked anchor, the
    /// read is not truncated and still carries the anchor, and every user
    /// message after the anchor in read order is an Absorbed Supplement. A
    /// message this record does not cover is a new Turn (another client's, or
    /// one whose steer answer never reached cola), so it refuses. Anything
    /// unproven is stale: a missing anchor, a paged prefix, an unrecorded
    /// Supplement.
    ///
    /// The submitted id resolves through `submissions`; on a generation whose
    /// messages carry cola's id the map is empty and the submitted id is the
    /// message's, the same fallback [`SessionTranscript::anchor_of_user`] uses.
    pub(crate) fn admits_continue(&self, anchor: &TurnAnchor, transcript: &SessionTranscript) -> bool {
        if &self.anchor != anchor || transcript.truncated {
            return false;
        }
        let Some(anchor_index) = transcript
            .messages
            .iter()
            .position(|message| message.role == MessageRole::User && message.id == anchor.message_id)
        else {
            // A read from another store cannot prove the anchor is still the
            // Turn's own user message.
            return false;
        };
        transcript.messages[anchor_index + 1..]
            .iter()
            .filter(|message| message.role == MessageRole::User)
            .all(|message| {
                self.absorbed.iter().any(|submitted| {
                    transcript
                        .submissions
                        .get(submitted.as_str())
                        .unwrap_or(submitted)
                        .as_str()
                        == message.id.as_str()
                })
            })
    }
}

/// The one freshness decision a Continue click and its submit-time re-check
/// share (ADR-0127 §4): the Session's durable **Turn Record** admits the
/// clicked anchor and the read. No record — a card from before ADR-0127, or a
/// Turn whose anchor no read ever captured — is stale.
pub(crate) fn turn_admits_continue(
    chains: &ChainRecords,
    session_id: &str,
    anchor: &TurnAnchor,
    transcript: &SessionTranscript,
) -> bool {
    chains
        .turn_record(session_id)
        .is_some_and(|turn| turn.admits_continue(anchor, transcript))
}

impl ChainRecords {
    /// The Session's current Turn Record, when one was written. A card from
    /// before ADR-0127 — or a Turn whose anchor no read ever captured — has
    /// none, and its Continue refuses.
    pub(crate) fn turn_record(&self, session_id: &str) -> Option<TurnRecord> {
        let state = self.lock();
        let client = state.client_id.clone();
        let session_id = super::records::resolved_session(&state, session_id);
        state.turn.get(&client, &session_id).cloned()
    }

    /// Record the Turn's anchor once a read captures it (ADR-0127 §3). A
    /// different anchor replaces the entry with an empty absorbed set; the same
    /// anchor keeps it, so a split, a continuation or a Wake that continues the
    /// Turn never loses the Supplements it already took. Idempotent, and a
    /// no-op while the anchor stays the same.
    ///
    /// Any Supplement the steer accepted before this first read is drained
    /// from the in-memory pending queue into the entry it creates — the startup
    /// window where the run is live but its user message is not observed yet.
    pub(crate) fn record_turn_anchor(&self, session_id: &str, anchor: &TurnAnchor) {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let session_id = super::records::resolved_session(&state, session_id);
        if state
            .turn
            .get(&client, &session_id)
            .is_some_and(|record| &record.anchor == anchor)
        {
            // The entry already exists (a split, a continuation or a later
            // capture): ids queued since it was written still belong to it.
            let pending = state
                .pending_absorbed
                .remove(&client, &session_id)
                .unwrap_or_default();
            let record = state
                .turn
                .get_mut(&client, &session_id)
                .expect("the record's anchor just matched");
            let mut changed = false;
            for submitted in pending {
                if !record.absorbed.contains(&submitted) {
                    record.absorbed.push(submitted);
                    changed = true;
                }
            }
            if changed {
                self.write(&state);
            }
            return;
        }
        let absorbed = state
            .pending_absorbed
            .remove(&client, &session_id)
            .unwrap_or_default();
        state.turn.insert(
            &client,
            &session_id,
            TurnRecord {
                anchor: anchor.clone(),
                absorbed,
            },
        );
        self.write(&state);
    }

    /// Add one **Absorbed Supplement** by the id cola submitted (ADR-0127 §3),
    /// immediately after the steer answers `Merged` or `Unconfirmed` and before
    /// the chain split. A `Refused` steer never calls this: it proves nothing
    /// was submitted.
    ///
    /// The id joins the record only when `turn_anchor` is the record's own
    /// anchor — the live Turn's captured anchor. A Turn whose first read has not
    /// captured it yet (or a new Turn still carrying the previous record) has no
    /// entry to write, so the id waits in an in-memory queue that
    /// [`Self::record_turn_anchor`] drains. A process that dies before that read
    /// loses the queue — the same documented safe direction as a crash between
    /// the Backend's acceptance and the durable write: the Supplement stays
    /// unrecorded and the click refuses.
    pub(crate) fn record_absorbed_supplement(
        &self,
        session_id: &str,
        submitted: &MessageId,
        turn_anchor: Option<&TurnAnchor>,
    ) {
        let mut state = self.lock();
        let client = state.client_id.clone();
        let session_id = super::records::resolved_session(&state, session_id);
        let matches = turn_anchor.is_some_and(|anchor| {
            state
                .turn
                .get(&client, &session_id)
                .is_some_and(|record| &record.anchor == anchor)
        });
        if !matches {
            let pending = state.pending_absorbed.entry_mut(&client, &session_id);
            if !pending.contains(submitted) {
                pending.push(submitted.clone());
            }
            return;
        }
        let record = state
            .turn
            .get_mut(&client, &session_id)
            .expect("the record's anchor just matched");
        if record.absorbed.contains(submitted) {
            return;
        }
        record.absorbed.push(submitted.clone());
        self.write(&state);
    }
}

/// The pre-ADR-0127 Chain Record (versions 1 and 2, ADR-0091 / ADR-0122): every
/// client-scoped section the current file has except `turn`, with
/// `delivered_compactions` defaulting empty for a version-1 file. Migration
/// input only; both versions rewrite once in the version-3 form.
#[derive(Debug, Deserialize)]
struct ChainRecordFilePreTurn {
    #[serde(default)]
    records: ClientScoped<ChainRecord>,
    #[serde(default)]
    announcements: ClientScoped<WakeMark>,
    #[serde(default)]
    endings: ClientScoped<Vec<TaskRunRecord>>,
    #[serde(default)]
    delivered: ClientScoped<MessageId>,
    #[serde(default)]
    delivered_compactions: ClientScoped<Vec<DeliveredCompaction>>,
}

/// Read a version-1 or version-2 Chain Record into the current [`State`]: every
/// section is kept and the sections those versions lacked default empty, so a
/// card from before ADR-0127 refuses Continue once and every Turn started after
/// it writes one. `None` when the body does not parse; the caller fails open
/// rather than rewriting.
pub(super) fn migrate_earlier(raw: &str, client_id: &str) -> Option<State> {
    let file: ChainRecordFilePreTurn = serde_json::from_str(raw).ok()?;
    Some(State {
        client_id: client_id.to_string(),
        records: file.records,
        announcements: file.announcements,
        delivered: file.delivered,
        delivered_compactions: file.delivered_compactions,
        endings: file.endings,
        owed: std::collections::HashMap::new(),
        renamed: ClientScoped::default(),
        turn: ClientScoped::default(),
        pending_absorbed: ClientScoped::default(),
    })
}
