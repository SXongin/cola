//! The Turn's card flush/split state machine (spec #298, A2a).
//!
//! The operations sibling flows invoke live on `Turn` (`Turn::flush_card` /
//! `Turn::split_card_chain`) in the parent module; this module owns how a card
//! is built, sent, advanced and degraded, and nothing here is reachable from
//! outside the Turn module. The card-delivery helpers other flows genuinely use
//! (target resolution, stale marking) stay in their owning modules.

use super::state::{BuiltCard, CardFallback, SliceFingerprint};
use super::wake::record_landed_rendered;
use super::{MAX_CARD_CHAIN, SplitKind, Turn};

use crate::bridge::card_handles::RenderedBlock;
use crate::bridge::chain::{EndingKey, RenderedCursor, release_spent};
use crate::bridge::handles::CardsHandle;

/// The visible marker a twice-refused payload leaves on its continuation card
/// (issue #886): the user must never see a card silently stop updating.
const CARD_CONTENT_SKIPPED: &str = "⚠️ 部分内容未能显示（飞书拒绝了卡片内容）";

/// Whether `e` is Feishu's deterministic card-content rejection (`230099`).
/// The same card JSON fails on every retry, so the flush degrades instead.
fn is_card_content_rejected(e: &crate::error::BridgeError) -> bool {
    matches!(e, crate::error::BridgeError::CardContentRejected { .. })
}

/// Stage a live slice's Rendered Cursor and the Wake Watermark it can carry
/// (review #569): both must be captured before the write, and only a confirmed
/// write drains them.
async fn stage_live_slice(
    cards: &CardsHandle,
    session_id: &str,
    card_id: &str,
    built: &BuiltCard,
) -> (crate::bridge::turn::state::StagedCursorId, Option<u64>) {
    let stage = stage_rendered_cursor(
        cards,
        session_id,
        Some(card_id),
        &built.cursor,
        built.gap.as_ref(),
        built.rendered_endings.clone(),
        built.rendered_compactions.clone(),
    )
    .await;
    let watermark = staged_watermark_id(cards, session_id).await;
    (stage, watermark)
}

/// Commit a delivered live-slice PATCH, in this synchronous step before any
/// await (ADR-0080): the Rendered Cursor, its gap coverage and its endings'
/// shown bits in ONE chains write, so a later cancellation cannot lose the bit.
fn commit_delivered_slice(cards: &CardsHandle, session_id: &str, card_id: &str, built: &BuiltCard) {
    cards.chains.advance_cursor_and_gap(
        session_id,
        card_id,
        &built.cursor,
        built.gap.as_ref().map(|gap| (&gap.frontier, gap.complete)),
        &built.rendered_endings,
        &built.rendered_compactions,
    );
}

/// Whether a failed card write **proves** the card did not receive the body
/// (issue #1103). Deliberately an allow-list: only an answer Feishu itself
/// returned can prove non-delivery, so everything else — a transport error, a
/// timeout, a 5xx, or a 2xx whose body failed to parse after the PATCH was
/// applied — is read as "may have landed" and keeps the freeze closed.
///
/// The allow-list is the flush's own error surface:
/// - [`BridgeError::CardContentRejected`]: HTTP 400 with `230099`, the JSON was
///   refused;
/// - [`BridgeError::FeishuRateLimited`]: the per-message frequency limit;
/// - [`BridgeError::Feishu`]: `api_error`'s business refusal, decoded from a
///   response with a non-zero `code` — the write was refused;
/// - [`BridgeError::FeishuHttp`] with a 4xx other than 408: refused before it ran.
fn refusal_proves_nothing_written(e: &crate::error::BridgeError) -> bool {
    match e {
        crate::error::BridgeError::CardContentRejected { .. }
        | crate::error::BridgeError::FeishuRateLimited { .. }
        | crate::error::BridgeError::Feishu(_) => true,
        crate::error::BridgeError::FeishuHttp { status, .. } => (400..500).contains(status) && *status != 408,
        _ => false,
    }
}

/// Whether the body just written rendered a live **question** block — the only
/// kind whose arrival the retry window exists for (issue #1103). A finalized
/// prefix and an intermediate continuation slice render no tail, so their writes
/// neither close nor re-open the window.
fn body_carries_question(rendered: &[RenderedBlock]) -> bool {
    rendered
        .iter()
        .any(|block| block.kind == crate::bridge::request::kind::InteractionKind::Question)
}

/// Book a failed card write on the arrival window, **synchronously at the
/// failure** (issue #1103): the state must move before any await, so a
/// cancellation during logging or a lock wait cannot leave the freeze lifted
/// over a box the card may already show.
///
/// The write closed the window before it started (see [`close_arrival_window`]).
/// Only a refusal that PROVES nothing was written re-opens it, and only while the
/// window still has time on it: an ambiguous failure may have landed the body, and
/// an expired window has run out of storm cover either way.
fn note_arrival_failure(
    open: &std::sync::atomic::AtomicBool,
    deadline: &std::sync::atomic::AtomicU64,
    error: &crate::error::BridgeError,
    was_open: bool,
) {
    use std::sync::atomic::Ordering;
    if !was_open || !refusal_proves_nothing_written(error) {
        return;
    }
    if crate::bridge::turn::state::arrival_window_expired(deadline) {
        // The expiry itself is reported once by the predicate that closes the
        // freeze ([`StreamAccumulator::block_arrival_owed`]), which also runs on
        // the ticks where no write is attempted.
        return;
    }
    open.store(true, Ordering::Relaxed);
}

