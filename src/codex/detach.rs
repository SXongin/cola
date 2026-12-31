//! Idle-detach coordination helpers (issue #1442).
//!
//! `Interactions` orders a prompt's interaction guard against an idle detach:
//! marking detached and beginning an interaction take one lock, so either the
//! prompt keeps the live subscription or its `ensure_subscription` waits for
//! the detach to finish. `confirm_idle` is the fresh `thread/read` that guards
//! against a stale folded status broadcast before any unsubscribe.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::backend::{Projections, SubscriptionState};
use super::error::CodexError;
use super::read_model::{ThreadStatus, decode_thread_status};
use super::threads::Threads;

/// Bound the fresh `thread/read` that confirms idleness before an idle detach.
const RELEASE_CONFIRM_TIMEOUT: Duration = Duration::from_millis(500);

/// In-flight prompts/steers per thread.
#[derive(Default)]
pub(crate) struct Interactions {
    counts: Mutex<HashMap<String, usize>>,
}

impl Interactions {
    pub(crate) fn begin(self: &Arc<Self>, thread_id: &str) -> InteractionGuard {
        *self
            .counts
            .lock()
            .expect("codex interactions")
            .entry(thread_id.to_string())
            .or_default() += 1;
        InteractionGuard {
            interactions: Arc::clone(self),
            thread_id: thread_id.to_string(),
        }
    }

    pub(crate) fn has(&self, thread_id: &str) -> bool {
        self.counts
            .lock()
            .expect("codex interactions")
            .get(thread_id)
            .copied()
            .unwrap_or(0)
            > 0
    }

    /// Run `mark` only while no interaction is in flight for `thread_id`.
    pub(crate) fn try_mark_detached(&self, thread_id: &str, mark: impl FnOnce()) -> bool {
        let counts = self.counts.lock().expect("codex interactions");
        if counts.get(thread_id).copied().unwrap_or(0) > 0 {
            return false;
        }
        mark();
        true
    }
}

/// Keeps an in-flight interaction visible to [`Interactions::try_mark_detached`].
pub(crate) struct InteractionGuard {
    interactions: Arc<Interactions>,
    thread_id: String,
}

impl Drop for InteractionGuard {
    fn drop(&mut self) {
        let mut counts = self.interactions.counts.lock().expect("codex interactions");
        if let Some(count) = counts.get_mut(&self.thread_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.thread_id);
            }
        }
    }
}

/// Confirm idleness with a fresh server read before unsubscribing. A
/// failed/unanswered read is conservative (not idle).
pub(crate) async fn confirm_idle(threads: &Threads, thread_id: &str) -> bool {
    match tokio::time::timeout(RELEASE_CONFIRM_TIMEOUT, threads.read(thread_id, true)).await {
        Ok(Ok(thread)) => {
            let active = decode_thread_status(&thread.status) == Some(ThreadStatus::Active);
            let turn_live = thread
                .turns
                .iter()
                .any(|turn| turn.get("status").and_then(Value::as_str) == Some("inProgress"));
            !active && !turn_live
        }
        Ok(Err(error)) => {
            tracing::debug!(
                thread = %thread_id,
                "idle release skipped: fresh thread/read failed: {error}"
            );
            false
        }
        Err(_) => {
            tracing::debug!(
                thread = %thread_id,
                "idle release skipped: fresh thread/read timed out"
            );
            false
        }
    }
}

fn restore_detached(cache: &Projections, thread_id: &str, was_detached: bool) {
    if was_detached {
        cache.mark_detached(thread_id);
    }
}

pub(crate) fn no_history_yet(projections: &Weak<Projections>, thread_id: &str, was_detached: bool) {
    if let Some(cache) = projections.upgrade() {
        restore_detached(&cache, thread_id, was_detached);
        cache.clear_state(thread_id);
        cache.clear_incomplete(thread_id);
    }
}

pub(crate) fn adoption_failed(
    projections: &Weak<Projections>,
    thread_id: &str,
    was_detached: bool,
    error: &CodexError,
) {
    tracing::warn!(thread = %thread_id, "could not adopt the codex thread: {error}");
    if let Some(cache) = projections.upgrade() {
        restore_detached(&cache, thread_id, was_detached);
        cache.forget(thread_id);
    }
}

