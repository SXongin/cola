//! `/restart-runtime` (ADR-0128): plan first, confirm only when the restart
//! would interrupt cola's own work, then execute.
//!
//! The command and the confirmation card's click share this module so the
//! counting rule, the admission claim and the copy cannot drift.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::backend::{RestartOutcome, RestartPlan};
use crate::bridge::handles::FlowHandles;
use crate::config::ClientKind;
use crate::error::Result;
use crate::feishu::card::restart::runtime_noun;

/// What a restart would take with it, counted cola-wide (ADR-0128 decision 5):
/// a restart is a process-wide act, so a per-chat count would under-report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Interruption {
    /// Prompts currently in flight (`WaitsHandle::inflight`).
    pub(crate) turns: usize,
    /// Question/Permission requests not yet answered, whether they render on a
    /// standalone card or inline on a live one.
    pub(crate) requests: usize,
    /// Live Background Tasks and child Agent Runs a restart kills with the
    /// runtime.
    pub(crate) runs: usize,
    /// Prompt submissions (a Supplement's steer, the Unreceived resume) still
    /// in flight. Normally zero under the claim — the claim waits for them —
    /// but a stalled transport past [`SUBMISSION_SETTLE`] leaves one here, and
    /// the restart must still ask before cutting it.
    pub(crate) submitting: usize,
}

impl Interruption {
    pub(crate) fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// The card's one-line count sentence: only non-zero parts, so an idle
    /// category never reads as "0 个".
    pub(crate) fn sentence(self) -> String {
        let mut parts = Vec::new();
        if self.turns > 0 {
            parts.push(format!("{} 个正在进行的回合", self.turns));
        }
        if self.requests > 0 {
            parts.push(format!("{} 个待回答请求", self.requests));
        }
        if self.runs > 0 {
            parts.push(format!("{} 个后台任务", self.runs));
        }
        if self.submitting > 0 {
            parts.push(format!("{} 个正在提交的请求", self.submitting));
        }
        format!("将中断 {}。", parts.join("、"))
    }
}

/// How long the claim waits for in-flight submissions before it proceeds
/// (ADR-0128): a stalled transport must not block the command that fixes a
/// wedged runtime.
const SUBMISSION_SETTLE: std::time::Duration = std::time::Duration::from_secs(5);

/// The outcome of acquiring the shared claim for a client switch.
pub(crate) enum SwitchClaim {
    /// The claim is held, declarations are frozen, and the declaration drain
    /// completed within the settle bound.
    Claimed(RestartClaim),
    /// Another restart or switch holds the shared claim.
    Held,
    /// A fresh-topic declaration held the declaration gate past the settle
    /// bound; the reservation was released and nothing was frozen or cleared.
    DeclarationsBusy,
}

/// The claim that makes "cola is idle" and "the restart starts" one instant
/// (ADR-0128). Held from before the interruption recount to the end of the
/// restart; [`crate::bridge::turn::Turn::try_admit`] reads the flag under the
/// same `inflight` lock this sets it under, so no Turn can slip between the
/// count that promised an idle runtime and the restart that would kill it.
pub(crate) struct RestartClaim {
    flag: Arc<AtomicBool>,
    declarations_frozen: Arc<AtomicBool>,
    /// The reservation that rejects a concurrent claim while the bounded
    /// declaration drain runs before `flag` is frozen true.
    reserved: Arc<AtomicBool>,
    /// The submission-gate wait timed out: some submission was still in flight
    /// when the claim proceeded, so the recount must treat it as work it
    /// cannot prove gone.
    unsettled: bool,
}

impl RestartClaim {
    /// Take the claim, or `None` when a restart already holds it (a replayed
    /// click, a second command).
    ///
    /// `/restart-runtime`'s claim: it sets the flag first, then waits
    /// (bounded) for prompt submissions to finish. A submission counts itself
    /// before it reads the flag, so one that already started is visible to the
    /// recount and one that arrives after refuses. There is no check-then-await
    /// window on either side. Pending declarations are not frozen.
    pub(crate) async fn take(flow: &FlowHandles) -> Option<Self> {
        Self::take_within(flow, SUBMISSION_SETTLE).await
    }

