//! `/mode` — explicit Thread Settings control for a Codex Active Session
//! (ADR-0142, #1476).
//!
//! One capability-neutral validator and confirmation gate serves the command
//! text form, the control card's select clicks and the confirmation card's
//! confirm click. It resolves only the Active Session (a Pending Session keeps
//! the `[clients.codex]` new-thread defaults), validates values against the
//! server's reported choices, sends only changed fields through
//! `Backend::update_thread_settings`, and asks first when a choice's risk is
//! `ConfirmationRequired`.

use crate::backend::types::{
    SessionConfigOption, SessionConfigOptionChoice, ThreadSettingKind, ThreadSettingRisk, ThreadSettings,
    ThreadSettingsPatch,
};
use crate::bridge::command::{Command, ModeAction, capability_unavailable};
use crate::bridge::config_option_pick::{choice_label as option_choice_label, resolve_choice};
use crate::bridge::handles::CommandHandles;
use crate::config::ThreadKey;
use crate::feishu::card::thread_settings::{
    MODE_ACTION, MODE_OP_CHOOSE, ModeChange, build_mode_card, build_mode_confirm_card,
    build_session_mode_error_card, choice_label, field_label,
};

/// The explicit Active-session-only refusal a Pending Session receives.
pub(crate) const ACTIVE_SESSION_ONLY: &str = "⚠️ `/mode` 仅适用于当前活动的会话（Active Session）；待建会话（Pending Session）不会修改线程模式，新线程继续使用 `[clients.codex]` 的默认值。请先发送一条消息创建会话。";

/// The usage refusal for a malformed `/mode` text form.
pub(crate) const MODE_USAGE: &str = "⚠️ `/mode` 用法：`/mode`（打开控制卡）或 `/mode <approval> [sandbox]`。";

/// The usage refusal for a Session Config Option `/mode` text with extra words.
pub(crate) const SESSION_MODE_USAGE: &str =
    "⚠️ `/mode` 用法：`/mode`（打开控制卡）、`/mode <模式>` 或 `/mode --reset`。";

const NO_DEFAULT_SESSION_MODE: &str = "⚠️ 当前 Agent 没有记录可重置的默认会话模式，请直接选择一个模式值。";

/// Parse `/mode`'s arguments into the card, a one/two-value set, or usage.
pub(crate) fn parse_mode_command(arg: Option<&str>) -> Command {
    let Some(arg) = arg else {
        return Command::ModeCard;
    };
    let words: Vec<&str> = arg.split_whitespace().collect();
    let action = match words.as_slice() {
        ["--reset"] => ModeAction::Reset,
        [approval] => ModeAction::Set {
            approval: (*approval).to_string(),
            sandbox: None,
        },
        [approval, sandbox] => ModeAction::Set {
            approval: (*approval).to_string(),
            sandbox: Some((*sandbox).to_string()),
        },
        _ => ModeAction::Usage,
    };
    Command::Mode(action)
}

/// Which conversation target exists right now.
pub(crate) enum ModeTarget {
    Active {
        session_id: String,
        directory: Option<String>,
    },
    Pending,
    NoSession,
}

/// The result of validating one requested change against the server facts.
pub(crate) enum ChangePlan {
    Invalid(String),
    Unsupported,
    NoChange,
    Direct {
        patch: ThreadSettingsPatch,
        changes: Vec<ModeChange>,
    },
    Confirm {
        patch: ThreadSettingsPatch,
        changes: Vec<ModeChange>,
    },
}

pub(crate) async fn resolve_target(handles: &CommandHandles, thread_key: &ThreadKey) -> ModeTarget {
    let Some(settings) = handles.flow.sessions.session_settings(thread_key).await else {
        return ModeTarget::NoSession;
    };
    match settings.session_id {
        None => ModeTarget::Pending,
        Some(session_id) => ModeTarget::Active {
            session_id,
            directory: (!settings.directory.is_empty()).then_some(settings.directory),
        },
    }
}

pub(crate) async fn read_settings(
    handles: &CommandHandles,
    session_id: &str,
    directory: Option<&str>,
) -> crate::error::Result<Option<ThreadSettings>> {
    handles.flow.backend.thread_settings(session_id, directory).await
}

pub(crate) fn capability_text(handles: &CommandHandles) -> String {
    capability_unavailable(handles, "不提供会话模式", "/mode")
}

