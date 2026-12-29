//! `/restart-runtime`'s cards (ADR-0128): the confirmation a busy restart must
//! ask for, and the two terminal surfaces its click produces.
//!
//! One card, three bodies: the confirmation carries the interruption counts,
//! the click's ack says the restart is running (the ack is what survives
//! Feishu restoring the pre-click card, pitfall `card-repaints`), and the
//! spawned restart PATCHes the same message with its outcome. No body renders
//! a form, so none of the typed-answer freeze rules apply.

use serde_json::json;

use crate::config::{ClientKind, ThreadKey};
use crate::feishu::card::element::CardElement;
use crate::feishu::card::shell::card_shell;

/// The action tag the click carries; the verb is registered in
/// `src/bridge/card_action/`.
pub(crate) const RESTART_ACTION: &str = "restart_runtime";
pub(crate) const RESTART_CONFIRM_OP: &str = "confirm";
pub(crate) const RESTART_CANCEL_OP: &str = "cancel";

/// The runtime's display name, the one noun the three cards and the command's
/// replies share.
pub(crate) fn runtime_noun(kind: ClientKind) -> &'static str {
    match kind {
        ClientKind::Opencode => "OpenCode 服务器",
        ClientKind::Codex => "Codex app-server daemon",
        ClientKind::Acp => "ACP Agent 进程",
    }
}

/// The confirmation card. `interruption` is the already-rendered count
/// sentence (the bridge owns the numbers); the blind spot and the snapshot
/// caveat are fixed copy so no caller can drop them.
pub(crate) fn build_confirm_card(
    kind: ClientKind,
    interruption: &str,
    thread_key: &ThreadKey,
) -> serde_json::Value {
    let elements = vec![
        CardElement::markdown(interruption).into_value(),
        CardElement::markdown("同一 runtime 上其他客户端的会话也可能受影响，cola 看不到它们。").into_value(),
        CardElement::markdown("以上是发起时的状态；点击时 cola 会重新核对。").into_value(),
        button("重启", "danger", thread_key, RESTART_CONFIRM_OP),
        button("取消", "default", thread_key, RESTART_CANCEL_OP),
    ];
    card_shell(&format!("♻️ 重启 {}？", runtime_noun(kind)), "orange", elements)
}

/// The click's ack: what is happening now. Always buttonless — the click is
/// already spent, and a replacement carrying controls would invite a second
/// one.
pub(crate) fn build_progress_card(kind: ClientKind, lead: &str) -> serde_json::Value {
    card_shell(
        &format!("♻️ 重启 {}", runtime_noun(kind)),
        "orange",
        vec![CardElement::markdown(lead).into_value()],
    )
}

/// The restart's outcome, PATCHed onto the same message once the spawned work
/// returns.
pub(crate) fn build_result_card(kind: ClientKind, text: &str) -> serde_json::Value {
    card_shell(
        &format!("♻️ 重启 {}", runtime_noun(kind)),
        "orange",
        vec![CardElement::markdown(text).into_value()],
    )
}

/// The cancel ack.
pub(crate) fn build_cancelled_card(kind: ClientKind) -> serde_json::Value {
    card_shell(
        &format!("♻️ 重启 {}", runtime_noun(kind)),
        "grey",
        vec![CardElement::markdown("已取消重启。").into_value()],
    )
}

fn button(label: &str, kind: &str, thread_key: &ThreadKey, op: &str) -> serde_json::Value {
    json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": label },
        "type": kind,
        "width": "fill",
        "value": {
            "action": RESTART_ACTION,
            "op": op,
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
        },
    })
}
