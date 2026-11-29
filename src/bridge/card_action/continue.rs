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

use std::sync::Arc;

use tokio::time::Instant;
use tracing::Instrument;

use crate::backend::{MessageId, SessionTranscript, TranscriptMessage, TurnAnchor};
use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult};
use crate::bridge::span;
use crate::bridge::turn::{ContinueCardFacts, ContinueClaimError, PromptContext, Turn};
use crate::config::ThreadKey;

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

/// Why a click did nothing, each with its own typed WARN and a user-visible
/// toast (ADR-0120: never a silent click).
enum Refusal {
    NoSession,
    NoAnchor,
    WrongState,
    AlreadyClaimed,
    InFlight,
}

impl Refusal {
    fn toast(&self) -> &'static str {
        match self {
            Self::NoSession => TOAST_NO_SESSION,
            Self::NoAnchor => TOAST_NO_ANCHOR,
            Self::WrongState => TOAST_WRONG_STATE,
            Self::AlreadyClaimed => TOAST_CLAIMED,
            Self::InFlight => TOAST_IN_FLIGHT,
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
    handles: crate::bridge::handles::TurnHandles,
    card: Option<ContinueCardFacts>,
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
        let click = match claim(app, value).await {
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
async fn claim(app: &Arc<App>, value: &serde_json::Value) -> Result<ContinueClick, Refusal> {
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
    // button carries no Chat/Topic, so the click routes from the store.
    let (thread_key, mapped_directory) = {
        let sessions = app.sessions.lock().await;
        let entry = sessions.entry_for_session(&session_id);
        (
            entry.map(|entry| entry.thread_key.clone()),
            entry.map(|entry| entry.directory.clone()),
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
    let directory = value_directory
        .or_else(|| card.as_ref().and_then(|facts| facts.directory.clone()))
        .or(mapped_directory);
    let reply_to = card
        .as_ref()
        .and_then(|facts| facts.reply_to.clone())
        .or(clicked_card);
    let mut card = card.unwrap_or(ContinueCardFacts {
        subtitle: String::new(),
        reply_to: reply_to.clone(),
        requester_open_id: None,
        is_group: false,
        directory: directory.clone(),
    });
    if card.subtitle.is_empty() {
        // A fresh process has no accumulator to carry the card subtitle; the
        // durable mapping still identifies the Session.
        card.subtitle = Turn::session_subtitle(
            &app.sessions_handle(),
            &handles.backend,
            &thread_key,
            crate::feishu::card::CONTINUE_PROMPT,
        )
        .await;
    }
    Ok(ContinueClick {
        session_id,
        anchor,
        thread_key,
        directory,
        reply_to,
        handles,
        card: Some(card),
        claim,
    })
}

/// Re-attach a live run to the clicked card: no prompt, the card leaves its
/// terminal state and the out-of-turn follow owns the run.
async fn reattach(
    handles: crate::bridge::handles::TurnHandles,
    session_id: String,
    thread_key: ThreadKey,
    directory: Option<String>,
    claim: ContinueClaim,
) -> CardActionResult {
    let attached = Turn::reattach_run(&handles, &session_id, &thread_key, directory).await;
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
fn submit(
    app: &Arc<App>,
    session_id: String,
    thread_key: ThreadKey,
    reply_to: Option<String>,
    facts: ContinueCardFacts,
    handles: crate::bridge::handles::TurnHandles,
    claim: ContinueClaim,
) -> CardActionResult {
    let context = PromptContext {
        session_id: session_id.clone(),
        thread_key: thread_key.clone(),
        text: crate::feishu::card::CONTINUE_PROMPT.to_string(),
        message_id: reply_to.unwrap_or_default(),
        subtitle: facts.subtitle,
        is_recovery: true,
        requester_open_id: facts.requester_open_id,
        is_group: facts.is_group,
        // Continue ALWAYS mints a fresh id (ADR-0120): the id matrix left with
        // the re-ask.
        cola_message_id: None,
        files: Vec::new(),
        skills: Vec::new(),
        advisory_live: false,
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
        card: None,
        toast: Some(TOAST_CONTINUING.to_string()),
    }
}

/// The inline half of the click: one bounded read pair, then re-attach (live),
/// refuse (stale), or spawn the submission (idle). Returns the ack.
async fn decide_and_submit(app: &Arc<App>, click: ContinueClick, deadline: Instant) -> CardActionResult {
    let ContinueClick {
        session_id,
        anchor,
        thread_key,
        directory,
        reply_to,
        handles,
        card,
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
    if status.is_some_and(|status| status.is_live()) {
        return reattach(handles, session_id, thread_key, directory, claim).await;
    }
    let transcript: Option<SessionTranscript> = match crate::bridge::bounded_call(
        "continue transcript",
        remaining_ms(deadline),
        handles.backend.transcript(&session_id),
    )
    .await
    {
        Some(Ok(transcript)) => Some(transcript),
        Some(Err(e)) => {
            tracing::warn!("continue transcript: {e}");
            None
        }
        None => None,
    };
    if let Some(newest) = transcript
        .as_ref()
        .and_then(SessionTranscript::newest_user)
        .and_then(TranscriptMessage::anchor)
        && newest.created_ms > anchor.created_ms
    {
        let repainted = Turn::mark_continue_stale(&handles.cards, &session_id, &anchor).await;
        tracing::warn!(
            "continue: session {session_id} anchor ({}@{}) is older than the newest user message; repainted={repainted}",
            anchor.message_id,
            anchor.created_ms
        );
        // The card half of the claim goes back with the refusal: the repaint may
        // itself be refused (a rate-limited PATCH leaves the old button on
        // screen), and a held claim would answer its every later click with
        // 「正在继续，请稍候」 forever.
        Turn::release_recovery_claim(&handles.cards, &session_id).await;
        drop(claim);
        return CardActionResult {
            card: None,
            toast: Some(TOAST_STALE.to_string()),
        };
    }
    let facts = card.expect("the claim always carries card facts for a submission");
    submit(app, session_id, thread_key, reply_to, facts, handles, claim)
}

/// The milliseconds left before the callback's ack deadline, at least a token
/// window so a late click still attempts its bounded reads instead of asking
/// for an immediate timeout.
fn remaining_ms(deadline: Instant) -> u64 {
    let remaining = deadline.saturating_duration_since(Instant::now());
    u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX).max(50)
}
