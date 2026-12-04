//! The ended card's 「▶️ 继续」 click (ADR-0120, ticket #1238).
//!
//! One recovery action for a Turn that stopped without a result: a fixed
//! synthetic prompt that resumes from where the run stopped — never the
//! original question re-asked. The button carries its own identity (session,
//! Turn anchor, directory), so the click needs no accumulator and therefore
//! survives a cola restart (#510, AC10).
//!
//! The click decides INLINE inside the callback's ack budget: one bounded read
//! pair (status + transcript) is what lets a live run be re-attached, a stale
//! anchor be refused with a toast, and an idle conversation be prompted. Only
//! the submission itself (the new Turn) is spawned.
//!
//! Neither read may be guessed: an unreadable status cannot prove the run idle
//! (submitting blind would duplicate a live run), and an unreadable transcript
//! cannot prove the card fresh (submitting blind would inject a stray prompt).
//! Both refuse with a typed toast and release their claims, leaving the button
//! usable — a refusal is an effect too.

use std::sync::Arc;

use tokio::time::Instant;
use tracing::Instrument;

use crate::backend::{MessageId, SessionTranscript, TurnAnchor};
use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult};
use crate::bridge::span;
use crate::bridge::turn::{ContinueCardFacts, ContinueClaimError, PromptContext, Turn};
use crate::config::ThreadKey;
use crate::feishu::card::CardState;
use crate::feishu::card::shell::CardBuilder;

/// The toast a live re-attach answers with: nothing was submitted, the card
/// follows the run again.
const TOAST_REATTACHED: &str = "已重新接入运行";

/// The toast an idle, fresh click answers with.
const TOAST_CONTINUING: &str = "正在继续...";

/// The retired `action: "retry"` value: a card persisted before the upgrade
/// carries no anchor, so it can only tell the Host to send the message again.
const TOAST_PRE_UPGRADE: &str = "这张卡来自旧版本，请重新发送消息";

/// A click whose anchor is older than the Session's newest user message: the
/// conversation moved on, so submitting now would inject a stray prompt.
const TOAST_STALE: &str = "这张卡已经过期，会话已经继续过了";

/// The card is no longer in a state that offers Continue (a new Turn replaced
/// it, it already followed up, or it is live).
const TOAST_WRONG_STATE: &str = "这张卡已经不能继续了";

/// Another click already holds the claim.
const TOAST_CLAIMED: &str = "正在继续，请稍候";

/// A Continue button with no anchor cannot decide freshness; only a pre-upgrade
/// card or a malformed payload gets here.
const TOAST_NO_ANCHOR: &str = "这张卡缺少继续所需的信息，请重新发送消息";

/// The button names a Session the durable mapping no longer routes.
const TOAST_NO_SESSION: &str = "无法继续：找不到这个会话";

/// The Session already has a prompt in flight.
const TOAST_IN_FLIGHT: &str = "这条会话正在处理中，请稍后再试";

/// The status read said live but the card could not be re-attached (it was
/// replaced, or carries no accumulator to follow).
const TOAST_REATTACH_FAILED: &str = "运行仍在进行，但无法重挂这张卡，请稍后再试";

/// The status read could not say whether the run is live: submitting blind
/// could duplicate a live run, so the click refuses and leaves the button.
const TOAST_STATUS_UNKNOWN: &str = "无法确认运行状态，请稍后再试";

/// The transcript read could not prove the card fresh: submitting blind could
/// inject a stray prompt into a conversation that already moved on.
const TOAST_TRANSCRIPT_UNREADABLE: &str = "无法确认这张卡是否过期，请稍后再试";

/// Why a click did nothing, each with its own typed WARN and a user-visible
/// toast (ADR-0120: never a silent click).
enum Refusal {
    NoSession,
    NoAnchor,
    WrongState,
    AlreadyClaimed,
    InFlight,
    /// The status read failed, timed out, or returned an unrecognised kind.
    StatusUnknown,
    /// The transcript read failed or timed out.
    TranscriptUnreadable,
}

