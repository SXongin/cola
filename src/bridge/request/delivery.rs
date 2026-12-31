//! The card-delivery helpers (spec #298, ticket C): how a resolved request
//! reaches every card that renders its block — the one resolution seam
//! ([`resolve_blocks`]), the callback-ack settling, and the neutral receipt
//! vocabulary shared by every request kind.

use std::sync::Arc;

use crate::bridge::handler::CardActionResult;
use crate::bridge::handles::{CardsHandle, RequestsHandle};
use crate::bridge::pollers::result_card;
use crate::bridge::turn::Turn;
use crate::feishu::card::budget::SurfaceBudget;
use crate::feishu::card::clip;

use super::flow::RequestFlow;
use super::kind::{InteractionKind, PendingRequest, RequestKind};

/// The budget for one standalone card send (`reply_card`/`send_card`). A card
/// callback runs on a deadline, and the sweep must not hang on a stalled Feishu
/// call either: a timeout is a retry next sweep, exactly like a send error. It
/// matches the companion lane's own send budget.
pub(super) const STANDALONE_SEND_TIMEOUT_MS: u64 = 10_000;

/// Prefix of the receipt left when a click discovers the request was already
/// resolved by another client (a 404 reply): neutral — never claims cola
/// decided. The sweep adopts the same line for a block resolved remotely
/// (#175) while its session's run is still live.
pub(super) const HANDLED_ELSEWHERE_PREFIX: &str = "⏱ 已由其他客户端处理";

/// Prefix of the receipt left when the request vanished together with its
/// session's run: an interrupted execution (a stop, a location eviction, a
/// crash), a server restart, or a run that ended before anyone consumed the
/// request. Neutral too, but it must not claim another client decided — the
/// sweep only uses it when the owning session is provably NOT running
/// (ADR-0059's live predicate, read as `Idle`).
pub(super) const INTERRUPTED_PREFIX: &str = "⏱ 已随会话中断";

/// Receipt prefix for a denied permission or a rejected question.
pub(super) const DENIED_PREFIX: &str = "🚫 已拒绝";

/// Cap for an Interaction Receipt line: a receipt is a one-line residue, not
/// a report.
pub(super) const RECEIPT_MAX_CHARS: usize = 120;

/// Compose one receipt line: `prefix：detail`, clipped to stay a residue. A
/// block with no derivable detail (should not happen for a live block) keeps
/// the bare prefix.
pub(super) fn receipt_line(prefix: &str, detail: &str) -> String {
    if detail.is_empty() {
        prefix.to_string()
    } else {
        clip::clip(&format!("{prefix}：{detail}")).cut(SurfaceBudget::chars(RECEIPT_MAX_CHARS))
    }
}

/// Receipt for a block a click found already resolved elsewhere.
pub(crate) fn handled_elsewhere_receipt(target: &str) -> String {
    receipt_line(HANDLED_ELSEWHERE_PREFIX, target)
}

/// Receipt for a block whose request died with its session's run — nobody
/// answered it.
pub(crate) fn interrupted_receipt(target: &str) -> String {
    receipt_line(INTERRUPTED_PREFIX, target)
}

/// The receipt for a block that vanished without cola deciding: the
/// interrupted line when its owning session's run is over (`dead`), the
/// neutral handled-elsewhere line while the run is still live. One chooser, so
/// the accumulator path and the card-handle path cannot disagree.
pub(crate) fn vanished_receipt(
    session_id: &str,
    target: &str,
    dead: &std::collections::HashSet<String>,
) -> String {
    if dead.contains(session_id) {
        interrupted_receipt(target)
    } else {
        handled_elsewhere_receipt(target)
    }
}

/// Receipt for a denied permission or a rejected question.
pub(super) fn denied_receipt(target: &str) -> String {
    receipt_line(DENIED_PREFIX, target)
}

/// Receipt for a form cancelled through the explicit ACP `cancel` action, which
/// is distinct from a decline.
pub(super) fn cancelled_receipt(target: &str) -> String {
    receipt_line("🚫 已取消", target)
}