/// The arrival window captured with the body's write facts, so a write site can
/// close it and book a failure in one line each (issue #1103).
struct ArrivalWindow {
    open: std::sync::Arc<std::sync::atomic::AtomicBool>,
    deadline: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ArrivalWindow {
    /// Close the window around a write that may carry the block; the answer is
    /// what [`Self::refused`] needs to re-open it.
    fn close(&self) -> bool {
        close_arrival_window(&self.open)
    }

    /// Book the failed write (see [`note_arrival_failure`]).
    fn refused(&self, error: &crate::error::BridgeError, was_open: bool) {
        note_arrival_failure(&self.open, &self.deadline, error, was_open);
    }
}

/// Close the arrival window around a write that may carry the block: if the write
/// lands — or a cancellation swallows its outcome — the freeze must already be
/// engaged, so a later pass cannot repaint the box the Host may be typing into
/// (issue #1103). Returns whether the window was open, which is what a *definite*
/// refusal uses to re-open it.
fn close_arrival_window(open: &std::sync::atomic::AtomicBool) -> bool {
    open.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// The transition a refused card write logs (issue #886): one vocabulary for
/// the three write sites, and the per-message frequency limit is never called a
/// permanent refusal (issue #1103) — nothing was written, so the identical body
/// can land once the window passes. `site` names the write site (`""` for the
/// live slice, `"finalized"`/`"continuation"` for the others) and is prefixed
/// with one space, so no call site carries its own trailing separator.
fn refusal_transition(site: &str, e: &crate::error::BridgeError) -> String {
    let site = if site.is_empty() {
        String::new()
    } else {
        format!("{site} ")
    };
    if is_card_content_rejected(e) {
        format!("{site}content refused; fallback None/Fenced -> Fenced/Suspended")
    } else if e.is_rate_limited() {
        format!("{site}rate limited; nothing written")
    } else {
        format!("{site}permanent refusal; fallback unchanged")
    }
}

/// The serialized size and element count of a card body — the two numbers
/// Feishu's `230099` / `11310` refusal is about (issue #886; #279).
fn card_payload_metrics(card: &serde_json::Value) -> (usize, usize) {
    let bytes = serde_json::to_string(card).map(|json| json.len()).unwrap_or(0);
    (bytes, count_card_components(card))
}

/// Count every tagged element in a card body, recursively: the component count
/// Feishu's `11310` guards, measured on the REAL payload rather than the
/// splitter's estimate.
fn count_card_components(value: &serde_json::Value) -> usize {
    match value {
        serde_json::Value::Object(map) => {
            usize::from(map.contains_key("tag")) + map.values().map(count_card_components).sum::<usize>()
        }
        serde_json::Value::Array(items) => items.iter().map(count_card_components).sum(),
        _ => 0,
    }
}

/// Log a rejected payload with the facts the next diagnosis needs (issue
/// #886): the transition, the exact size and component count, and the slice.
async fn log_card_rejection(
    cards: &CardsHandle,
    session_id: &str,
    error: &crate::error::BridgeError,
    transition: &str,
    card: &serde_json::Value,
    from: usize,
    to: usize,
) {
    let (bytes, components) = card_payload_metrics(card);
    let fallback = { cards.card(session_id).await.map(|card| card.acc.card_fallback()) };
    tracing::warn!(
        "Card update failed: {error} ({transition}; fallback {fallback:?}; session {session_id}; {bytes} bytes, {components} components, slice {from}..{to})"
    );
}

/// Abandon a payload Feishu refused twice (plain and fenced) instead of
/// suspending the card for the rest of the Turn (issue #886): skip the refused
/// slice, leave one visible marker on the next card, reset the fallback and let
/// the chain continue on a NEW card. The tracked card keeps its last delivered
/// body — the refused PATCH never changed it.
///
/// Returns `false` when the payload carried no timeline content and nothing new
/// arrived: the card shell itself was refused, so a new card cannot help. The
/// caller keeps the conservative refusal, and the next flush retries from a
/// clean fallback rather than staying suspended forever.
async fn abandon_rejected_payload(
    cards: &CardsHandle,
    session_id: &str,
    slice_from: usize,
    slice_end: usize,
    expected: SliceFingerprint,
) -> bool {
    let Some(mut card) = cards.card(session_id).await else {
        return false;
    };
    // A streaming text/reasoning part merges into an EXISTING entry, so the
    // slice can grow while the write is in flight without `timeline_len`
    // changing. Skipping it then would drop content Feishu never saw: keep the
    // slice for the next flush instead, which re-renders (and attempts) it.
    if card.acc.slice_fingerprint(slice_from, slice_end) != expected {
        tracing::warn!(
            "Card content fallback: the refused slice grew in flight; retrying it on the next flush (session {session_id})"
        );
        return false;
    }
    let dropped = slice_end > slice_from;
    let newer = card.acc.timeline_len() > slice_end;
    if !dropped && !newer {
        return false;
    }
    if !card.acc.note_card_abandonment() {
        return false;
    }
    card.acc.skip_rejected_slice(slice_from, slice_end);
    card.acc.push_receipt_at(None, CARD_CONTENT_SKIPPED);
    card.acc.reset_card_fallback();
    card.card_is_live = false;
    true
}

/// Return a delivered write's card to the plain renderer (issue #886): the
/// fenced fallback covers the payload Feishu refused, never the ones after it.
async fn reset_card_fallback(cards: &CardsHandle, session_id: &str) {
    if let Some(mut card) = cards.card(session_id).await {
        card.acc.reset_card_fallback();
        card.acc.clear_card_abandonments();
    }
}

/// The card-handle registry record of `span`'s block, or `None` for a resolved
/// block's tombstone — nothing live to repaint. The block is the accumulator's
/// own render source, so the registry facts (kind, owner, receipt target) are
/// read off it at the one render seam.
fn rendered_block(
    span: &crate::bridge::card_handles::BlockSpan,
    block: &super::state::InteractionBlock,
) -> Option<RenderedBlock> {
    use super::state::InteractionBlock;
    use crate::bridge::request::kind::InteractionKind;
    let kind = match block {
        InteractionBlock::Permission(_) => InteractionKind::Permission,
        InteractionBlock::Question(_) => InteractionKind::Question,
        InteractionBlock::Receipt(_) => return None,
    };
    Some(RenderedBlock {
        request_id: span.request_id.clone(),
        start: span.start,
        end: span.end,
        kind,
        session_id: block.session_id().to_string(),
        directory: block.directory().to_string(),
        target: block.receipt_target(),
        asked_at: block.asked_at(),
    })
}

/// What a rejected card's flush should do next.
enum FallbackAdvance {
    /// Retry the same slice once, with model markdown fenced.
    RetryFenced,
    /// Stop: the fenced content was rejected too, so the card is suspended
    /// rather than PATCHed again on every poll.
    Stop,
}

/// What became of the card write(s) one flush issued (ADR-0073's
/// record-after-flush invariant, write outcome; review, PR #595). The
/// classification reuses the delivery layer's own (ADR-0067): a recoverable
/// failure is still owed a retry, so its payload counts as accepted; only a
/// permanent refusal — or a flush that issued no write at all — is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlushOutcome {
    /// The flush issued no write: no card id yet, nothing built, or a create
    /// that failed with its slice still owed to a later flush. Never read as
    /// acceptance: nothing reached a card.
    Unwritten,
    /// The carrying write was delivered, or failed recoverably and is still
    /// owed by the delivery layer's retry (ADR-0067): the payload is accepted
    /// and the card converges to it. A refusal elsewhere in the same flush
    /// dominates.
    Accepted,
    /// The write was permanently refused — a typed content rejection the
    /// fenced fallback shared (the card is suspended), or any non-recoverable
    /// error. Nothing will ever be written for it; a caller that gates a
    /// record on this write must record nothing.
    Refused,
}

impl FlushOutcome {
    /// Whether a caller may read the carrying write as accepted (ADR-0073):
    /// delivered now, or owed by the delivery layer's retry.
    pub(crate) fn accepted(self) -> bool {
        matches!(self, Self::Accepted)
    }
}

/// The one answer a flush's tracked write facts sum to: a permanent refusal
/// dominates, an accepted write answers [`FlushOutcome::Accepted`], and no
/// write at all is [`FlushOutcome::Unwritten`].
fn flush_outcome(wrote: bool, refused: bool) -> FlushOutcome {
    if refused {
        FlushOutcome::Refused
    } else if wrote {
        FlushOutcome::Accepted
    } else {
        FlushOutcome::Unwritten
    }
}

/// Record on the session's accumulator the fate of the write carrying this
/// flush's **terminal slice** (spec #602, ticket #607). A later flush overwrites
/// it, and `announce_completion` reads it.
async fn set_ending_write(cards: &CardsHandle, session_id: &str, ending: super::state::EndingWrite) {
    if let Some(mut card) = cards.card(session_id).await {
        card.acc.set_ending_write(ending);
    }
}

/// The two signatures the render gate compares against its own cache
/// (`TurnState::last_header_sig` / `last_context_sig`), captured when the body
/// carrying them was BUILT (see [`advance_sent_signatures`]).
struct SentSignatures {
    header: String,
    context: super::state::ContextSig,
}

/// Advance the render gate's signature cache to what `card_id` now shows.
///
/// The cache exists so a render pass only PATCHes when the header (its phase
/// timer) or the footer's context segment actually moved. It is a cache of
/// what the CARD SHOWS, so every card write owns it — not only the render pass
/// that decides to write. A flush issued out of band (a question surfacing, a
/// click's ack, a receipt landing) renders the new header itself, and a stale
/// cache then made the next render tick re-send the identical body just to
/// "discover" a header the card already carried. That repaint is the observable
/// "the card refreshed for no reason" of issue #917 — and on a card rendering a
/// free-text form it eats the answer being typed, because Feishu rebuilds
/// `body.elements` on every update.
///
/// A card the session no longer tracks (a re-point won a race) is left alone:
/// the signatures belong to the card that was written.
async fn advance_sent_signatures(
    cards: &CardsHandle,
    session_id: &str,
    card_id: &str,
    sent: &SentSignatures,
) {
    if let Some(mut card) = cards.card(session_id).await
        && card.card_message_id.as_deref() == Some(card_id)
    {
        card.last_header_sig = sent.header.clone();
        card.last_context_sig = sent.context.clone();
    }
}

/// The terminal write's fate after an ending PATCH settled (spec #602, ticket
/// #607). Delivered now reads [`EndingWrite::Delivered`]; a permanent refusal
/// reads [`EndingWrite::Failed`]; a recoverable failure is still owed by the
/// delivery layer as a Pending Card Update, at its own sequence — the keyless
/// entry's pending tie, or the failure memory once a newer write replaced the
/// entry. A recoverable failure with no sequence to point at (a platform with
/// no delivery decorator) can never be confirmed, so it reads
/// [`EndingWrite::Failed`].
fn ending_write_for_patch(
    cards: &CardsHandle,
    message_id: &str,
    card: &serde_json::Value,
    delivered: bool,
    refused: bool,
) -> super::state::EndingWrite {
    use super::state::EndingWrite;
    if delivered {
        EndingWrite::Delivered
    } else if refused {
        EndingWrite::Failed
    } else if let Some(seq) = cards
        .feishu
        .delivery()
        .pending_card_write(message_id, card)
        .or_else(|| cards.feishu.delivery().failed_card_write(message_id, card))
    {
        EndingWrite::Owed(seq)
    } else {
        EndingWrite::Failed
    }
}

/// Whether a flush may finalize the tracked card and continue on a new one.
#[derive(Clone, Copy)]
pub(super) enum SplitPolicy {
    /// The standard flush: a slice that outgrows its card finalizes and hands
    /// off to a continuation.
    Allow,
    /// A yielded card's ledger-only refresh (ADR-0060): the freeze's carve-out
    /// must never post a new card for a ledger update. The whole live slice —
    /// tail included — is re-rendered on the same card instead, with
    /// `render_from` untouched, so the chain keeps its card and the next flush
    /// resumes from the same place. The caller passes this only for a card
    /// that is still live with no split queued
    /// ([`Turn::refresh_yielded_ledger`](super::Turn::refresh_yielded_ledger)),
    /// so the unsplit build always takes the plain-update path. The ledger
    /// delta sits inside the splitter's own reserve margin, so the card stays
    /// under Feishu's hard cap even when its estimate crosses the split
    /// budget.
    Forbid,
}

/// Advance the turn's [`CardFallback`] after Feishu rejected a card it built.
async fn advance_card_fallback(cards: &CardsHandle, session_id: &str) -> FallbackAdvance {
    let Some(mut card) = cards.card(session_id).await else {
        return FallbackAdvance::Stop;
    };
    if card.acc.advance_card_fallback() {
        FallbackAdvance::RetryFenced
    } else {
        FallbackAdvance::Stop
    }
}

/// Stage the Rendered Cursor of the body about to be written (spec #561):
/// `card_message_id` is `None` for a create, whose id is only known once the
/// send lands. Only a confirmed write drains the staged value. Returns the
/// stage identity the confirmation must name (spec #561, review #569); id `0`
/// means nothing was staged (no session), which no confirmation ever matches.
/// `rendered` is the Task Endings the body actually rendered (ADR-0080), from
/// `BuiltCard::rendered_endings`: exactly what its confirmed write may flip, so a
/// split's prefix never claims an entry its continuation shows.
async fn stage_rendered_cursor(
    cards: &CardsHandle,
    session_id: &str,
    card_message_id: Option<&str>,
    cursor: &RenderedCursor,
    gap: Option<&crate::bridge::turn::state::GapCoverage>,
    rendered: Vec<EndingKey>,
    compactions: Vec<crate::bridge::chain::DeliveredCompaction>,
) -> crate::bridge::turn::state::StagedCursorId {
    match cards.card(session_id).await {
        Some(mut card) => {
            let id = card.acc.stage_cursor(
                card_message_id,
                cursor.clone(),
                gap.cloned(),
                rendered,
                compactions,
            );
            crate::bridge::turn::state::StagedCursorId {
                id,
                awaiting_seq: None,
            }
        }
        None => crate::bridge::turn::state::StagedCursorId {
            id: 0,
            awaiting_seq: None,
        },
    }
}

/// Confirm the staged Rendered Cursor once the write carrying it landed
/// (spec #561): the staged value is taken exactly once, mirrored into the
/// accumulator's confirmed base and advanced on the Chain Record, scoped to
/// the card the flush wrote. `chain_id` narrows the call to one chain when the
/// caller knows it (review #569): a fresh Turn that replaced the session
/// meanwhile owns its staged cursor itself, so its accumulator is never read,
/// mutated or advanced by a foreign confirmation. `expected` is the exact
/// stage the caller's write carried (its generation, plus the outbox sequence
/// a drain verified): a body staged SINCE that write — for example a fresh
/// flush whose PATCH is still pending — never matches and is left untouched
/// for its own confirmation (review #569).
async fn confirm_staged_cursor(
    cards: &CardsHandle,
    session_id: &str,
    card_message_id: &str,
    chain_id: Option<u64>,
    expected: crate::bridge::turn::state::StagedCursorId,
    rendered: &[EndingKey],
    delivered: &[crate::bridge::chain::DeliveredCompaction],
) {
    // ONE critical section (spec #561, review #569): the stage comparison —
    // `take_staged_cursor`'s last-applied guard — and the durable record write
    // happen atomically, so a concurrent confirmation can never interleave
    // between them. An older stage arriving after a newer one was applied is
    // discarded by the guard, and the durable cursor only ever moves forward.
    // The record keeps the body's stamp for the same reason (issue #1186): the
    // live PATCH advances it directly, without this accumulator's watermark, so
    // the durable write itself refuses a stage the record has already overtaken.
    //
    // A confirmation whose stage can NO LONGER be taken — the session was
    // replaced by a fresh Turn, its chain changed, or the cap evicted the stage
    // — still describes a DELIVERED body, so its endings reach the durable
    // Record and, when a session is live, that session's accumulator gate
    // (ADR-0080): the same rule a lost projection takeover follows, and the only
    // thing that stops an already-seeded chain from re-planning the entry.
    let Some(mut card) = cards.card(session_id).await else {
        record_landed_rendered(cards, None, session_id, rendered, delivered, Some(expected.id));
        return;
    };
    if chain_id.is_some_and(|chain_id| card.chain_id() != chain_id) {
        record_landed_rendered(
            cards,
            Some(&mut card),
            session_id,
            rendered,
            delivered,
            Some(expected.id),
        );
        return;
    }
    let Some(confirmed) = card.acc.take_staged_cursor(card_message_id, expected) else {
        record_landed_rendered(
            cards,
            Some(&mut card),
            session_id,
            rendered,
            delivered,
            Some(expected.id),
        );
        return;
    };
    // ONE record write (spec #561, review #569): this very body carried the
    // chain's orphan gap this far — a PARTIAL body only advances the durable
    // gap, so a restart (or the next slice) resumes after what a card showed,
    // while a body that reached the gap's end consumes the fact — and the
    // cursor and the gap must never be observable apart. The body's completion
    // entries ride the same write (ADR-0080): a crash between two writes would
    // leave the card having shown the entry with its shown bit still owed, and a
    // restart would re-post it.
    cards.chains.advance_staged_cursor_and_gap(
        session_id,
        card_message_id,
        expected.id,
        &confirmed.cursor,
        confirmed.gap.as_ref().map(|gap| (&gap.frontier, gap.complete)),
        &confirmed.rendered_endings,
        &confirmed.rendered_compactions,
    );
    // The owed mirror's job is done: this body's endings were flipped by the
    // very write above (or by the superseded confirmation that already won,
    // whose one write carries them). Drop it so the reconcile never flips it
    // twice (idempotent, but pointless).
    if let Some(seq) = expected.awaiting_seq {
        cards.chains.clear_owed_rendered(card_message_id, seq);
    }
}

/// Fold a failed card write into the staged Rendered Cursor (spec #561): a
/// recoverable failure — or a frequency limit the flush has just claimed as
/// owed (issue #1201) — ties the stage to the Pending Card Update payload it
/// left owed, and the drain reconcile confirms the cursor once that payload
/// delivers; while anything else (a permanent refusal, a create that will
/// never be retried, a rate limit nothing queued) drops the stage, because no
/// later write can carry it.
///
/// A recoverable failure whose payload the drain ALREADY delivered before this
/// note ran (the sequence lookup finds the payload settled, not owed) is a
/// confirmation, not a discard: the write reached the card, so the stage
/// advances now — a crash before another confirmed flush must never leave the
/// durable cursor behind content already on the card (spec #561, review #569).
async fn note_cursor_write_failure(
    cards: &CardsHandle,
    session_id: &str,
    card_message_id: Option<&str>,
    built: &BuiltCard,
    error: &crate::error::BridgeError,
    stage: crate::bridge::turn::state::StagedCursorId,
) {
    if (error.is_recoverable_card_write() || error.is_rate_limited())
        && let Some(card_message_id) = card_message_id
    {
        if let Some(seq) = cards
            .feishu
            .delivery()
            .pending_card_write(card_message_id, &built.card)
        {
            // Still owed: the drain reconcile confirms the cursor once that
            // payload delivers. The body's endings are mirrored on the Chain
            // Records, keyed by this card (ADR-0080) — held there, not on the
            // accumulator, because a stage can be evicted, a card replaced and a
            // Session re-keyed before that confirmation, and the pairs are this
            // fact's only copy.
            cards.chains.note_owed_rendered(
                card_message_id,
                session_id,
                seq,
                stage.id,
                &built.rendered_endings,
                &built.rendered_compactions,
            );
            if let Some(mut session) = cards.card(session_id).await {
                session.acc.await_cursor_write(stage, card_message_id, seq);
            }
            return;
        }
        // The payload is no longer owed: only ITS OWN sequence's delivered
        // verdict confirms the stage (spec #561, review #569). A newer write's
        // success — a cached repaint that may omit this body's delta — must
        // never advance the cursor, so the sequence asked about is the one
        // THIS payload failed at, not the entry's newest.
        if let Some(seq) = cards
            .feishu
            .delivery()
            .failed_card_write(card_message_id, &built.card)
            && cards.feishu.delivery().card_write_delivered(card_message_id, seq)
        {
            // The drain delivered this payload first: the write landed, so
            // confirm the exact stage this body carried — the mark and the
            // cursor in ONE write (issue #671, ticket #672).
            confirm_staged_cursor(
                cards,
                session_id,
                card_message_id,
                None,
                stage,
                &built.rendered_endings,
                &built.rendered_compactions,
            )
            .await;
            return;
        }
    }
    if let Some(mut session) = cards.card(session_id).await {
        session.acc.discard_staged_cursor(stage);
    }
}

/// Advance every staged Rendered Cursor whose owed Pending Card Update has
/// since delivered (spec #561). Runs after a drain: the failed payload a
/// cursor was tied to landed out of band, so the confirmation comes from the
/// delivery state rather than from a flush. Every retained stage is resolved
/// by its OWN sequence (review #569) — a delivered one persists even while a
/// newer stage holds the pending slot; one whose entry settled without
/// delivering it (a refusal, or a superseded payload) is dropped; a still-owed
/// one stays for its own confirmation.
pub(crate) async fn reconcile_staged_cursors(cards: &CardsHandle) {
    let due: Vec<(String, String, u64, crate::bridge::turn::state::StagedCursorId)> = cards
        .with_map(|live| {
            live.iter()
                .flat_map(|(session_id, session)| {
                    session
                        .acc
                        .staged_cursor_due()
                        .into_iter()
                        .map(|(card_message_id, seq, expected)| {
                            (session_id.clone(), card_message_id, seq, expected)
                        })
                })
                .collect()
        })
        .await;
    for (session_id, card_message_id, seq, expected) in due {
        if cards
            .feishu
            .delivery()
            .card_write_delivered(&card_message_id, seq)
        {
            // Only the stage whose delivery was just verified is confirmed: a
            // body staged since (a fresh flush whose PATCH is still pending) is
            // left for its own confirmation (review #569).
            confirm_staged_cursor(cards, &session_id, &card_message_id, None, expected, &[], &[]).await;
        } else if cards
            .feishu
            .delivery()
            .settled_card_write_delivered(&card_message_id)
            .is_some()
        {
            // The card's newest write settled at this or a newer sequence
            // without delivering this stage's payload (a permanent refusal, or
            // a payload a newer write superseded): nothing may advance by it,
            // and no later confirmation waits for it — drop the stage.
            discard_staged_cursor(cards, &session_id, expected).await;
        }
    }
    // The owed endings (ADR-0080): a card whose queued payload delivered flips
    // its endings' shown bits even when the stage that carried them was evicted,
    // or the Session replaced or re-keyed meanwhile — nothing owed is lost to
    // the cap — and one that can never deliver clears them. The mirror lives on
    // the Chain Records keyed by card, so it survives every accumulator
    // lifecycle; the Session it names is corrected by a rename.
    let owed = cards.chains.owed_rendered();
    for (card_message_id, owed) in owed {
        if cards
            .feishu
            .delivery()
            .card_write_delivered(&card_message_id, owed.seq)
        {
            // Flip the bits and tell the live session's gate in ONE chains
            // critical section: `confirm_owed_rendered` re-reads the entry, so a
            // rename that moved it before this moment is honored (the cards lock
            // is taken first, and a recreate re-keys under that same lock, so
            // none interleaves after). A chain that SEEDED before the delivery
            // holds the older, empty announce set, so the gate insert is what
            // stops its next read re-planning the entry.
            cards
                .with_map(|live| {
                    if let Some((session_id, shown)) =
                        cards.chains.confirm_owed_rendered(&card_message_id, owed.seq)
                        && let Some(card) = live.get_mut(&session_id)
                    {
                        for (run, class) in shown {
                            card.acc.announce_ending(&run, class);
                        }
                    }
                })
                .await;
        } else if cards
            .feishu
            .delivery()
            .settled_card_write_delivered(&card_message_id)
            .is_some()
        {
            cards.chains.clear_owed_rendered(&card_message_id, owed.seq);
        }
    }
}

/// Drop one staged cursor (spec #561, review #569) — the reconcile's own
/// cleanup for a stage whose payload can no longer deliver.
async fn discard_staged_cursor(
    cards: &CardsHandle,
    session_id: &str,
    expected: crate::bridge::turn::state::StagedCursorId,
) {
    if let Some(mut session) = cards.card(session_id).await {
        session.acc.discard_staged_cursor(expected);
    }
}

/// Claim a rate-limited body that is **proved unsent** as the card's Pending
/// Card Update (issues #1201, #1208): a typed frequency limit proves the PATCH
/// wrote nothing, so the drain can retry the exact payload once the window
/// clears. Only a body that renders **no live block** is claimable — the
/// ending slice, or the finalized prefix of a split (which carries no tail
/// either, ADR-0114). A plain live slice converges on its next render pass, and
/// queueing a live-block arrival would let the freeze-blind drain repaint a
/// form the Host is typing into (#917).
///
/// `hold` parks the retry (ADR-0116): the writer claims a body that replaces a
/// card still showing an unanswered typed answer, so the drain must wait for
/// the answer before repainting that box ([`release_held_prefix`]).
///
/// The claim requires the delivery layer to recognise this exact attempt as the
/// card's newest (see
/// [`crate::feishu::delivery::DeliveryObserver::owe_rate_limited_write`]); when
/// it cannot, the caller keeps its permanent refusal.
fn claim_rate_limited_unsent(
    cards: &CardsHandle,
    card_id: &str,
    card: &serde_json::Value,
    claimable: bool,
    hold: bool,
    error: &crate::error::BridgeError,
) -> bool {
    if !claimable || !error.is_rate_limited() {
        return false;
    }
    let delivery = cards.feishu.delivery();
    if hold {
        delivery.owe_rate_limited_write_parked(card_id, card)
    } else {
        delivery.owe_rate_limited_write(card_id, card)
    }
    .is_some()
}

/// Whether the card a finalized prefix replaces may still render a typed
/// answer. A refused prefix is claimable only when it does not: the drain's
/// keyless retry is freeze-blind, so repainting that old body would erase what
/// the Host is typing into it (ADR-0038/0100, #917). The predicate ignores the
/// arrival window's carve-out — an owed block's arrival must not mask an older
/// form the card is still showing.
async fn replaced_card_shows_typed_answer(cards: &CardsHandle, session_id: &str) -> bool {
    cards
        .card(session_id)
        .await
        .is_some_and(|card| card.acc.has_open_typed_answer())
}

/// Remember the old card whose claimed prefix retry is parked (ADR-0116): the
/// next flush that finds no open typed answer releases it. A chain may split
/// more than once before the form resolves, so every parked card is kept.
async fn park_held_prefix(cards: &CardsHandle, session_id: &str, card_id: &str, park: bool) {
    if park
        && let Some(mut card) = cards.card(session_id).await
        && !card.held_prefixes.iter().any(|held| held == card_id)
    {
        card.held_prefixes.push(card_id.to_string());
    }
}

/// Release every parked prefix retry once the card no longer renders a typed
/// answer (ADR-0116): the drain may deliver the old cards' owed bodies now. Runs
/// on every flush, so the answer's own settlement flush is the release trigger.
async fn release_held_prefix(cards: &CardsHandle, session_id: &str) {
    let Some(mut card) = cards.card(session_id).await else {
        return;
    };
    if card.held_prefixes.is_empty() || card.acc.has_open_typed_answer() {
        return;
    }
    for card_id in &card.held_prefixes {
        cards.feishu.delivery().release_card_write(card_id);
    }
    card.held_prefixes.clear();
}

/// The flush machine proper, entered with the session's card-write lock
/// already held by [`Turn::flush_card`](super::Turn::flush_card),
/// [`Turn::split_card_chain`](super::Turn::split_card_chain),
/// [`Turn::split_chain_for_continuation`](super::Turn::split_chain_for_continuation) or
/// [`Turn::refresh_yielded_ledger`](super::Turn::refresh_yielded_ledger).
/// `split_policy` decides whether an over-budget slice may finalize the card
/// and continue on a new one ([`SplitPolicy`]).
///
/// Returns what became of the writes it issued ([`FlushOutcome`], review, PR
/// #595): the carriers (the render pass, the yielded refresh, the wake
/// split/resume) report it so a reconcile pass commits only on an accepted
/// write — delivered, or owed by the delivery layer's retry. A refused one
/// records nothing and the task stays live for the next card that can render
/// its entry.
pub(super) async fn flush_card_locked(
    cards: &CardsHandle,
    session_id: &str,
    split_policy: SplitPolicy,
) -> FlushOutcome {
    // A terminal card's durable record is dropped only once its ending write
    // is confirmed (ADR-0063 amendment): each ending PATCH below goes through
    // `chain::release_spent`, which re-checks the pending outbox before
    // releasing, so a failed final write keeps the record the reap needs.
    // The card-chain state a flush resumes from: a pending Supplement split
    // (ADR-0043) and whether the tracked card is still the live (growing) one.
    // Both survive the flush — a chain that exhausted the size bound, or died
    // between a finalize and its continuation, must be picked up where it
    // stopped, never restarted by overwriting the finalized slice.
    let (pending_split, mut card_is_live, suspended, is_read) = {
        let Some(card) = cards.card(session_id).await else {
            return FlushOutcome::Unwritten;
        };
        (
            card.pending_split.clone(),
            card.card_is_live,
            card.acc.card_fallback() == CardFallback::Suspended,
            // The one "read is not a chain" predicate (ADR-0100): an idle
            // Session Card is the only non-chain entry.
            !card.is_chain_card(),
        )
    };
    // A read-only Session Card is sent once and never flushed (ADR-0100): a
    // flush would repaint it as a live card and, with `card_is_live` false,
    // could even continue it onto a new card and write a Chain Record. The
    // admission paths refuse it first; this is the last line so no caller can
    // repurpose the read as the chain.
    if is_read {
        return FlushOutcome::Unwritten;
    }
    if suspended {
        // A yielded card's ledger-only refresh (`Forbid`, ADR-0060) must never
        // post a new card, so a payload it cannot land stays suspended: the
        // Session Sync pass would otherwise re-PATCH it every tick. The latch
        // is scoped to this path — the live card (`Allow`) recovers below.
        if matches!(split_policy, SplitPolicy::Forbid) {
            set_ending_write(cards, session_id, super::state::EndingWrite::Failed).await;
            return FlushOutcome::Refused;
        }
        // A card left `Suspended` by an earlier flush is not dead (issue #886):
        // its payload was refused, but the content since then is new, and the
        // tail that may have caused the refusal can have changed too. Retry
        // from a clean fallback instead of refusing every later write for the
        // rest of the Turn.
        if let Some(mut card) = cards.card(session_id).await {
            tracing::info!("Card fallback recovered after a suspended payload: {session_id}");
            card.acc.reset_card_fallback();
        }
    }
    // A parked prefix retry may be safe to release now (ADR-0116): the card's
    // typed answer resolved since it was claimed.
    release_held_prefix(cards, session_id).await;
    // The writes this flush issues, tracked for its answer (review, PR #595):
    // `wrote` is any delivered or owed write, `refused` any permanent refusal.
    // A refusal dominates; no write at all answers `Unwritten`.
    let mut wrote = false;
    let mut refused = false;
    // The size bound must never refuse a supplement split: it gets one
    // continuation slot of its own beyond the cap, and any remaining slice is
    // reconciled on the next flush.
    let flush_limit = if !pending_split.is_empty() {
        MAX_CARD_CHAIN + 1
    } else {
        MAX_CARD_CHAIN
    };
    // A chain that already owes a continuation (a failed send, or the remainder
    // of a bound-exhausted chain) will build it below: apply the receipts of
    // any supplements queued SINCE that attempt first, so they ride it. The
    // finalizing flush applies its receipts after the previous card's final
    // build instead (see the live branch), keeping them off that card.
    if !card_is_live {
        push_queued_receipts(cards, session_id).await;
    }
    for _ in 0..flush_limit {
        // The tracked card id, read BEFORE the build: while the loading card's
        // reply is still in flight the session has a live accumulator but no
        // card to send to, and building would advance `render_from` past a
        // slice nothing rendered. Leaving the state untouched lets the first
        // flush after the id lands serve it — including a Supplement split
        // requested in that window.
        let card_id = {
            cards
                .card(session_id)
                .await
                .and_then(|c| c.card_message_id.clone())
        };
        let Some(card_id) = card_id else {
            return FlushOutcome::Unwritten;
        };

        let (built, rendered, slice_from, slice_to, sent_sigs, arrival, carries_question, terminal) = {
            let Some(mut card) = cards.card(session_id).await else {
                return FlushOutcome::Unwritten;
            };
            // `build_card_with_info` advances `render_from` when the built
            // card is a finalized (full) slice. Remember the boundary: a
            // failed continuation send must restore it, or the slice it built
            // reaches no card and the retry silently starts after it.
            let slice_from = card.acc.render_from();
            let built = match split_policy {
                SplitPolicy::Allow => card.acc.build_card_with_info(),
                // A ledger-only refresh never finalizes: the whole live slice
                // renders on the tracked card, `render_from` unmoved.
                SplitPolicy::Forbid => card.acc.build_card_unsplit(),
            };
            let slice_to = card.acc.render_from();
            let rendered = built
                .spans
                .iter()
                .filter_map(|span| {
                    let block = card.acc.interaction(&span.request_id)?;
                    rendered_block(span, block)
                })
                .collect::<Vec<_>>();
            // What this body shows of the two signatures the render gate
            // compares, captured under the SAME lock that built it: the write
            // below advances the gate's cache to exactly what the card carries
            // (see [`advance_sent_signatures`]).
            let sent_sigs = SentSignatures {
                header: card.acc.header_sig(),
                context: card.acc.context_sig(),
            };
            // The arrival window's synchronous handles (issue #1103): the write
            // below closes the window before it starts, so a body that lands —
            // or whose outcome a cancellation swallows — cannot leave the freeze
            // lifted over a box the card now shows.
            let (arrival_open, arrival_deadline) = card.acc.block_arrival_handle();
            let arrival = ArrivalWindow {
                open: arrival_open,
                deadline: arrival_deadline,
            };
            let carries_question = body_carries_question(&rendered);
            // Whether the final render applied a terminal card state before this
            // flush's ending: the plain slice claims only then (a live slice's
            // render pass retries); the finalized prefix claims regardless.
            let terminal = card.acc.card_state().is_terminal();
            (
                built,
                rendered,
                slice_from,
                slice_to,
                sent_sigs,
                arrival,
                carries_question,
                terminal,
            )
        };
        if card_is_live {
            let supplement_split_requested = !pending_split.is_empty();
            if !supplement_split_requested && !built.full {
                // The live card still fits: a plain update. Stage this body's
                // Rendered Cursor first; only a confirmed write drains it. The
                // stage identity (and the watermark it can carry) is captured
                // before the write, so a body staged meanwhile is never
                // confirmed by this one (review #569).
                let (stage, watermark) = stage_live_slice(cards, session_id, &card_id, &built).await;
                // Close the arrival window BEFORE writing, and only for a body
                // that carries the block (issue #1103): the write may land, or
                // its outcome may be swallowed by a cancellation.
                let arrival_was_open = carries_question && arrival.close();
                let delivered = match cards.feishu.update_message(&card_id, &built.card).await {
                    Ok(()) => {
                        commit_delivered_slice(cards, session_id, &card_id, &built);
                        wrote = true;
                        true
                    }
                    Err(e) => {
                        arrival.refused(&e, arrival_was_open);
                        let content_rejected = is_card_content_rejected(&e);
                        log_card_rejection(
                            cards,
                            session_id,
                            &e,
                            &refusal_transition("", &e),
                            &built.card,
                            slice_from,
                            built.end,
                        )
                        .await;
                        if content_rejected {
                            match advance_card_fallback(cards, session_id).await {
                                // Feishu refused the content: rebuild the SAME
                                // slice with every markdown element fenced and
                                // PATCH again. `render_from` did not advance, so
                                // the retry renders exactly this content. This
                                // stage never landed and can never confirm — the
                                // rebuild stages its own — so drop it rather
                                // than let it linger (issue #671, ticket #672).
                                FallbackAdvance::RetryFenced => {
                                    discard_staged_cursor(cards, session_id, stage).await;
                                    continue;
                                }
                                // The fenced retry was rejected too. Abandon the
                                // PAYLOAD, not the card (issue #886): skip the
                                // refused slice, leave a visible marker and
                                // continue the chain on a NEW card, so the rest
                                // of the Turn stays visible and its ending has a
                                // card to land on.
                                FallbackAdvance::Stop => {
                                    // This body can never confirm: drop its
                                    // staged cursor (issue #671, ticket #672).
                                    note_cursor_write_failure(
                                        cards,
                                        session_id,
                                        Some(&card_id),
                                        &built,
                                        &e,
                                        stage,
                                    )
                                    .await;
                                    tracing::warn!(
                                        "Card content fallback: fenced retry refused too (Fenced -> Suspended); abandoning slice {slice_from}..{} for {session_id}",
                                        built.end
                                    );
                                    if matches!(split_policy, SplitPolicy::Allow)
                                        && abandon_rejected_payload(
                                            cards,
                                            session_id,
                                            slice_from,
                                            built.end,
                                            built.slice,
                                        )
                                        .await
                                    {
                                        // The tracked card keeps its last
                                        // delivered body; the chain continues
                                        // from after the refused slice. Do NOT
                                        // release its record here: the
                                        // continuation create re-points it, and
                                        // a crash before that must leave the
                                        // reap a card to reconcile.
                                        card_is_live = false;
                                        continue;
                                    }
                                    // Nothing to skip: the card shell itself was
                                    // refused. Keep the conservative refusal;
                                    // the next flush retries from a clean
                                    // fallback instead of staying suspended.
                                    release_spent(cards, session_id).await;
                                    set_ending_write(cards, session_id, super::state::EndingWrite::Failed)
                                        .await;
                                    return FlushOutcome::Refused;
                                }
                            }
                        }
                        // A rate-limited terminal body is claimable only when
                        // tail-less: a live block would let the freeze-blind
                        // drain wipe a typed form or revive resolved controls
                        // (ADR-0144; #1201).
                        let claimable = terminal && rendered.is_empty();
                        let owed =
                            claim_rate_limited_unsent(cards, &card_id, &built.card, claimable, false, &e);
                        note_cursor_write_failure(cards, session_id, Some(&card_id), &built, &e, stage).await;
                        // The delivery layer's own split (ADR-0067): a
                        // recoverable failure — or a rate limit this flush has
                        // just queued — stays owed a retry and counts as
                        // accepted; anything else is a permanent refusal.
                        if owed || e.is_recoverable_card_write() {
                            wrote = true;
                        } else {
                            refused = true;
                        }
                        false
                    }
                };
                // The ending write is settled — delivered, or permanently
                // refused: a terminal record may go once nothing is pending.
                release_spent(cards, session_id).await;
                // Record what this card now renders: the live blocks.
                cards
                    .card_handles
                    .lock()
                    .await
                    .record(&card_id, &built.card, rendered);
                if delivered {
                    // The fenced fallback covered THIS payload only (issue
                    // #886): a later slice starts from the plain renderer again,
                    // so one transient rejection cannot fence the whole Turn.
                    reset_card_fallback(cards, session_id).await;
                    // The confirmed PATCH carries this body's Rendered Cursor
                    // (spec #561): advance the chain's record — only while the
                    // exact stage this write carried is still the staged one.
                    // The body's endings ride the same confirmation, so a
                    // superseded or replaced chain still flips their shown bits
                    // (ADR-0080; issue #671, ticket #672).
                    confirm_staged_cursor(
                        cards,
                        session_id,
                        &card_id,
                        None,
                        stage,
                        &built.rendered_endings,
                        &built.rendered_compactions,
                    )
                    .await;
                    // The PATCH carried this slice's completion entries: the
                    // staged Wake Watermark is now user-visible (ADR-0061).
                    drain_wake_watermark(cards, session_id, watermark).await;
                }
                // The direct PATCH is this flush's terminal carrier: its fate
                // (delivered, owed at its own sequence, or refused) is what the
                // notice gate reads (#607).
                let ending = ending_write_for_patch(cards, &card_id, &built.card, delivered, refused);
                // The body the card now carries is what the render gate must
                // compare against — delivered, or owed a retry that lands it.
                if !matches!(ending, super::state::EndingWrite::Failed) {
                    advance_sent_signatures(cards, session_id, &card_id, &sent_sigs).await;
                }
                set_ending_write(cards, session_id, ending).await;
                return flush_outcome(wrote, refused);
            }
            // The tracked card is finalized: it overflowed (size split) or a
            // supplement forced the split. Either way the finalized card
            // renders NO tail — its live Interaction Blocks migrate to the
            // continuation (ADR-0038), so the old card's controls are settled
            // rather than left dead.
            let continues_an_ended_card = pending_split
                .iter()
                .any(|split| split.kind.continues_an_ended_card());
            // Whether the outgoing card received a ledger handover (ADR-0060)
            // before this split: its remaining list left, a retiring Wake's
            // completion entry arrived. A terminal card that received one
            // still owes the handover PATCH.
            let handover = pending_split.iter().any(|split| split.handover);
            let (finalized, should_patch, sent_sigs) = if supplement_split_requested && !built.full {
                // The live slice still fits, but a supplement forces the split
                // anyway: finalize the slice here and HAND IT OFF — the
                // continuation carries only the receipts queued below and the
                // content that arrives after them, exactly like a size split.
                let Some(mut card) = cards.card(session_id).await else {
                    return FlushOutcome::Unwritten;
                };
                // A cause that continues an ENDED card (a Wake) advances the
                // render boundary either way, but only a waiting or live card
                // takes the standard 「部分完成，继续中…」 header — a terminal
                // card keeps the ending it recorded. It is still PATCHed when
                // the ledger handover wrote its last facts; without one it
                // keeps the ending it already shows and is not touched. Every
                // other cause splits a live card and re-stamps
                // unconditionally: its slice may not have reached Feishu yet
                // (the loading-card window's deferred split).
                let terminal = continues_an_ended_card && card.acc.card_state().is_terminal();
                let state = terminal.then(|| card.acc.card_state().clone());
                let finalized = card.acc.build_finalized_handoff(state);
                // The handoff re-stamps the card's display state, so the
                // signatures this body shows are captured after it — same lock,
                // same body.
                let sent_sigs = SentSignatures {
                    header: card.acc.header_sig(),
                    context: card.acc.context_sig(),
                };
                (finalized, !terminal || handover, sent_sigs)
            } else {
                (built, true, sent_sigs)
            };
            // Persist the finalization BEFORE the send: a failed or cancelled
            // send must not leave the next flush thinking this card still
            // grows — it would overwrite the finalized slice.
            {
                if let Some(mut card) = cards.card(session_id).await {
                    card.card_is_live = false;
                    if continues_an_ended_card {
                        // The continuation card is a fresh live card: the
                        // ended attempt's display facts stay with the card the
                        // handoff just finalized (ADR-0059).
                        card.acc.continue_on_new_card();
                    }
                }
            }
            card_is_live = false;
            if supplement_split_requested {
                // Record EVERY queued supplement with its own receipt line, in
                // arrival order: written AFTER the previous card's final build
                // and BEFORE the continuation's, so they ride the continuation
                // only. The per-entry flag keeps a retried flush from doubling
                // them.
                push_queued_receipts(cards, session_id).await;
            }
            // Stage the finalized body's Rendered Cursor before its PATCH; only
            // the confirmed write drains it — and only while this exact stage is
            // still the staged one (review #569). A slice that is not PATCHed
            // stages nothing.
            let stage = if should_patch {
                Some(
                    stage_rendered_cursor(
                        cards,
                        session_id,
                        Some(&card_id),
                        &finalized.cursor,
                        finalized.gap.as_ref(),
                        finalized.rendered_endings.clone(),
                        finalized.rendered_compactions.clone(),
                    )
                    .await,
                )
            } else {
                None
            };
            let watermark = if should_patch {
                staged_watermark_id(cards, session_id).await
            } else {
                None
            };
            let delivered = if should_patch {
                let stage = stage.expect("a PATCHed slice stages its cursor");
                match cards.feishu.update_message(&card_id, &finalized.card).await {
                    Ok(()) => {
                        // Accepted NOW: advance the finalized body's cursor, gap
                        // and endings' shown bits in ONE synchronous write, before
                        // any await (ADR-0080). The staged confirmation below is
                        // refused as stale — this write stamped itself newest (issue
                        // #1186) — so no older stage can move the record back.
                        cards.chains.advance_cursor_and_gap(
                            session_id,
                            &card_id,
                            &finalized.cursor,
                            finalized.gap.as_ref().map(|gap| (&gap.frontier, gap.complete)),
                            &finalized.rendered_endings,
                            &finalized.rendered_compactions,
                        );
                        wrote = true;
                        true
                    }
                    Err(e) => {
                        let content_rejected = is_card_content_rejected(&e);
                        log_card_rejection(
                            cards,
                            session_id,
                            &e,
                            &refusal_transition("finalized", &e),
                            &finalized.card,
                            slice_from,
                            finalized.end,
                        )
                        .await;
                        if content_rejected {
                            if matches!(
                                advance_card_fallback(cards, session_id).await,
                                FallbackAdvance::RetryFenced
                            ) {
                                // The finalized slice never reached Feishu: restore it
                                // and re-send it fenced on the same card, instead of
                                // losing it to a rejection that would repeat verbatim.
                                {
                                    if let Some(mut card) = cards.card(session_id).await
                                        && card.acc.restore_render_boundary(slice_from, slice_to)
                                    {
                                        card.card_is_live = true;
                                        card_is_live = true;
                                    }
                                }
                                // This stage never landed and can never confirm —
                                // the fenced rebuild stages its own — so drop it
                                // rather than let it linger (issue #671, ticket
                                // #672).
                                discard_staged_cursor(cards, session_id, stage).await;
                                continue;
                            }
                            // The fenced retry was rejected too. Abandon the
                            // finalized slice, not the chain (issue #886): the
                            // outgoing card keeps its last delivered body, and
                            // the continuation carries later content (and the
                            // visible marker) instead of the rest of the Turn
                            // going dark. A terminal ending still lands there.
                            note_cursor_write_failure(
                                cards,
                                session_id,
                                Some(&card_id),
                                &finalized,
                                &e,
                                stage,
                            )
                            .await;
                            tracing::warn!(
                                "Card content fallback: fenced retry refused too (Fenced -> Suspended); abandoning finalized slice {slice_from}..{} for {session_id}",
                                finalized.end
                            );
                            // Do NOT release the record before the abandonment
                            // is secured: if the slice grew in flight the
                            // check below declines it, and a released record
                            // would leave the reap nothing to reconcile.
                            if matches!(split_policy, SplitPolicy::Allow)
                                && abandon_rejected_payload(
                                    cards,
                                    session_id,
                                    slice_from,
                                    finalized.end,
                                    finalized.slice,
                                )
                                .await
                            {
                                // The continuation create re-points the record;
                                // a crash before it leaves the old card's
                                // record intact.
                                continue;
                            }
                            // Nothing to skip (the shell itself, or a slice
                            // that grew while the write was in flight). Keep
                            // the conservative refusal, and REWIND the
                            // boundary the finalized build advanced: the next
                            // flush must re-render what no card ever received.
                            {
                                if let Some(mut card) = cards.card(session_id).await {
                                    card.acc.restore_render_boundary(slice_from, finalized.end);
                                }
                            }
                            release_spent(cards, session_id).await;
                            cards
                                .card_handles
                                .lock()
                                .await
                                .record(&card_id, &finalized.card, Vec::new());
                            set_ending_write(cards, session_id, super::state::EndingWrite::Failed).await;
                            return FlushOutcome::Refused;
                        }
                        // A finalized prefix refused by the frequency limit is
                        // proven unsent, so claim it (#1201, #1208). Claiming
                        // over a typed form parks the retry until the answer
                        // (ADR-0116, #917). Register the card BEFORE the claim:
                        // the registration awaits, the claim does not, so a
                        // cancellation can never leave a parked entry with no
                        // id to release.
                        let hold = replaced_card_shows_typed_answer(cards, session_id).await;
                        park_held_prefix(cards, session_id, &card_id, hold).await;
                        let owed =
                            claim_rate_limited_unsent(cards, &card_id, &finalized.card, true, hold, &e);
                        note_cursor_write_failure(cards, session_id, Some(&card_id), &finalized, &e, stage)
                            .await;
                        // The delivery layer's own split (ADR-0067): a
                        // recoverable failure — or a rate limit this flush has
                        // just queued — stays owed a retry and counts as
                        // accepted; anything else is a permanent refusal.
                        if owed || e.is_recoverable_card_write() {
                            wrote = true;
                        } else {
                            refused = true;
                        }
                        false
                    }
                }
            } else {
                false
            };
            // The ending write is settled — delivered, or permanently refused:
            // a terminal record may go once nothing is pending.
            release_spent(cards, session_id).await;
            cards
                .card_handles
                .lock()
                .await
                .record(&card_id, &finalized.card, Vec::new());
            // The finalized body the card now carries (or is owed) is what the
            // render gate must compare against.
            if should_patch && !refused {
                // The finalized prefix renders NO tail, so its body carries no
                // block: landing it settles no arrival (issue #1103 — the
                // blocks are the continuation's).
                advance_sent_signatures(cards, session_id, &card_id, &sent_sigs).await;
            }
            if delivered {
                // The fenced fallback covered THIS payload only (issue #886).
                reset_card_fallback(cards, session_id).await;
                // The confirmed PATCH carries this body's Rendered Cursor
                // (spec #561): advance the chain's record — only while the
                // exact stage this write carried is still the staged one.
                if let Some(stage) = stage {
                    confirm_staged_cursor(
                        cards,
                        session_id,
                        &card_id,
                        None,
                        stage,
                        &finalized.rendered_endings,
                        &finalized.rendered_compactions,
                    )
                    .await;
                }
                // The finalized PATCH delivered this slice's entries; with no
                // split queued the mark is fully user-visible, so it may drain
                // (a queued split's 承接 line still owes the continuation send
                // — the drain helper holds it back).
                drain_wake_watermark(cards, session_id, watermark).await;
            }
            // The finalized prefix's PATCH is NOT this flush's terminal carrier
            // (spec #602 review, finding B): a split is queued, so the terminal
            // slice lives on the continuation create below — that create (or
            // the no-reachable-target dead end) records `ending_write`, never
            // this prefix. Recording the prefix here would mark its `Delivered`
            // as terminal even when the continuation never runs, firing the
            // notice though the tail never reached Feishu (#607).
            continue;
        }

        // The tracked card is a FINALIZED slice: the chain continues on a NEW
        // card. Either split already advanced `render_from` past the finalized
        // content — a size split inside `build_card_with_info`, a supplement
        // split in `build_finalized_handoff` — so this card renders only the
        // delta after it (the receipts included), never the prior content
        // again.
        //
        // Where it goes: the newest queued split's message, else the chain's
        // own reply target, else — a top-level Wake continuation armed after a
        // restart, which has no user message to reply to — the Chat the card
        // was sent to. Only when neither is known does the chain stop: nothing
        // can reach a card that answers nowhere.
        let (reply_to, fallback_chat) = {
            let card = cards.card(session_id).await;
            match pending_split.last() {
                // A supplement split anchors its chain at the NEWEST
                // supplement: one continuation serves the whole queued batch.
                Some(split) => (Some(split.reply_to.clone()), None),
                None => (
                    card.as_ref()
                        .and_then(|card| card.acc.reply_to_message_id().map(str::to_string)),
                    card.as_ref().and_then(|card| card.fallback_chat.clone()),
                ),
            }
        };
        if reply_to.is_none() && fallback_chat.is_none() {
            // Nothing can reach a card: no continuation is attempted, so no
            // cursor is staged. Whatever this flush already wrote keeps its
            // outcome; without one, the payload stays owed in the accumulator.
            // The terminal slice this flush built is the continuation's, and it
            // never landed — so the ending write is Failed, suppressing the
            // notice rather than standing on the finalized prefix's delivered
            // PATCH (spec #602 review, finding B; #607).
            set_ending_write(cards, session_id, super::state::EndingWrite::Failed).await;
            return flush_outcome(wrote, refused);
        }
        // Stage this continuation body's Rendered Cursor before the create:
        // creates are never outbox-retried, so only this send's own Ok drains
        // it (the new card's id is attached after `track_live_card`) — and only
        // while this exact stage is still the staged one (review #569).
        let stage = stage_rendered_cursor(
            cards,
            session_id,
            None,
            &built.cursor,
            built.gap.as_ref(),
            built.rendered_endings.clone(),
            built.rendered_compactions.clone(),
        )
        .await;
        let watermark = staged_watermark_id(cards, session_id).await;
        // Close the window around a create that carries the tail (issue #1103).
        // An intermediate `built.full` slice renders no tail — its success must
        // not close a window the tail-carrying create still needs.
        let arrival_was_open = carries_question && arrival.close();
        let sent = match (reply_to.as_deref(), fallback_chat.as_deref()) {
            (Some(reply_to), _) => cards.feishu.reply_card(reply_to, &built.card).await,
            (None, Some(chat)) => cards.feishu.send_card("chat_id", chat, &built.card).await,
            (None, None) => unreachable!("checked above"),
        };
        match sent {
            Ok(new_id) => {
                // The create is accepted. Its keys are written by
                // `track_continuation_card` below, in the SAME one write as the
                // record re-point and the confirmed cursor — so a crash can
                // never leave the mark apart from the cursor it was confirmed
                // with (issue #671, ticket #672).
                //
                wrote = true;
                {
                    if let Some(mut card) = cards.card(session_id).await {
                        // This continuation create is the flush's terminal
                        // carrier only when no further slice is owed (spec #602
                        // review, finding B): a create that is itself over the
                        // budget (`built.full`) hands the terminal content to a
                        // LATER slice, so its delivery must NOT read Delivered.
                        // The next slice's send overwrites this; if the flush
                        // stops here, `Failed` suppresses the notice over a tail
                        // that never landed (#607).
                        card.acc.set_ending_write(if built.full {
                            super::state::EndingWrite::Failed
                        } else {
                            super::state::EndingWrite::Delivered
                        });
                        card.card_message_id = Some(new_id.clone());
                        // A new card starts from the plain renderer: the fenced
                        // fallback covered the outgoing card's payload, not
                        // this one (issue #886). Its delivery also clears the
                        // abandonment budget.
                        card.acc.reset_card_fallback();
                        card.acc.clear_card_abandonments();
                        // A continuation that fits becomes the live card; one
                        // that is itself over the budget stays finalized and
                        // loops for the next slice.
                        card.card_is_live = !built.full;
                        if !pending_split.is_empty() {
                            // The continuation is the chain's new anchor: a
                            // later size split (and the group completion
                            // notice) continues from the newest supplement. The
                            // queue is served — its receipts are on the card —
                            // so a later supplement starts a fresh one.
                            if let Some(newest) = pending_split.last() {
                                card.acc.set_reply_target(Some(newest.reply_to.clone()));
                            }
                            card.pending_split.clear();
                        }
                    }
                }
                card_is_live = !built.full;
                // The chain continues on a new card: its durable record
                // follows it, re-pointed AND carrying the confirmed create's
                // Rendered Cursor in ONE record write (spec #561, review
                // #569). No predecessor is collected — the split above
                // finalized the outgoing card itself — and a crash right after
                // Feishu accepted the create can never leave the record naming
                // this card with the predecessor's frontier.
                Turn::track_continuation_card(
                    cards,
                    session_id,
                    &new_id,
                    stage,
                    &built.rendered_endings,
                    &built.rendered_compactions,
                )
                .await;
                // The continuation takes the blocks over from the finalized
                // slice it follows (its spans are the tail this card renders).
                cards
                    .card_handles
                    .lock()
                    .await
                    .record(&new_id, &built.card, rendered);
                // The new card carries this body: the render gate's signature
                // cache follows the card it now describes.
                advance_sent_signatures(cards, session_id, &new_id, &sent_sigs).await;
                // The send delivered the 承接 line (or the size-split slice):
                // the staged Wake Watermark is user-visible now (ADR-0061).
                drain_wake_watermark(cards, session_id, watermark).await;
                if !built.full {
                    return flush_outcome(wrote, refused);
                }
                // The continuation is itself over the limit → loop for the
                // next slice's card.
            }
            Err(e) => {
                arrival.refused(&e, arrival_was_open);
                let content_rejected = is_card_content_rejected(&e);
                log_card_rejection(
                    cards,
                    session_id,
                    &e,
                    &refusal_transition("continuation", &e),
                    &built.card,
                    slice_from,
                    built.end,
                )
                .await;
                // The create reached no card and is never retried: its staged
                // cursor is dropped (a fenced retry rebuilds and re-stages).
                note_cursor_write_failure(cards, session_id, None, &built, &e, stage).await;
                let retry_fenced = content_rejected
                    && matches!(
                        advance_card_fallback(cards, session_id).await,
                        FallbackAdvance::RetryFenced
                    );
                if retry_fenced {
                    // The failed send's slice reached no card, but its build
                    // already advanced `render_from` past it: restore the
                    // boundary so the retry re-renders the SAME slice instead
                    // of silently skipping it. The equality check keeps a
                    // boundary moved elsewhere (defensive; the card-write lock
                    // serializes flushes) from being rewound. The retry
                    // overwrites the Failed mark on its next send.
                    if let Some(mut card) = cards.card(session_id).await {
                        card.acc.set_ending_write(super::state::EndingWrite::Failed);
                        card.acc.restore_render_boundary(slice_from, slice_to);
                    }
                    // This failed create's stage can never confirm — the fenced
                    // rebuild stages its own — so drop it (issue #671, ticket
                    // #672).
                    discard_staged_cursor(cards, session_id, stage).await;
                    continue;
                }
                if content_rejected
                    && matches!(split_policy, SplitPolicy::Allow)
                    && abandon_rejected_payload(cards, session_id, slice_from, built.end, built.slice).await
                {
                    // The fenced retry was refused too: abandon the slice and
                    // let the chain continue on the next slice's card (issue
                    // #886) instead of leaving the rest of the Turn invisible.
                    continue;
                }
                // A create is never outbox-retried (ADR-0067), so a failed one
                // proves no write landed here: the slice stays owed to a later
                // flush, never accepted (review, PR #595).
                if let Some(mut card) = cards.card(session_id).await {
                    // The continuation create reached no card: the terminal
                    // slice never landed, so the notice must be suppressed
                    // (#607).
                    card.acc.set_ending_write(super::state::EndingWrite::Failed);
                    card.acc.restore_render_boundary(slice_from, slice_to);
                }
                return flush_outcome(wrote, refused);
            }
        }
    }
    flush_outcome(wrote, refused)
}

/// Write one receipt line (and any skill warning lines / folds) per queued
/// supplement that does not have one yet, in arrival order. Exactly once per
/// supplement: the per-entry flag travels with the queue, so a flush retried
/// after a failed continuation send re-applies nothing — and a supplement
/// queued after that attempt still gets its content.
async fn push_queued_receipts(cards: &CardsHandle, session_id: &str) {
    let Some(mut card) = cards.card(session_id).await else {
        return;
    };
    for i in 0..card.pending_split.len() {
        if card.pending_split[i].receipt_pushed {
            continue;
        }
        let kind = card.pending_split[i].kind;
        let line = card.pending_split[i].line.clone();
        let key = line.as_ref().map(|line| line.at);
        card.acc.push_receipt_at(key, kind.receipt());
        let skill_display = card.pending_split[i].skill_display.clone();
        card.acc.push_skill_display_at(key, &skill_display);
        if kind == SplitKind::Residual {
            // The neutral residual floor fires at most once per request (spec
            // #602, ticket #606): mark the chain the moment its receipt is
            // written, so a later pass over further late content cannot post a
            // second neutral card. The split itself may still be owed (a failed
            // create is retried by a later flush), so the mark never drops the
            // content it announced.
            card.acc.mark_residual_card_posted();
        }
        if let Some((wake, created_ms)) = line.as_ref().and_then(|line| line.wake.as_ref()) {
            // The 承接 line announces this Wake's completion and hands its work
            // to the continuation card: mark both, so the merged-path entry (a
            // Wake that resumes an already-live card) cannot double it, and a
            // later tail past the Wake still splits (ADR-0059) instead of
            // resuming the continuation in place. The announcement also stages
            // the durable Wake Watermark, which advances only when this line's
            // card actually sends (ADR-0061).
            card.acc.announce_wake(wake, *created_ms);
            card.acc.hand_over_wake(wake);
        }
        card.pending_split[i].receipt_pushed = true;
    }
}

/// The stage generation of the session's staged Wake Watermark, when one is
/// staged: what its drain must match (spec #561, review #569), so a watermark
/// staged after a write is never drained by it.
async fn staged_watermark_id(cards: &CardsHandle, session_id: &str) -> Option<u64> {
    cards
        .card(session_id)
        .await
        .and_then(|card| card.acc.pending_watermark_id())
}

/// Persist the chain's staged Wake Watermark (ADR-0061) after a card write
/// delivered it. A queued split keeps the mark staged: its 承接 line still
/// owes its own send, and until that lands the covered Wake is not
/// user-visible, so a crash here must leave it unannounced for the next
/// restart. The staged value is cleared only on a successful drain. The
/// projections' confirmed creates drain through this same choke point (spec
/// #561, ticket #566), so a Wake their successor rendered cannot be
/// re-announced by a later recordless Fresh post. `expected` is the stage the
/// delivered write carried: a watermark staged since is left untouched
/// (review #569).
pub(crate) async fn drain_wake_watermark(cards: &CardsHandle, session_id: &str, expected: Option<u64>) {
    drain_staged_watermark(cards, session_id, None, expected).await;
}

/// [`drain_wake_watermark`] scoped to the armed successor's chain identity
/// (spec #561, review #569): after a projection's atomic takeover a fresh Turn
/// can still replace the session before this runs — its staged watermark is
/// its own chain's, so only the armed accumulator's is ever drained.
pub(crate) async fn drain_armed_watermark(
    cards: &CardsHandle,
    session_id: &str,
    chain_id: u64,
    expected: Option<u64>,
) {
    drain_staged_watermark(cards, session_id, Some(chain_id), expected).await;
}

/// The shared drain body: take the exact staged Wake Watermark a delivered
/// write carried and persist it — optionally only while the session is still
/// `chain_id`'s (spec #561, review #569).
async fn drain_staged_watermark(
    cards: &CardsHandle,
    session_id: &str,
    chain_id: Option<u64>,
    expected: Option<u64>,
) {
    let Some(mut card) = cards.card(session_id).await else {
        return;
    };
    if chain_id.is_some_and(|chain_id| card.chain_id() != chain_id) {
        return;
    }
    if !card.pending_split.is_empty() {
        return;
    }
    // The delivered write's own stage drains even when a newer mark has
    // been staged since: a durable announcement is never lost to a later
    // stage (review #569). The take and the durable write share ONE critical
    // section, and `ChainRecords::advance` is monotonic by `created_ms`, so
    // even a stale drain could never move the mark backwards.
    let Some(staged) = expected.and_then(|expected| card.acc.take_staged_watermark(expected)) else {
        return;
    };
    cards
        .chains
        .advance(session_id, &staged.wake_id, staged.created_ms);
}

#[cfg(test)]
mod tests {
    //! Card-content rejection recovery (`230099`): Feishu refuses to compile a
    //! card whose markdown it cannot parse (a model-written Feishu tag), whose
    //! table budget is blown, or whose image key is invalid. The rejection is
    //! deterministic — resending the same JSON fails on every future flush, which
    //! silently freezes the turn's card. The flush must recognize the typed error,
    //! degrade every model-markdown element to a code fence (the one form the
    //! parser accepts unconditionally), and retry the same slice once.

