//! `/restart-runtime` (ADR-0128): plan first, confirm only when the restart
//! would interrupt cola's own work, then execute.
//!
//! The command and the confirmation card's click share this module so the
//! counting rule and the copy cannot drift: the command asks the plan, counts,
//! and either restarts or posts [`crate::feishu::card::restart::build_confirm_card`];
//! the click recounts (the card is a snapshot) and executes.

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
    /// Question/Permission cards surfaced and not yet answered.
    pub(crate) requests: usize,
    /// Live Background Tasks and child Agent Runs a restart kills with the
    /// runtime.
    pub(crate) runs: usize,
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
        format!("将中断 {}。", parts.join("、"))
    }
}

/// The cola-wide count a restart would interrupt.
pub(crate) async fn count(flow: &FlowHandles) -> Interruption {
    let turns = flow.waits.inflight.lock().await.len();
    let requests = flow.requests.permission.sent_cards.lock().await.len()
        + flow.requests.question.sent_cards.lock().await.len();
    let runs = flow.cards.live_run_count().await;
    Interruption {
        turns,
        requests,
        runs,
    }
}

/// Execute the restart the plan promised.
pub(crate) async fn execute(flow: &FlowHandles) -> Result<RestartOutcome> {
    flow.backend.restart_server().await
}

/// The reply for a plan that will not restart anything. The remedy is per
/// client (ADR-0128 decision 6): OpenCode's Coexistent server has no single
/// command, Codex's daemon does.
pub(crate) fn plan_text(kind: ClientKind, plan: RestartPlan) -> String {
    match (kind, plan) {
        (ClientKind::Opencode, RestartPlan::NotOwned) => {
            "这个 OpenCode 服务器由其他程序启动，cola 不会重启它；请在启动它的工具里重启。".to_string()
        }
        (ClientKind::Codex, RestartPlan::NotOwned) => {
            "Codex app-server daemon 由 Codex 自己管理，cola 不会重启它；在终端运行 \
             `codex app-server daemon restart`。"
                .to_string()
        }
        (ClientKind::Opencode, RestartPlan::NoServer { may_start: true }) => {
            "当前没有正在运行的 OpenCode 服务器；下一条消息会在需要时启动一个。".to_string()
        }
        (ClientKind::Opencode, RestartPlan::NoServer { may_start: false }) => {
            "当前没有正在运行的 OpenCode 服务器；start_server = \"never\"，cola 不会代为启动。".to_string()
        }
        (ClientKind::Codex, RestartPlan::NoServer { may_start: true }) => {
            "没有发现 Codex app-server daemon；下一条消息会按 start_server 策略尝试启动。".to_string()
        }
        (ClientKind::Codex, RestartPlan::NoServer { may_start: false }) => {
            "没有发现 Codex app-server daemon；start_server = \"never\"，cola 不会代为启动。".to_string()
        }
        // The plan already said restartable; a caller that reaches here is
        // asking the wrong question, and the honest answer names no action.
        (_, RestartPlan::Restartable) => format!("{}可以重启。", runtime_noun(kind)),
    }
}

/// The reply for a completed restart.
pub(crate) fn outcome_text(kind: ClientKind, outcome: RestartOutcome) -> String {
    match outcome {
        RestartOutcome::Restarted => format!("♻️ 已重启 {}。", runtime_noun(kind)),
        RestartOutcome::RestartedService => {
            "♻️ 已重启 OpenCode 托管服务（Shared Service）；cola 会在几秒内重新连接。".to_string()
        }
        RestartOutcome::NotOwned => plan_text(kind, RestartPlan::NotOwned),
        RestartOutcome::NoServer => plan_text(kind, RestartPlan::NoServer { may_start: false }),
    }
}

/// The click's ack lead: the card is the snapshot, and the click says which
/// state it found.
pub(crate) fn progress_lead(interruption: Interruption) -> String {
    if interruption.is_empty() {
        "已无进行中的回合，正在重启…".to_string()
    } else {
        format!("{}正在重启…", interruption.sentence())
    }
}

/// Run the restart a click confirmed and PATCH the clicked card with the
/// outcome. Split out of the card-action verb so a test can drive it without a
/// spawned task or a click budget.
pub(crate) async fn perform(flow: &FlowHandles, kind: ClientKind, message_id: &str) {
    let text = match execute(flow).await {
        Ok(outcome) => outcome_text(kind, outcome),
        Err(e) => format!("重启失败：{e}"),
    };
    let card = crate::feishu::card::restart::build_result_card(kind, &text);
    if message_id.is_empty() {
        tracing::warn!("restart finished with no card to patch: {text}");
        return;
    }
    if let Err(e) = flow.platform.update_message(message_id, &card).await {
        tracing::warn!("restart result card update failed: {e}");
    }
}