pub(crate) async fn wait_for_initial(projections: &Projections, thread_id: &str, bound: Duration) {
    if !projections.is_adopting(thread_id) {
        return;
    }
    let ready = projections.ready_signal(thread_id);
    let _ = tokio::time::timeout(bound, async {
        loop {
            if !projections.is_adopting(thread_id) {
                break;
            }
            ready.notified().await;
        }
    })
    .await;
    projections.mark_incomplete_if_adopting(thread_id);
}

/// How long pending-request recovery waits for the background `thread/resume`
/// adoption to settle before deferring to the next poll sweep.
pub(crate) const RECOVERY_SETTLE_BOUND: Duration = Duration::from_secs(5);

/// Wait until the thread's adoption settles (`Live`, incomplete, or cleared
/// after a failure). `false` means still adopting at the bound, so the caller
/// must not declare the replay missing yet.
pub(crate) async fn wait_for_settled(projections: &Projections, thread_id: &str) -> bool {
    if !projections.is_adopting(thread_id) {
        return true;
    }
    let ready = projections.ready_signal(thread_id);
    tokio::time::timeout(RECOVERY_SETTLE_BOUND, async {
        loop {
            if !projections.is_adopting(thread_id) {
                break;
            }
            ready.notified().await;
        }
    })
    .await
    .is_ok()
        && !projections.is_adopting(thread_id)
}

pub(crate) async fn resync(
    threads: &Threads,
    projections: &Weak<Projections>,
    thread_id: &str,
    retry: Duration,
) {
    if let Some(projections) = projections.upgrade() {
        projections.mark_incomplete(thread_id);
        projections.clear_thread_settings(thread_id);
    }
    let boundary = threads.inbound_seq();
    match threads.all_turns(thread_id).await {
        Ok(turns) => {
            if let Some(projections) = projections.upgrade() {
                projections.resync(thread_id, &turns, boundary);
                projections.set_state(thread_id, SubscriptionState::Live);
            }
        }
        Err(error) => {
            tracing::warn!(
                thread = %thread_id,
                "could not resync the codex projection from thread/turns/list: {error}"
            );
            if let Some(projections) = projections.upgrade() {
                projections.mark_incomplete(thread_id);
                projections.set_state(
                    thread_id,
                    SubscriptionState::PagingIncomplete {
                        retry_at: Instant::now() + retry,
                    },
                );
            }
        }
    }
}

pub(crate) fn apply_resumed_status(cache: &Projections, thread: &super::threads::Thread, seq: u64) {
    if decode_thread_status(&thread.status) == Some(ThreadStatus::Active) {
        cache.apply_read_status(&thread.id, Some(ThreadStatus::Active), seq);
    }
}

pub(crate) fn neutral_session_input(directory: Option<&str>) -> crate::backend::types::CreateSessionInput {
    crate::backend::types::CreateSessionInput {
        id: None,
        agent: None,
        model: None,
        location: directory.map(|directory| crate::backend::types::Location {
            directory: directory.to_string(),
        }),
        origin: crate::config::ThreadOrigin::ColaCreated,
        origin_thread: None,
    }
}

pub(crate) fn scope_key(directory: Option<&str>) -> String {
    directory
        .unwrap_or_default()
        .trim_end_matches(['/', '\\'])
        .to_string()
}

pub(crate) fn unix_now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

pub(crate) fn not_attached() -> crate::error::BridgeError {
    crate::error::BridgeError::Client {
        client: "codex",
        detail: "not attached to a codex app-server daemon".to_string(),
    }
}

pub(crate) fn is_active_detached(projections: &Projections, thread_id: &str) -> bool {
    projections.is_detached(thread_id) && projections.observed_status(thread_id) == Some(ThreadStatus::Active)
}

pub(crate) fn thread_has_no_history(error: &CodexError, child_id: &str) -> bool {
    matches!(
        error,
        CodexError::Rpc { code, detail, .. } if crate::codex::threads::is_no_rollout(*code, child_id, detail)
    )
}

pub(crate) fn codable_thread_id(id: &str) -> bool {
    !id.trim().is_empty()
}