    use std::sync::Arc;

    use super::{
        drain_wake_watermark, ending_write_for_patch, note_arrival_failure, note_cursor_write_failure,
        park_held_prefix, refusal_transition, release_held_prefix, staged_watermark_id,
    };
    use crate::backend::runs::{RunKey, TaskEnding, TaskEndingClass, TaskEndingState, TaskRunIdentity};
    use crate::bridge::chain::EndingKey;
    use crate::bridge::test_support::*;
    use crate::bridge::turn::Turn;
    use crate::bridge::turn::state::{CardFallback, CardSession, EndingWrite, StreamAccumulator};
    use crate::feishu::card::CardState;

    /// The refusal log names what happened (issue #1103): the frequency limit
    /// says "nothing written" — it is retryable, never "permanent" — while a
    /// content rejection still names the fenced fallback and any other refusal
    /// stays permanent.
    #[test]
    fn a_refused_write_logs_its_own_transition() {
        let rate = crate::error::BridgeError::FeishuRateLimited {
            code: 230429,
            detail: "update error 230429".into(),
        };
        assert_eq!(refusal_transition("", &rate), "rate limited; nothing written");
        assert_eq!(
            refusal_transition("finalized", &rate),
            "finalized rate limited; nothing written"
        );
        let content = crate::error::BridgeError::CardContentRejected {
            code: 230099,
            detail: "refused".into(),
        };
        assert_eq!(
            refusal_transition("", &content),
            "content refused; fallback None/Fenced -> Fenced/Suspended"
        );
        let permanent = crate::error::BridgeError::Feishu("update error 230002: message not found".into());
        assert_eq!(
            refusal_transition("continuation", &permanent),
            "continuation permanent refusal; fallback unchanged"
        );
    }