    /// [`Self::take`] with the gate wait spelled out, so a test can exercise the
    /// timeout path without spending the production bound.
    pub(crate) async fn take_within(flow: &FlowHandles, settle: std::time::Duration) -> Option<Self> {
        let mut claim = Self::reserve(flow)?;
        // The flag is set under the `inflight` lock `Turn::try_admit` reads it
        // under, and only then does the claim wait for the submission gate.
        // That order closes the timeout window: a submission increments its
        // counter before it reads the flag, so either it sees the flag set and
        // refuses, or its counter is already visible to the recount even when
        // the gate wait gave up on it. A Turn admitted before the flag is in
        // the recount; one that arrives after refuses.
        {
            let _inflight = flow.waits.inflight.lock().await;
            claim
                .flag
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .ok()?;
        }
        claim.unsettled = Self::wait_for_submissions(flow, settle).await;
        Some(claim)
    }

    /// Take the shared claim for a client switch, draining fresh-topic
    /// declarations with a bounded wait before freezing them. On timeout the
    /// reservation is released and the switch refuses; no freeze, write, clear
    /// or restart happens, and the in-flight topic later completes normally.
    pub(crate) async fn take_for_switch(flow: &FlowHandles) -> SwitchClaim {
        Self::take_for_switch_within(flow, SUBMISSION_SETTLE).await
    }

    /// [`Self::take_for_switch`] with the declaration/submission settle
    /// spelled out for timeout-path tests.
    pub(crate) async fn take_for_switch_within(
        flow: &FlowHandles,
        settle: std::time::Duration,
    ) -> SwitchClaim {
        let Some(mut claim) = Self::reserve(flow) else {
            return SwitchClaim::Held;
        };
        let declaration_gate = Arc::clone(&flow.waits.declaration_gate);
        let Ok(declaration_guard) = tokio::time::timeout(settle, declaration_gate.write()).await else {
            // Drop releases the reservation; nothing was frozen or cleared.
            return SwitchClaim::DeclarationsBusy;
        };
        {
            let _inflight = flow.waits.inflight.lock().await;
            if claim
                .flag
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return SwitchClaim::Held;
            }
            claim.declarations_frozen.store(true, Ordering::SeqCst);
        }
        drop(declaration_guard);
        claim.unsettled = Self::wait_for_submissions(flow, settle).await;
        SwitchClaim::Claimed(claim)
    }

    fn reserve(flow: &FlowHandles) -> Option<Self> {
        let reserved = Arc::clone(&flow.waits.restart_claim_reserved);
        reserved
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()?;
        Some(Self {
            flag: Arc::clone(&flow.waits.restart_in_progress),
            declarations_frozen: Arc::clone(&flow.waits.declarations_frozen),
            reserved,
            unsettled: false,
        })
    }

    async fn wait_for_submissions(flow: &FlowHandles, settle: std::time::Duration) -> bool {
        let gate = Arc::clone(&flow.waits.submission_gate);
        match tokio::time::timeout(settle, gate.write()).await {
            Ok(guard) => {
                drop(guard);
                false
            }
            Err(_) => {
                // A transport that deliberately has no total timeout must not
                // park the command that fixes a wedged runtime.
                tracing::warn!("restart claim: a submission is still in flight after {settle:?}; proceeding");
                true
            }
        }
    }

    /// Whether the claim proceeded past a submission it could not wait for.
    pub(crate) fn unsettled(&self) -> bool {
        self.unsettled
    }
}

impl Drop for RestartClaim {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        self.declarations_frozen.store(false, Ordering::SeqCst);
        self.reserved.store(false, Ordering::SeqCst);
    }
}

/// Counts one prompt submission for as long as it is in flight, so a restart
/// that could not wait for it (the bounded claim wait) still sees it as work it
/// would cut.
pub(crate) struct SubmissionSlot {
    count: Arc<std::sync::atomic::AtomicUsize>,
}

impl SubmissionSlot {
    pub(crate) fn new(waits: &crate::bridge::handles::WaitsHandle) -> Self {
        let count = Arc::clone(&waits.inflight_submissions);
        count.fetch_add(1, Ordering::SeqCst);
        Self { count }
    }
}

