//! Pending Session declaration gate during a restart or Client switch claim
//! (ADR-0128, ADR-0145). Command and card paths refuse frozen declarations
//! without mutating the store, and the shared refusal text lives here so every
//! surface says the same thing.

use std::sync::atomic::Ordering;

use crate::bridge::command::Command;
use crate::bridge::handles::{CommandHandles, PENDING_DECLARATION_FROZEN_TEXT, TopicHandles};
use crate::bridge::session::PendingEntry;
use crate::bridge::topic::OpenTopicError;
use crate::config::ThreadKey;
use crate::error::Result;

/// Whether `cmd` is a fresh-conversation command that declares a Pending
/// Session and must be refused before any directory/worktree/topic work.
pub(crate) fn declares_pending(cmd: &Command) -> bool {
    matches!(
        cmd,
        Command::Dir(_)
            | Command::New(_)
            | Command::NewWorktree { .. }
            | Command::Topic { .. }
            | Command::TopicWorktree { .. }
    )
}

/// Whether a restart or Client switch claim currently freezes declarations.
pub(crate) fn frozen(handles: &CommandHandles) -> bool {
    handles.flow.waits.restart_in_progress.load(Ordering::SeqCst)
}

/// Reply with the shared refusal for a frozen Pending declaration.
pub(crate) async fn reply_frozen(handles: &CommandHandles, message_id: &str) -> Result<()> {
    handles
        .flow
        .platform
        .reply_text(message_id, PENDING_DECLARATION_FROZEN_TEXT)
        .await?;
    Ok(())
}

/// Refuse a pending-declaring command before its work when the claim is held;
/// `true` means the refusal reply was sent and the caller returns.
pub(crate) async fn refuse_frozen_command(
    handles: &CommandHandles,
    message_id: &str,
    cmd: &Command,
) -> Result<bool> {
    if declares_pending(cmd) && frozen(handles) {
        reply_frozen(handles, message_id).await?;
        return Ok(true);
    }
    Ok(false)
}

/// Turn a Pending declaration's frozen refusal into the shared reply; other
/// outcomes pass through unchanged. `Ok(None)` means the freeze was answered.
pub(crate) async fn refuse_frozen<T>(
    handles: &CommandHandles,
    message_id: &str,
    result: Result<T>,
) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_pending_frozen() => {
            reply_frozen(handles, message_id).await?;
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Whether a fresh-topic opening failed only because the pending declaration
/// froze, which the command surface answers with the shared refusal.
pub(crate) fn frozen_open_topic(error: &OpenTopicError) -> bool {
    matches!(error, OpenTopicError::Failed(inner) if inner.is_pending_frozen())
}

/// Enter a fresh-topic opening under the declaration read guard, refusing
/// before any cover/seed side effect when a restart/switch claim already
/// started. The claim drains this guard before freezing and clearing, so a
/// declaration that wins the guard completes and is then cleared; one that
/// arrives after the freeze sees the flag on the recheck and refuses here.
pub(crate) async fn begin_topic_declaration(
    handles: &TopicHandles,
) -> std::result::Result<tokio::sync::RwLockReadGuard<'_, ()>, OpenTopicError> {
    let waits = &handles.flow.waits;
    if waits.restart_in_progress.load(Ordering::SeqCst) {
        return Err(crate::error::BridgeError::PendingFrozen.into());
    }
    let guard = waits.declaration_gate.read().await;
    if waits.restart_in_progress.load(Ordering::SeqCst) {
        return Err(crate::error::BridgeError::PendingFrozen.into());
    }
    Ok(guard)
}

impl CommandHandles {
    /// [`Self::declare_pending_in_current_project`] for a text command, turning
    /// the restart/switch freeze into the shared refusal reply (`Ok(None)`).
    pub(crate) async fn declare_pending_in_current_project_or_refuse(
        &self,
        message_id: &str,
        thread_key: &ThreadKey,
        title: Option<String>,
    ) -> Result<Option<PendingEntry>> {
        refuse_frozen(
            self,
            message_id,
            self.declare_pending_in_current_project(thread_key, title).await,
        )
        .await
    }

    /// Explicit-directory declaration for a text command with the shared
    /// frozen-refusal reply (`Ok(None)`).
    pub(crate) async fn declare_pending_or_refuse(
        &self,
        message_id: &str,
        thread_key: &ThreadKey,
        directory: impl Into<String>,
        title: Option<String>,
    ) -> Result<Option<PendingEntry>> {
        refuse_frozen(
            self,
            message_id,
            self.flow
                .sessions
                .declare_pending(thread_key, directory, title)
                .await,
        )
        .await
    }

    /// Worktree declaration for a text command with the shared frozen-refusal
    /// reply; the inner `None` still means a newer pending won the epoch check.
    pub(crate) async fn declare_pending_worktree_or_refuse(
        &self,
        message_id: &str,
        thread_key: &ThreadKey,
        expected_epoch: u64,
        directory: impl Into<String>,
        title: Option<String>,
        worktree: crate::bridge::session::WorktreeIntent,
    ) -> Result<Option<Option<PendingEntry>>> {
        refuse_frozen(
            self,
            message_id,
            self.flow
                .sessions
                .declare_pending_worktree_if_unchanged(thread_key, expected_epoch, directory, title, worktree)
                .await,
        )
        .await
    }
}
