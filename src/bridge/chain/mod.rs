//! The Chain Record module (ADR-0069): one home for the durable per-Session
//! facts about a Card Chain.
//!
//! [`ChainRecords`] owns the sidecar — `chain_records.json`, two sections:
//! the live card record (ADR-0063) and the Wake Watermark (ADR-0061) — and
//! answers every reader through one seam. The restart reap that reconciles
//! those records against each Session's own reads lives beside them.

mod decision;
mod delivered;
mod owed;
mod reconcile;
mod records;
mod reply;
mod turn;

pub(crate) use decision::{FreshDisposition, FreshReads, fresh};
pub(crate) use delivered::DeliveredCompaction;
pub(crate) use reconcile::{
    AdoptedFollow, collect_orphan, collect_orphan_after_takeover, collect_orphan_after_takeover_detached,
    reconcile, restamped_keeping_body, stamp_taken_over,
};
pub(crate) use records::{
    ChainRecord, ChainRecords, CursorFrontier, CursorPartKind, EndingFacts, EndingKey, PendingGap,
    RenderedCursor, cursor_prefix_digest, release_spent,
};
pub(crate) use turn::turn_admits_continue;
