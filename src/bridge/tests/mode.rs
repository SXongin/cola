//! `/mode` — Codex Thread Settings control, text form and confirmation
//! (ADR-0142, #1476).

use serde_json::Value;

use super::drain::{assistant, scripted_app_prepared, user};
use crate::backend::types::{
    SessionStatus, ThreadSettingChoice, ThreadSettingField, ThreadSettingKind, ThreadSettingRisk,
    ThreadSettings,
};
use crate::bridge::session::PendingEntry;
use crate::bridge::test_support::*;
use crate::config::ThreadKey;

fn choice(value: &str, label: &str, risk: ThreadSettingRisk) -> ThreadSettingChoice {
    ThreadSettingChoice {
        value: value.into(),
        label: label.into(),
        risk,
    }
}

fn mode_settings(approval: Option<&str>, sandbox: Option<&str>, update_available: bool) -> ThreadSettings {
    ThreadSettings {
        fields: vec![
            ThreadSettingField {
                kind: ThreadSettingKind::ApprovalPolicy,
                current: approval.map(str::to_string),
                choices: vec![
                    choice("untrusted", "不可信", ThreadSettingRisk::Direct),
                    choice("on-request", "按需询问", ThreadSettingRisk::Direct),
                    choice("never", "从不询问", ThreadSettingRisk::ConfirmationRequired),
                ],
            },
            ThreadSettingField {
                kind: ThreadSettingKind::Sandbox,
                current: sandbox.map(str::to_string),
                choices: vec![
                    choice("read-only", "只读", ThreadSettingRisk::Direct),
                    choice("workspace-write", "工作区可写", ThreadSettingRisk::Direct),
                    choice(
                        "danger-full-access",
                        "完全放行",
                        ThreadSettingRisk::ConfirmationRequired,
                    ),
                ],
            },
        ],
        update_available,
    }
}

fn transcript() -> crate::backend::SessionTranscript {
    crate::backend::SessionTranscript::new(vec![
        user("msg_cola_anchor", 1_000, "做点活"),
        assistant(2_000, "答案。"),
    ])
}

async fn mode_app(
    approval: Option<&str>,
    sandbox: Option<&str>,
    update_available: bool,
) -> (
    tempfile::TempDir,
    std::sync::Arc<App>,
    std::sync::Arc<MockBackend>,
    std::sync::Arc<RecordingPlatform>,
) {
    let settings = mode_settings(approval, sandbox, update_available);
    scripted_app_prepared(
        vec![transcript()],
        Some(SessionStatus::Idle),
        |_| {},
        move |backend| {
            backend.given_thread_settings("ses_test", settings);
        },
    )
    .await
}

async fn posted_cards(platform: &RecordingPlatform) -> Vec<Value> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } | PlatformCall::SendCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect()
}

async fn last_reply_text(platform: &RecordingPlatform) -> Option<String> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
}

fn button_with(
    card: &Value,
    action: &str,
    op: Option<&str>,
    field: Option<&str>,
    value: Option<&str>,
) -> Value {
    card_buttons(card)
        .into_iter()
        .find(|button| {
            let payload = &button["value"];
            payload.get("action").and_then(Value::as_str) == Some(action)
                && op.is_none_or(|op| payload.get("op").and_then(Value::as_str) == Some(op))
                && field.is_none_or(|field| payload.get("field").and_then(Value::as_str) == Some(field))
                && value.is_none_or(|value| payload.get("value").and_then(Value::as_str) == Some(value))
        })
        .unwrap_or_else(|| panic!("no matching {action}/{op:?}/{field:?}/{value:?} button: {card}"))["value"]
        .clone()
}

fn select_button(card: &Value, field: &str, value: &str) -> Value {
    button_with(
        card,
        crate::feishu::card::thread_settings::MODE_ACTION,
        Some(crate::feishu::card::thread_settings::MODE_OP_SELECT),
        Some(field),
        Some(value),
    )
}