    /// A delivered body that carries the question settles the arrival retry in
    /// the write's own `Ok` arm (issue #1103, gate round 3): as soon as the card
    /// shows the box the freeze is back, so no cancellation between the PATCH and
    /// its bookkeeping can leave the freeze lifted over visible text.
    #[tokio::test]
    async fn a_delivered_body_that_carries_the_block_settles_the_arrival() {
        let (app, _platform) = app_with_live_card("streaming").await;
        let cards = app.cards_handle();
        let request = crate::backend::types::QuestionRequest {
            id: "que_settle".into(),
            session_id: "ses_test".into(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "备注?".into(),
                header: "备注".into(),
                kind: crate::backend::types::FormFieldKind::String,
                custom: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(
            Turn::add_question(
                &cards,
                "ses_test",
                &request,
                "/work",
                &crate::bridge::question::QuestionPaint::blank(1),
                None,
            )
            .await
        );
        let freeze_armed = || {
            let cards = cards.clone();
            async move { !cards.card("ses_test").await.unwrap().acc.awaits_typed_answer() }
        };
        assert!(freeze_armed().await, "the insert arms the arrival retry");
        Turn::flush_card(&cards, "ses_test").await;
        assert!(
            !freeze_armed().await,
            "the delivered body carried the block, so the freeze is back"
        );
    }

    /// Only a refusal that PROVES nothing was written may re-open the window
    /// (issue #1103): the allow-list is the flush's own refusal surface, and
    /// everything else may have landed the body.
    #[test]
    fn only_a_definite_refusal_proves_nothing_was_written() {
        use crate::error::BridgeError;
        let definite = [
            BridgeError::CardContentRejected {
                code: 230099,
                detail: "refused".into(),
            },
            BridgeError::FeishuRateLimited {
                code: 230429,
                detail: "update error 230429".into(),
            },
            BridgeError::Feishu("update error 230002: message not found".into()),
            BridgeError::FeishuHttp {
                status: 400,
                detail: "bad request".into(),
            },
            // A 429 at the transport layer is the same refusal: not applied.
            BridgeError::FeishuHttp {
                status: 429,
                detail: "proxy rate limit".into(),
            },
        ];
        for error in definite {
            assert!(
                super::refusal_proves_nothing_written(&error),
                "a definite refusal may retry: {error}"
            );
        }
        let ambiguous = [
            BridgeError::FeishuParse("parse update message response: EOF".into()),
            BridgeError::Io(std::io::Error::other("connection reset")),
            BridgeError::FeishuHttp {
                status: 503,
                detail: "unavailable".into(),
            },
            BridgeError::FeishuHttp {
                status: 408,
                detail: "timeout".into(),
            },
            // The PATCH can be APPLIED while its 200 body fails to parse: a
            // parse error proves nothing, so it must not re-open the window.
            BridgeError::Json(serde_json::from_str::<u8>("applied").unwrap_err()),
        ];
        for error in ambiguous {
            assert!(
                !super::refusal_proves_nothing_written(&error),
                "an ambiguous failure closes the freeze instead: {error}"
            );
        }
    }

    /// A write closes the window before it starts, and a refusal that proves
    /// nothing was written re-opens it (issue #1103).
    #[test]
    fn a_definite_refusal_reopens_the_arrival_window() {
        use crate::bridge::turn::state::now_ms;
        use crate::error::BridgeError;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let rate = BridgeError::FeishuRateLimited {
            code: 230429,
            detail: "update error 230429".into(),
        };
        let deadline = AtomicU64::new(now_ms() + 60_000);
        let open = AtomicBool::new(true);

        let was_open = super::close_arrival_window(&open);
        assert!(was_open, "the write finds the window open");
        assert!(!open.load(Ordering::Relaxed), "and closes it before writing");

        note_arrival_failure(&open, &deadline, &rate, was_open);
        assert!(open.load(Ordering::Relaxed), "a definite refusal re-opens it");
    }

    /// An ambiguous failure leaves the window closed, because the body may have
    /// landed: the freeze must stay engaged over a box the card could show
    /// (issue #1103). A body this build could not parse is one of those.
    #[test]
    fn an_ambiguous_failure_leaves_the_arrival_window_closed() {
        use crate::bridge::turn::state::now_ms;
        use crate::error::BridgeError;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

        let deadline = AtomicU64::new(now_ms() + 60_000);
        for error in [
            BridgeError::Io(std::io::Error::other("connection reset")),
            BridgeError::FeishuHttp {
                status: 408,
                detail: "timeout".into(),
            },
            BridgeError::FeishuHttp {
                status: 503,
                detail: "unavailable".into(),
            },
            BridgeError::FeishuParse("parse update message response: EOF".into()),
        ] {
            let open = AtomicBool::new(true);
            let was_open = super::close_arrival_window(&open);
            note_arrival_failure(&open, &deadline, &error, was_open);
            assert!(
                !open.load(Ordering::Relaxed),
                "an ambiguous failure keeps the freeze engaged: {error}"
            );
        }
    }

    /// The run one test's synthetic retirement belongs to (ADR-0080).
    fn run(call_id: &str) -> RunKey {
        RunKey {
            key: call_id.to_string(),
            call_id: Some(call_id.to_string()),
            shell_id: None,
            child_id: Some("ses_child".to_string()),
            job_id: None,
            wake_id: None,
        }
    }

    /// A just-derived **Task Ending** (ADR-0080), recorded durably so a
    /// confirmation has a bit to flip.
    fn owed_ending(class: TaskEndingClass) -> TaskEnding {
        TaskEnding {
            class,
            state: TaskEndingState::Owed,
            finished_at: Some(2_000),
            evidence: None,
            identity: TaskRunIdentity::default(),
        }
    }

    /// The staged `(run, class)` pair a body rendering `call_id`'s ending
    /// claims (ADR-0080).
    fn staged(call_id: &str, class: TaskEndingClass) -> EndingKey {
        (run(call_id), class)
    }

    /// The markdown content of the first body element.
    fn first_markdown(card: &serde_json::Value) -> String {
        card["body"]["elements"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// Every card the platform was asked to send, in call order.
    async fn sent_cards(platform: &RecordingPlatform) -> Vec<serde_json::Value> {
        platform
            .calls
            .lock()
            .await
            .iter()
            .filter_map(|c| match c {
                PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
                _ => None,
            })
            .collect()
    }

    /// Seed a live card whose text holds a construct Feishu refuses (a bare
    /// Feishu tag) and the in-flight guard.
    async fn seed_live_card(app: &Arc<App>, text: &str) {
        let mut acc = StreamAccumulator::new("回合");
        acc.set_card_state(CardState::Streaming);
        acc.push_text(text);
        acc.set_reply_target(Some("msg_1".into()));
        app.cards
            .insert("ses_test", CardSession::new(acc, Some("om_live".into())))
            .await;
        app.inflight.lock().await.insert("ses_test".to_string());
    }

    /// A test app with `ses_test` seeded, plus its recording platform.
    async fn app_with_session() -> (Arc<App>, Arc<RecordingPlatform>) {
        let _wd = test_work_dir();
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(&dir.path().join("sessions.json"));
        let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
        seed_session(&app, "ses_test", "/work").await;
        (app, platform)
    }

    /// The same, with a live card carrying `text` and the in-flight guard.
    async fn app_with_live_card(text: &str) -> (Arc<App>, Arc<RecordingPlatform>) {
        let (app, platform) = app_with_session().await;
        seed_live_card(&app, text).await;
        (app, platform)
    }

    /// Gate round 3: the parked id is registered BEFORE the claim. The
    /// registration awaits and the claim does not, so a flush cancelled at that
    /// await leaves an id a later flush can release — never a held queue entry
    /// nobody can name.
    #[tokio::test]
    async fn a_parked_id_is_registered_before_the_claim_and_released_later() {
        let (app, _platform) = app_with_live_card("").await;
        let cards = app.cards_handle();
        // Simulate the cancellation: the registration lands, the claim does not.
        park_held_prefix(&cards, "ses_test", "om_live", true).await;
        assert!(
            cards
                .card("ses_test")
                .await
                .expect("the session's card")
                .held_prefixes
                .iter()
                .any(|id| id == "om_live"),
            "the cancelled flush left the card nameable"
        );
        release_held_prefix(&cards, "ses_test").await;
        assert!(
            cards
                .card("ses_test")
                .await
                .expect("the session's card")
                .held_prefixes
                .is_empty(),
            "a later clean flush clears the registration"
        );
    }

    /// Issue #1201's interleaving: a forced drain (a WS reconnect) can deliver
    /// the claimed terminal body between the claim and the flush's ending read.
    /// The payload's own failure memory must still answer for its sequence —
    /// otherwise the ending reads `Failed` even though the body landed,
    /// suppressing the notice and discarding the staged cursor.
    #[tokio::test]
    async fn a_claimed_terminal_write_delivered_before_the_ending_read_still_reads_owed() {
        let (app, platform) = app_with_session().await;
        let cards = app.cards_handle();
        let delivery = cards.feishu.delivery();
        let card = serde_json::json!({ "body": "terminal" });

        platform.fail_update(UpdateFailure::RateLimited, 1);
        assert!(cards.feishu.update_message("om_live", &card).await.is_err());
        let seq = delivery
            .owe_rate_limited_write("om_live", &card)
            .expect("the terminal body is claimed as owed");

        // The reconnect drain delivers it while the flush is still between the
        // claim and its ending read.
        delivery.drain_pending_card_updates(true).await;
        assert!(delivery.card_write_delivered("om_live", seq));

        assert_eq!(
            ending_write_for_patch(&cards, "om_live", &card, false, false),
            EndingWrite::Owed(seq),
            "the delivered claim still answers for its own sequence (the notice gate resolves it to Delivered)"
        );
    }

    /// A `230099` rejection flips the turn to the fenced fallback and the SAME
    /// slice is re-sent fenced — the card recovers instead of freezing.
    #[tokio::test]
    async fn a_rejected_card_update_is_retried_fenced() {
        let (app, platform) = app_with_live_card("回答 <number_tag> 里。").await;
        platform.fail_update(UpdateFailure::ContentRefused, 1);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        let updates = patches_to(&platform, "om_live").await;
        assert_eq!(
            updates.len(),
            2,
            "the rejected attempt and the fenced retry: {updates:?}"
        );
        assert!(
            first_markdown(&updates[0]).contains("&#60;number_tag>"),
            "the first attempt is the plain sanitized render: {}",
            updates[0]
        );
        let retry = first_markdown(&updates[1]);
        assert!(
            retry.starts_with("```") && retry.contains("<number_tag>"),
            "the retry fences the model markdown: {retry}"
        );
        let card = app.cards.card("ses_test").await.unwrap();
        assert_eq!(
            card.acc.card_fallback(),
            CardFallback::None,
            "a delivered fenced write resets the fallback: it covered ONE payload, not the turn (#886)"
        );
    }

    /// A rejection on the FINALIZED patch (the live slice overflowed and was
    /// finalized in place) must restore the slice and re-send it fenced on the
    /// same card — not lose it to a continuation that starts after it.
    #[tokio::test]
    async fn a_rejected_finalized_update_is_re_sent_fenced_on_the_same_card() {
        let (app, platform) = app_with_session().await;

        // Two exactly-full text slices: the first build fills the card and
        // finalizes it (advancing `render_from` to the second slice).
        let max = crate::feishu::card::MAX_CARD_TEXT_CHARS;
        let slice = |i: usize| format!("【S{i:02}】{}", "长".repeat(max - 5));
        let mut acc = StreamAccumulator::new("回合");
        acc.set_card_state(CardState::Streaming);
        acc.push_text(&slice(0));
        acc.push_text(&slice(1));
        acc.set_reply_target(Some("msg_1".into()));
        app.cards
            .insert("ses_test", CardSession::new(acc, Some("om_live".into())))
            .await;
        app.inflight.lock().await.insert("ses_test".to_string());
        platform.fail_update(UpdateFailure::ContentRefused, 1);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        let updates = patches_to(&platform, "om_live").await;
        assert_eq!(
            updates.len(),
            2,
            "the rejected finalize and its fenced re-send: {updates:?}"
        );
        assert!(
            !first_markdown(&updates[0]).starts_with("```"),
            "the first finalize is the plain render"
        );
        assert!(
            first_markdown(&updates[1]).starts_with("```"),
            "the re-send fences the slice: {}",
            updates[1]
        );
        // The second slice continues on a new card, as a normal full-slice flush.
        let continuation = platform
            .calls
            .lock()
            .await
            .iter()
            .find_map(|c| match c {
                PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
                _ => None,
            })
            .expect("the remainder continues on a new card");
        assert!(
            continuation.to_string().contains("【S01】"),
            "the continuation carries the second slice: {continuation}"
        );
    }

    /// The finalized prefix's fenced retry can be refused too (issue #886): the
    /// chain continues on a new card with the visible marker instead of
    /// suspending, and the second slice still follows.
    #[tokio::test]
    async fn a_second_rejection_of_the_finalized_update_continues_on_a_new_card() {
        let (app, platform) = app_with_session().await;
        let max = crate::feishu::card::MAX_CARD_TEXT_CHARS;
        let slice = |i: usize| format!("【S{i:02}】{}", "长".repeat(max - 5));
        let mut acc = StreamAccumulator::new("回合");
        acc.set_card_state(CardState::Streaming);
        acc.push_text(&slice(0));
        acc.push_text(&slice(1));
        acc.set_reply_target(Some("msg_1".into()));
        app.cards
            .insert("ses_test", CardSession::new(acc, Some("om_live".into())))
            .await;
        app.inflight.lock().await.insert("ses_test".to_string());
        platform.fail_update(UpdateFailure::ContentRefused, 2);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        assert_eq!(
            patches_to(&platform, "om_live").await.len(),
            2,
            "the finalized attempt and its fenced retry only"
        );
        let continuation = sent_cards(&platform)
            .await
            .pop()
            .expect("the refused prefix continues on a new card");
        assert!(
            card_text(&continuation).contains("部分内容未能显示"),
            "the continuation names the dropped prefix: {continuation}"
        );
        assert!(
            !Turn::card_is_suspended(&app.cards_handle(), "ses_test").await,
            "a refused finalized prefix never suspends the turn's card"
        );
    }

    /// The refused prefix's record survives until the continuation create
    /// re-points it (issue #886 review): a crash or a declined abandonment
    /// between the two must leave the reap a card to reconcile.
    #[tokio::test]
    async fn a_refused_prefix_keeps_its_record_until_the_continuation_lands() {
        let (app, platform) = app_with_session().await;
        let max = crate::feishu::card::MAX_CARD_TEXT_CHARS;
        let slice = |i: usize| format!("【S{i:02}】{}", "长".repeat(max - 5));
        let mut acc = StreamAccumulator::new("回合");
        acc.set_card_state(CardState::Streaming);
        acc.push_text(&slice(0));
        acc.push_text(&slice(1));
        acc.set_reply_target(Some("msg_1".into()));
        acc.set_cola_message_id("msg_1");
        app.cards
            .insert("ses_test", CardSession::new(acc, Some("om_live".into())))
            .await;
        app.inflight.lock().await.insert("ses_test".to_string());
        app.cards_handle().chains.track(
            "ses_test",
            "om_live",
            crate::backend::MessageId::new("msg_1"),
            Some(1_000),
            Some("/work"),
            None,
        );
        platform.fail_update(UpdateFailure::ContentRefused, 2);
        let (entered, release) = platform.pause("reply", "msg_1");

        let flush = tokio::spawn({
            let cards = app.cards_handle();
            async move { Turn::flush_card(&cards, "ses_test").await }
        });
        entered.notified().await;
        // The old card's record is still there while the continuation create is
        // parked: the abandon did not release it.
        let record = app
            .cards_handle()
            .chains
            .get("ses_test")
            .expect("the refused prefix keeps its record until the create lands");
        assert_eq!(record.card_message_id, "om_live");

        release.notify_one();
        flush.await.unwrap();
        let record = app
            .cards_handle()
            .chains
            .get("ses_test")
            .expect("the continuation re-points the record");
        assert_eq!(record.card_message_id, "msg_reply");
    }

    /// The continuation `reply_card` can be rejected too: its retry re-renders the
    /// same slice fenced and lands.
    #[tokio::test]
    async fn a_rejected_continuation_send_is_retried_fenced() {
        let (app, platform) = app_with_live_card("回答 <number_tag> 里。").await;
        // The tracked card is already finalized, so this flush owes a continuation.
        {
            let mut card = app.cards.card("ses_test").await.unwrap();
            card.card_is_live = false;
            card.acc.set_reply_target(Some("msg_1".into()));
        }
        platform.given_reply_card_outcomes(ReplyOutcome::RejectedRecorded, 1);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        let cards = sent_cards(&platform).await;
        assert_eq!(
            cards.len(),
            2,
            "the rejected send and the fenced retry: {cards:?}"
        );
        assert!(
            cards[1].to_string().contains("```") && cards[1].to_string().contains("<number_tag>"),
            "the retry fences the model markdown: {}",
            cards[1]
        );
        assert_eq!(
            app.cards.card("ses_test").await.unwrap().acc.card_fallback(),
            CardFallback::None,
            "the delivered create resets the fallback for the new card (#886)"
        );
    }

    /// The continuation create's fenced retry can be refused too (issue #886):
    /// the slice is abandoned and the chain continues on the NEXT slice's card
    /// with the visible marker, instead of suspending the turn.
    #[tokio::test]
    async fn a_second_rejection_of_the_continuation_send_continues_on_the_next_slice() {
        let (app, platform) = app_with_live_card("回答 <number_tag> 里。").await;
        {
            let mut card = app.cards.card("ses_test").await.unwrap();
            card.card_is_live = false;
            card.acc.set_reply_target(Some("msg_1".into()));
        }
        platform.given_reply_card_outcomes(ReplyOutcome::RejectedRecorded, 2);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        let cards = sent_cards(&platform).await;
        assert_eq!(
            cards.len(),
            3,
            "the rejected create, its fenced retry, then the next slice: {cards:?}"
        );
        assert!(
            cards[1].to_string().contains("```"),
            "the retry fences the model markdown: {}",
            cards[1]
        );
        assert!(
            card_text(&cards[2]).contains("部分内容未能显示"),
            "the next slice's card names the dropped content: {}",
            cards[2]
        );
        assert!(
            !card_text(&cards[2]).contains("<number_tag>"),
            "the refused content is not re-rendered on the next card: {}",
            cards[2]
        );
        assert!(
            !Turn::card_is_suspended(&app.cards_handle(), "ses_test").await,
            "a refused continuation never suspends the turn's card"
        );
    }

    /// A terminal ending Feishu refuses twice is abandoned with its slice, not
    /// suppressed (issue #886): the chain continues on a NEW card that carries
    /// the ending, so the completion notice still has a delivered terminal
    /// write to gate on. The old record is re-pointed to the continuation.
    #[tokio::test]
    async fn a_refused_terminal_ending_continues_on_a_new_card() {
        let (app, platform) = app_with_live_card("回答 <number_tag> 里。").await;
        {
            let mut card = app.cards.card("ses_test").await.unwrap();
            let acc = &mut card.acc;
            acc.set_card_state(CardState::Done);
            // The Turn's own message scopes the durable record a continuation
            // re-points (`track_continuation_card`).
            acc.set_cola_message_id("msg_1");
        }
        app.cards_handle().chains.track(
            "ses_test",
            "om_live",
            crate::backend::MessageId::new("msg_1"),
            Some(1_000),
            Some("/work"),
            None,
        );
        platform.fail_update(UpdateFailure::ContentRefused, 2);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        assert_eq!(
            patches_to(&platform, "om_live").await.len(),
            2,
            "the plain attempt and the fenced one only"
        );
        // The ending is not suppressed: the continuation carries it, so the
        // completion notice has a delivered terminal write to gate on.
        let continuation = sent_cards(&platform)
            .await
            .pop()
            .expect("the refused ending continues on a new card");
        assert!(
            card_text(&continuation).contains("部分内容未能显示"),
            "the continuation names the dropped content: {continuation}"
        );
        assert!(
            app.cards_handle().chains.get("ses_test").is_some(),
            "the ending's record follows the continuation"
        );
        let card = app.cards.card("ses_test").await.unwrap();
        assert_eq!(
            card.card_message_id.as_deref(),
            Some("msg_reply"),
            "the continuation is the tracked card"
        );
        assert_eq!(
            card.acc.ending_write(),
            EndingWrite::Delivered,
            "the continuation delivered the terminal slice"
        );
        assert_eq!(
            card.acc.card_fallback(),
            CardFallback::None,
            "the new card starts from the plain renderer"
        );
    }

    /// Two rejections in one flush abandon the PAYLOAD, not the card (issue
    /// #886): the refused slice is skipped with a visible marker and the chain
    /// continues on a NEW card, so the rest of the Turn stays visible and its
    /// ending has a card to land on. The tracked card keeps its last delivered
    /// body, and a later flush writes the new card, not the refused one.
    #[tokio::test]
    async fn a_second_rejection_continues_on_a_new_card() {
        let (app, platform) = app_with_live_card("回答 <number_tag> 里。").await;
        platform.fail_update(UpdateFailure::ContentRefused, 2);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;
        assert_eq!(
            patches_to(&platform, "om_live").await.len(),
            2,
            "the plain attempt and the fenced one only"
        );
        let continuation = sent_cards(&platform)
            .await
            .pop()
            .expect("the refused payload continues on a new card");
        assert!(
            card_text(&continuation).contains("部分内容未能显示"),
            "the continuation names the dropped content: {continuation}"
        );
        {
            let card = app.cards.card("ses_test").await.unwrap();
            assert_eq!(
                card.card_message_id.as_deref(),
                Some("msg_reply"),
                "the continuation is the tracked card"
            );
            assert_eq!(
                card.acc.card_fallback(),
                CardFallback::None,
                "the new card starts from the plain renderer"
            );
        }
        assert!(
            !Turn::card_is_suspended(&app.cards_handle(), "ses_test").await,
            "a refused payload never suspends the turn's card"
        );

        // A later flush writes the continuation; the refused card is left as
        // it was, with its last delivered body.
        Turn::flush_card(&app.cards_handle(), "ses_test").await;
        assert_eq!(
            patches_to(&platform, "om_live").await.len(),
            2,
            "the refused card is not PATCHed again"
        );
        assert_eq!(
            patches_to(&platform, "msg_reply").await.len(),
            1,
            "the continuation receives the later flush"
        );
    }

    /// A card whose SHELL is refused has nothing to skip, so it keeps the
    /// conservative refusal — but not permanently (issue #886): the next flush
    /// retries from a clean fallback instead of staying suspended forever.
    #[tokio::test]
    async fn a_shell_refusal_is_retried_on_a_later_flush() {
        let (app, platform) = app_with_session().await;
        {
            let mut acc = StreamAccumulator::new("回合");
            acc.set_card_state(CardState::Streaming);
            acc.set_reply_target(Some("msg_1".into()));
            app.cards
                .insert("ses_test", CardSession::new(acc, Some("om_live".into())))
                .await;
        }
        platform.fail_update(UpdateFailure::ContentRefused, 2);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;
        assert_eq!(
            patches_to(&platform, "om_live").await.len(),
            2,
            "the plain attempt and the fenced one only"
        );
        assert!(
            Turn::card_is_suspended(&app.cards_handle(), "ses_test").await,
            "nothing was skipped, so the card keeps the conservative refusal"
        );

        // The next flush starts from `None` and tries again (the refusal
        // counter is spent): the card is not dead for the rest of the Turn.
        Turn::flush_card(&app.cards_handle(), "ses_test").await;
        assert_eq!(
            patches_to(&platform, "om_live").await.len(),
            3,
            "a suspended card is retried, never refused forever"
        );
    }

    /// A refused slice's cursor is never confirmed (issue #886 review): the
    /// continuation starts after it, and the durable record carries the
    /// continuation's cursor — not the refused text's frontier.
    #[tokio::test]
    async fn an_abandoned_slice_does_not_confirm_its_cursor() {
        let (app, platform) = app_with_live_card("回答 <number_tag> 里。").await;
        {
            let mut card = app.cards.card("ses_test").await.unwrap();
            card.acc.set_cola_message_id("msg_1");
        }
        platform.fail_update(UpdateFailure::ContentRefused, 2);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        let record = app
            .cards_handle()
            .chains
            .get("ses_test")
            .expect("the continuation re-points the record");
        assert_eq!(record.card_message_id, "msg_reply");
        let cursor = app.cards_handle().chains.cursor("ses_test");
        assert!(
            cursor.and_then(|cursor| cursor.frontier).is_none(),
            "the refused text's frontier is not marked delivered"
        );
    }

    /// A streaming chunk can merge into an EXISTING timeline entry while the
    /// refused PATCH is in flight, so `timeline_len` does not change (issue
    /// #886). The abandon must see that growth and keep the slice for the next
    /// flush instead of skipping content Feishu never attempted.
    #[tokio::test]
    async fn a_slice_that_grew_in_flight_is_not_skipped() {
        let (app, _platform) = app_with_session().await;
        {
            let mut acc = StreamAccumulator::new("回合");
            acc.set_card_state(CardState::Streaming);
            // The same part start keys both chunks, so the second MERGES into
            // the first entry instead of adding one.
            acc.push_text_at(Some(1_000), "回答");
            acc.set_reply_target(Some("msg_1".into()));
            app.cards
                .insert("ses_test", CardSession::new(acc, Some("om_live".into())))
                .await;
        }
        let cards = app.cards_handle();
        let built = {
            let mut card = cards.card("ses_test").await.unwrap();
            card.acc.build_card_with_info()
        };
        {
            let mut card = cards.card("ses_test").await.unwrap();
            card.acc.push_text_at(Some(1_000), " 新到的内容。");
            assert_eq!(
                card.acc.timeline_len(),
                built.end,
                "the chunk merged into the same entry"
            );
        }

        let skipped = super::abandon_rejected_payload(&cards, "ses_test", 0, built.end, built.slice).await;
        assert!(!skipped, "content that arrived in flight is never dropped unseen");
        let card = cards.card("ses_test").await.unwrap();
        assert_eq!(
            card.acc.render_from(),
            0,
            "the boundary did not move past the grown entry"
        );
        assert!(
            !card.acc.has_receipt_prefix("⚠️ 部分内容未能显示"),
            "no abandonment marker is left when nothing was abandoned"
        );
    }

    /// The rejection log's metrics are measured on the REAL payload (issue
    /// #886): nested panels, buttons and images all count.
    #[test]
    fn the_rejection_metrics_count_every_nested_element() {
        let card = serde_json::json!({
            "header": { "title": { "tag": "markdown", "content": "hi" } },
            "body": { "elements": [
                { "tag": "collapsible_panel", "elements": [
                    { "tag": "markdown", "content": "a" },
                    { "tag": "img", "img_key": "k" }
                ]},
                { "tag": "button" }
            ]}
        });
        let (bytes, components) = super::card_payload_metrics(&card);
        assert_eq!(components, 5, "every tagged element counts: {card}");
        assert_eq!(bytes, serde_json::to_string(&card).unwrap().len());
    }

    /// The production rejection WARN carries the payload's exact metrics and
    /// the fallback transition (issue #886): a test that only checked the
    /// helper would pass with the log call removed.
    #[tokio::test]
    async fn the_rejection_warn_records_the_payload_and_transition() {
        let (app, platform) = app_with_live_card("回答 <number_tag> 里。").await;
        platform.fail_update(UpdateFailure::ContentRefused, 2);

        let (_, logs) = capture_logs(async {
            Turn::flush_card(&app.cards_handle(), "ses_test").await;
        })
        .await;

        let first = assert_line_level(&logs, "Card update failed", "WARN");
        assert!(
            first.contains("components") && first.contains("bytes"),
            "the WARN carries the payload's exact size: {first}"
        );
        assert!(
            first.contains("fallback Some(None)"),
            "the first attempt records the pre-fallback state: {first}"
        );
        assert!(
            logs.contains("fallback Some(Fenced)"),
            "the fenced retry records its own state:\n{logs}"
        );
        assert!(
            logs.contains("Fenced -> Suspended"),
            "the abandoned payload records the transition:\n{logs}"
        );
    }

    /// The budget is enforced by the FLUSH, not just the counter (issue #886
    /// review): two abandoned slices, then the third refusal stops instead of
    /// posting another warning card.
    #[tokio::test]
    async fn the_flush_stops_after_the_abandonment_budget() {
        let (app, platform) = app_with_live_card("回答 <number_tag> 里。").await;
        // The old card's plain + fenced attempt.
        platform.fail_update(UpdateFailure::ContentRefused, 2);
        // Two abandoned continuations, each refused plain and fenced.
        platform.given_reply_card_outcomes(ReplyOutcome::RejectedRecorded, 4);

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        assert_eq!(
            patches_to(&platform, "om_live").await.len(),
            2,
            "the old card's plain attempt and its fenced retry only"
        );
        assert_eq!(
            sent_cards(&platform).await.len(),
            4,
            "two continuations, each refused plain and fenced; no third"
        );
        assert!(
            Turn::card_is_suspended(&app.cards_handle(), "ses_test").await,
            "the exhausted budget keeps the conservative refusal"
        );
    }

    /// The abandonment budget bounds the continuation cards a broken card can
    /// post (issue #886); a delivered write restores it.
    #[test]
    fn the_abandonment_budget_bounds_the_continuation_cards() {
        let mut acc = StreamAccumulator::new("回合");
        assert!(acc.note_card_abandonment());
        assert!(acc.note_card_abandonment());
        assert!(
            !acc.note_card_abandonment(),
            "a broken shell cannot spam a new card every flush"
        );
        acc.clear_card_abandonments();
        assert!(
            acc.note_card_abandonment(),
            "a delivered write restores the budget"
        );
    }

    /// The Wake Watermark drain names the exact stage the delivered write
    /// carried (spec #561, review #569): a watermark staged after that write is
    /// left for its own confirmation, so a durable announcement never runs
    /// ahead of the card that shows it.
    #[tokio::test]
    async fn the_watermark_drain_names_the_delivered_write_stage() {
        let (app, _platform) = app_with_session().await;
        let cards = app.cards_handle();
        Turn::seed_card(&cards, "ses_test", Some("om_live")).await;

        // A read stages the Wake Watermark while the write is in flight.
        {
            let mut card = cards.card("ses_test").await.expect("the seeded card");
            assert!(card.acc.announce_wake("wake_1", 1_000));
        }
        let staged = staged_watermark_id(&cards, "ses_test")
            .await
            .expect("a staged watermark");

        // A confirmation for a write that carried no watermark — or an earlier
        // stage — must not drain it.
        drain_wake_watermark(&cards, "ses_test", None).await;
        assert_eq!(
            cards.chains.announced("ses_test"),
            None,
            "a write with no staged watermark drains nothing"
        );
        drain_wake_watermark(&cards, "ses_test", Some(staged.wrapping_add(1))).await;
        assert_eq!(
            cards.chains.announced("ses_test"),
            None,
            "a superseded stage is left for its own confirmation"
        );

        // The write that carried it drains it exactly once.
        drain_wake_watermark(&cards, "ses_test", Some(staged)).await;
        assert_eq!(
            cards.chains.announced("ses_test").map(|mark| mark.created_ms),
            Some(1_000),
            "the matching stage drains"
        );
        drain_wake_watermark(&cards, "ses_test", Some(staged)).await;
        assert_eq!(
            cards.chains.announced("ses_test").map(|mark| mark.created_ms),
            Some(1_000),
            "a drained stage never advances twice"
        );
    }

    /// A delivered stage still drains after a NEWER Wake Watermark is staged
    /// (spec #561, review #569): the durable announcement must not be lost
    /// when the mark advances while the delivered write's drain is in flight.
    #[tokio::test]
    async fn a_delivered_watermark_drains_though_a_newer_stage_replaced_it() {
        let (app, _platform) = app_with_session().await;
        let cards = app.cards_handle();
        Turn::seed_card(&cards, "ses_test", Some("om_live")).await;

        {
            let mut card = cards.card("ses_test").await.expect("the seeded card");
            assert!(card.acc.announce_wake("wake_1", 1_000));
        }
        let delivered = staged_watermark_id(&cards, "ses_test")
            .await
            .expect("a staged watermark");
        // A newer Wake stages while the delivered write's drain has not run.
        {
            let mut card = cards.card("ses_test").await.expect("the seeded card");
            assert!(card.acc.announce_wake("wake_2", 2_000));
        }

        // The delivered write's own stage drains: its mark is persisted even
        // though the newer stage now rides the accumulator.
        drain_wake_watermark(&cards, "ses_test", Some(delivered)).await;
        assert_eq!(
            cards.chains.announced("ses_test").map(|mark| mark.created_ms),
            Some(1_000),
            "the delivered stage persists despite the newer one"
        );
        let newer = staged_watermark_id(&cards, "ses_test")
            .await
            .expect("the newer stage stays staged for its own drain");
        drain_wake_watermark(&cards, "ses_test", Some(newer)).await;
        assert_eq!(
            cards.chains.announced("ses_test").map(|mark| mark.created_ms),
            Some(2_000),
            "the newer stage then advances the mark"
        );
    }

    /// A newer cached repaint succeeds before the failure note runs (spec
    /// #561, review #569): its success must never confirm the OLDER failed
    /// write's stage — the repaint's body may omit that write's delta, and a
    /// restart would then skip content that never reached a card.
    #[tokio::test]
    async fn a_newer_repaint_never_confirms_an_older_failed_stages_cursor() {
        use crate::backend::MessageId;
        use crate::bridge::chain::{CursorFrontier, CursorPartKind, RenderedCursor, cursor_prefix_digest};
        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        cards.chains.track(
            "ses_test",
            "om_live",
            MessageId::new("msg_cola_anchor"),
            Some(1_000),
            None,
            None,
        );
        let built = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.build_card_with_info()
        };
        // The write fails recoverably: the payload is owed...
        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &built.card)
            .await
            .expect_err("the transport failure");
        // ...and a NEWER cached repaint — a different, older body that may omit
        // this write's delta — succeeds before the failure note runs.
        let repaint = serde_json::json!({ "schema": "2.0", "header": { "title": "repaint" } });
        cards
            .feishu
            .update_message("om_live", &repaint)
            .await
            .expect("the repaint lands");
        assert_eq!(
            cards.feishu.delivery().settled_card_write_delivered("om_live"),
            Some(true),
            "the newest write settled delivered"
        );

        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_2000"),
                part_index: 0,
                kind: CursorPartKind::Text,
                started_at: Some(2_000),
                delivered_chars: "回答".chars().count(),
                prefix_digest: Some(cursor_prefix_digest("回答")),
            }),
            live_calls: Default::default(),
        };
        let stage = Turn::stage_cursor(&cards, "ses_test", Some("om_live"), &cursor).await;
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &built, &error, stage).await;

