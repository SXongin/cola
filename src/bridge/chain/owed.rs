//! The Chain Record's **owed mirror** (ADR-0080, ADR-0122): what a
//! recoverably-failed card write already showed, waiting for the queued Pending
//! Card Update payload to deliver. It lives here rather than on the accumulator
//! because a stage is evicted at its capacity bound, discarded on a permanent
//! refusal and superseded by a newer confirmation — a durable fact may ride a
//! stage, never be owned by it (CODING_STANDARDS). The mirror is keyed by the
//! card, whose id survives every accumulator lifecycle; a newer failure for the
//! same card replaces the older entry, exactly as the delivery layer replaces
//! its payload. In-memory only: a restart that loses it lets the entry re-render
//! once, the same duplicate-over-loss trade the positional bound makes.

use crate::backend::runs::TaskRunRecord;

use super::delivered::{DeliveredCompaction, push_delivered_compactions};
use super::records::{ChainRecords, EndingKey, push_shown, resolved_session};

/// A recoverably-failed body's endings and Compaction revisions, waiting on the
/// delivery of the Pending Card Update payload at [`Self::seq`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OwedRendered {
    /// The Session the fact is owed to (corrected by
    /// [`ChainRecords::rename`] when the Session is recreated).
    pub(crate) session_id: String,
    pub(crate) seq: u64,
    /// The failed body's cursor-stage stamp (issue #1186), so a late delivery
    /// can tell it is older than the record's current body and must not
    /// overwrite a newer terminal revision.
    pub(crate) stage_id: u64,
    pub(crate) shown: Vec<EndingKey>,
    /// The Compaction revisions the same delivered body showed (issue #1049).
    pub(crate) rendered_compactions: Vec<DeliveredCompaction>,
}

impl ChainRecords {
    /// Remember what a recoverably-failed body showed, keyed by its card, until
    /// the Pending Card Update payload at `seq` delivers.
    pub(crate) fn note_owed_rendered(
        &self,
        card_message_id: &str,
        session_id: &str,
        seq: u64,
        stage_id: u64,
        shown: &[EndingKey],
        rendered_compactions: &[DeliveredCompaction],
    ) {
        if shown.is_empty() && rendered_compactions.is_empty() {
            return;
        }
        self.lock().owed.insert(
            card_message_id.to_string(),
            OwedRendered {
                session_id: session_id.to_string(),
                seq,
                stage_id,
                shown: shown.to_vec(),
                rendered_compactions: rendered_compactions.to_vec(),
            },
        );
    }

    /// Every card's owed mirror, with the Session it belongs to and the sequence
    /// whose delivery records it.
    pub(crate) fn owed_rendered(&self) -> Vec<(String, OwedRendered)> {
        self.lock()
            .owed
            .iter()
            .map(|(card, owed)| (card.clone(), owed.clone()))
            .collect()
    }

    /// `session_id`'s run records together with its owed mirrors, read under ONE
    /// lock: a commit's snapshot must not mix a record and an owed entry from two
    /// instants, or a concurrent accepted write could slip between the two reads
    /// and be missed by both.
    pub(crate) fn endings_and_owed(
        &self,
        session_id: &str,
    ) -> (Vec<TaskRunRecord>, Vec<(String, OwedRendered)>) {
        let state = self.lock();
        let client = state.client_id.clone();
        let session = resolved_session(&state, session_id);
        let records = state.endings.get(&client, &session).cloned().unwrap_or_default();
        let owed = state
            .owed
            .iter()
            .filter(|(_, owed)| owed.session_id == session)
            .map(|(card, owed)| (card.clone(), owed.clone()))
            .collect();
        (records, owed)
    }

    /// Drop a card's owed mirror once its payload's fate is settled — delivered
    /// (already recorded) or never delivering. A stale sequence names an entry a
    /// newer failure replaced, so it is a no-op.
    pub(crate) fn clear_owed_rendered(&self, card_message_id: &str, seq: u64) {
        let mut state = self.lock();
        if state
            .owed
            .get(card_message_id)
            .is_some_and(|owed| owed.seq == seq)
        {
            state.owed.remove(card_message_id);
        }
    }

    /// The payload at `seq` for `card_message_id` delivered: record its Compaction
    /// revisions and flip its endings' shown bits, then drop the mirror, in ONE
    /// chains critical section and write — so a [`Self::rename`] racing the
    /// delivery can neither move the entry out from under the write nor leave it
    /// cleared without its facts. Returns the Session and the ending pairs for
    /// the caller's live-gate insert; `None` when no entry matches `seq` (a newer
    /// failure replaced it, or it was already settled).
    pub(crate) fn confirm_owed_rendered(
        &self,
        card_message_id: &str,
        seq: u64,
    ) -> Option<(String, Vec<EndingKey>)> {
        let mut state = self.lock();
        if state.owed.get(card_message_id).is_none_or(|owed| owed.seq != seq) {
            return None;
        }
        let owed = state.owed.remove(card_message_id).expect("checked above");
        // A late delivery of an older body must not overwrite a newer terminal
        // revision: the record's cursor stage is the newest body it has
        // accepted, and an owed body whose stage is older is superseded.
        let client = state.client_id.clone();
        let session = resolved_session(&state, &owed.session_id);
        let superseded = state
            .records
            .get(&client, &session)
            .and_then(|record| record.cursor_stage)
            .is_some_and(|written| owed.stage_id < written);
        let shown_changed = push_shown(&mut state, &owed.session_id, &owed.shown);
        let compactions_changed = push_delivered_compactions(
            &mut state,
            &owed.session_id,
            &owed.rendered_compactions,
            superseded,
        );
        if shown_changed || compactions_changed {
            self.write(&state);
        }
        Some((owed.session_id, owed.shown))
    }
}