fn confirm_button(card: &Value) -> Value {
    button_with(
        card,
        crate::feishu::card::thread_settings::MODE_ACTION,
        Some(crate::feishu::card::thread_settings::MODE_OP_CONFIRM),
        None,
        None,
    )
}

fn cancel_button(card: &Value) -> Value {
    button_with(
        card,
        crate::feishu::card::thread_settings::MODE_ACTION,
        Some(crate::feishu::card::thread_settings::MODE_OP_CANCEL),
        None,
        None,
    )
}

fn progress_ack(result: Option<crate::bridge::handler::CardActionResult>) -> Value {
    let card = result
        .expect("the click is answered")
        .card
        .expect("the click acks with a progress card");
    assert!(
        card_buttons(&card).is_empty(),
        "the progress ack is control-free so buttons cannot be double-clicked: {card}"
    );
    assert!(
        card_text(&card).contains("正在"),
        "the progress ack explains the work: {card}"
    );
    card
}

async fn wait_for_patch(platform: &RecordingPlatform, message_id: &str, needle: &str) -> Value {
    wait_for(
        &format!("mode card {message_id} patched with {needle:?}"),
        || async {
            let calls = platform.calls.lock().await;
            calls.iter().rev().find_map(|call| match call {
                PlatformCall::UpdateMessage {
                    message_id: mid,
                    card,
                } if mid == message_id && card_text(card).contains(needle) => Some(card.clone()),
                _ => None,
            })
        },
    )
    .await
}

#[tokio::test]
async fn mode_no_arg_opens_control_card_with_current_values_and_choices() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode", "msg_mode").await;
    let cards = posted_cards(&platform).await;
    assert_eq!(cards.len(), 1, "one control card is posted");
    let card = &cards[0];
    let text = card_text(card);
    assert!(
        text.contains("on-request")
            && text.contains("按需询问")
            && text.contains("read-only")
            && text.contains("只读"),
        "current approval and sandbox are shown: {text}"
    );
    for label in ["不可信", "从不询问", "工作区可写", "完全放行"] {
        assert!(text.contains(label), "the card offers {label}: {text}");
    }
    assert_eq!(card_buttons(card).len(), 6, "one button per available value");
    assert!(
        card_tags(card, ElementTag::Form).is_empty(),
        "the control card uses no form: {card}"
    );
    assert!(
        card_tags(card, ElementTag::Overflow).is_empty(),
        "the control card uses no overflow control: {card}"
    );
    assert_eq!(
        backend.thread_settings_read_calls.lock().await.as_slice(),
        &["ses_test".to_string()],
        "one settings read for the active session"
    );
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "opening the card sends no mutation"
    );
}

#[tokio::test]
async fn mode_text_one_value_updates_only_approval_policy() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode untrusted", "msg_mode").await;
    let reply = last_reply_text(&platform).await.expect("a text confirmation");
    assert!(
        reply.contains("已更新") && reply.contains("不可信") && reply.contains("untrusted"),
        "the reply confirms the confirmed setting: {reply}"
    );
    let calls = backend.thread_settings_update_calls.lock().await;
    assert_eq!(calls.len(), 1, "one partial update");
    assert_eq!(calls[0].session_id, "ses_test");
    assert_eq!(calls[0].patch.approval_policy.as_deref(), Some("untrusted"));
    assert_eq!(calls[0].patch.sandbox, None, "no sandboxPolicy is sent");
}

#[tokio::test]
async fn mode_text_two_values_update_both_changed_fields() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode untrusted workspace-write", "msg_mode").await;
    let reply = last_reply_text(&platform).await.expect("a text confirmation");
    assert!(
        reply.contains("untrusted") && reply.contains("workspace-write") && reply.contains("已更新"),
        "both changes are confirmed: {reply}"
    );
    let calls = backend.thread_settings_update_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].patch.approval_policy.as_deref(), Some("untrusted"));
    assert_eq!(calls[0].patch.sandbox.as_deref(), Some("workspace-write"));
}

