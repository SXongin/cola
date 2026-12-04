//! Whether a Session's Turn still scopes a Continue click.
//!
//! A Supplement is a user message the Turn absorbed while it was live; it does
//! not begin a new Turn (ADR-0043), so it must not make the ended card stale.
//! The card records the absorbed ids: a message in that set is fresh whatever
//! its read position, because the ending assistant can be created before the
//! Supplement and complete after it. Any other newer user message is compared
//! with the settle that applied the card's ending — by read order when the
//! ending message is in the read, else by its server time. A read with no
//! proven end keeps the safe direction: stale.

use crate::backend::{MessageRole, SessionTranscript, TurnAnchor};

/// Whether `anchor` still scopes the Turn: the anchor itself, or a user
/// message the Turn recorded as a Supplement (`supplements`). Any other newer
/// user message must fall at or before the recorded ending.
///
/// A TRUNCATED read, an anchor absent from the read, or a newer user message
/// with no proven Turn end cannot prove freshness and answers `false`.
pub(crate) fn anchor_still_current(
    transcript: &SessionTranscript,
    anchor: &TurnAnchor,
    ended_at_ms: Option<i64>,
    ended_at_id: Option<&str>,
    supplements: &[String],
) -> bool {
    if transcript.truncated {
        return false;
    }
    let Some(anchor_index) = transcript
        .messages
        .iter()
        .position(|message| message.role == MessageRole::User && message.id == anchor.message_id)
    else {
        return false;
    };
    // The anchor is a user message, so a user message provably exists.
    let newest_user = transcript
        .messages
        .iter()
        .rposition(|message| message.role == MessageRole::User)
        .expect("the anchor is a user message");
    if newest_user <= anchor_index {
        return true;
    }
    // A recorded Supplement is inside the Turn by construction, whatever its
    // read position: the ending assistant's message can be created before the
    // Supplement and complete after it.
    if supplements
        .iter()
        .any(|id| id == transcript.messages[newest_user].id.as_str())
    {
        return true;
    }
    // Read order decides when the ending message is still in the read: a later
    // Turn's user message can carry a skewed or equal millisecond.
    if let Some(end_id) = ended_at_id
        && let Some(end_index) = transcript
            .messages
            .iter()
            .position(|message| message.id.as_str() == end_id)
    {
        return newest_user <= end_index;
    }
    let Some(end_ms) = ended_at_ms else {
        // No proven Turn end: a newer user message may start a new Turn.
        return false;
    };
    transcript.messages[newest_user]
        .time
        .is_some_and(|time| time.created < end_ms)
}