impl Refusal {
    fn toast(&self) -> &'static str {
        match self {
            Self::NoSession => TOAST_NO_SESSION,
            Self::NoAnchor => TOAST_NO_ANCHOR,
            Self::WrongState => TOAST_WRONG_STATE,
            Self::AlreadyClaimed => TOAST_CLAIMED,
            Self::InFlight => TOAST_IN_FLIGHT,
            Self::StatusUnknown => TOAST_STATUS_UNKNOWN,
            Self::TranscriptUnreadable => TOAST_TRANSCRIPT_UNREADABLE,
        }
    }

    fn warn(&self, session_id: &str) {
        match self {
            Self::NoSession => tracing::warn!("continue: the click names no routable session"),
            Self::NoAnchor => tracing::warn!("continue: session {session_id} click carries no usable anchor"),
            Self::WrongState => {
                tracing::warn!("continue: session {session_id} card is not in a continuable state")
            }
            Self::AlreadyClaimed => {
                tracing::warn!("continue: session {session_id} already has a Continue claim")
            }
            Self::InFlight => tracing::warn!("continue: session {session_id} already has a prompt in flight"),
            Self::StatusUnknown => {
                tracing::warn!("continue: session {session_id} status is unknown; refusing to guess")
            }
            Self::TranscriptUnreadable => {
                tracing::warn!("continue: session {session_id} transcript is unreadable; refusing to guess")
            }
        }
    }
}

/// One claimed Continue click: everything the decision and the submission
/// need, plus the process-wide claim released on drop.
struct ContinueClick {
    session_id: String,
    anchor: TurnAnchor,
    thread_key: ThreadKey,
    directory: Option<String>,
    /// Where the new card replies: the clicked card's own message id (the
    /// callback context carries it), else the ended card's reply target.
    reply_to: Option<String>,
    /// The message the click was made on (`open_message_id`): the card a
    /// fresh process must seed and re-attach, since no accumulator names it.
    clicked_card: Option<String>,
    handles: crate::bridge::handles::TurnHandles,
    card: Option<ContinueCardFacts>,
    /// Whether [`Turn::claim_continue_card`] found an in-memory card. When it
    /// did not (a fresh process), only the callback ack can retire the clicked
    /// message's button after an idle submission.
    had_card: bool,
    claim: ContinueClaim,
}

/// The process-wide Continue claim (ADR-0120): keyed by Session so a double
/// click submits once even when no accumulator (and therefore no card claim)
/// exists. A dead pipeline's claim expires; a mismatch can only make a later
/// click decide again.
struct ContinueClaim {
    app: Arc<App>,
    session_id: String,
}

impl Drop for ContinueClaim {
    fn drop(&mut self) {
        self.app.release_continue(&self.session_id);
    }
}

/// The Error card's 「▶️ 继续」 click: claim, read the Session once, then either
/// re-attach (live), refuse as stale, or submit [`crate::feishu::card::CONTINUE_PROMPT`]
/// on a NEW card below the ended one. The failed card becomes `FollowedUp`
/// once the submission holds the inflight guard.
pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        let click = match claim(app, value, deadline).await {
            Ok(click) => click,
            Err(refusal) => {
                let sid = value
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                refusal.warn(sid);
                return Some(CardActionResult {
                    card: None,
                    toast: Some(refusal.toast().to_string()),
                });
            }
        };
        Some(decide_and_submit(app, click, deadline).await)
    })
}

/// The retired `action: "retry"` callback: answer it instead of dropping it.
/// The card predates ADR-0120 and carries no anchor, so it cannot continue —
/// the Host re-sends the visible message.
pub(crate) fn run_legacy<'a>(
    _app: &'a Arc<App>,
    _value: &'a serde_json::Value,
    _deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        tracing::warn!("retry: a pre-upgrade card was clicked; it has no anchor and cannot continue");
        Some(CardActionResult {
            card: None,
            toast: Some(TOAST_PRE_UPGRADE.to_string()),
        })
    })
}