#[tokio::test]
async fn mode_invalid_values_return_named_refusals_without_update() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode bogus", "msg_bad_approval").await;
    let approval_reply = last_reply_text(&platform).await.expect("refusal");
    assert!(
        approval_reply.contains("approvalPolicy")
            && approval_reply.contains("bogus")
            && approval_reply.contains("无效")
            && approval_reply.contains("on-request"),
        "an invalid approval policy is refused by name with the choices: {approval_reply}"
    );
    send_command(&app, "/mode on-request bogus-sandbox", "msg_bad_sandbox").await;
    let sandbox_reply = last_reply_text(&platform).await.expect("refusal");
    assert!(
        sandbox_reply.contains("sandbox")
            && sandbox_reply.contains("bogus-sandbox")
            && sandbox_reply.contains("无效")
            && sandbox_reply.contains("workspace-write"),
        "an invalid sandbox is refused by name with the choices: {sandbox_reply}"
    );
    send_command(&app, "/mode on-request read-only extra", "msg_bad_usage").await;
    let usage_reply = last_reply_text(&platform).await.expect("usage refusal");
    assert!(
        usage_reply.contains("/mode <approval> [sandbox]"),
        "extra values get usage: {usage_reply}"
    );
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "an invalid value sends no mutation"
    );
}

#[tokio::test]
async fn mode_pending_session_is_refused_as_active_only_without_server_call() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    let key = ThreadKey::new("chat_1".into(), "chat_1".into());
    seed_pending(&app, PendingEntry::new(key, fixture_dir("work/pending"))).await;
    send_command(&app, "/mode", "msg_mode").await;
    send_command(&app, "/mode never", "msg_mode_set").await;
    let replies = platform.texts().await;
    assert_eq!(replies.len(), 2, "both forms answer a text refusal");
    for reply in &replies {
        assert!(
            reply.contains("Active Session") && reply.contains("Pending Session"),
            "the refusal names the Active-session-only rule: {reply}"
        );
    }
    assert!(posted_cards(&platform).await.is_empty(), "no mode card is posted");
    assert!(
        backend.thread_settings_read_calls.lock().await.is_empty(),
        "a Pending Session sends no settings read"
    );
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "a Pending Session sends no settings update"
    );
}

#[tokio::test]
async fn mode_without_thread_settings_capability_is_unavailable_and_shows_no_card() {
    let transcript = transcript();
    let (_dir, app, backend, platform) =
        scripted_app_prepared(vec![transcript], Some(SessionStatus::Idle), |_| {}, |_| {}).await;
    send_command(&app, "/mode", "msg_mode").await;
    send_command(&app, "/mode on-request", "msg_mode_set").await;
    let replies = platform.texts().await;
    assert_eq!(replies.len(), 2);
    for reply in &replies {
        assert!(
            reply.contains("Thread Settings") && reply.contains("不可用"),
            "the capability refusal keeps the existing convention: {reply}"
        );
    }
    assert!(
        posted_cards(&platform).await.is_empty(),
        "no mode surface is shown"
    );
    assert!(backend.thread_settings_update_calls.lock().await.is_empty());
}

#[tokio::test]
async fn mode_card_widening_requires_confirmation_and_cancel_sends_nothing() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode", "msg_mode").await;
    let card = posted_cards(&platform)
        .await
        .last()
        .cloned()
        .expect("control card");
    let ack = progress_ack(
        app.host_action_on_message(select_button(&card, "approvalPolicy", "never"), "om_mode")
            .await,
    );
    assert!(!card_text(&ack).contains("从不询问"));
    let confirmation = wait_for_patch(&platform, "om_mode", "请确认放宽当前线程权限").await;
    let text = card_text(&confirmation);
    assert!(
        text.contains("按需询问") && text.contains("从不询问") && text.contains("后果"),
        "the confirmation names the change and consequence: {text}"
    );
    assert!(
        text.contains("不再请求审批"),
        "the never consequence is explicit: {text}"
    );
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "opening the confirmation sends no update"
    );
    let cancelled = app
        .host_action_on_message(cancel_button(&confirmation), "om_mode")
        .await
        .expect("cancel click");
    assert!(
        card_text(&cancelled.card.expect("cancel ack card")).contains("已取消"),
        "cancelling confirms no mutation"
    );
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "cancelling sends no update"
    );
    progress_ack(
        app.host_action_on_message(confirm_button(&confirmation), "om_mode")
            .await,
    );
    let refreshed = wait_for_patch(&platform, "om_mode", "已更新：审批策略：从不询问").await;
    let calls = backend.thread_settings_update_calls.lock().await;
    assert_eq!(calls.len(), 1, "confirm sends the one update");
    assert_eq!(calls[0].patch.approval_policy.as_deref(), Some("never"));
    assert_eq!(calls[0].patch.sandbox, None, "only approvalPolicy changes");
    assert!(
        card_text(&refreshed).contains("从不询问") && card_text(&refreshed).contains("never"),
        "the refreshed card shows the confirmed value: {refreshed}"
    );
}

