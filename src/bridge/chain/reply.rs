//! The Chain Record's durable **reply target** rule (issue #580/#582): how a
//! re-point updates the Feishu message a Session's cards reply under. It lived
//! in `records.rs`; it moves here so the record file stays under the structure
//! ratchet's size budget while the rule keeps one home.

use super::records::ChainRecord;

/// How a re-point updates the chain's durable reply target (#580/#582): the
/// carry-only rule a plain re-point needs, and the landing rule the
/// projection's create paths need — the record adopts the rung the create
/// actually landed on, `Set(None)` included.
#[derive(Clone, Copy)]
pub(super) enum ReplyToUpdate<'a> {
    /// Carry the previous record's target: a re-point that learns no new one
    /// never loses the one it had.
    Keep,
    /// Write the caller's target; `Set(None)` clears it. In the SAME record
    /// write as the re-point, so no crash can leave a refused target behind
    /// (#582).
    Set(Option<&'a str>),
}

/// `ChainRecords::track`'s rule as a [`ReplyToUpdate`]: a known target sets,
/// an unknown one carries.
pub(super) fn known_or_carry(reply_to: Option<&str>) -> ReplyToUpdate<'_> {
    match reply_to {
        Some(reply_to) => ReplyToUpdate::Set(Some(reply_to)),
        None => ReplyToUpdate::Keep,
    }
}

/// The durable reply target a track leaves on the new record (issue #580): the
/// update's value, one rule for all three re-point entries.
pub(super) fn resolved_reply_to(previous: Option<&ChainRecord>, update: ReplyToUpdate<'_>) -> Option<String> {
    match update {
        ReplyToUpdate::Keep => previous.and_then(|previous| previous.reply_to.clone()),
        ReplyToUpdate::Set(reply_to) => reply_to.map(str::to_string),
    }
}
