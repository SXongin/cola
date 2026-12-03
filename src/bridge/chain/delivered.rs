//! The Chain Record's **delivered-compaction revisions** (ADR-0122, issue
//! #1049): which Compaction revisions a confirmed card write has shown.
//!
//! ADR-0082 §3 bounds the compaction walk by the Session's positional
//! `delivered` frontier. That bound cannot tell a terminal revision updating
//! the `running` row an earlier card showed from the same row replaying: the
//! confirmed running write advances the bound past the position either way. The
//! section this module owns is keyed by the part's position and carries the
//! revision a card actually showed, so a split or a restart can render a
//! terminal revision the position alone would suppress — without reposting one
//! an earlier card already delivered.
//!
//! The section lives beside the Chain Record's other session-scoped sections
//! but keeps its own code here: the record file is close to the structure
//! ratchet's size budget, and the rule (one revision per position, bounded,
//! newest confirmed wins) is cohesive enough to own a module.

use serde::{Deserialize, Serialize};

use crate::backend::runs::TaskRunRecord;
use crate::backend::{CompactionStatus, MessageId};
use crate::state::ClientScoped;

use super::records::{ChainRecord, ChainRecords, State, WakeMark};

/// The version-1 Chain Record (ADR-0091, before issue #1049): the same sections
/// as the current file without `delivered_compactions`. Migration input only.
#[derive(Debug, Deserialize)]
struct ChainRecordFileV1 {
    #[serde(default)]
    records: ClientScoped<ChainRecord>,
    #[serde(default)]
    announcements: ClientScoped<WakeMark>,
    #[serde(default)]
    endings: ClientScoped<Vec<TaskRunRecord>>,
    #[serde(default)]
    delivered: ClientScoped<MessageId>,
}

/// One Compaction revision a confirmed card write delivered (issue #1049). The
/// position is the part's identity (message + ordinal); the revision is
/// [`crate::feishu::card::compaction::revision_digest`] plus the status the
/// digest also covers, so a recorded `running` revision is recognisable as one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DeliveredCompaction {
    /// The message that carried the compaction part.
    pub(crate) message_id: MessageId,
    /// The part's index in its message's typed `parts` vec.
    pub(crate) part_index: usize,
    /// The delivered revision's status.
    pub(crate) status: CompactionStatus,
    /// The delivered revision's [`crate::feishu::card::compaction::revision_digest`].
    pub(crate) digest: u64,
}

impl DeliveredCompaction {
    /// Whether this record names `source`'s position.
    pub(crate) fn names(&self, message_id: &MessageId, part_index: usize) -> bool {
        &self.message_id == message_id && self.part_index == part_index
    }
}

/// The most Compaction positions one Session retains (issue #1049): a bounded
/// set, oldest-confirmed first out. A Session with more live compactions than
/// this is already a very long conversation; the evicted position's revisions
/// fall back to the positional `delivered` bound, which suppresses (bounded loss
/// rather than an unbounded sidecar), the same trade ADR-0080's run records make.
pub(super) const MAX_DELIVERED_COMPACTIONS: usize = 32;

impl ChainRecords {
    /// The Compaction revisions a **confirmed** card write delivered for
    /// `session_id` (issue #1049), oldest-confirmed first. Empty for a Session
    /// this build has never confirmed a compaction for — a version-1 sidecar
    /// reads empty and the walk falls back to the positional `delivered` bound.
    pub(crate) fn delivered_compactions(&self, session_id: &str) -> Vec<DeliveredCompaction> {
        let state = self.lock();
        let client = state.client_id.clone();
        let session_id = super::records::resolved_session(&state, session_id);
        state
            .delivered_compactions
            .get(&client, &session_id)
            .cloned()
            .unwrap_or_default()
    }
}

/// Record the Compaction revisions a delivered body showed (issue #1049), for a
/// caller already holding the state lock. One entry per part position: the
/// newest revision **in lifecycle order** replaces the older one at that
/// position (a running row's terminal revision is the same position, so the set
/// stays bounded by positions, not deliveries), and a late confirmation of an
/// older body's `running` revision never regresses a terminal one. Past
/// [`MAX_DELIVERED_COMPACTIONS`] the oldest-confirmed position falls back to
/// the positional bound. Returns whether the section changed.
pub(super) fn push_delivered_compactions(
    state: &mut State,
    session_id: &str,
    delivered: &[DeliveredCompaction],
    superseded: bool,
) -> bool {
    if delivered.is_empty() {
        return false;
    }
    let session_id = super::records::resolved_session(state, session_id);
    let entries = state
        .delivered_compactions
        .entry_mut(&state.client_id, &session_id);
    let mut changed = false;
    for new in delivered {
        match entries
            .iter()
            .position(|old| old.names(&new.message_id, new.part_index))
        {
            Some(index) if entries[index] != *new => {
                // A compaction's revision only moves `running` → terminal (a
                // stale read is the reverse, never a real update). A LATE
                // confirmation of an older body — a parked split prefix whose
                // payload drains after its successor recorded the terminal
                // revision — therefore must not regress the record, or the
                // terminal revision would be owed and rendered again on a later
                // card (adversarial review of issue #1049).
                if entries[index].status != CompactionStatus::Running
                    && new.status == CompactionStatus::Running
                {
                    continue;
                }
                // The same late body can carry a DIFFERENT terminal revision
                // while a newer body already recorded the current one.
                // Overwriting it would re-owe the recorded revision and render
                // it again; a superseded body is older, so its terminal never
                // wins over a terminal already there.
                if superseded && entries[index].status != CompactionStatus::Running {
                    continue;
                }
                // Re-confirming a position moves it to the fresh end: the bound
                // evicts by confirmation order, not by first sight.
                entries.remove(index);
                entries.push(new.clone());
                changed = true;
            }
            Some(_) => {}
            None => {
                entries.push(new.clone());
                changed = true;
            }
        }
    }
    if entries.len() > MAX_DELIVERED_COMPACTIONS {
        let excess = entries.len() - MAX_DELIVERED_COMPACTIONS;
        entries.drain(..excess);
        changed = true;
    }
    changed
}

/// Read a version-1 Chain Record (ADR-0091, before issue #1049) into the current
/// [`State`]: the same sections without `delivered_compactions`, which defaults
/// empty so the walk falls back to the positional bound. `None` when the body
/// does not parse; the caller fails open rather than rewriting it.
pub(super) fn migrate_v1(raw: &str, client_id: &str) -> Option<State> {
    let file: ChainRecordFileV1 = serde_json::from_str(raw).ok()?;
    Some(State {
        client_id: client_id.to_string(),
        records: file.records,
        announcements: file.announcements,
        delivered: file.delivered,
        delivered_compactions: ClientScoped::default(),
        endings: file.endings,
        owed: std::collections::HashMap::new(),
        renamed: ClientScoped::default(),
    })
}