#[tokio::test]
async fn mode_card_tightening_applies_directly_and_sandbox_widening_confirms() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode", "msg_mode").await;
    let card = posted_cards(&platform)
        .await
        .last()
        .cloned()
        .expect("control card");
    progress_ack(
        app.host_action_on_message(select_button(&card, "sandbox", "workspace-write"), "om_mode")
            .await,
    );
    let direct_card = wait_for_patch(&platform, "om_mode", "已更新：沙盒：工作区可写").await;
    assert!(
        backend.thread_settings_update_calls.lock().await.len() == 1,
        "a tighter sandbox applies directly"
    );
    assert!(
        card_text(&direct_card).contains("workspace-write") && card_text(&direct_card).contains("工作区可写"),
        "the refreshed card shows the new sandbox: {direct_card}"
    );
    progress_ack(
        app.host_action_on_message(
            select_button(&direct_card, "sandbox", "danger-full-access"),
            "om_mode",
        )
        .await,
    );
    let confirmation = wait_for_patch(&platform, "om_mode", "请确认放宽当前线程权限").await;
    let text = card_text(&confirmation);
    assert!(
        text.contains("工作区可写") && text.contains("完全放行") && text.contains("移除沙盒与网络限制"),
        "the confirmation names the change and consequence: {text}"
    );
    assert_eq!(
        backend.thread_settings_update_calls.lock().await.len(),
        1,
        "the widening sends nothing before confirm"
    );
    progress_ack(
        app.host_action_on_message(confirm_button(&confirmation), "om_mode")
            .await,
    );
    let refreshed = wait_for_patch(&platform, "om_mode", "已更新：沙盒：完全放行").await;
    assert!(card_text(&refreshed).contains("danger-full-access"));
    let calls = backend.thread_settings_update_calls.lock().await;
    assert_eq!(calls.len(), 2, "confirm sends the sandbox-only update");
    assert_eq!(calls[1].patch.approval_policy, None, "no approvalPolicy is sent");
    assert_eq!(
        calls[1].patch.sandbox.as_deref(),
        Some("danger-full-access"),
        "only sandboxPolicy changes"
    );
}

#[tokio::test]
async fn mode_text_widening_confirms_and_cancel_sends_nothing() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode never", "msg_mode").await;
    let cards = posted_cards(&platform).await;
    let confirmation = cards.last().expect("a confirmation card, not a text update");
    let text = card_text(confirmation);
    assert!(
        text.contains("按需询问") && text.contains("从不询问") && text.contains("后果"),
        "the text form shares the confirmation copy: {text}"
    );
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "the text form sends no update before confirm"
    );
    app.host_action_on_message(cancel_button(confirmation), "om_confirm")
        .await
        .expect("cancel click");
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "declining sends no mutation"
    );
}