impl Drop for SubmissionSlot {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The cola-wide count a restart would interrupt. Called **after** the claim
/// is taken, so it is not a snapshot: admission is closed while it runs.
pub(crate) async fn count(flow: &FlowHandles) -> Interruption {
    let turns = flow.waits.inflight.lock().await.len();
    // A pending request renders on ONE surface: a standalone card (`sent_cards`)
    // or an inline block on a live card. Counting only `sent_cards` missed an
    // unanswered request the session card was showing, so union both by id.
    let mut pending = flow.cards.live_request_ids().await;
    pending.extend(flow.requests.permission.sent_cards.lock().await.keys().cloned());
    pending.extend(flow.requests.question.sent_cards.lock().await.keys().cloned());
    let requests = pending.len();
    let runs = flow.cards.live_run_count().await;
    let submitting = flow.waits.inflight_submissions.load(Ordering::SeqCst);
    Interruption {
        turns,
        requests,
        runs,
        submitting,
    }
}

/// Execute the restart the plan promised.
pub(crate) async fn execute(flow: &FlowHandles) -> Result<RestartOutcome> {
    flow.backend.restart_server().await
}

/// A runtime another tool — or the user — owns. The remedy is per client
/// (ADR-0128 decision 6): OpenCode's Coexistent server has no single command,
/// Codex's daemon does.
pub(crate) fn not_owned_text(kind: ClientKind) -> String {
    match kind {
        ClientKind::Opencode => {
            "这个 OpenCode 服务器由其他程序启动，cola 不会重启它；请在启动它的工具里重启。".to_string()
        }
        ClientKind::Codex => "Codex app-server daemon 由 Codex 自己管理，cola 不会重启它；在终端运行 \
             `codex app-server daemon restart`。"
            .to_string(),
        ClientKind::Acp => "ACP Agent 进程由 cola 启动并管理，没有外部进程需要处理。".to_string(),
    }
}

/// No runtime is running. `may_start` is the client's `start_server` policy:
/// the reply points at what the next message will actually do, and a `never`
/// policy is stated rather than glossed over.
pub(crate) fn no_runtime_text(kind: ClientKind, may_start: bool) -> String {
    match (kind, may_start) {
        (ClientKind::Opencode, true) => {
            "当前没有正在运行的 OpenCode 服务器；下一条消息会在需要时启动一个。".to_string()
        }
        (ClientKind::Opencode, false) => {
            "当前没有正在运行的 OpenCode 服务器；start_server = \"never\"，cola 不会代为启动。".to_string()
        }
        (ClientKind::Codex, true) => {
            "没有发现 Codex app-server daemon；下一条消息会按 start_server 策略尝试启动。".to_string()
        }
        (ClientKind::Codex, false) => {
            "没有发现 Codex app-server daemon；start_server = \"never\"，cola 不会代为启动。".to_string()
        }
        (ClientKind::Acp, _) => {
            "当前没有正在运行的 ACP Agent 进程；下一条消息会在需要时启动一个。".to_string()
        }
    }
}

/// The reply for a completed (or refused-at-execution) restart. `NoServer` is
/// re-planned: the runtime may have vanished between the plan and the act, and
/// the reply must not claim `start_server = "never"` when it is `auto`.
pub(crate) async fn outcome_text(flow: &FlowHandles, kind: ClientKind, outcome: RestartOutcome) -> String {
    match outcome {
        RestartOutcome::Restarted => format!("♻️ 已重启 {}。", runtime_noun(kind)),
        RestartOutcome::RestartedService => {
            "♻️ 已重启 OpenCode 托管服务（Shared Service）；cola 会在几秒内重新连接。".to_string()
        }
        RestartOutcome::NotOwned => not_owned_text(kind),
        RestartOutcome::NoServer => match flow.backend.restart_plan().await {
            Ok(RestartPlan::NoServer { may_start }) => no_runtime_text(kind, may_start),
            Ok(RestartPlan::NotOwned) => not_owned_text(kind),
            // The plan changed under us (a runtime is restartable again, or the
            // scan failed): say only that the state moved and nothing was done.
            _ => format!("重启未发生：{}的状态已变化，请重新发起。", runtime_noun(kind)),
        },
    }
}

/// Run the restart a click confirmed and PATCH the clicked card with the
/// outcome. Split out of the card-action verb so a test can drive it without a
/// spawned task or a click budget.
///
/// `patch_after` is the instant the click's ack has certainly been sent
/// (`callback_started + CARD_ACK_BUDGET`): Feishu restores the pre-click card
/// when the ack lands, so the result waits for it. The restart itself runs
/// first — the claim is held only while the runtime is actually restarting.
pub(crate) async fn perform(
    flow: &FlowHandles,
    kind: ClientKind,
    message_id: &str,
    patch_after: Option<tokio::time::Instant>,
    claim: Option<RestartClaim>,
    decisions: Option<&CardDecisions>,
) {
    let text = match execute(flow).await {
        Ok(outcome) => outcome_text(flow, kind, outcome).await,
        Err(e) => format!("重启失败：{e}"),
    };
    // Admission reopens as soon as the runtime work is done; only the card
    // write waits for the ack.
    drop(claim);
    let card = crate::feishu::card::restart::build_result_card(kind, &text);
    match patch_after {
        Some(at) => patch_after_ack(flow, message_id, &card, at).await,
        None => {
            if message_id.is_empty() {
                tracing::warn!("restart finished with no card to patch: {text}");
            } else if let Err(e) = flow.platform.update_message(message_id, &card).await {
                tracing::warn!("restart result card update failed: {e}");
            }
        }
    }
    // Recorded even when the write failed: the production platform queues the
    // card for retry (ADR-0067), and a replay's ack re-writes it — the one
    // channel that cannot be lost. Leaving the card `Running` would make every
    // replay answer "still running" and never surface the outcome.
    if let Some(decisions) = decisions {
        mark_done(decisions, message_id, &text);
    }
}

/// PATCH `message_id` with `card` once the click's ack has certainly landed: a
/// write before that is restored over by the ack (pitfall `card-repaints`).
pub(crate) async fn patch_after_ack(
    flow: &FlowHandles,
    message_id: &str,
    card: &serde_json::Value,
    patch_after: tokio::time::Instant,
) {
    if message_id.is_empty() {
        tracing::warn!("restart card update skipped: the click carried no message id");
        return;
    }
    if patch_after > tokio::time::Instant::now() {
        tokio::time::sleep_until(patch_after).await;
    }
    if let Err(e) = flow.platform.update_message(message_id, card).await {
        tracing::warn!("restart result card update failed: {e}");
    }
}

/// How long a confirmation card's decision is remembered (ADR-0128): long
/// enough for a replays, short enough that a stale id cannot wedge anything.
const CARD_DECISION_TTL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// What one `/restart-runtime` confirmation card already decided. Both are
/// terminal: a replayed callback can neither reverse nor repeat the click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decided {
    /// The user pressed 取消.
    Cancelled,
    /// The card started a restart (which may since have finished).
    Running,
    /// The restart finished and its outcome was written to the card.
    Done,
}

