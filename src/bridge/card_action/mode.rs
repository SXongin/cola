//! The `/mode` control card's select/confirm/cancel clicks (ADR-0142, #1476).
//!
//! Select/confirm clicks never wait on backend I/O inside the callback: they
//! ack a control-free progress card immediately, spawn the read/plan/apply
//! work, and PATCH the clicked card after the ack budget with the outcome.
//! Cancel stays an immediate buttonless ack with no mutation.

use std::sync::Arc;

use serde_json::Value;
use tokio::time::Instant;

use crate::backend::types::{ThreadSettingKind, ThreadSettingsPatch};
use crate::bridge::card_action::VerbFuture;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::bridge::handles::CommandHandles;
use crate::bridge::mode::{
    ACTIVE_SESSION_ONLY, ChangePlan, ModeTarget, apply_patch, apply_session_mode_choice, capability_text,
    no_change_text, no_session_text, plan_change, read_session_mode_option, read_settings,
    resolve_session_mode_choice, resolve_target, session_mode_card, session_mode_no_change_text,
    session_mode_success_text, success_text, unsupported_update_text,
};
use crate::config::ThreadKey;
use crate::feishu::card::thread_settings::{
    MODE_OP_CANCEL, MODE_OP_CHOOSE, MODE_OP_CONFIRM, MODE_OP_SELECT, ModeChange, build_mode_cancelled_card,
    build_mode_card_with_notice, build_mode_confirm_card, build_mode_error_card, build_mode_progress_card,
    build_session_mode_error_card, build_session_mode_progress_card,
};

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a Value,
    _deadline: Instant,
    callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move { handle(app, value, callback_started).await })
}

fn toast(text: impl Into<String>) -> Option<CardActionResult> {
    Some(CardActionResult {
        card: None,
        toast: Some(text.into()),
    })
}

fn requested_for(kind: ThreadSettingKind, value: &str) -> ThreadSettingsPatch {
    match kind {
        ThreadSettingKind::ApprovalPolicy => ThreadSettingsPatch {
            approval_policy: Some(value.to_string()),
            sandbox: None,
        },
        ThreadSettingKind::Sandbox => ThreadSettingsPatch {
            approval_policy: None,
            sandbox: Some(value.to_string()),
        },
    }
}

fn card_request(value: &Value, op: &str) -> Result<ThreadSettingsPatch, String> {
    match op {
        MODE_OP_SELECT => {
            let kind = match value.get("field").and_then(Value::as_str) {
                Some("approvalPolicy") => ThreadSettingKind::ApprovalPolicy,
                Some("sandbox") => ThreadSettingKind::Sandbox,
                _ => return Err("⚠️ 无效的模式字段。".to_string()),
            };
            let Some(selected) = value.get("value").and_then(Value::as_str) else {
                return Err("⚠️ 未选择模式值。".to_string());
            };
            Ok(requested_for(kind, selected))
        }
        MODE_OP_CONFIRM => {
            let approval = value
                .get("approvalPolicy")
                .and_then(Value::as_str)
                .map(str::to_string);
            let sandbox = value.get("sandbox").and_then(Value::as_str).map(str::to_string);
            if approval.is_none() && sandbox.is_none() {
                return Err("⚠️ 确认回调缺少修改内容。".to_string());
            }
            Ok(ThreadSettingsPatch {
                approval_policy: approval,
                sandbox,
            })
        }
        _ => Err("⚠️ 未知的线程模式操作。".to_string()),
    }
}

async fn patch_after_ack(handles: &CommandHandles, message_id: &str, card: &Value, patch_after: Instant) {
    if patch_after > Instant::now() {
        tokio::time::sleep_until(patch_after).await;
    }
    if let Err(error) = handles.flow.platform.update_message(message_id, card).await {
        tracing::warn!("mode result card update failed: {error}");
    }
}

async fn apply_result(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    session_id: &str,
    directory: Option<&str>,
    patch: &ThreadSettingsPatch,
    changes: &[ModeChange],
) -> Value {
    match apply_patch(handles, session_id, directory, patch).await {
        Ok(updated) => build_mode_card_with_notice(
            thread_key,
            session_id,
            &updated,
            Some(&success_text(&updated, changes)),
        ),
        Err(text) => build_mode_error_card(&text),
    }
}

/// The spawned select/confirm work: resolve the active session, re-read the
/// authoritative settings, validate/confirm against the shared gate, and
/// return the final card.
async fn perform(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    callback_session: Option<&str>,
    requested: &ThreadSettingsPatch,
    select: bool,
) -> Value {
    let (session_id, directory) = match resolve_target(handles, thread_key).await {
        ModeTarget::NoSession => return build_mode_error_card(&no_session_text(thread_key)),
        ModeTarget::Pending => return build_mode_error_card(ACTIVE_SESSION_ONLY),
        ModeTarget::Active {
            session_id,
            directory,
        } => (session_id, directory),
    };
    if let Some(callback_session) = callback_session.filter(|id| !id.is_empty())
        && callback_session != session_id
    {
        return build_mode_error_card("⚠️ 当前会话已切换，请重新打开 `/mode`。");
    }
    let settings = match read_settings(handles, &session_id, directory.as_deref()).await {
        Ok(Some(settings)) => settings,
        Ok(None) => return build_mode_error_card(&capability_text(handles)),
        Err(error) => return build_mode_error_card(&format!("⚠️ 读取线程模式失败：{error}")),
    };
    match plan_change(&settings, requested) {
        ChangePlan::Invalid(refusal) => build_mode_error_card(&refusal),
        ChangePlan::Unsupported => {
            build_mode_error_card(&unsupported_update_text(handles.flow.backend.client_name()))
        }
        ChangePlan::NoChange => build_mode_card_with_notice(
            thread_key,
            &session_id,
            &settings,
            Some(&no_change_text(&settings)),
        ),
        ChangePlan::Direct { patch, changes } => {
            apply_result(
                handles,
                thread_key,
                &session_id,
                directory.as_deref(),
                &patch,
                &changes,
            )
            .await
        }
        ChangePlan::Confirm { patch, changes } if select => {
            build_mode_confirm_card(thread_key, &session_id, &settings, &changes, &patch)
        }
        ChangePlan::Confirm { patch, changes } => {
            apply_result(
                handles,
                thread_key,
                &session_id,
                directory.as_deref(),
                &patch,
                &changes,
            )
            .await
        }
    }
}