#[tokio::test]
async fn mode_text_tightening_applies_directly_and_sandbox_widening_sends_only_sandbox() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode untrusted", "msg_mode_tighten").await;
    let reply = last_reply_text(&platform).await.expect("direct update reply");
    assert!(
        reply.contains("已更新") && reply.contains("untrusted"),
        "restoring a safer approval policy applies directly: {reply}"
    );
    assert_eq!(
        backend.thread_settings_update_calls.lock().await.len(),
        1,
        "the direct change sent an update"
    );
    send_command(&app, "/mode untrusted danger-full-access", "msg_mode_widen").await;
    let cards = posted_cards(&platform).await;
    let confirmation = cards.last().expect("sandbox widening confirms");
    assert!(
        card_text(confirmation).contains("完全放行"),
        "the confirmation names danger-full-access: {confirmation}"
    );
    assert_eq!(
        backend.thread_settings_update_calls.lock().await.len(),
        1,
        "no update before confirmation"
    );
    progress_ack(
        app.host_action_on_message(confirm_button(confirmation), "om_confirm")
            .await,
    );
    let refreshed = wait_for_patch(&platform, "om_confirm", "已更新：沙盒：完全放行").await;
    assert!(card_text(&refreshed).contains("danger-full-access"));
    let calls = backend.thread_settings_update_calls.lock().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[1].patch.approval_policy, None,
        "approval was already untrusted, so only sandboxPolicy is sent"
    );
    assert_eq!(calls[1].patch.sandbox.as_deref(), Some("danger-full-access"));
}

#[tokio::test]
async fn mode_card_unknown_op_and_missing_message_id_refuse_without_mutation() {
    let (_dir, app, backend, _platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    let unknown = app
        .host_action_on_message(
            serde_json::json!({
                "action": "mode",
                "op": "bogus",
                "chat_id": "chat_1",
                "thread_id": "chat_1",
                "session_id": "ses_test",
            }),
            "om_mode",
        )
        .await
        .expect("unknown op is answered");
    assert!(unknown.card.is_none());
    assert!(
        unknown
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("未知")),
        "an unknown op is refused instead of silently dropped: {:?}",
        unknown.toast
    );
    let missing = app
        .host_action(serde_json::json!({
            "action": "mode",
            "op": "select",
            "field": "approvalPolicy",
            "value": "untrusted",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
            "session_id": "ses_test",
        }))
        .await
        .expect("missing message id is answered");
    assert!(missing.card.is_none());
    assert!(
        missing
            .toast
            .as_deref()
            .is_some_and(|toast| toast.contains("无法定位")),
        "a click without a card message id refuses without feedback: {:?}",
        missing.toast
    );
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "cheap callback refusals send no mutation"
    );
}

async fn hold_store_lock_past_ack_budget(app: &Arc<App>) -> tokio::task::JoinHandle<()> {
    let guard = app.sessions.clone().lock_owned().await;
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(2_200)).await;
        drop(guard);
    })
}

#[tokio::test]
async fn mode_card_click_acks_before_store_lock_and_patches_after_release() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), true).await;
    send_command(&app, "/mode", "msg_mode").await;
    let card = posted_cards(&platform)
        .await
        .last()
        .cloned()
        .expect("control card");

    let releaser = hold_store_lock_past_ack_budget(&app).await;
    let started = std::time::Instant::now();
    let ack = progress_ack(
        app.host_action_on_message(select_button(&card, "sandbox", "workspace-write"), "om_mode")
            .await,
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < crate::feishu::ws::CARD_ACK_BUDGET,
        "a held SessionStore lock must not delay the click ack: {elapsed:?}"
    );
    assert!(!card_text(&ack).contains("工作区可写"), "{ack}");
    releaser.await.expect("lock releaser");
    let direct_card = wait_for_patch(&platform, "om_mode", "已更新：沙盒：工作区可写").await;
    assert!(card_text(&direct_card).contains("工作区可写"));

    let releaser = hold_store_lock_past_ack_budget(&app).await;
    let started = std::time::Instant::now();
    let ack = progress_ack(
        app.host_action_on_message(
            select_button(&direct_card, "sandbox", "danger-full-access"),
            "om_mode",
        )
        .await,
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < crate::feishu::ws::CARD_ACK_BUDGET,
        "a widening click acks inside the budget despite the held lock: {elapsed:?}"
    );
    assert!(!card_text(&ack).contains("完全放行"), "{ack}");
    releaser.await.expect("lock releaser");
    let confirmation = wait_for_patch(&platform, "om_mode", "请确认放宽当前线程权限").await;

    let releaser = hold_store_lock_past_ack_budget(&app).await;
    let started = std::time::Instant::now();
    progress_ack(
        app.host_action_on_message(confirm_button(&confirmation), "om_mode")
            .await,
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < crate::feishu::ws::CARD_ACK_BUDGET,
        "a confirm click acks inside the budget despite the held lock: {elapsed:?}"
    );
    releaser.await.expect("lock releaser");
    let refreshed = wait_for_patch(&platform, "om_mode", "已更新：沙盒：完全放行").await;
    assert!(card_text(&refreshed).contains("danger-full-access"));
    let calls = backend.thread_settings_update_calls.lock().await;
    assert_eq!(calls.len(), 2, "one direct update and one confirmed update");
    assert_eq!(calls[0].patch.sandbox.as_deref(), Some("workspace-write"));
    assert_eq!(calls[1].patch.sandbox.as_deref(), Some("danger-full-access"));
}

