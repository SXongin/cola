//! The `/mode` control card's select/confirm/cancel clicks (ADR-0142, #1476).

use std::sync::Arc;

use serde_json::Value;
use tokio::time::Instant;

use crate::backend::types::{ThreadSettingKind, ThreadSettingsPatch};
use crate::bridge::card_action::VerbFuture;
use crate::bridge::core::SharedCore;
use crate::bridge::handler::{App, CardActionResult, thread_key_from_value};
use crate::bridge::handles::CommandHandles;
use crate::bridge::mode::{
    ACTIVE_SESSION_ONLY, ChangePlan, ModeTarget, apply_patch, capability_text, no_change_text,
    no_session_text, plan_change, read_settings, resolve_target, success_text, unsupported_update_text,
};
use crate::config::ThreadKey;
use crate::feishu::card::thread_settings::{
    MODE_OP_CANCEL, MODE_OP_CONFIRM, MODE_OP_SELECT, ModeChange, build_mode_cancelled_card, build_mode_card,
    build_mode_confirm_card,
};

pub(crate) fn run<'a>(
    app: &'a Arc<App>,
    value: &'a Value,
    _deadline: Instant,
    _callback_started: Instant,
) -> VerbFuture<'a> {
    Box::pin(async move { handle(&app.core, value).await })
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

async fn apply_result(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    session_id: &str,
    directory: Option<&str>,
    patch: &ThreadSettingsPatch,
    changes: &[ModeChange],
) -> Option<CardActionResult> {
    match apply_patch(handles, session_id, directory, patch).await {
        Ok(updated) => Some(CardActionResult {
            card: Some(build_mode_card(thread_key, session_id, &updated)),
            toast: Some(success_text(&updated, changes)),
        }),
        Err(text) => toast(text),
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
        _ => Err(String::new()),
    }
}

async fn handle(core: &Arc<SharedCore>, value: &Value) -> Option<CardActionResult> {
    let op = value.get("op").and_then(Value::as_str).unwrap_or("");
    if op == MODE_OP_CANCEL {
        return Some(CardActionResult {
            card: Some(build_mode_cancelled_card()),
            toast: None,
        });
    }
    let thread_key = thread_key_from_value(value);
    let handles = core.command_handles();
    let (session_id, directory) = match resolve_target(&handles, &thread_key).await {
        ModeTarget::NoSession => return toast(no_session_text(&thread_key)),
        ModeTarget::Pending => return toast(ACTIVE_SESSION_ONLY),
        ModeTarget::Active {
            session_id,
            directory,
        } => (session_id, directory),
    };
    if let Some(callback_session) = value
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        && callback_session != session_id
    {
        return toast("⚠️ 当前会话已切换，请重新打开 `/mode`。");
    }
    let settings = match read_settings(&handles, &session_id, directory.as_deref()).await {
        Ok(Some(settings)) => settings,
        Ok(None) => return toast(capability_text(&handles)),
        Err(error) => return toast(format!("⚠️ 读取线程模式失败：{error}")),
    };
    let client_name = handles.flow.backend.client_name();
    let requested = match card_request(value, op) {
        Ok(patch) => patch,
        Err(refusal) if refusal.is_empty() => return None,
        Err(refusal) => return toast(refusal),
    };
    match plan_change(&settings, &requested) {
        ChangePlan::Invalid(refusal) => toast(refusal),
        ChangePlan::Unsupported => toast(unsupported_update_text(client_name)),
        ChangePlan::NoChange => Some(CardActionResult {
            card: Some(build_mode_card(&thread_key, &session_id, &settings)),
            toast: Some(no_change_text(&settings)),
        }),
        ChangePlan::Direct { patch, changes } => {
            apply_result(
                &handles,
                &thread_key,
                &session_id,
                directory.as_deref(),
                &patch,
                &changes,
            )
            .await
        }
        ChangePlan::Confirm { patch, changes } if op == MODE_OP_SELECT => Some(CardActionResult {
            card: Some(build_mode_confirm_card(
                &thread_key,
                &session_id,
                &settings,
                &changes,
                &patch,
            )),
            toast: Some("放宽线程权限需要确认".to_string()),
        }),
        ChangePlan::Confirm { patch, changes } => {
            apply_result(
                &handles,
                &thread_key,
                &session_id,
                directory.as_deref(),
                &patch,
                &changes,
            )
            .await
        }
    }
}