/// Claim the click: parse the button's own identity, resolve the durable
/// session mapping, take the process-wide and card claims, and copy the
/// accumulator facts a render may still hold. Any refusal releases the process
/// claim as the guard drops.
async fn claim(
    app: &Arc<App>,
    value: &serde_json::Value,
    deadline: Instant,
) -> Result<ContinueClick, Refusal> {
    let session_id = value
        .get("session_id")
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .ok_or(Refusal::NoSession)?;
    let anchor = value
        .get("anchor")
        .and_then(|anchor| {
            let message_id = anchor.get("message_id")?.as_str()?.to_string();
            let created_ms = anchor.get("created_ms")?.as_i64()?;
            (!message_id.is_empty()).then(|| TurnAnchor {
                message_id: MessageId::new(message_id),
                created_ms,
            })
        })
        .ok_or(Refusal::NoAnchor)?;
    let clicked_card = value
        .get("open_message_id")
        .and_then(|v| v.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let value_directory = value
        .get("directory")
        .and_then(|v| v.as_str())
        .filter(|directory| !directory.is_empty())
        .map(str::to_string);
    // The durable Session mapping is the cross-restart half of AC10: the
    // button carries no Chat/Topic, so the click routes from the store. It also
    // carries the Session's last prompt origin (persisted by `Turn::start`), so
    // a group Continue after a restart still addresses its Completion Notice —
    // the button itself stays at its four keys (AC4).
    let (thread_key, mapped_directory, mapped_requester, mapped_is_group) = {
        let sessions = app.sessions.lock().await;
        let entry = sessions.entry_for_session(&session_id);
        (
            entry.map(|entry| entry.thread_key.clone()),
            entry.map(|entry| entry.directory.clone()),
            entry.and_then(|entry| entry.requester_open_id.clone()),
            entry.is_some_and(|entry| entry.is_group),
        )
    };
    let thread_key = thread_key.ok_or(Refusal::NoSession)?;
    if !app.claim_continue(&session_id) {
        return Err(Refusal::AlreadyClaimed);
    }
    let claim = ContinueClaim {
        app: Arc::clone(app),
        session_id: session_id.clone(),
    };
    if app.inflight.lock().await.contains(&session_id) {
        return Err(Refusal::InFlight);
    }
    let handles = app.turn_handles();
    let card = match Turn::claim_continue_card(&handles.cards, &session_id, &anchor).await {
        Ok(card) => card,
        Err(ContinueClaimError::WrongState) => return Err(Refusal::WrongState),
        Err(ContinueClaimError::AlreadyClaimed) => return Err(Refusal::AlreadyClaimed),
    };
    let had_card = card.is_some();
    let directory = value_directory
        .or_else(|| card.as_ref().and_then(|facts| facts.directory.clone()))
        .or(mapped_directory);
    let reply_to = card
        .as_ref()
        .and_then(|facts| facts.reply_to.clone())
        .or_else(|| clicked_card.clone());
    let mut card = card.unwrap_or(ContinueCardFacts {
        reply_to: reply_to.clone(),
        requester_open_id: mapped_requester,
        is_group: mapped_is_group,
        directory: directory.clone(),
        ..ContinueCardFacts::default()
    });
    if card.subtitle.is_empty() {
        // A fresh process has no accumulator to carry the card subtitle; the
        // durable mapping still identifies the Session. The read is bounded by
        // the click's own ack budget: a slow `session_info` must not eat the
        // budget the later status/transcript reads and the refusal toast need
        // (a timed-out toast is a silent click). An empty subtitle still
        // identifies the click, so the fallback is harmless.
        card.subtitle = crate::bridge::bounded_call("continue subtitle", remaining_ms(deadline), async {
            Ok::<_, crate::error::BridgeError>(
                Turn::session_subtitle(
                    &app.sessions_handle(),
                    &handles.backend,
                    &thread_key,
                    crate::feishu::card::CONTINUE_PROMPT,
                )
                .await,
            )
        })
        .await
        .and_then(Result::ok)
        .unwrap_or_default();
    }
    Ok(ContinueClick {
        session_id,
        anchor,
        thread_key,
        directory,
        reply_to,
        clicked_card,
        handles,
        card: Some(card),
        had_card,
        claim,
    })
}

/// Re-attach a live run to the clicked card: no prompt, the card leaves its
/// terminal state and the out-of-turn follow owns the run. The in-process path
/// re-arms the card the map still holds; a fresh process has none, so the
/// clicked message's own card is seeded from the button's facts instead
/// (AC10's cross-restart half) — the follow renders the live run into it either
/// way.
#[allow(clippy::too_many_arguments)] // the click's own fields, one by one (#1238)
async fn reattach(
    handles: crate::bridge::handles::TurnHandles,
    session_id: String,
    thread_key: ThreadKey,
    directory: Option<String>,
    anchor: TurnAnchor,
    clicked_card: Option<String>,
    facts: ContinueCardFacts,
    claim: ContinueClaim,
) -> CardActionResult {
    let attached = Turn::reattach_run(&handles, &session_id, &thread_key, directory.clone()).await
        || Turn::reattach_run_on_clicked_card(
            &handles,
            &session_id,
            &thread_key,
            directory,
            &anchor,
            clicked_card.as_deref(),
            &facts,
        )
        .await;
    if attached {
        tracing::info!("continue: session {session_id} still live; re-attached");
        drop(claim);
        CardActionResult {
            card: None,
            toast: Some(TOAST_REATTACHED.to_string()),
        }
    } else {
        tracing::warn!("continue: session {session_id} is live but the card could not be re-attached");
        // `reattach_run`'s contract leaves the claim to the caller: nothing was
        // re-attached, the card stayed in its ending with a visible Continue, so
        // a later click must be able to claim again — never a dead button. The
        // card half goes back before the process claim, so no click can slip in
        // and have its own claim cleared by this release.
        Turn::release_recovery_claim(&handles.cards, &session_id).await;
        drop(claim);
        CardActionResult {
            card: None,
            toast: Some(TOAST_REATTACH_FAILED.to_string()),
        }
    }
}

/// Submit the fixed Continue prompt on a NEW card and release the claim when
/// the resulting Turn returns (or fails before `Turn::start`'s FollowedUp
/// mark).
#[allow(clippy::too_many_arguments)] // the click's own fields, one by one (#1238)
async fn submit(
    app: &Arc<App>,
    session_id: String,
    thread_key: ThreadKey,
    reply_to: Option<String>,
    clicked_card: Option<String>,
    anchor: TurnAnchor,
    facts: ContinueCardFacts,
    handles: crate::bridge::handles::TurnHandles,
    had_card: bool,
    deadline: Instant,
    claim: ContinueClaim,
) -> CardActionResult {
    let context = PromptContext {
        session_id: session_id.clone(),
        thread_key: thread_key.clone(),
        text: crate::feishu::card::CONTINUE_PROMPT.to_string(),
        message_id: reply_to.unwrap_or_default(),
        subtitle: facts.subtitle,
        is_recovery: true,
        // The submit-time re-check under the inflight guard closes the
        // stale-check-to-submit race: a newer message's finished Turn aborts
        // this submission instead of being continued into (AC6).
        expected_anchor: Some(anchor),
        requester_open_id: facts.requester_open_id,
        is_group: facts.is_group,
        // Continue ALWAYS mints a fresh id (ADR-0120): the id matrix left with
        // the re-ask.
        cola_message_id: None,
        files: Vec::new(),
        skills: Vec::new(),
        advisory_live: false,
    };
    // `Turn::start` marks the ended card FollowedUp through the in-memory map.
    // A fresh process has no card there, so the callback ack is the one write
    // that can retire the clicked message's button and show the follow-up line
    // (AC4); the marker restamps the message's own body, keeping its content.
    // The new Turn still posts its card below.
    let card = if had_card {
        None
    } else {
        Some(
            marker_over_clicked_card(
                &handles,
                clicked_card.as_deref(),
                deadline,
                followed_up_marker(),
                false,
            )
            .await,
        )
    };
    tracing::info!("continue: session {session_id} is idle; submitting CONTINUE_PROMPT on a new card");
    let app = Arc::clone(app);
    let span = span::turn(&session_id, &thread_key, None);
    tokio::spawn(
        async move {
            if let Err(e) = app.run_prompt(context).await {
                tracing::error!("continue prompt: {e}");
            }
            // `Turn::start` marks the ended card FollowedUp once it holds the
            // guard; this release only covers a submission that returned
            // without ever reaching that mark, so the button cannot wedge.
            Turn::release_recovery_claim(&handles.cards, &session_id).await;
            drop(claim);
        }
        .instrument(span),
    );
    CardActionResult {
        card,
        toast: Some(TOAST_CONTINUING.to_string()),
    }
}

/// The inline half of the click: the bounded read pair (status + transcript,
/// always both), then refuse (stale, or a read that could not decide) or
/// proceed — live re-attach, idle submit. Returns the ack.
async fn decide_and_submit(app: &Arc<App>, click: ContinueClick, deadline: Instant) -> CardActionResult {
    let ContinueClick {
        session_id,
        anchor,
        thread_key,
        directory,
        reply_to,
        clicked_card,
        handles,
        card,
        had_card,
        claim,
    } = click;
    let status = crate::bridge::handler::read_session_status(
        "continue session status",
        remaining_ms(deadline),
        &handles.backend,
        &session_id,
        directory.as_deref(),
    )
    .await;
    // An unknown status cannot prove the run idle: submitting blind would
    // duplicate a run that is still live. Refuse and leave the button.
    let Some(status) = status else {
        return refuse_unknown(&handles, &session_id, claim, Refusal::StatusUnknown).await;
    };
    // The read pair is ALWAYS both reads (ADR-0120), the transcript even when
    // the status reads live: a live run whose Session has a newer user message
    // must get the stale refusal, never a re-attach of the older card (AC6).
    // An unreadable transcript refuses on its own — a live status cannot prove
    // the card fresh.
    let transcript: SessionTranscript = match crate::bridge::bounded_call(
        "continue transcript",
        remaining_ms(deadline),
        handles.backend.transcript(&session_id),
    )
    .await
    {
        Some(Ok(transcript)) => transcript,
        Some(Err(e)) => {
            tracing::warn!("continue transcript: {e}");
            return refuse_unknown(&handles, &session_id, claim, Refusal::TranscriptUnreadable).await;
        }
        // `bounded_call` already logged the timeout.
        None => {
            return refuse_unknown(&handles, &session_id, claim, Refusal::TranscriptUnreadable).await;
        }
    };
    if is_stale(&transcript, &anchor, card.as_ref()) {
        let repainted = Turn::mark_continue_stale(&handles.cards, &session_id, &anchor).await;
        tracing::warn!(
            "continue: session {session_id} anchor ({}@{}) is no longer the current Turn; repainted={repainted}",
            anchor.message_id,
            anchor.created_ms
        );
        // The card half of the claim goes back with the refusal: the repaint may
        // itself be refused (a rate-limited PATCH leaves the old button on
        // screen), and a held claim would answer its every later click with
        // 「正在继续，请稍候」 forever.
        Turn::release_recovery_claim(&handles.cards, &session_id).await;
        drop(claim);
        // A repaint that never reached the card — a fresh process has no
        // accumulator, and a permanently refused PATCH leaves the old button
        // on screen — falls back to the callback response's marker card, the
        // one write that retires the clicked message's button. The marker
        // restamps the message's own rendered body (its ending header stays):
        // an ending never erases the content it ends (#1237).
        let card = if repainted {
            None
        } else {
            Some(
                marker_over_clicked_card(
                    &handles,
                    clicked_card.as_deref(),
                    deadline,
                    stale_continue_card(),
                    true,
                )
                .await,
            )
        };
        return CardActionResult {
            card,
            toast: Some(TOAST_STALE.to_string()),
        };
    }
    let facts = card.expect("the claim always carries card facts for a submission");
    if status.is_live() {
        return reattach(
            handles,
            session_id,
            thread_key,
            directory,
            anchor,
            clicked_card,
            facts,
            claim,
        )
        .await;
    }
    submit(
        app,
        session_id,
        thread_key,
        reply_to,
        clicked_card,
        anchor,
        facts,
        handles,
        had_card,
        deadline,
        claim,
    )
    .await
}

/// Whether the clicked card's anchor is no longer the Session's current Turn —
/// the click's freshness rule, shared with the submit-time re-check under the
/// inflight guard ([`crate::backend::freshness::anchor_still_current`]). A
/// Supplement newer than the anchor but at or before the recorded Turn end
/// belongs to the same Turn and is not stale; a user message after that end is.
/// A TRUNCATED read cannot prove freshness either: V2 pages to a cap and
/// returns an oldest-first PREFIX, so a newer user message may lie beyond it
/// and the prefix's newest user can still be the anchor. An unprovable read is
/// read as stale — the click refuses rather than submitting into a conversation
/// that may have moved on (AC6).
fn is_stale(transcript: &SessionTranscript, anchor: &TurnAnchor, card: Option<&ContinueCardFacts>) -> bool {
    let ended_at_ms = card.and_then(|facts| facts.ended_at_ms);
    let ended_at_id = card.and_then(|facts| facts.ended_at_id.as_deref());
    let supplements = card.map(|facts| facts.supplements.as_slice()).unwrap_or(&[]);
    !crate::backend::freshness::anchor_still_current(
        transcript,
        anchor,
        ended_at_ms,
        ended_at_id,
        supplements,
    )
}

/// Refuse a click whose read could not decide. The card claim goes back BEFORE
/// the process claim, so a later click can claim again (the button stays
/// usable); nothing is submitted and no repaint is attempted.
async fn refuse_unknown(
    handles: &crate::bridge::handles::TurnHandles,
    session_id: &str,
    claim: ContinueClaim,
    refusal: Refusal,
) -> CardActionResult {
    refusal.warn(session_id);
    Turn::release_recovery_claim(&handles.cards, session_id).await;
    drop(claim);
    CardActionResult {
        card: None,
        toast: Some(refusal.toast().to_string()),
    }
}

/// The clicked message's replacement when no in-memory card can be repainted
/// (a fresh process): the callback response is the one write that reaches that
/// message, so it retires the Continue button and records the refusal. The
/// ending is static (the run is over and the conversation moved on), so a
/// marker card — no button, the stale line — is the whole truth it can carry.
fn stale_continue_card() -> serde_json::Value {
    CardBuilder::new()
        .with_state(CardState::FollowedUp)
        .with_text(TOAST_STALE)
        .build()
}

/// The clicked message's replacement after an idle submission when no
/// in-memory card exists (a fresh process, so `Turn::start` cannot mark the
/// ended card): the callback response is the one write that reaches that
/// message, so it shows the follow-up marker — 「↩️ 已继续」 with the line and no
/// button — exactly as the accumulated card's own FollowedUp render would. The
/// new Turn still posts its card below.
fn followed_up_marker() -> serde_json::Value {
    CardBuilder::new()
        .with_state(CardState::FollowedUp)
        .with_text("已继续，见下方新卡片")
        .build()
}

/// [`stale_continue_card`] / [`followed_up_marker`] laid over the clicked
/// message's own rendered card (#1237: 「旧卡标记 ↩️ 已继续（内容全留、无按钮）」).
/// The whole-card read is bounded by the click's remaining ack budget; the
/// restamp keeps the fetched body, strips every control (a whole-card read does
/// not return a button's callback value, so a preserved control could only
/// render dead), and takes the marker's header — unless `keep_view_header`
/// (the stale refusal leaves the ending itself unchanged, so its header stays).
/// A failed or timed-out read falls back to the bare marker with a WARN: the
/// content cannot be reconstructed, but the button is still retired.
async fn marker_over_clicked_card(
    handles: &crate::bridge::handles::TurnHandles,
    clicked_card: Option<&str>,
    deadline: Instant,
    bare: serde_json::Value,
    keep_view_header: bool,
) -> serde_json::Value {
    let Some(clicked_card) = clicked_card else {
        return bare;
    };
    let view = crate::bridge::bounded_call(
        "continue card view",
        remaining_ms(deadline),
        handles.platform.get_card_view(clicked_card),
    )
    .await
    .and_then(Result::ok);
    let Some(view) = view else {
        tracing::warn!(
            "continue: the clicked card {clicked_card}'s view is unreadable; answering the bare marker"
        );
        return bare;
    };
    let mut bare = bare;
    if keep_view_header && let Some(header) = view.get("header") {
        bare["header"] = header.clone();
    }
    crate::bridge::chain::restamped_keeping_body(&bare, &view)
}

/// The milliseconds left before the callback's ack deadline, at least a token
/// window so a late click still attempts its bounded reads instead of asking
/// for an immediate timeout.
fn remaining_ms(deadline: Instant) -> u64 {
    let remaining = deadline.saturating_duration_since(Instant::now());
    u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX).max(50)
}