#[tokio::test]
async fn mode_card_click_acks_inside_budget_and_patches_result_after_ack() {
    let settings = mode_settings(Some("on-request"), Some("read-only"), true);
    let (_dir, app, backend, platform) = scripted_app_prepared(
        vec![transcript()],
        Some(SessionStatus::Idle),
        |_| {},
        move |backend| {
            backend.given_thread_settings("ses_test", settings);
            *backend
                .thread_settings_delay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(std::time::Duration::from_millis(1_100));
        },
    )
    .await;
    send_command(&app, "/mode", "msg_mode").await;
    let card = posted_cards(&platform)
        .await
        .last()
        .cloned()
        .expect("control card");
    let started = std::time::Instant::now();
    let ack = progress_ack(
        app.host_action_on_message(select_button(&card, "approvalPolicy", "untrusted"), "om_mode")
            .await,
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < crate::feishu::ws::CARD_ACK_BUDGET,
        "the click acks with the progress card inside the budget: {elapsed:?}"
    );
    assert!(card_text(&ack).contains("正在"), "{ack}");
    assert!(
        platform.calls.lock().await.iter().all(
            |call| !matches!(call, PlatformCall::UpdateMessage { message_id, .. } if message_id == "om_mode")
        ),
        "no result patch is written before the spawned work and ack budget"
    );
    let patched = wait_for_patch(&platform, "om_mode", "已更新：审批策略：不可信").await;
    assert!(card_text(&patched).contains("untrusted"));
    let calls = backend.thread_settings_update_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].patch.approval_policy.as_deref(), Some("untrusted"));
    assert_eq!(calls[0].patch.sandbox, None);
}

#[tokio::test]
async fn mode_without_settings_update_is_read_only_and_refuses_mutation() {
    let (_dir, app, backend, platform) = mode_app(Some("on-request"), Some("read-only"), false).await;
    send_command(&app, "/mode", "msg_mode").await;
    let cards = posted_cards(&platform).await;
    let card = cards.last().expect("read-only control card");
    let text = card_text(card);
    assert!(
        text.contains("on-request")
            && text.contains("按需询问")
            && text.contains("read-only")
            && text.contains("只读"),
        "the read-only card still shows readable values: {text}"
    );
    assert!(
        text.contains("thread/settings/update") && text.contains("只读"),
        "the read-only card names the unsupported method: {text}"
    );
    assert!(
        card_buttons(card).is_empty(),
        "a read-only server offers no mutation buttons: {card}"
    );
    send_command(&app, "/mode never", "msg_mode_set").await;
    let reply = last_reply_text(&platform).await.expect("unsupported refusal");
    assert!(
        reply.contains("thread/settings/update") && reply.contains("不支持") && reply.contains("只读"),
        "mutation is refused with the named unsupported method: {reply}"
    );
    assert!(
        backend.thread_settings_update_calls.lock().await.is_empty(),
        "no mutation is sent to a read-only server"
    );
}
