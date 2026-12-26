//! `/client`'s busy-switch confirmation and the surfaces its click produces
//! (ADR-0145): a confirmation naming the target Agent Client with the shared
//! interruption sentence, then a buttonless progress/result/cancelled body on
//! the same message. No body carries a form, so the typed-answer freeze rules
//! do not apply.

use serde_json::json;

use crate::config::{ClientKind, ThreadKey};
use crate::feishu::card::element::CardElement;
use crate::feishu::card::shell::card_shell;

/// The action tag the click carries; the verb is registered in
/// `src/bridge/card_action/`.
pub(crate) const CLIENT_SWITCH_ACTION: &str = "client_switch";
pub(crate) const CLIENT_SWITCH_CONFIRM_OP: &str = "confirm";
pub(crate) const CLIENT_SWITCH_CANCEL_OP: &str = "cancel";

fn display_target(target_id: &str) -> &str {
    if target_id.is_empty() { "?" } else { target_id }
}

fn title(target_id: &str) -> String {
    format!("♻️ 切换 Agent Client `{}`", display_target(target_id))
}

/// The confirmation card a busy `/client <id>` posts. `interruption` is the
/// already-rendered [`crate::bridge::restart::Interruption::sentence`] shared
/// with `/restart-runtime`; both controls carry the target id and the
/// Chat/Topic routing.
pub(crate) fn build_confirm_card(
    target_id: &str,
    kind: ClientKind,
    interruption: &str,
    thread_key: &ThreadKey,
) -> serde_json::Value {
    let target = display_target(target_id);
    let elements = vec![
        CardElement::markdown(format!("将切换到 Agent Client `{target}`（{kind}）并重启 cola。"))
            .into_value(),
        CardElement::markdown(interruption).into_value(),
        CardElement::markdown("以上是发起时的状态；点击确认时 cola 会重新核对配置与目标 Agent Client。")
            .into_value(),
        button(
            "确认切换",
            "danger",
            thread_key,
            target_id,
            CLIENT_SWITCH_CONFIRM_OP,
        ),
        button("取消", "default", thread_key, target_id, CLIENT_SWITCH_CANCEL_OP),
    ];
    card_shell(
        &format!("♻️ 切换到 Agent Client `{target}`？"),
        "orange",
        elements,
    )
}

/// The click's ack: what is happening now. Buttonless, because the click is
/// already spent.
pub(crate) fn build_progress_card(target_id: &str, lead: &str) -> serde_json::Value {
    card_shell(
        &title(target_id),
        "orange",
        vec![CardElement::markdown(lead).into_value()],
    )
}

/// The switch's outcome, PATCHed onto the same message after the ack budget.
pub(crate) fn build_result_card(target_id: &str, text: &str) -> serde_json::Value {
    card_shell(
        &title(target_id),
        "orange",
        vec![CardElement::markdown(text).into_value()],
    )
}

/// The cancel ack.
pub(crate) fn build_cancelled_card(target_id: &str) -> serde_json::Value {
    card_shell(
        &title(target_id),
        "grey",
        vec![CardElement::markdown("已取消切换 Agent Client；配置未改写，cola 未重启。").into_value()],
    )
}

fn button(label: &str, kind: &str, thread_key: &ThreadKey, target_id: &str, op: &str) -> serde_json::Value {
    json!({
        "tag": "button",
        "text": { "tag": "plain_text", "content": label },
        "type": kind,
        "width": "fill",
        "value": {
            "action": CLIENT_SWITCH_ACTION,
            "op": op,
            "target_client": target_id,
            "chat_id": thread_key.chat_id,
            "thread_id": thread_key.thread_id,
        },
    })
}
