//! The Unreceived card's 重新发起 click (ADR-0062, #437).

use std::sync::Arc;

use tokio::time::Instant;
use tracing::Instrument;

use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult, RecoveryClick};
use crate::bridge::span;
use crate::feishu::card::CardState;

/// A 重新发起 click whose claim can no longer proceed (the card was replaced, is
/// already claimed, or the Session/thread moved on). Answered as a typed
/// refusal: ADR-0120 retired the silent click, and an `Unreceived` card may be
/// replaced by a Wake continuation (ADR-0100) whose successor no longer holds
/// the action.
const TOAST_NOT_RESUMABLE: &str = "这张卡已经不能重新发起了，请重新发送消息";

/// Handle the Unreceived card's 重新发起 action (ADR-0062, #437): on V2 the
/// click interrupts (a no-op when the Session is already idle) and resumes,
/// promoting the queued steer at the new run's start; on V1, which has no
/// resume endpoint, the action degrades to resubmitting the message as a
/// new Turn. Either way the already-admitted message is reused, never
/// retyped, and the transcript message is never duplicated.
///
/// The card callback must ack within 3s, so the click claims the action
/// (the same atomic double-click guard the Error card's retry uses), spawns
/// the pipeline and returns a toast immediately. A claim that cannot
/// proceed (no thread mapping, or a prompt already in flight) is released,
/// so a later press can try again. When the claim yields nothing at all — no
/// `Unreceived` card for the Session (a Wake continuation replaced it, or the
/// Session moved on), already claimed, or no routable Session/thread — the
/// click is answered with its own refusal toast instead of the silent ack a
/// `None` would send.
pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a serde_json::Value,
    _deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move {
        // A runtime restart is in flight (ADR-0128): the Unreceived click is a
        // runtime write (interrupt + resume), so it is refused at the click and
        // the user can press again once the runtime is back.
        if app.restart_in_progress.load(std::sync::atomic::Ordering::SeqCst) {
            return Some(CardActionResult {
                card: None,
                toast: Some("正在重启 runtime，请稍后再试".to_string()),
            });
        }
        let claimed = app
            .claim_recovery_click(value, CardState::Unreceived, "resume")
            .await;
        let Some(RecoveryClick {
            recovery,
            thread_key,
            directory,
            handles,
        }) = claimed
        else {
            tracing::warn!("resume: the click cannot claim an Unreceived card; refusing it with a toast");
            return Some(CardActionResult {
                card: None,
                toast: Some(TOAST_NOT_RESUMABLE.to_string()),
            });
        };
        let app = Arc::clone(app);
        let span = span::turn(&recovery.session_id, &thread_key, None);
        tokio::spawn(
            async move {
                app.run_resume(handles, recovery, thread_key, directory).await;
            }
            .instrument(span),
        );
        Some(CardActionResult {
            card: None,
            toast: Some("正在重新发起...".to_string()),
        })
    })
}