/// The intro for a Session Config Option `/mode` card, optionally carrying an
/// out-of-ack outcome line.
pub(crate) fn session_mode_intro(option: &SessionConfigOption, notice: Option<&str>) -> String {
    let current = option.current_value.as_select().unwrap_or_default();
    let label = option
        .choice(current)
        .map(option_choice_label)
        .unwrap_or_else(|| current.to_string());
    let mut intro = String::new();
    if let Some(notice) = notice {
        intro.push_str(notice);
        intro.push_str("\n\n");
    }
    intro.push_str(&format!("**当前会话模式**：{label}（`{current}`）"));
    if let Some(description) = option
        .description
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        intro.push('\n');
        intro.push_str(description);
    }
    intro.push_str("\n选择后立即生效：");
    intro
}

/// Build the `/mode` card for a Session Config Option backed mode surface and
/// register its oversized-callback choices on the handles.
pub(crate) fn session_mode_card(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    session_id: &str,
    option: &SessionConfigOption,
    notice: Option<&str>,
) -> serde_json::Value {
    let intro = session_mode_intro(option, notice);
    let built = crate::feishu::card::picker::build_config_option_picker(
        "🎛 会话模式",
        &intro,
        thread_key,
        MODE_ACTION,
        &[("op", MODE_OP_CHOOSE), ("session_id", session_id)],
        option,
    );
    handles.picker_choices.register(thread_key, built.choices);
    built
        .cards
        .into_iter()
        .next()
        .unwrap_or_else(|| build_session_mode_error_card("⚠️ 无法构建会话模式卡片。"))
}

pub(crate) fn session_mode_success_text(choice: &SessionConfigOptionChoice) -> String {
    format!(
        "✅ 会话模式已更新：{}（`{}`）。",
        option_choice_label(choice),
        choice.value
    )
}

pub(crate) fn session_mode_no_change_text(choice: &SessionConfigOptionChoice) -> String {
    format!(
        "当前已是该会话模式：{}（`{}`），未发送修改。",
        option_choice_label(choice),
        choice.value
    )
}

pub(crate) fn resolve_session_mode_choice(
    option: &SessionConfigOption,
    input: &str,
) -> Result<SessionConfigOptionChoice, String> {
    resolve_choice(option, input, "会话模式")
}

pub(crate) async fn read_session_mode_option(
    handles: &CommandHandles,
    session_id: &str,
    directory: Option<&str>,
) -> Result<SessionConfigOption, String> {
    match handles
        .flow
        .backend
        .session_mode_option(session_id, directory)
        .await
    {
        Ok(Some(option)) => Ok(option),
        Ok(None) => Err(capability_text(handles)),
        Err(error) => Err(format!("⚠️ 读取会话模式失败：{error}")),
    }
}

pub(crate) async fn apply_session_mode_choice(
    handles: &CommandHandles,
    session_id: &str,
    directory: Option<&str>,
    choice: &SessionConfigOptionChoice,
) -> Result<SessionConfigOption, String> {
    match handles
        .flow
        .backend
        .set_session_mode(session_id, &choice.value, directory)
        .await
    {
        Ok(Some(updated)) => Ok(updated),
        Ok(None) => Err(capability_text(handles)),
        Err(error) => Err(format!("⚠️ 修改会话模式失败：{error}")),
    }
}

pub(crate) fn unsupported_update_text(client_name: &str) -> String {
    format!(
        "⚠️ 当前 Agent Client（{client_name}）的服务器不支持 `thread/settings/update`，线程模式只能只读查看，本次修改未发送。"
    )
}

pub(crate) fn no_session_text(thread_key: &ThreadKey) -> String {
    format!(
        "⚠️ {}还没有会话，先用 `/new` 或 `/dir` 创建。",
        crate::bridge::display::feishu_side_label(thread_key)
    )
}

fn invalid_value(settings: &ThreadSettings, kind: ThreadSettingKind, value: &str) -> String {
    let available = settings
        .field(kind)
        .map(|field| {
            field
                .choices
                .iter()
                .map(|choice| format!("`{}`", choice.value))
                .collect::<Vec<_>>()
                .join("、")
        })
        .filter(|values| !values.is_empty())
        .unwrap_or_else(|| "（无）".to_string());
    format!(
        "⚠️ 无效的{}（{}）值 `{value}`；可用值：{available}。",
        field_label(kind),
        kind.key()
    )
}

fn requires_confirmation(settings: &ThreadSettings, changes: &[ModeChange]) -> bool {
    changes.iter().any(|change| {
        settings
            .field(change.kind)
            .and_then(|field| field.choices.iter().find(|choice| choice.value == change.to))
            .is_some_and(|choice| choice.risk == ThreadSettingRisk::ConfirmationRequired)
    })
}

