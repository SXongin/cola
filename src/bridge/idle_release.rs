//! Idle subscription release (issue #1442): a mapped session keeps its
//! mapping, card and cached transcript, while an idle Backend subscription is
//! dropped so another client (the Codex desktop app) can resume the thread at
//! zero subscribers and apply fresh per-thread config.

use crate::bridge::handles::FlowHandles;
use crate::bridge::turn::Turn;

const RELEASE_BOUND: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleReleaseReport {
    pub released: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// Why one session was not released.
enum Attempt {
    Released,
    Skipped,
    Failed,
}

/// Session Sync's periodic idle reclaim: the grace window and per-session idle
/// start. The companion handoff uses [`release_idle`] directly, bypassing it.
pub(crate) struct IdleRelease {
    pub(crate) grace_ms: std::sync::atomic::AtomicU64,
    since: std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl IdleRelease {
    pub(crate) fn new() -> Self {
        Self {
            grace_ms: std::sync::atomic::AtomicU64::new(5_000),
            since: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Release the idle mapped sessions in the shared store after the grace.
    pub(crate) async fn sweep_mapped(&self, handles: &FlowHandles) -> IdleReleaseReport {
        let session_ids: Vec<String> = {
            let store = handles.sessions.store.lock().await;
            store
                .all_entries()
                .into_iter()
                .map(|entry| entry.session_id.clone())
                .collect()
        };
        let grace =
            std::time::Duration::from_millis(self.grace_ms.load(std::sync::atomic::Ordering::Relaxed));
        let report = release_idle_settled(handles, &session_ids, &self.since, grace).await;
        self.since
            .lock()
            .expect("idle release tracker")
            .retain(|session_id, _| session_ids.contains(session_id));
        if report.released > 0 || report.failed > 0 {
            tracing::info!(
                released = report.released,
                skipped = report.skipped,
                failed = report.failed,
                "session sync: released idle mapped subscriptions"
            );
        }
        report
    }
}

/// Release idle subscriptions for the mapped sessions `session_ids` in
/// parallel. A session holding a live Turn, a renderer lease, an in-flight
/// prompt or a pending permission/question is skipped before the Backend is
/// asked; the Backend repeats its own idle/pending check atomically with the
/// release.
pub(crate) async fn release_idle(handles: &FlowHandles, session_ids: &[String]) -> IdleReleaseReport {
    let attempts = session_ids.iter().map(|session_id| async move {
        if session_busy(handles, session_id).await {
            return Attempt::Skipped;
        }
        match tokio::time::timeout(RELEASE_BOUND, handles.backend.release_idle_session(session_id)).await {
            Ok(Ok(true)) => Attempt::Released,
            Ok(Ok(false)) => Attempt::Skipped,
            Ok(Err(error)) => {
                tracing::warn!(
                    session = %session_id,
                    "could not release an idle backend subscription: {error}"
                );
                Attempt::Failed
            }
            Err(_) => {
                tracing::warn!(
                    session = %session_id,
                    "idle backend subscription release timed out after {RELEASE_BOUND:?}"
                );
                Attempt::Failed
            }
        }
    });
    let mut report = IdleReleaseReport::default();
    for attempt in futures_util::future::join_all(attempts).await {
        match attempt {
            Attempt::Released => report.released += 1,
            Attempt::Skipped => report.skipped += 1,
            Attempt::Failed => report.failed += 1,
        }
    }
    report
}

/// Periodic idle reclaim for Session Sync: a session must stay idle for
/// `grace` before its subscription is released, so the normal poll path does
/// not detach a thread the test/UI just started observing. The explicit
/// companion handoff uses [`release_idle`] with no grace.
pub(crate) async fn release_idle_settled(
    handles: &FlowHandles,
    session_ids: &[String],
    idle_since: &std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    grace: std::time::Duration,
) -> IdleReleaseReport {
    let mut report = IdleReleaseReport::default();
    let mut attempts = Vec::new();
    for session_id in session_ids {
        if session_busy(handles, session_id).await {
            idle_since
                .lock()
                .expect("idle release tracker")
                .remove(session_id);
            report.skipped += 1;
            continue;
        }
        let due = {
            let mut since = idle_since.lock().expect("idle release tracker");
            let now = std::time::Instant::now();
            match since.get(session_id) {
                Some(started) if now.duration_since(*started) >= grace => true,
                Some(_) => false,
                None => {
                    since.insert(session_id.clone(), now);
                    grace.is_zero()
                }
            }
        };
        if !due {
            report.skipped += 1;
            continue;
        }
        attempts.push(session_id.as_str());
    }
    if attempts.is_empty() {
        return report;
    }
    let outcomes = futures_util::future::join_all(attempts.iter().map(|session_id| async move {
        let result =
            tokio::time::timeout(RELEASE_BOUND, handles.backend.release_idle_session(session_id)).await;
        (*session_id, result)
    }))
    .await;
    for (session_id, result) in outcomes {
        match result {
            Ok(Ok(true)) => {
                idle_since
                    .lock()
                    .expect("idle release tracker")
                    .remove(session_id);
                report.released += 1;
            }
            Ok(Ok(false)) => {
                idle_since
                    .lock()
                    .expect("idle release tracker")
                    .remove(session_id);
                report.skipped += 1;
            }
            Ok(Err(error)) => {
                idle_since
                    .lock()
                    .expect("idle release tracker")
                    .insert(session_id.to_string(), std::time::Instant::now());
                tracing::warn!(
                    session = %session_id,
                    "could not release an idle backend subscription: {error}"
                );
                report.failed += 1;
            }
            Err(_) => {
                idle_since
                    .lock()
                    .expect("idle release tracker")
                    .insert(session_id.to_string(), std::time::Instant::now());
                tracing::warn!(
                    session = %session_id,
                    "idle backend subscription release timed out after {RELEASE_BOUND:?}"
                );
                report.failed += 1;
            }
        }
    }
    report
}

pub(crate) async fn session_busy(handles: &FlowHandles, session_id: &str) -> bool {
    if handles.waits.inflight.lock().await.contains(session_id) {
        return true;
    }
    if handles.waits.render_leases.lock().await.contains_key(session_id) {
        return true;
    }
    if Turn::is_running(&handles.cards, session_id).await {
        return true;
    }
    if handles.requests.permission.is_pending_for(session_id).await {
        return true;
    }
    handles.requests.question.is_pending_for(session_id).await
}