        assert_eq!(
            cards.chains.cursor("ses_test"),
            None,
            "a newer repaint's success never confirms the older failed write's cursor"
        );
    }

    /// A failure note whose payload the drain delivered before the note looked
    /// up its sequence must CONFIRM the staged cursor, not discard it (spec
    /// #561, review #569): the write reached the card, so the durable cursor
    /// must cover it — a crash before another confirmed flush would otherwise
    /// repeat content the card already shows.
    #[tokio::test]
    async fn a_failure_note_after_the_drain_delivered_confirms_the_stage() {
        use crate::backend::MessageId;
        use crate::bridge::chain::{CursorFrontier, CursorPartKind, RenderedCursor, cursor_prefix_digest};
        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        cards.chains.track(
            "ses_test",
            "om_live",
            MessageId::new("msg_cola_anchor"),
            Some(1_000),
            None,
            None,
        );
        let built = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.build_card_with_info()
        };
        // The write fails recoverably: the payload is owed...
        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &built.card)
            .await
            .expect_err("the transport failure");
        assert!(
            cards.feishu.delivery().has_pending_card_update("om_live"),
            "a recoverable failure leaves the payload owed"
        );
        // ...and the drain delivers it before the failure note runs.
        cards.feishu.delivery().drain_pending_card_updates(true).await;
        assert!(!cards.feishu.delivery().has_pending_card_update("om_live"));
        assert_eq!(
            cards.feishu.delivery().settled_card_write_delivered("om_live"),
            Some(true),
            "the settled write delivered"
        );

        let cursor = RenderedCursor {
            frontier: Some(CursorFrontier {
                message_id: MessageId::new("msg_a_2000"),
                part_index: 0,
                kind: CursorPartKind::Text,
                started_at: Some(2_000),
                delivered_chars: "回答".chars().count(),
                prefix_digest: Some(cursor_prefix_digest("回答")),
            }),
            live_calls: Default::default(),
        };
        let stage = Turn::stage_cursor(&cards, "ses_test", Some("om_live"), &cursor).await;
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &built, &error, stage).await;

        assert_eq!(
            cards.chains.cursor("ses_test"),
            Some(cursor),
            "the drain-delivered write advances the staged cursor"
        );
        assert_eq!(
            Turn::staged_cursor(&cards, "ses_test").await,
            None,
            "the stage was consumed exactly once"
        );
    }

    /// Issue #671 / ticket #672 (CI gate): a body's endings are mirrored on the
    /// Chain Record, so a stage the cap evicts before its queued payload
    /// delivers still flips their shown bits once that payload lands — the
    /// durable fact is never lost to the eviction.
    #[tokio::test]
    async fn an_evicted_stage_still_records_its_owed_endings_on_delivery() {
        use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding, TaskKind};

        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        cards
            .chains
            .record_ending("ses_test", &run("call_1"), owed_ending(TaskEndingClass::Evidence));

        // The body renders a synthetic retirement, so it claims the entry's key.
        let built = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_ledger_entry_at(
                None,
                TaskCompletionEntry {
                    kind: TaskKind::Subagent,
                    label: Some("review the diff".into()),
                    id: Some("ses_child".into()),
                    started_at: Some(1_000),
                    finished_at: Some(2_000),
                    ending: TaskEnding::RuntimeEnded,
                    output: None,
                },
                Some(staged("call_1", TaskEndingClass::Evidence)),
            );
            card.acc.build_card_with_info()
        };
        assert_eq!(
            built.rendered_endings,
            vec![staged("call_1", TaskEndingClass::Evidence)],
            "the body claims the ending it rendered"
        );
        let stage = super::stage_rendered_cursor(
            &cards,
            "ses_test",
            Some("om_live"),
            &built.cursor,
            built.gap.as_ref(),
            built.rendered_endings.clone(),
            built.rendered_compactions.clone(),
        )
        .await;

        // Its PATCH fails recoverably: the payload is queued and the keys are
        // mirrored outside the stage.
        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &built.card)
            .await
            .expect_err("the transport failure");
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &built, &error, stage).await;
        assert!(
            !cards
                .chains
                .ending_shown("ses_test", &run("call_1"), TaskEndingClass::Evidence),
            "nothing is shown while the payload is owed"
        );

        // The cap evicts the stage before its payload delivers: the keys
        // survive only in the accumulator's owed mirror.
        super::discard_staged_cursor(&cards, "ses_test", stage).await;

        // Feishu returns: the drain delivers the queued payload, and the
        // reconcile records the keys from the mirror even though the stage is
        // gone.
        platform.clear_fail_update();
        cards.feishu.delivery().drain_pending_card_updates(true).await;
        crate::bridge::turn::reconcile_staged_cursors(&cards).await;

        assert!(
            cards
                .chains
                .ending_shown("ses_test", &run("call_1"), TaskEndingClass::Evidence),
            "an evicted stage's ending is still shown on delivery"
        );
        // The live chain's gate takes the delivered endings too, so a chain that
        // SEEDED before this delivery was observed cannot re-plan the entry.
        let card = cards.card("ses_test").await.expect("the live card");
        assert!(
            card.acc
                .ending_announced(&run("call_1"), TaskEndingClass::Evidence),
            "the delivered endings reach the live accumulator's gate"
        );
    }

    /// Issue #1049: a confirmed card write records the Compaction revision it
    /// showed — the body's own `rendered_compactions`, carried through the same
    /// one confirmation as its endings — and a write that never confirms records
    /// nothing, so the revision stays owed and retryable.
    #[tokio::test]
    async fn a_confirmed_compaction_revision_is_recorded_and_a_refused_one_is_not() {
        use crate::backend::{CompactionReason, CompactionStatus, MessageId};

        let (app, _platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        let fact = crate::backend::Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Auto,
            summary: "保留了结论。".into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let built = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(
                Some(1_500),
                crate::bridge::turn::timeline::PartSource::at(MessageId::new("msg_comp"), 0),
                &fact,
            );
            card.acc.build_card_with_info()
        };
        assert_eq!(built.rendered_compactions.len(), 1, "the body shows the row");
        assert!(
            cards.chains.delivered_compactions("ses_test").is_empty(),
            "building the body delivers nothing"
        );

        super::commit_delivered_slice(&cards, "ses_test", "om_live", &built);
        let recorded = cards.chains.delivered_compactions("ses_test");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].status, CompactionStatus::Completed);
        assert_eq!(
            recorded[0].digest,
            crate::feishu::card::compaction::revision_digest(&fact),
            "the delivered revision is the row's own rendering identity"
        );
    }

    /// Issue #1049: a recoverably refused write records nothing, and the
    /// revision stays owed until the queued retry actually delivers and the
    /// staged cursor's confirmation records it.
    #[tokio::test]
    async fn a_refused_compaction_write_stays_owed_until_the_retry_lands() {
        use crate::backend::{CompactionReason, CompactionStatus, MessageId};

        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        let fact = crate::backend::Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Auto,
            summary: "保留了结论。".into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let built = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(
                Some(1_500),
                crate::bridge::turn::timeline::PartSource::at(MessageId::new("msg_comp"), 0),
                &fact,
            );
            card.acc.build_card_with_info()
        };
        let stage = super::stage_rendered_cursor(
            &cards,
            "ses_test",
            Some("om_live"),
            &built.cursor,
            built.gap.as_ref(),
            built.rendered_endings.clone(),
            built.rendered_compactions.clone(),
        )
        .await;

        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &built.card)
            .await
            .expect_err("the transport failure");
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &built, &error, stage).await;
        assert!(
            cards.chains.delivered_compactions("ses_test").is_empty(),
            "a refused write records nothing, so the revision stays owed"
        );

        platform.clear_fail_update();
        cards.feishu.delivery().drain_pending_card_updates(true).await;
        crate::bridge::turn::reconcile_staged_cursors(&cards).await;
        let recorded = cards.chains.delivered_compactions("ses_test");
        assert_eq!(recorded.len(), 1, "the retry's delivery records the revision");
        assert_eq!(
            recorded[0].digest,
            crate::feishu::card::compaction::revision_digest(&fact)
        );
    }

    /// Issue #1049, adversarial review: a parked split prefix carries the
    /// confirmed `running` row, while the successor's delivered body records
    /// the terminal revision. When the parked prefix finally drains, its late
    /// confirmation must not regress the record back to `running` — otherwise
    /// the terminal revision is owed (and rendered) again on a later card.
    #[tokio::test]
    async fn a_parked_prefix_never_regresses_the_terminals_recorded_revision() {
        use crate::backend::{CompactionReason, CompactionStatus, MessageId};

        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        let source = crate::bridge::turn::timeline::PartSource::at(MessageId::new("msg_comp"), 0);
        let running = crate::backend::Compaction {
            status: CompactionStatus::Running,
            reason: CompactionReason::Auto,
            summary: String::new(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let terminal = crate::backend::Compaction {
            status: CompactionStatus::Completed,
            summary: "保留了结论。".into(),
            ..running.clone()
        };
        // The prefix body shows the running row, and its write is refused
        // recoverably: the stage is parked on the pending payload.
        let prefix = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(Some(1_500), source.clone(), &running);
            card.acc.build_card_with_info()
        };
        let stage = super::stage_rendered_cursor(
            &cards,
            "ses_test",
            Some("om_live"),
            &prefix.cursor,
            prefix.gap.as_ref(),
            prefix.rendered_endings.clone(),
            prefix.rendered_compactions.clone(),
        )
        .await;
        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &prefix.card)
            .await
            .expect_err("the transport failure");
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &prefix, &error, stage).await;

        // The successor's body shows the terminal row and its write lands,
        // recording the terminal revision.
        let successor = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(Some(1_500), source, &terminal);
            card.acc.build_card_with_info()
        };
        super::commit_delivered_slice(&cards, "ses_test", "om_live", &successor);
        assert_eq!(
            cards.chains.delivered_compactions("ses_test")[0].status,
            CompactionStatus::Completed,
            "the successor recorded the terminal revision"
        );

        // The parked prefix now drains; its older confirmation must not win.
        platform.clear_fail_update();
        cards.feishu.delivery().drain_pending_card_updates(true).await;
        crate::bridge::turn::reconcile_staged_cursors(&cards).await;
        let recorded = cards.chains.delivered_compactions("ses_test");
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].status,
            CompactionStatus::Completed,
            "a late running confirmation never regresses the terminal revision"
        );
        assert_eq!(
            recorded[0].digest,
            crate::feishu::card::compaction::revision_digest(&terminal)
        );
    }

    /// Issue #1049, Codex gate: a terminal revision A queued on a split prefix,
    /// a newer terminal revision B confirmed on the successor, then A's queued
    /// write landing — A is superseded and must not overwrite B, or the next
    /// read would re-owe B and render it again.
    #[tokio::test]
    async fn a_late_terminal_prefix_never_overwrites_the_successors_terminal() {
        use crate::backend::{CompactionReason, CompactionStatus, MessageId};

        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        cards.chains.track(
            "ses_test",
            "om_live",
            MessageId::new("msg_anchor"),
            Some(1_000),
            None,
            None,
        );
        let source = crate::bridge::turn::timeline::PartSource::at(MessageId::new("msg_comp"), 0);
        let fact = |summary: &str| crate::backend::Compaction {
            status: CompactionStatus::Completed,
            reason: CompactionReason::Auto,
            summary: summary.into(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let older = fact("旧的摘要。");
        let newer = fact("新的摘要。");

        // The prefix body shows the OLDER terminal revision and is queued.
        let prefix = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(Some(1_500), source.clone(), &older);
            card.acc.build_card_with_info()
        };
        let stage = super::stage_rendered_cursor(
            &cards,
            "ses_test",
            Some("om_live"),
            &prefix.cursor,
            prefix.gap.as_ref(),
            prefix.rendered_endings.clone(),
            prefix.rendered_compactions.clone(),
        )
        .await;
        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &prefix.card)
            .await
            .expect_err("the transport failure");
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &prefix, &error, stage).await;

        // The successor shows the NEWER terminal revision and lands first.
        let successor = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(Some(1_500), source, &newer);
            card.acc.build_card_with_info()
        };
        super::commit_delivered_slice(&cards, "ses_test", "om_live", &successor);
        assert_eq!(
            cards.chains.delivered_compactions("ses_test")[0].digest,
            crate::feishu::card::compaction::revision_digest(&newer)
        );

        // The parked prefix now drains: its superseded older revision must not
        // overwrite the newer one.
        platform.clear_fail_update();
        cards.feishu.delivery().drain_pending_card_updates(true).await;
        crate::bridge::turn::reconcile_staged_cursors(&cards).await;
        let recorded = cards.chains.delivered_compactions("ses_test");
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].digest,
            crate::feishu::card::compaction::revision_digest(&newer),
            "a late older terminal never overwrites the successor's terminal"
        );
    }

    /// Issue #1049, acceptance criterion 3: a PERMANENTLY refused terminal
    /// write never records the revision. The durable record keeps the last
    /// confirmed `running` revision, so a later card owes the terminal — the
    /// gate's permanently-refused case, distinct from the queued retry.
    #[tokio::test]
    async fn a_permanently_refused_terminal_write_leaves_the_revision_owed() {
        use crate::backend::{CompactionReason, CompactionStatus, MessageId};

        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        cards.chains.track(
            "ses_test",
            "om_live",
            MessageId::new("msg_anchor"),
            Some(1_000),
            None,
            None,
        );
        let source = crate::bridge::turn::timeline::PartSource::at(MessageId::new("msg_comp"), 0);
        let running = crate::backend::Compaction {
            status: CompactionStatus::Running,
            reason: CompactionReason::Auto,
            summary: String::new(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let terminal = crate::backend::Compaction {
            status: CompactionStatus::Completed,
            summary: "保留了结论。".into(),
            ..running.clone()
        };
        let first = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(Some(1_500), source.clone(), &running);
            card.acc.build_card_with_info()
        };
        super::commit_delivered_slice(&cards, "ses_test", "om_live", &first);

        // The terminal body's write is refused permanently (not a content
        // rejection, no queued retry).
        let second = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(Some(1_500), source, &terminal);
            card.acc.build_card_with_info()
        };
        let stage = super::stage_rendered_cursor(
            &cards,
            "ses_test",
            Some("om_live"),
            &second.cursor,
            second.gap.as_ref(),
            second.rendered_endings.clone(),
            second.rendered_compactions.clone(),
        )
        .await;
        platform.fail_update(UpdateFailure::Permanent, 1);
        let error = cards
            .feishu
            .update_message("om_live", &second.card)
            .await
            .expect_err("the permanent refusal");
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &second, &error, stage).await;

        let recorded = cards.chains.delivered_compactions("ses_test");
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].status,
            CompactionStatus::Running,
            "a permanently refused terminal revision is not recorded as delivered"
        );
        assert_eq!(
            recorded[0].digest,
            crate::feishu::card::compaction::revision_digest(&running),
            "the last confirmed revision remains the owed fact for a later card"
        );
    }

    /// Issue #1049, Codex gate: the cursor stage is capped at four. A queued
    /// compaction PATCH whose stage the cap evicts must still record its
    /// revision when the payload delivers — the owed mirror kept on the Chain
    /// Records carries it, exactly like the endings (ADR-0080, ADR-0122), so a
    /// delivered terminal revision is never re-owed and rendered again.
    #[tokio::test]
    async fn an_evicted_stage_still_records_its_owed_compaction_revision() {
        use crate::backend::{CompactionReason, CompactionStatus, MessageId};

        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        let source = crate::bridge::turn::timeline::PartSource::at(MessageId::new("msg_comp"), 0);
        let running = crate::backend::Compaction {
            status: CompactionStatus::Running,
            reason: CompactionReason::Auto,
            summary: String::new(),
            usage: None,
            error: None,
            recent: String::new(),
        };
        let terminal = crate::backend::Compaction {
            status: CompactionStatus::Completed,
            summary: "保留了结论。".into(),
            ..running.clone()
        };
        // An earlier body confirms the running revision.
        let first = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(Some(1_500), source.clone(), &running);
            card.acc.build_card_with_info()
        };
        super::commit_delivered_slice(&cards, "ses_test", "om_live", &first);
        assert_eq!(
            cards.chains.delivered_compactions("ses_test")[0].status,
            CompactionStatus::Running
        );

        // The terminal body's PATCH fails recoverably and is queued; its
        // stage is then evicted by the four-entry cap.
        let second = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_compaction_at(Some(1_500), source, &terminal);
            card.acc.build_card_with_info()
        };
        let stage = super::stage_rendered_cursor(
            &cards,
            "ses_test",
            Some("om_live"),
            &second.cursor,
            second.gap.as_ref(),
            second.rendered_endings.clone(),
            second.rendered_compactions.clone(),
        )
        .await;
        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &second.card)
            .await
            .expect_err("the transport failure");
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &second, &error, stage).await;
        for _ in 0..4 {
            super::stage_rendered_cursor(
                &cards,
                "ses_test",
                Some("om_live"),
                &crate::bridge::chain::RenderedCursor::default(),
                None,
                Vec::new(),
                Vec::new(),
            )
            .await;
        }
        assert!(
            !cards
                .card("ses_test")
                .await
                .expect("the live card")
                .acc
                .staged_cursor_due()
                .iter()
                .any(|(_, _, due)| due.id == stage.id),
            "the cap evicted the compaction body's stage"
        );

        platform.clear_fail_update();
        cards.feishu.delivery().drain_pending_card_updates(true).await;
        crate::bridge::turn::reconcile_staged_cursors(&cards).await;
        let recorded = cards.chains.delivered_compactions("ses_test");
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].status,
            CompactionStatus::Completed,
            "the owed mirror records the delivered terminal revision despite the eviction"
        );
        assert_eq!(
            recorded[0].digest,
            crate::feishu::card::compaction::revision_digest(&terminal)
        );
    }

    /// Issue #671 / ticket #672 (CI gate): a delivered body's confirmation
    /// whose stage can no longer be taken — a fresh Turn replaced the chain
    /// while the write was in flight — still marks its keys durably AND tells
    /// the replacement chain's gate. Without the gate insert the replacement,
    /// which seeded its marks before the write landed, would re-plan and
    /// re-post the entry.
    #[tokio::test]
    async fn a_confirmation_after_a_replace_still_marks_its_keys() {
        use crate::bridge::turn::state::StagedCursorId;

        let (app, _platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        // The delivered body's stage, on the chain the confirmation will find
        // replaced.
        let stage = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            let id = card.acc.stage_cursor(
                Some("om_live"),
                Default::default(),
                None,
                vec![staged("call_1", TaskEndingClass::Evidence)],
                Vec::new(),
            );
            StagedCursorId {
                id,
                awaiting_seq: None,
            }
        };
        // A fresh Turn replaced the chain before the confirmation ran, seeding
        // an empty durable-mark set.
        let mut fresh = StreamAccumulator::new("回合");
        fresh.set_card_state(CardState::Streaming);
        let replacement = CardSession::new(fresh, Some("om_new".into()));
        let replacement_chain = replacement.chain_id();
        cards.insert("ses_test", replacement).await;

        // The confirmation cannot take the replaced stage, but the body
        // DELIVERED: the bit lands and the replacement's gate is told.
        cards
            .chains
            .record_ending("ses_test", &run("call_1"), owed_ending(TaskEndingClass::Evidence));
        super::confirm_staged_cursor(
            &cards,
            "ses_test",
            "om_live",
            None,
            stage,
            &[staged("call_1", TaskEndingClass::Evidence)],
            &[],
        )
        .await;

        assert!(
            cards
                .chains
                .ending_shown("ses_test", &run("call_1"), TaskEndingClass::Evidence),
            "a replaced chain's delivered endings are still shown"
        );
        let fresh = cards.card("ses_test").await.expect("the replacement session");
        assert_eq!(fresh.chain_id(), replacement_chain);
        assert!(
            fresh
                .acc
                .ending_announced(&run("call_1"), TaskEndingClass::Evidence),
            "the replacement's gate takes the landed endings"
        );
    }

    /// Issue #671 / ticket #672 (CI gate): the reconcile's owed mirror must
    /// reach the chain that is live WHEN the payload delivers, not the one that
    /// was live when the keys were mirrored. A fresh Turn can install its
    /// (empty, seeded) accumulator between the snapshot and the persist; if its
    /// gate is left empty it re-plans and re-posts the entry the delivered body
    /// already showed. This interleaves the eviction and the replacement the
    /// two other tests cover separately.
    #[tokio::test]
    async fn an_owed_delivery_tells_the_chain_installed_meanwhile() {
        use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding, TaskKind};

        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        cards
            .chains
            .record_ending("ses_test", &run("call_1"), owed_ending(TaskEndingClass::Evidence));
        let built = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_ledger_entry_at(
                None,
                TaskCompletionEntry {
                    kind: TaskKind::Subagent,
                    label: Some("review the diff".into()),
                    id: Some("ses_child".into()),
                    started_at: Some(1_000),
                    finished_at: Some(2_000),
                    ending: TaskEnding::RuntimeEnded,
                    output: None,
                },
                Some(staged("call_1", TaskEndingClass::Evidence)),
            );
            card.acc.build_card_with_info()
        };
        let stage = super::stage_rendered_cursor(
            &cards,
            "ses_test",
            Some("om_live"),
            &built.cursor,
            built.gap.as_ref(),
            built.rendered_endings.clone(),
            built.rendered_compactions.clone(),
        )
        .await;
        // A recoverable failure: the payload is queued and the keys are
        // mirrored, then the cap evicts the stage.
        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &built.card)
            .await
            .expect_err("the transport failure");
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &built, &error, stage).await;
        super::discard_staged_cursor(&cards, "ses_test", stage).await;

        // A fresh Turn installs its own accumulator (carrying the owed mirror)
        // and seeds an empty durable-mark set, all before the payload delivers.
        Turn::install_fresh_session(&cards, "ses_test", StreamAccumulator::new("回合")).await;
        let replacement_chain = {
            cards
                .card("ses_test")
                .await
                .expect("the fresh session")
                .chain_id()
        };

        // Delivery arrives: the reconcile records the mark AND tells the chain
        // that is live now.
        platform.clear_fail_update();
        cards.feishu.delivery().drain_pending_card_updates(true).await;
        // A chain committing in THIS window — after the payload delivered but
        // before the reconcile records — must already see the entry's key, or it
        // would render the retirement the delivered card already showed (issue
        // #671, ticket #672).
        assert!(
            crate::bridge::turn::render::Endings::of(&cards, "ses_test")
                .facts()
                .shown_any(&run("call_1")),
            "a delivered owed ending is visible to a commit before the reconcile flips its bit"
        );
        crate::bridge::turn::reconcile_staged_cursors(&cards).await;

        assert!(
            cards
                .chains
                .ending_shown("ses_test", &run("call_1"), TaskEndingClass::Evidence),
            "the delivered ending's bit is flipped"
        );
        let fresh = cards.card("ses_test").await.expect("the fresh session");
        assert_eq!(fresh.chain_id(), replacement_chain);
        assert!(
            fresh
                .acc
                .ending_announced(&run("call_1"), TaskEndingClass::Evidence),
            "the chain installed before the persist takes the delivered endings"
        );
    }

    /// Issue #671 / ticket #672 (CI gate): the owed mirror must survive the
    /// session (and its accumulator) being GONE by the time the failure is
    /// noted. It lives on the Chain Records keyed by the stable card, so the
    /// keys are recorded once the payload delivers even with no accumulator
    /// left to carry them.
    #[tokio::test]
    async fn a_failure_noted_after_the_session_vanished_still_marks_on_delivery() {
        use crate::feishu::card::ledger::{TaskCompletionEntry, TaskEnding, TaskKind};

        let (app, platform) = app_with_live_card("回答。").await;
        let cards = app.cards_handle();
        cards
            .chains
            .record_ending("ses_test", &run("call_1"), owed_ending(TaskEndingClass::Evidence));
        let built = {
            let mut card = cards.card("ses_test").await.expect("the live card");
            card.acc.push_ledger_entry_at(
                None,
                TaskCompletionEntry {
                    kind: TaskKind::Subagent,
                    label: Some("review the diff".into()),
                    id: Some("ses_child".into()),
                    started_at: Some(1_000),
                    finished_at: Some(2_000),
                    ending: TaskEnding::RuntimeEnded,
                    output: None,
                },
                Some(staged("call_1", TaskEndingClass::Evidence)),
            );
            card.acc.build_card_with_info()
        };
        let stage = super::stage_rendered_cursor(
            &cards,
            "ses_test",
            Some("om_live"),
            &built.cursor,
            built.gap.as_ref(),
            built.rendered_endings.clone(),
            built.rendered_compactions.clone(),
        )
        .await;
        platform.fail_update(UpdateFailure::Transport, 1);
        let error = cards
            .feishu
            .update_message("om_live", &built.card)
            .await
            .expect_err("the transport failure");
        // The session is gone before the failure is noted: no accumulator can
        // host the mirror.
        Turn::drop_card(&cards, "ses_test").await;
        note_cursor_write_failure(&cards, "ses_test", Some("om_live"), &built, &error, stage).await;

        // Delivery arrives; the reconcile records the mark even though no
        // accumulator remains.
        platform.clear_fail_update();
        cards.feishu.delivery().drain_pending_card_updates(true).await;
        crate::bridge::turn::reconcile_staged_cursors(&cards).await;

        assert!(
            cards
                .chains
                .ending_shown("ses_test", &run("call_1"), TaskEndingClass::Evidence),
            "a vanished session's delivered ending is still shown"
        );
    }

    /// Finding B (spec #602 review, ticket #607): a size-split terminal flush
    /// whose continuation has NO reachable target (no reply target, no fallback
    /// Chat) records the terminal write as failed — the terminal tail never
    /// reached Feishu, so the notice gate must not read the finalized prefix's
    /// delivered PATCH as acceptance.
    #[tokio::test]
    async fn a_size_split_with_no_reachable_continuation_target_records_failed() {
        let (app, platform) = app_with_session().await;
        let mut acc = StreamAccumulator::new("回合");
        acc.set_card_state(CardState::Streaming);
        acc.push_text(&"很长的回答。".repeat(2000));
        // Deliberately no reply target and no fallback Chat: the continuation
        // cannot be attempted, so the terminal tail never lands.
        let mut session = CardSession::new(acc, Some("om_live".into()));
        session.fallback_chat = None;
        app.cards.insert("ses_test", session).await;
        app.inflight.lock().await.insert("ses_test".to_string());

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        // The prefix was finalized and its PATCH delivered...
        assert!(
            !patches_to(&platform, "om_live").await.is_empty(),
            "the prefix is finalized in place"
        );
        // ...but the terminal tail never landed, so the ending write must not
        // read Delivered.
        let ending = app.cards.card("ses_test").await.unwrap().acc.ending_write();
        assert_eq!(
            ending,
            EndingWrite::Failed,
            "a split with no continuation target never landed the tail"
        );
    }

    /// Finding B (spec #602 review, ticket #607): a size-split chain that needs
    /// more slices than one flush sends stops with the terminal slice still owed
    /// — the last continuation create was itself over the budget, so it must not
    /// read Delivered and the notice must be suppressed.
    #[tokio::test]
    async fn a_size_split_chain_that_stops_mid_way_records_failed() {
        let (app, _platform) = app_with_session().await;
        let mut acc = StreamAccumulator::new("回合");
        acc.set_card_state(CardState::Streaming);
        // Far more content than one flush's MAX_CARD_CHAIN slices can carry.
        acc.push_text(&"很长的回答。".repeat(12000));
        acc.set_reply_target(Some("msg_1".into()));
        app.cards
            .insert("ses_test", CardSession::new(acc, Some("om_live".into())))
            .await;
        app.inflight.lock().await.insert("ses_test".to_string());

        Turn::flush_card(&app.cards_handle(), "ses_test").await;

        let ending = app.cards.card("ses_test").await.unwrap().acc.ending_write();
        assert_eq!(
            ending,
            EndingWrite::Failed,
            "the flush stopped before the terminal slice landed"
        );
    }
}