fn collect_change(
    settings: &ThreadSettings,
    kind: ThreadSettingKind,
    requested: &Option<String>,
    patch: &mut ThreadSettingsPatch,
    changes: &mut Vec<ModeChange>,
) -> Result<(), String> {
    let Some(value) = requested.as_deref() else {
        return Ok(());
    };
    let Some(field) = settings.field(kind) else {
        return Err(format!(
            "⚠️ 服务器未提供{}（{}）设置，无法修改。",
            field_label(kind),
            kind.key()
        ));
    };
    if !field.choices.iter().any(|choice| choice.value == value) {
        return Err(invalid_value(settings, kind, value));
    }
    if field.current.as_deref() == Some(value) {
        return Ok(());
    }
    match kind {
        ThreadSettingKind::ApprovalPolicy => patch.approval_policy = Some(value.to_string()),
        ThreadSettingKind::Sandbox => patch.sandbox = Some(value.to_string()),
    }
    changes.push(ModeChange {
        kind,
        from: field.current.clone(),
        to: value.to_string(),
    });
    Ok(())
}

/// The one validator/confirmation gate shared by text and card paths.
pub(crate) fn plan_change(settings: &ThreadSettings, requested: &ThreadSettingsPatch) -> ChangePlan {
    let mut patch = ThreadSettingsPatch::default();
    let mut changes = Vec::new();
    if let Err(refusal) = collect_change(
        settings,
        ThreadSettingKind::ApprovalPolicy,
        &requested.approval_policy,
        &mut patch,
        &mut changes,
    )
    .and_then(|_| {
        collect_change(
            settings,
            ThreadSettingKind::Sandbox,
            &requested.sandbox,
            &mut patch,
            &mut changes,
        )
    }) {
        return ChangePlan::Invalid(refusal);
    }
    if patch.is_empty() {
        return ChangePlan::NoChange;
    }
    if !settings.update_available {
        return ChangePlan::Unsupported;
    }
    if requires_confirmation(settings, &changes) {
        ChangePlan::Confirm { patch, changes }
    } else {
        ChangePlan::Direct { patch, changes }
    }
}

fn changes_summary(settings: &ThreadSettings, changes: &[ModeChange]) -> String {
    changes
        .iter()
        .map(|change| {
            format!(
                "{}：{}（`{}`）",
                field_label(change.kind),
                choice_label(settings, change.kind, &change.to),
                change.to
            )
        })
        .collect::<Vec<_>>()
        .join("；")
}

pub(crate) fn success_text(settings: &ThreadSettings, changes: &[ModeChange]) -> String {
    format!("✅ 线程模式已更新：{}。", changes_summary(settings, changes))
}

pub(crate) fn no_change_text(settings: &ThreadSettings) -> String {
    format!(
        "当前已是该线程模式（审批策略：{}；沙盒：{}），未发送修改。",
        crate::feishu::card::thread_settings::current_field_text(settings, ThreadSettingKind::ApprovalPolicy),
        crate::feishu::card::thread_settings::current_field_text(settings, ThreadSettingKind::Sandbox)
    )
}

pub(crate) async fn apply_patch(
    handles: &CommandHandles,
    session_id: &str,
    directory: Option<&str>,
    patch: &ThreadSettingsPatch,
) -> Result<ThreadSettings, String> {
    match handles
        .flow
        .backend
        .update_thread_settings(session_id, patch, directory)
        .await
    {
        Ok(Some(settings)) => Ok(settings),
        Ok(None) => Err(capability_text(handles)),
        Err(error) => Err(format!("⚠️ 修改线程模式失败：{error}")),
    }
}

async fn reply(handles: &CommandHandles, message_id: &str, text: &str) -> crate::error::Result<()> {
    handles.flow.platform.reply_text(message_id, text).await?;
    Ok(())
}