/// One card's recorded decision, its outcome text, and an optional exact card
/// surface a replay should re-ack with (e.g. a busy selector confirmation that
/// has not landed on the message yet).
#[derive(Debug, Clone)]
pub(crate) struct CardDecisionRecord {
    pub(crate) decided: Decided,
    at: std::time::Instant,
    outcome: Option<String>,
    replay_card: Option<serde_json::Value>,
}

/// The map a [`Decided`] is recorded in, keyed by the card's message id.
pub(crate) type CardDecisions = std::sync::Mutex<std::collections::HashMap<String, CardDecisionRecord>>;

/// Who owns a confirmation card's decision: [`CardClaim::Claimed`] is returned
/// only to the caller that inserted it, while [`CardClaim::Already`] carries
/// the decision that already stood — including an identical `Decided::Running`
/// from a racing confirm, which must not spawn a second action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardClaim {
    Claimed(Decided),
    Already(Decided),
}

/// Atomically claim `message_id`'s confirmation-card decision, pruning entries
/// past [`CARD_DECISION_TTL`]. Unlike [`decide_card`], a fresh insert and an
/// existing decision of the same value are distinguishable, so two racing
/// confirm callbacks cannot both proceed to the destructive action.
pub(crate) fn claim_card_decision(decisions: &CardDecisions, message_id: &str, wanted: Decided) -> CardClaim {
    if message_id.is_empty() {
        return CardClaim::Claimed(wanted);
    }
    let mut map = decisions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    map.retain(|_, record| now.duration_since(record.at) < CARD_DECISION_TTL);
    if let Some(record) = map.get(message_id) {
        return CardClaim::Already(record.decided);
    }
    map.insert(
        message_id.to_string(),
        CardDecisionRecord {
            decided: wanted,
            at: now,
            outcome: None,
            replay_card: None,
        },
    );
    CardClaim::Claimed(wanted)
}

