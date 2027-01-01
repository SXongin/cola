//! Thread Settings surfaces (ADR-0142, #1476): the Session Card's read-only
//! mode line and the `/mode` control/confirmation cards.
//!
//! The one-shot Session Card never carries controls; when both server-owned
//! fields are known it names the current approval policy and sandbox, and when
//! either is unknown or the client does not publish the capability it omits
//! the line rather than fabricating a default.

use serde_json::{Value, json};

use crate::backend::types::{
    ThreadSettingField, ThreadSettingKind, ThreadSettingRisk, ThreadSettings, ThreadSettingsPatch,
};
use crate::config::ThreadKey;

use super::budget::SurfaceBudget;
use super::clip;
use super::element::CardElement;
use super::sanitize::{CardMarkdown, sanitize_markdown};
use super::shell::card_shell;

/// The card action tag and ops `/mode` uses (registered in `card_action`).
pub(crate) const MODE_ACTION: &str = "mode";
pub(crate) const MODE_OP_SELECT: &str = "select";
pub(crate) const MODE_OP_CONFIRM: &str = "confirm";
pub(crate) const MODE_OP_CANCEL: &str = "cancel";
pub(crate) const MODE_OP_CHOOSE: &str = "choose";

/// One mode-line clip, before the markdown sanitizer expands `<`.
const MODE_LINE_CHARS: usize = 400;
/// One control-card markdown block's clip.
const MODE_CARD_BLOCK_CHARS: usize = 1_200;
/// One mode button label's clip (one line, Feishu buttons stay compact).
const MODE_BUTTON_LABEL_CHARS: usize = 80;

/// One changed field the confirmation card names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModeChange {
    pub(crate) kind: ThreadSettingKind,
    pub(crate) from: Option<String>,
    pub(crate) to: String,
}

/// The operator-facing field name.
pub(crate) fn field_label(kind: ThreadSettingKind) -> &'static str {
    match kind {
        ThreadSettingKind::ApprovalPolicy => "审批策略",
        ThreadSettingKind::Sandbox => "沙盒",
    }
}

/// The label of `value` in the field's choices, or the value itself.
pub(crate) fn choice_label(settings: &ThreadSettings, kind: ThreadSettingKind, value: &str) -> String {
    settings
        .field(kind)
        .and_then(|field| field.choices.iter().find(|choice| choice.value == value))
        .map(|choice| choice.label.clone())
        .unwrap_or_else(|| value.to_string())
}

fn field_text(field: &ThreadSettingField) -> Option<String> {
    let current = field.current.as_deref()?;
    let label = field
        .choices
        .iter()
        .find(|choice| choice.value == current)
        .map(|choice| choice.label.as_str());
    Some(match label {
        Some(label) => format!("{label}（`{current}`）"),
        None => format!("`{current}`"),
    })
}

/// The displayed current value of one field, never a fabricated default.
pub(crate) fn current_field_text(settings: &ThreadSettings, kind: ThreadSettingKind) -> String {
    match settings.field(kind).and_then(field_text) {
        Some(text) => text,
        None => "未知（服务器未报告）".to_string(),
    }
}

fn clipped_markdown(content: &str) -> Value {
    let clipped = clip::clip(content).cut(SurfaceBudget::chars(MODE_CARD_BLOCK_CHARS));
    CardElement::markdown(sanitize_markdown(&clipped)).into_value()
}

/// The card's single read-only mode line, omitted unless both fields carry a
/// known current value.
pub(crate) fn mode_line(settings: Option<&ThreadSettings>) -> Option<String> {
    let settings = settings?;
    let approval = field_text(settings.field(ThreadSettingKind::ApprovalPolicy)?)?;
    let sandbox = field_text(settings.field(ThreadSettingKind::Sandbox)?)?;
    let raw = format!("**当前模式**：审批策略 {approval} · 沙盒 {sandbox}");
    let clipped = clip::clip(&raw).cut(SurfaceBudget::chars(MODE_LINE_CHARS));
    Some(CardMarkdown::new().clean(&clipped))
}

/// The `/mode` control card: current values plus one button per available
/// value, no form or overflow. A read-only server keeps the values visible
/// with no mutation buttons and names the unsupported update method.
/// The immediate ack card for a select/confirm click: control-free, so the
/// clicked buttons cannot be clicked twice while the spawned work runs.
pub(crate) fn build_mode_progress_card(lead: &str) -> Value {
    card_shell("🎛 线程模式", "blue", vec![clipped_markdown(lead)])
}

/// The out-of-ack error/refusal card: control-free because the click's
/// original controls are already gone; a later `/mode` opens a fresh card.
pub(crate) fn build_mode_error_card(text: &str) -> Value {
    card_shell("🎛 线程模式", "orange", vec![clipped_markdown(text)])
}

/// The control-free ack for a `/mode` Session Config Option click.
pub(crate) fn build_session_mode_progress_card(lead: &str) -> Value {
    card_shell("🎛 会话模式", "blue", vec![clipped_markdown(lead)])
}

/// The out-of-ack error/refusal card for a `/mode` Session Config Option click.
pub(crate) fn build_session_mode_error_card(text: &str) -> Value {
    card_shell("🎛 会话模式", "orange", vec![clipped_markdown(text)])
}

pub(crate) fn build_mode_card(thread_key: &ThreadKey, session_id: &str, settings: &ThreadSettings) -> Value {
    build_mode_card_with_notice(thread_key, session_id, settings, None)
}