fn resolve_session_mode_click(
    app: &Arc<App>,
    thread_key: &ThreadKey,
    value: &Value,
) -> Result<String, String> {
    if let (Some(token), Some(choice)) = (
        value.get("picker_token").and_then(Value::as_str),
        value.get("picker_choice").and_then(Value::as_str),
    ) {
        return app
            .core
            .picker_choices
            .resolve(token, thread_key, choice)
            .map(|target| target.value)
            .ok_or_else(|| "⚠️ 此会话模式选择已过期，请重新发送 `/mode`。".to_string());
    }
    Ok(value
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

async fn perform_session_mode_choose(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    callback_session: Option<&str>,
    picked: String,
) -> Value {
    let (session_id, directory) = match resolve_target(handles, thread_key).await {
        ModeTarget::NoSession => return build_session_mode_error_card(&no_session_text(thread_key)),
        ModeTarget::Pending => return build_session_mode_error_card(ACTIVE_SESSION_ONLY),
        ModeTarget::Active {
            session_id,
            directory,
        } => (session_id, directory),
    };
    if let Some(callback_session) = callback_session.filter(|id| !id.is_empty())
        && callback_session != session_id
    {
        return build_session_mode_error_card("⚠️ 当前会话已切换，请重新打开 `/mode`。");
    }
    let option = match read_session_mode_option(handles, &session_id, directory.as_deref()).await {
        Ok(option) => option,
        Err(text) => return build_session_mode_error_card(&text),
    };
    let choice = match resolve_session_mode_choice(&option, &picked) {
        Ok(choice) => choice,
        Err(text) => return build_session_mode_error_card(&text),
    };
    if option.current_value.as_select() == Some(choice.value.as_str()) {
        return session_mode_card(
            handles,
            thread_key,
            &session_id,
            &option,
            Some(&session_mode_no_change_text(&choice)),
        );
    }
    match apply_session_mode_choice(handles, &session_id, directory.as_deref(), &choice).await {
        Ok(updated) => session_mode_card(
            handles,
            thread_key,
            &session_id,
            &updated,
            Some(&session_mode_success_text(&choice)),
        ),
        Err(text) => build_session_mode_error_card(&text),
    }
}

async fn handle_session_mode_choose(
    app: &Arc<App>,
    value: &Value,
    callback_started: Instant,
) -> Option<CardActionResult> {
    let thread_key = thread_key_from_value(value);
    let picked = match resolve_session_mode_click(app, &thread_key, value) {
        Ok(picked) => picked,
        Err(text) => return toast(text),
    };
    let Some(message_id) = value
        .get("open_message_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return toast("⚠️ 无法定位会话模式卡片，请重新打开 `/mode`。");
    };
    let callback_session = value
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let message_id = message_id.to_string();
    let core = Arc::clone(&app.core);
    let patch_after = callback_started + crate::feishu::ws::CARD_ACK_BUDGET;
    tokio::spawn(async move {
        let handles = core.command_handles();
        let card =
            perform_session_mode_choose(&handles, &thread_key, callback_session.as_deref(), picked).await;
        patch_after_ack(&handles, &message_id, &card, patch_after).await;
    });
    Some(CardActionResult {
        card: Some(build_session_mode_progress_card("正在切换会话模式…")),
        toast: None,
    })
}

async fn handle(app: &Arc<App>, value: &Value, callback_started: Instant) -> Option<CardActionResult> {
    let op = value.get("op").and_then(Value::as_str).unwrap_or("");
    if op == MODE_OP_CHOOSE {
        return handle_session_mode_choose(app, value, callback_started).await;
    }
    if op == MODE_OP_CANCEL {
        return Some(CardActionResult {
            card: Some(build_mode_cancelled_card()),
            toast: None,
        });
    }
    if op != MODE_OP_SELECT && op != MODE_OP_CONFIRM {
        return toast("⚠️ 未知的线程模式操作。");
    }
    let requested = match card_request(value, op) {
        Ok(patch) => patch,
        Err(refusal) => return toast(refusal),
    };
    let Some(message_id) = value
        .get("open_message_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return toast("⚠️ 无法定位线程模式卡片，请重新打开 `/mode`。");
    };
    let thread_key = thread_key_from_value(value);
    let core = Arc::clone(&app.core);
    let callback_session = value
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let select = op == MODE_OP_SELECT;
    let message_id = message_id.to_string();
    let patch_after = callback_started + crate::feishu::ws::CARD_ACK_BUDGET;
    let progress = build_mode_progress_card(if select {
        "正在读取并更新线程模式…"
    } else {
        "正在应用线程模式修改…"
    });
    tokio::spawn(async move {
        let handles = core.command_handles();
        let card = perform(
            &handles,
            &thread_key,
            callback_session.as_deref(),
            &requested,
            select,
        )
        .await;
        patch_after_ack(&handles, &message_id, &card, patch_after).await;
    });
    Some(CardActionResult {
        card: Some(progress),
        toast: None,
    })
}
