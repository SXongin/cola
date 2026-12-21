//! Idle-detach coordination helpers (issue #1442).
//!
//! `Interactions` orders a prompt's interaction guard against an idle detach:
//! marking detached and beginning an interaction take one lock, so either the
//! prompt keeps the live subscription or its `ensure_subscription` waits for
//! the detach to finish. `confirm_idle` is the fresh `thread/read` that guards
//! against a stale folded status broadcast before any unsubscribe.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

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