/// `/mode`: the control card or the shared text change path.
pub(crate) async fn handle_command(
    handles: &CommandHandles,
    action: ModeAction,
    thread_key: ThreadKey,
    message_id: &str,
) -> crate::error::Result<()> {
    if matches!(action, ModeAction::Usage) {
        reply(handles, message_id, MODE_USAGE).await?;
        return Ok(());
    }
    let (session_id, directory) = match resolve_target(handles, &thread_key).await {
        ModeTarget::NoSession => {
            reply(handles, message_id, &no_session_text(&thread_key)).await?;
            return Ok(());
        }
        ModeTarget::Pending => {
            reply(handles, message_id, ACTIVE_SESSION_ONLY).await?;
            return Ok(());
        }
        ModeTarget::Active {
            session_id,
            directory,
        } => (session_id, directory),
    };
    let settings = match read_settings(handles, &session_id, directory.as_deref()).await {
        Ok(Some(settings)) => settings,
        Ok(None) => {
            return handle_session_mode_command(
                handles,
                action,
                &thread_key,
                &session_id,
                directory.as_deref(),
                message_id,
            )
            .await;
        }
        Err(error) => {
            reply(handles, message_id, &format!("⚠️ 读取线程模式失败：{error}")).await?;
            return Ok(());
        }
    };
    match action {
        ModeAction::Card => {
            let card = build_mode_card(&thread_key, &session_id, &settings);
            handles.flow.platform.reply_card(message_id, &card).await?;
        }
        ModeAction::Set { approval, sandbox } => {
            let requested = ThreadSettingsPatch {
                approval_policy: Some(approval),
                sandbox,
            };
            match plan_change(&settings, &requested) {
                ChangePlan::Invalid(refusal) => reply(handles, message_id, &refusal).await?,
                ChangePlan::Unsupported => {
                    reply(
                        handles,
                        message_id,
                        &unsupported_update_text(handles.flow.backend.client_name()),
                    )
                    .await?;
                }
                ChangePlan::NoChange => {
                    reply(handles, message_id, &no_change_text(&settings)).await?;
                }
                ChangePlan::Direct { patch, changes } => {
                    match apply_patch(handles, &session_id, directory.as_deref(), &patch).await {
                        Ok(updated) => {
                            reply(handles, message_id, &success_text(&updated, &changes)).await?;
                        }
                        Err(text) => reply(handles, message_id, &text).await?,
                    }
                }
                ChangePlan::Confirm { patch, changes } => {
                    let card = build_mode_confirm_card(&thread_key, &session_id, &settings, &changes, &patch);
                    handles.flow.platform.reply_card(message_id, &card).await?;
                }
            }
        }
        ModeAction::Reset => {
            reply(
                handles,
                message_id,
                &format!(
                    "⚠️ 当前 Agent Client（{}）不支持 `/mode --reset`，请直接指定目标模式。",
                    handles.flow.backend.client_name()
                ),
            )
            .await?;
        }
        ModeAction::Usage => unreachable!("handled above"),
    }
    Ok(())
}

async fn handle_session_mode_command(
    handles: &CommandHandles,
    action: ModeAction,
    thread_key: &ThreadKey,
    session_id: &str,
    directory: Option<&str>,
    message_id: &str,
) -> crate::error::Result<()> {
    let option = match read_session_mode_option(handles, session_id, directory).await {
        Ok(option) => option,
        Err(text) => {
            reply(handles, message_id, &text).await?;
            return Ok(());
        }
    };
    match action {
        ModeAction::Card => {
            let card = session_mode_card(handles, thread_key, session_id, &option, None);
            handles.flow.platform.reply_card(message_id, &card).await?;
        }
        ModeAction::Set { approval, sandbox } => {
            if sandbox.is_some() {
                reply(handles, message_id, SESSION_MODE_USAGE).await?;
                return Ok(());
            }
            let choice = match resolve_session_mode_choice(&option, &approval) {
                Ok(choice) => choice,
                Err(text) => {
                    reply(handles, message_id, &text).await?;
                    return Ok(());
                }
            };
            apply_or_reply_session_mode(handles, session_id, directory, &option, &choice, message_id).await?;
        }
        ModeAction::Reset => match handles
            .flow
            .backend
            .default_session_mode(session_id, directory)
            .await
        {
            Ok(Some(default)) => {
                let choice = match resolve_session_mode_choice(&option, &default) {
                    Ok(choice) => choice,
                    Err(text) => {
                        reply(handles, message_id, &text).await?;
                        return Ok(());
                    }
                };
                match apply_session_mode_choice(handles, session_id, directory, &choice).await {
                    Ok(_) => reply(handles, message_id, &session_mode_success_text(&choice)).await?,
                    Err(text) => reply(handles, message_id, &text).await?,
                }
            }
            Ok(None) => reply(handles, message_id, NO_DEFAULT_SESSION_MODE).await?,
            Err(error) => {
                reply(handles, message_id, &format!("⚠️ 读取会话模式失败：{error}")).await?;
            }
        },
        ModeAction::Usage => {
            reply(handles, message_id, SESSION_MODE_USAGE).await?;
        }
    }
    Ok(())
}

async fn apply_or_reply_session_mode(
    handles: &CommandHandles,
    session_id: &str,
    directory: Option<&str>,
    option: &SessionConfigOption,
    choice: &SessionConfigOptionChoice,
    message_id: &str,
) -> crate::error::Result<()> {
    if option.current_value.as_select() == Some(choice.value.as_str()) {
        reply(handles, message_id, &session_mode_no_change_text(choice)).await?;
        return Ok(());
    }
    match apply_session_mode_choice(handles, session_id, directory, choice).await {
        Ok(_) => reply(handles, message_id, &session_mode_success_text(choice)).await?,
        Err(text) => reply(handles, message_id, &text).await?,
    }
    Ok(())
}