/// [`build_mode_card`] with an optional out-of-ack outcome line prepended.
pub(crate) fn build_mode_card_with_notice(
    thread_key: &ThreadKey,
    session_id: &str,
    settings: &ThreadSettings,
    notice: Option<&str>,
) -> Value {
    let approval = current_field_text(settings, ThreadSettingKind::ApprovalPolicy);
    let sandbox = current_field_text(settings, ThreadSettingKind::Sandbox);
    let mut intro = format!("**当前线程模式**\n- 审批策略：{approval}\n- 沙盒：{sandbox}");
    if let Some(notice) = notice {
        intro = format!("{notice}\n\n{intro}");
    }
    let mut elements = Vec::new();
    if !settings.update_available {
        intro.push_str("\n\n服务器不支持 `thread/settings/update`，当前为只读视图，无法在此修改。");
        elements.push(clipped_markdown(&intro));
        return card_shell("🎛 线程模式（只读）", "grey", elements);
    }
    intro.push_str(
        "\n\n点击选项会调用 `thread/settings/update` 修改当前活动线程；放宽到「完全放行」或「从不询问」会先要求确认。",
    );
    elements.push(clipped_markdown(&intro));
    for kind in [ThreadSettingKind::ApprovalPolicy, ThreadSettingKind::Sandbox] {
        let Some(field) = settings.field(kind) else {
            continue;
        };
        elements.push(CardElement::markdown(format!("**{}**", field_label(kind))).into_value());
        for choice in &field.choices {
            let raw = format!("{}（{}）", choice.label, choice.value);
            let label = clip::clip(&raw).cut(SurfaceBudget::chars(MODE_BUTTON_LABEL_CHARS));
            let payload = json!({
                "action": MODE_ACTION,
                "op": MODE_OP_SELECT,
                "chat_id": thread_key.chat_id,
                "thread_id": thread_key.thread_id,
                "session_id": session_id,
                "field": kind.key(),
                "value": choice.value,
            });
            elements.push(CardElement::button(label, "default", payload).into_value());
        }
    }
    card_shell("🎛 线程模式", "blue", elements)
}

fn risk_requires_confirmation(settings: &ThreadSettings, change: &ModeChange) -> bool {
    settings
        .field(change.kind)
        .and_then(|field| field.choices.iter().find(|choice| choice.value == change.to))
        .is_some_and(|choice| choice.risk == ThreadSettingRisk::ConfirmationRequired)
}

fn consequence(kind: ThreadSettingKind, value: &str) -> &'static str {
    match (kind, value) {
        (ThreadSettingKind::ApprovalPolicy, "never") => "该线程不再请求审批，命令会自动放行。",
        (ThreadSettingKind::Sandbox, "danger-full-access") => {
            "将移除沙盒与网络限制，命令以守护进程用户权限运行，且不再有沙盒审批。"
        }
        _ => "会放宽该线程的权限限制。",
    }
}

fn change_sentence(settings: &ThreadSettings, change: &ModeChange) -> String {
    let from = match &change.from {
        Some(value) => format!("{}（`{}`）", choice_label(settings, change.kind, value), value),
        None => "未知（服务器未报告）".to_string(),
    };
    let to = format!(
        "{}（`{}`）",
        choice_label(settings, change.kind, &change.to),
        change.to
    );
    format!("将把{}从 {from} 改为 {to}。", field_label(change.kind))
}

/// The explicit widening confirmation: names each change and the risky
/// consequences; confirm sends the carried patch, cancel sends nothing.
pub(crate) fn build_mode_confirm_card(
    thread_key: &ThreadKey,
    session_id: &str,
    settings: &ThreadSettings,
    changes: &[ModeChange],
    patch: &ThreadSettingsPatch,
) -> Value {
    let mut lines = vec!["**请确认放宽当前线程权限**".to_string()];
    for change in changes {
        lines.push(change_sentence(settings, change));
    }
    for change in changes
        .iter()
        .filter(|change| risk_requires_confirmation(settings, change))
    {
        lines.push(format!("后果：{}", consequence(change.kind, &change.to)));
    }
    let mut elements = vec![clipped_markdown(&lines.join("\n\n"))];
    let mut confirm = json!({
        "action": MODE_ACTION,
        "op": MODE_OP_CONFIRM,
        "chat_id": thread_key.chat_id,
        "thread_id": thread_key.thread_id,
        "session_id": session_id,
    });
    if let Some(approval) = &patch.approval_policy {
        confirm["approvalPolicy"] = json!(approval);
    }
    if let Some(sandbox) = &patch.sandbox {
        confirm["sandbox"] = json!(sandbox);
    }
    elements.push(CardElement::button("确认修改", "danger", confirm).into_value());
    elements.push(
        CardElement::button(
            "取消",
            "default",
            json!({
                "action": MODE_ACTION,
                "op": MODE_OP_CANCEL,
                "chat_id": thread_key.chat_id,
                "thread_id": thread_key.thread_id,
                "session_id": session_id,
            }),
        )
        .into_value(),
    );
    card_shell("⚠️ 确认放宽线程权限？", "orange", elements)
}

/// The cancel ack: no mutation was sent.
pub(crate) fn build_mode_cancelled_card() -> Value {
    card_shell(
        "🎛 线程模式",
        "grey",
        vec![clipped_markdown("已取消，未修改线程模式。")],
    )
}
