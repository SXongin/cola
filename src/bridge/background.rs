//! `/background` — move blocking foreground shell/subagent work into the
//! background (issue #1304).
//!
//! Only a write trigger: the card settles the tool parts on its next render
//! read, so this module posts no PATCH.

use crate::bridge::command::capability_unavailable;
use crate::bridge::handles::CommandHandles;
use crate::config::ThreadKey;

/// `/background` confirmation: the write answers 204 without a count.
const REQUESTED: &str = "⏩ 已请求把前台阻塞的工作转入后台。";

/// `/background` pre-read says the Session is idle: skip the write.
const NO_WORK: &str = "当前没有正在执行的工作。";

/// Detailed help for `/background` (`/help background`).
pub(crate) const HELP: &str = "/background\nMove the current session's blocking foreground shell/subagent work into the background: the work keeps running server-side while the agent continues this turn, and the existing background completion notice resumes the card when it finishes. The opposite of `/stop`: `/stop` interrupts and ends the work, while `/background` preserves it. A session with no running work answers 当前没有正在执行的工作。 and skips the write; with no blocking foreground tool the write is an idle no-op. OpenCode V2 provides the endpoint; V1 and Codex answer 不可用. `/bg` is a hidden alias.\nExample: `/background`";

/// Detailed help for the hidden `/bg` alias (`/help bg`).
pub(crate) const ALIAS_HELP: &str =
    "/bg\nAlias for `/background` (move blocking foreground shell/subagent work into the background).";

/// Execute `/background` for the conversation's mapped session.
pub(crate) async fn run(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
) -> crate::error::Result<()> {
    let Some(id) = handles.flow.sessions.get_session_id(thread_key).await else {
        handles
            .flow
            .platform
            .reply_text(message_id, "当前没有正在执行的会话。")
            .await?;
        return Ok(());
    };
    if !handles.flow.backend.background_supported() {
        handles
            .flow
            .platform
            .reply_text(
                message_id,
                &capability_unavailable(handles, "不提供把前台工具转入后台", "/background"),
            )
            .await?;
        return Ok(());
    }
    // Best-effort pre-read: only Idle skips the write (a failed or unknown
    // read proceeds); the server answers 204 without a count, and the card
    // settles the tool parts on its next render read.
    let directory = handles.flow.sessions.directory_for_session(&id).await;
    let timeout_ms = handles
        .external
        .request_timeout_ms
        .load(std::sync::atomic::Ordering::Relaxed);
    let status = crate::bridge::handler::read_session_status(
        "background status",
        timeout_ms,
        &handles.flow.backend,
        &id,
        directory.as_deref(),
    )
    .await;
    if status == Some(crate::backend::types::SessionStatus::Idle) {
        handles.flow.platform.reply_text(message_id, NO_WORK).await?;
        return Ok(());
    }
    handles.flow.backend.background(&id).await?;
    handles.flow.platform.reply_text(message_id, REQUESTED).await?;
    Ok(())
}