/// Send one standalone request card, bounded by [`STANDALONE_SEND_TIMEOUT_MS`].
/// Returns the message id, or `None` on a failed or timed-out send.
pub(super) async fn send_standalone_card(
    platform: &Arc<dyn crate::feishu::Platform>,
    kind_label: &str,
    session_id: &str,
    target: Option<crate::bridge::pollers::CardTarget>,
    card: &serde_json::Value,
) -> Option<String> {
    use crate::bridge::pollers::CardTarget;
    let what = format!("{kind_label} card send on {session_id}");
    let sent = match target {
        Some(CardTarget::ReplyTo(msg_id)) => {
            crate::bridge::bounded_call(
                &what,
                STANDALONE_SEND_TIMEOUT_MS,
                platform.reply_card(&msg_id, card),
            )
            .await
        }
        Some(target @ (CardTarget::Chat(_) | CardTarget::OpenId(_))) => {
            let (receive_id_type, receive_id) = target.send_card_params().expect("chat/open_id target");
            crate::bridge::bounded_call(
                &what,
                STANDALONE_SEND_TIMEOUT_MS,
                platform.send_card(receive_id_type, receive_id, card),
            )
            .await
        }
        None => {
            tracing::warn!("No reply target or chat for {kind_label} on session {session_id}");
            return None;
        }
    };
    match sent {
        Some(Ok(mid)) => Some(mid),
        Some(Err(e)) => {
            tracing::warn!("{kind_label} card send failed on session {session_id}: {e}");
            None
        }
        None => None,
    }
}

/// Apply one capability gate to a question list: the poll listing and the
/// unscoped session-less listing share the same absence check and acceptance
/// rule.
pub(super) async fn list_question_pending(
    mode: crate::backend::QuestionMode,
    questions: impl std::future::Future<
        Output = crate::error::Result<Vec<crate::backend::types::QuestionRequest>>,
    >,
    request_only: bool,
) -> crate::error::Result<Vec<PendingRequest>> {
    if mode.is_absent() {
        return Ok(Vec::new());
    }
    let questions = questions.await?;
    Ok(questions
        .into_iter()
        .filter(|question| {
            mode.accepts(question) && (!request_only || question.is_request() || question.is_directory())
        })
        .map(PendingRequest::Question)
        .collect())
}

/// The listing scopes for one sweep: mapped session directories, plus the
/// empty unscoped lane when needed so a session-less request-scoped
/// elicitation can surface and later be reconciled through the Host main
/// conversation.
pub(super) fn list_scopes(directories: &[String], include_unscoped: bool) -> Vec<String> {
    let mut scopes = directories.to_vec();
    if include_unscoped {
        scopes.push(String::new());
    }
    scopes
}

/// List one scope's pending requests. The empty scope is the unscoped lane for
/// session-less request-scoped questions; other kinds have no unscoped pending
/// surface.
pub(super) async fn list_pending_requests(
    kind: &dyn RequestKind,
    handles: &crate::bridge::handles::FlowHandles,
    dir: &str,
) -> crate::error::Result<Vec<PendingRequest>> {
    if !dir.is_empty() {
        let backend = handles.backend.clone().for_directory(dir);
        return kind.list(&backend).await;
    }
    if kind.interaction_kind() == InteractionKind::Auth {
        return handles
            .backend
            .list_auth_requests(None)
            .await
            .map(|requests| requests.into_iter().map(PendingRequest::Auth).collect());
    }
    if kind.interaction_kind() != InteractionKind::Question {
        return Ok(Vec::new());
    }
    let mode = handles.backend.capabilities().questions;
    list_question_pending(mode, handles.backend.list_questions(None), true).await
}

/// The error-result block, shared by every kind: a red "处理失败" card (kept in
/// place when answered inline), with a toast that explains the failure.
pub(super) fn failed_result_card(inline: bool, body: &str, toast: &str) -> CardActionResult {
    let mut r = result_card("⚠️ 处理失败", "red", body);
    if inline {
        r.card = None;
    }
    r.toast = Some(toast.to_string());
    r
}

/// The neutral result for a request the backend no longer has (404): it was
/// already resolved — by another client, or by a click replayed after a cola
/// restart cleared the in-memory guard. NOT a failure, so it must never render
/// the red failure card. Reuses the stale-card body so both "resolved
/// elsewhere" paths look identical.
pub(super) fn already_handled_result(kind: &str, inline: bool, toast: &str) -> CardActionResult {
    let mut r = CardActionResult {
        card: Some(crate::feishu::card::notify::build_resolved_elsewhere_card(
            kind, "",
        )),
        toast: Some(toast.to_string()),
    };
    if inline {
        r.card = None;
    }
    r
}