/// Decide `message_id`'s card if it has not decided yet, pruning entries past
/// [`CARD_DECISION_TTL`]. Returns the decision that stands — the existing one
/// when the card already decided, so two racing clicks cannot both "win".
pub(crate) fn decide_card(decisions: &CardDecisions, message_id: &str, wanted: Decided) -> Option<Decided> {
    if message_id.is_empty() {
        return None;
    }
    let mut map = decisions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    map.retain(|_, record| now.duration_since(record.at) < CARD_DECISION_TTL);
    if let Some(record) = map.get(message_id) {
        return Some(record.decided);
    }
    map.insert(
        message_id.to_string(),
        CardDecisionRecord {
            decided: wanted,
            at: now,
            outcome: None,
            replay_card: None,
        },
    );
    Some(wanted)
}

/// What `message_id`'s card already decided, if anything recent.
pub(crate) fn card_decision(decisions: &CardDecisions, message_id: &str) -> Option<Decided> {
    let mut map = decisions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    map.retain(|_, record| now.duration_since(record.at) < CARD_DECISION_TTL);
    map.get(message_id).map(|record| record.decided)
}

/// The outcome text already written to `message_id`'s card, so a replayed
/// callback can acknowledge with the SAME result instead of overwriting it with
/// a progress card.
pub(crate) fn card_outcome(decisions: &CardDecisions, message_id: &str) -> Option<String> {
    let mut map = decisions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    map.retain(|_, record| now.duration_since(record.at) < CARD_DECISION_TTL);
    map.get(message_id).and_then(|record| record.outcome.clone())
}

/// The exact card a Done replay should re-ack with when a plain result card
/// built from [`card_outcome`] would not restore the same surface (a busy
/// confirmation's controls).
pub(crate) fn card_replay_card(decisions: &CardDecisions, message_id: &str) -> Option<serde_json::Value> {
    let mut map = decisions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    map.retain(|_, record| now.duration_since(record.at) < CARD_DECISION_TTL);
    map.get(message_id).and_then(|record| record.replay_card.clone())
}

/// Replace the replay card stored for an existing decision record, so a
/// later replay acknowledges the current settled surface (for example a
/// selector record following its confirmation card's transition).
pub(crate) fn set_replay_card(decisions: &CardDecisions, message_id: &str, card: serde_json::Value) {
    if message_id.is_empty() {
        return;
    }
    let mut map = decisions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = std::time::Instant::now();
    map.retain(|_, record| now.duration_since(record.at) < CARD_DECISION_TTL);
    if let Some(record) = map.get_mut(message_id) {
        record.replay_card = Some(card);
    }
}

/// Mark `message_id`'s card finished with the text that landed on it.
pub(crate) fn mark_done(decisions: &CardDecisions, message_id: &str, text: &str) {
    mark_done_with_card(decisions, message_id, text, None);
}

/// [`mark_done`] plus an optional exact card surface a Done replay re-acks.
pub(crate) fn mark_done_with_card(
    decisions: &CardDecisions,
    message_id: &str,
    text: &str,
    replay_card: Option<serde_json::Value>,
) {
    if message_id.is_empty() {
        return;
    }
    let mut map = decisions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = map.get_mut(message_id)
        && entry.decided == Decided::Running
    {
        entry.decided = Decided::Done;
        entry.outcome = Some(text.to_string());
        // A confirmation card click may have synced a newer settled surface
        // (cancelled/result) while this task was writing its own card; keep
        // that surface instead of replacing it with the older planned card.
        if replay_card.is_none() || entry.replay_card.is_none() {
            entry.replay_card = replay_card;
        }
    }
}