/// Where a resolution came from — decides how its cards are settled.
pub(crate) enum Origin<'a> {
    /// A card callback: `clicked` is the message id the callback carried (the
    /// card the Host actually clicked, when the platform supplies it). That
    /// card's edited JSON is the atomic ack (ADR-0038, rule 3), and a
    /// DIFFERENT registered card is patched. Without an id the ack is rebuilt
    /// from the accumulator and NO card is patched — the ack IS the update, so
    /// no PATCH may race behind it.
    Click { clicked: Option<&'a str> },
    /// No callback at all (a command, e.g. `/autoaccept on`): every card that
    /// renders a block is patched eagerly.
    Command,
}

/// How a resolution leaves its residue on the card and in the timeline
/// (ADR-0038, rule 4).
pub(crate) enum Residue<'a> {
    /// One receipt per resolved block, naming that block's own target — a
    /// click on the block's own controls.
    PerBlock(&'a (dyn Fn(&str) -> String + Send + Sync)),
    /// ONE receipt for the whole resolution: a mode change resolves every
    /// pending block at once and reports the mode, not the requests it
    /// swallowed. The rest are dismissed without lines of their own, so a card
    /// never carries the same line twice.
    Single(&'a str),
}

/// Apply one block's residue to the cached card `card_id`: a per-block receipt
/// line, or — for a mode change — the single mode line on the first block that
/// card renders and a plain removal for the rest. `stamped_cards` remembers which
/// cards already carry the mode line. `None` when that card does not render the
/// block.
fn residue_edit(
    handles: &mut crate::bridge::card_handles::CardHandles,
    card_id: &str,
    request_id: &str,
    residue: &Residue<'_>,
    stamped_cards: &mut std::collections::HashSet<String>,
) -> Option<serde_json::Value> {
    match residue {
        Residue::PerBlock(line) => {
            let text = handles.target_of(request_id).map(line)?;
            handles.resolve_on(card_id, request_id, &text)
        }
        Residue::Single(text) => {
            if stamped_cards.contains(card_id) {
                return handles.remove_on(card_id, request_id);
            }
            let card = handles.resolve_on(card_id, request_id, text)?;
            stamped_cards.insert(card_id.to_string());
            Some(card)
        }
    }
}

/// Apply one block's residue to the cached card `card_id` and stack the
/// repainted card into `patches` (one PATCH per card), restamping its header
/// from the accumulator's post-resolution state.
fn repaint_card(
    handles: &mut crate::bridge::card_handles::CardHandles,
    card_id: &str,
    request_id: &str,
    residue: &Residue<'_>,
    stamped_cards: &mut std::collections::HashSet<String>,
    header: Option<&(String, &'static str)>,
    patches: &mut Vec<(String, serde_json::Value)>,
) {
    if let Some(card) = residue_edit(handles, card_id, request_id, residue, stamped_cards) {
        crate::bridge::card_handles::merge_patch(
            patches,
            card_id.to_string(),
            restamped_header(card, header),
        );
    }
}

/// Resolve a set of answered request ids on EVERY surface that renders their
/// blocks (ADR-0038, rule 2) — the one mutation seam, so the accumulator and
/// the card handles cannot drift:
///
/// 1. `sent_cards` forgets them (the poller stops delivering standalone cards).
/// 2. The host accumulator that still carries a block resolves it into its
///    timeline receipt; the next flush (new part, header tick, split)
///    re-renders it in its transcript position.
/// 3. Every card handle that renders one of them gets its cached JSON edited
///    in place — the clicked card's edit becomes the callback ack, and another
///    card's edit is patched eagerly. The registry entry is then dropped, so a
///    resolved block never lingers.
///
/// `origin` decides how the cards are settled and `residue` what each block
/// leaves behind (ADR-0038, rules 3+4). Returns the clicked card's edited
/// JSON, when the click landed on a card carrying one of the blocks.
#[allow(clippy::too_many_arguments)] // the resolution seam: flow + the two handles it settles on + origin/residue
pub(crate) async fn resolve_blocks(
    flow: &RequestFlow,
    cards: &CardsHandle,
    requests: &RequestsHandle,
    host: &Option<String>,
    session_id: &str,
    origin: Origin<'_>,
    ids: &[String],
    residue: Residue<'_>,
) -> Option<serde_json::Value> {
    // A companion is a transcript artifact of a pending request: every
    // resolution path forgets it, so a later click cannot use it as proof for a
    // request it no longer belongs to (ADR-0102).
    for id in ids {
        flow.surfaces.remove_companion(id);
    }
    // The session's card-write lock, shared with `flush_card`: a resolution
    // settles the accumulator and the cached cards, and a flush that
    // snapshotted before it must not record its stale copy after — the block
    // would come back to life and the sweep would report cola's own decision
    // as another client's.
    let write_lock = cards.write_lock(host.as_deref().unwrap_or(session_id)).await;
    let _guard = write_lock.lock().await;
    // A click settles the standalone surface too, so its `sent_cards` entry
    // goes. A COMMAND does not: an id with no inline block and no card handle
    // is a standalone card, and clearing its entry here would strand its live
    // buttons — `mark_stale_cards` repaints standalone cards and owns that
    // lifecycle (ADR-0038, rule 6). Mixed surfaces (standalone copy + inline
    // block) keep their entry; the sweep marks the standalone copy while this
    // seam settles the inline one.
    if matches!(origin, Origin::Click { .. }) {
        {
            let mut sent = flow.sent_cards.lock().await;
            for id in ids {
                sent.remove(id);
            }
        }
        for id in ids {
            flow.surfaces.remove_standalone(id);
        }
    }
    // 1. The accumulator that still carries a block is the render source: a
    //    receipt must live in its timeline, or the next flush re-adds the
    //    block to the card the ack just cleaned. Resolving the last live block
    //    also changes the HEADER (the awaiting-action title lifts), so
    //    the post-resolution header is captured here and restamped onto every
    //    card this resolution edits — otherwise a click leaves the clicked
    //    card titled "waiting" until the next render-poll flush (~2 s).
    //    Only an accumulator that ACTUALLY resolved one of the blocks may
    //    restamp: a card whose own turn is gone (its block lives only in the
    //    handle cache) has no header source, and wearing another turn's live
    //    header would be a lie. The restamp also cannot overwrite a newer
    //    card's header: a flush that ran after this resolution rebuilt the
    //    card without this block's span, so `resolve_on` finds nothing and
    //    the ack falls back to a fresh rebuild.
    let residue_mode = match &residue {
        Residue::PerBlock(line) => crate::bridge::turn::InlineResidue::PerBlock(*line),
        Residue::Single(text) => crate::bridge::turn::InlineResidue::Single(text),
    };
    let post_resolution_header = Turn::resolve_interactions(
        cards,
        host.as_deref().unwrap_or(session_id),
        ids,
        &residue_mode,
        matches!(origin, Origin::Click { .. }),
    )
    .await;
    // 2. The card handles: every card that rendered one of the blocks is
    //    edited from its cache. The clicked card's edit is the ack; any other
    //    card's edit is patched so its controls do not linger.
    let session = host.as_deref().unwrap_or(session_id);
    let (ack, patches) = settle_card_handles(
        cards,
        session,
        &origin,
        ids,
        &residue,
        post_resolution_header.as_ref(),
    )
    .await;
    // Which cards now carry the post-resolution header, so the render gate's
    // cache may claim it for the card it describes. The eager repaints above
    // must have landed — a failed PATCH leaves the old block showing and needs
    // the next tick's retry. A click's ack is the callback's own body and is
    // delivered by construction (ADR-0038, rule 3), so it counts as written.
    let mut written: std::collections::HashSet<String> = patches.iter().map(|(id, _)| id.clone()).collect();
    let clicked_written = match origin {
        Origin::Click { clicked: Some(id) } if ack.is_some() => Some(id.to_string()),
        _ => None,
    };
    for (message_id, card) in patches {
        if let Err(e) = cards.feishu.update_message(&message_id, &card).await {
            written.remove(&message_id);
            tracing::warn!("resolved block repaint failed on {}: {}", message_id, e);
        }
    }
    if post_resolution_header.is_some() {
        let session = host.as_deref().unwrap_or(session_id);
        // The card the cache describes, read AFTER the writes: a card that did
        // not carry the header must not have its signature advanced, or its
        // receipt would wait for a content flush. `mark_header_shown` fences
        // the card id again under its own lock, so a re-point in between
        // cannot make the cache describe a card that never got it.
        let current = cards
            .card(session)
            .await
            .and_then(|card| card.card_message_id().map(str::to_string));
        if let Some(current) = current
            && (written.contains(&current) || clicked_written.as_deref() == Some(&current))
        {
            // The ack/re-patch carried that header instead of a flush, so the
            // cache follows — otherwise the next render tick re-sends the
            // identical body and wipes an unsubmitted form answer (issue #917).
            Turn::mark_header_shown(cards, session, &current).await;
        }
    }
    // The settlement rendered (or found nothing to render): release the
    // in-flight claim, so a standalone copy of the same request is left to
    // `mark_stale_cards` again.
    {
        let mut settling = requests.settling_requests.lock().await;
        for id in ids {
            settling.remove(id);
        }
    }
    ack
}

/// Edit every cached card that rendered one of the resolved blocks (step 2 of
/// [`resolve_blocks`]): the clicked card's edit becomes the callback ack, and
/// other copies are patched. A deferred terminal ending lands whole after its
/// typed box resolves, unless it is oversized — then `Split` drops the ack so
/// the split-capable flush fallback lands the terminal continuation.
async fn settle_card_handles(
    cards: &CardsHandle,
    session: &str,
    origin: &Origin<'_>,
    ids: &[String],
    residue: &Residue<'_>,
    post_resolution_header: Option<&(String, &'static str)>,
) -> (Option<serde_json::Value>, Vec<(String, serde_json::Value)>) {
    let deferred_ack = match origin {
        Origin::Click { clicked: Some(_) } => {
            crate::bridge::turn::Turn::take_deferred_ending_ack(cards, session).await
        }
        _ => None,
    };
    let mut ack = None;
    let mut patches: Vec<(String, serde_json::Value)> = Vec::new();
    // Cards that already carry a mode line; their remaining blocks are removed
    // without one (see `residue_edit`).
    let mut stamped_cards: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        let mut handles = cards.card_handles.lock().await;
        for id in ids {
            match origin {
                Origin::Click {
                    clicked: Some(clicked_id),
                } => {
                    // The clicked card carried the block: its edited JSON is
                    // the atomic callback ack (ADR-0038, rule 3).
                    if let Some(card) =
                        residue_edit(&mut handles, clicked_id, id, residue, &mut stamped_cards)
                    {
                        ack = Some(restamped_header(card, post_resolution_header));
                    }
                    // The registered card is a different one (the block moved,
                    // or the click landed on a stale copy): repaint it so its
                    // controls do not linger.
                    if let Some(registered) = handles.message_of(id).map(str::to_string)
                        && registered != *clicked_id
                    {
                        repaint_card(
                            &mut handles,
                            &registered,
                            id,
                            residue,
                            &mut stamped_cards,
                            post_resolution_header,
                            &mut patches,
                        );
                    }
                }
                // A callback with no card id: the ack is rebuilt from the
                // accumulator, so no card may be patched behind it.
                Origin::Click { clicked: None } => {}
                // No callback (a command resolved the block): every card that
                // still renders it is patched — the registered one and any
                // older copy a re-host left behind. Only the registered card
                // (the accumulator's current card) gets the header restamp:
                // an older copy may belong to a previous turn, and wearing
                // another turn's live header would be a lie.
                Origin::Command => {
                    for card_id in handles.cards_rendering(id) {
                        let registered = handles.message_of(id) == Some(card_id.as_str());
                        let header = if registered { post_resolution_header } else { None };
                        repaint_card(
                            &mut handles,
                            &card_id,
                            id,
                            residue,
                            &mut stamped_cards,
                            header,
                            &mut patches,
                        );
                    }
                }
            }
            handles.forget(id);
        }
    }
    match deferred_ack {
        Some(crate::bridge::turn::DeferredEndingAck::Card(full)) => ack = Some(full),
        Some(crate::bridge::turn::DeferredEndingAck::Split) => ack = None,
        None => {}
    }
    (ack, patches)
}

/// Restamp an edited card's header title and template from the accumulator's
/// post-resolution state, keeping the header's subtitle (the session/date
/// line) untouched. The cached card's own header was captured while the block
/// was still live, so without this a click would leave the "等待你的授权 /
/// 回答" title showing until the next render-poll flush.
pub(super) fn restamped_header(
    mut card: serde_json::Value,
    header: Option<&(String, &'static str)>,
) -> serde_json::Value {
    if let Some((title, template)) = header
        && let Some(h) = card.get_mut("header").and_then(|h| h.as_object_mut())
    {
        h.insert(
            "title".to_string(),
            crate::feishu::card::element::CardElement::plain_text(title).into_value(),
        );
        h.insert("template".to_string(), serde_json::json!(template));
    }
    card
}

/// Settle the callback ack for a click (ADR-0038, rule 3): a card-handle edit
/// (the clicked card's cached JSON, updated through the seam) wins; otherwise
/// an inline click re-renders the accumulator's current card and a standalone
/// click keeps its result card.
pub(super) async fn settle_ack(
    cards: &CardsHandle,
    host: &Option<String>,
    session_id: &str,
    inline: bool,
    cached: Option<serde_json::Value>,
    result: &mut CardActionResult,
) {
    if let Some(card) = cached {
        result.card = Some(card);
    } else if inline {
        result.card = ack_inline_card(cards, host, session_id).await;
    }
}

/// Keep a live question block's display state in step everywhere it renders
/// (ADR-0038, rule 2): the accumulator's section — the render source every
/// later flush re-renders the markers from — and, through its handle, the
/// clicked card's cached JSON, whose refreshed copy is the callback ack. One
/// seam, so the two cannot drift. Returns the refreshed clicked card when a
/// handle carries the block.
#[allow(clippy::too_many_arguments)] // the request, its routing and the seam's locks
pub(super) async fn refresh_question_block(
    cards: &CardsHandle,
    host: &Option<String>,
    session_id: &str,
    clicked: Option<&str>,
    req_id: &str,
    request: &crate::backend::types::QuestionRequest,
    directory: &str,
    flow: &crate::bridge::request::flow::RequestFlow,
) -> Option<serde_json::Value> {
    // The same lock the render pass takes (issue #917): applying the new paint
    // to the accumulator and building the ack must not interleave with a flush
    // that already passed its typed-answer check, or the older body can land
    // after the ack and leave the card on the previous question — with the
    // freeze then keeping it there.
    let write_lock = cards.write_lock(host.as_deref().unwrap_or(session_id)).await;
    let _guard = write_lock.lock().await;
    // Read the paint HERE, not from the caller: a callback that captured it
    // earlier can be overtaken by a concurrent click (an answer committing
    // while a switch waits for this lock), and applying the older paint would
    // restore the state that click already moved past. Under the lock, the
    // newest paint is what both the accumulator and the ack get.
    let paint = flow.with_question_state(req_id, |state| state.paint()).await?;
    Turn::update_question_state(cards, host.as_deref().unwrap_or(session_id), req_id, &paint).await;
    let message_id = clicked?;
    let elements = crate::feishu::card::question::question_elements(
        &request.title,
        request.uncollectable,
        req_id,
        &request.session_id,
        &request.questions,
        directory,
        &paint.display,
        &paint.done,
        paint.open,
        &paint.drafts,
        &paint.option_pages,
        request.supports_cancel || request.is_request(),
    );
    cards
        .card_handles
        .lock()
        .await
        .refresh_on(message_id, req_id, elements)
}

/// The clicked card's updated JSON, built from a CLONE of the host accumulator
/// — a split probe that cannot advance the live `render_from` from inside a
/// click handler (`flush_card` owns that flow). `None` when the card needs a
/// split or no accumulator exists; the caller falls back to the PATCH flush.
async fn inline_ack_card(
    cards: &CardsHandle,
    host: &Option<String>,
    session_id: &str,
) -> Option<serde_json::Value> {
    Turn::ack_card(cards, host.as_deref().unwrap_or(session_id)).await
}

/// Deliver the clicked card's updated card in the callback ack (ADR-0038,
/// rule 3): the host accumulator was already mutated through the seam, so the
/// ack carries the receipt / partial state atomically — no PATCH race and no
/// dependence on which card is current. Falls back to the PATCH flush when the
/// card needs a split or the accumulator is gone (the turn ended between the
/// click and now).
pub(super) async fn ack_inline_card(
    cards: &CardsHandle,
    host: &Option<String>,
    session_id: &str,
) -> Option<serde_json::Value> {
    let card = inline_ack_card(cards, host, session_id).await;
    if card.is_none() {
        flush_inline_card(cards, host, session_id).await;
    }
    card
}

/// Re-render the live streaming card so inline interaction state (✅/已选,
/// receipts, removed buttons) shows immediately. An interaction-blocked prompt
/// produces no new parts, so without an explicit flush the render poll never
/// fires until the AI resumes — the card would stay frozen on the pre-answer
/// state. Same reason the question paths flush explicitly.
async fn flush_inline_card(cards: &CardsHandle, host: &Option<String>, session_id: &str) {
    Turn::flush_card(cards, host.as_deref().unwrap_or(session_id)).await;
}
