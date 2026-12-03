//! The mid-turn work-context probe (#1219, ADR-0123).

use tracing::Instrument;

use super::Turn;
use crate::bridge::handles::TurnHandles;
use crate::bridge::span;
use crate::config::ThreadKey;

/// How long `stop` waits for a probe already in flight before aborting it. A
/// probe read is bounded at 5 s (`WORK_CONTEXT_READ_BOUND`), so this normally
/// just lets the read finish — which is what keeps finalization's own git read
/// from overlapping it.
const STOP_BOUND: std::time::Duration = std::time::Duration::from_secs(6);

/// The mid-turn work-context probe, on its own cadence. It must not share the
/// drain loop: a drain read stalled at its bound would otherwise delay the
/// next probe past the footer's refresh promise. Dropping the guard aborts the
/// task (and an in-flight git child, via `kill_on_drop`).
pub(super) struct WorkContextProbe {
    stop: std::sync::Arc<tokio::sync::Notify>,
    handle: tokio::task::JoinHandle<()>,
}

impl WorkContextProbe {
    pub(super) fn spawn(handles: &TurnHandles, session_id: &str, thread_key: &ThreadKey) -> Self {
        let stop = std::sync::Arc::new(tokio::sync::Notify::new());
        let stopping = std::sync::Arc::clone(&stop);
        let cards = handles.cards.clone();
        let sid = session_id.to_string();
        let every = std::time::Duration::from_millis(handles.config.work_context_probe_ms());
        // A spawned task does not inherit the drain's span (ADR-0048), so it
        // is instrumented explicitly with the turn's session fields.
        let span = span::turn(session_id, thread_key, None);
        let handle = tokio::spawn(
            async move {
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(every) => {}
                        _ = stopping.notified() => return,
                    }
                    Turn::probe_work_context(&cards, &sid).await;
                }
            }
            .instrument(span),
        );
        Self { stop, handle }
    }

    /// Stop the probe and wait for its current read to finish, so finalization
    /// (or a recreate's fresh probe) never runs a git read beside it. A probe
    /// that will not come back is aborted after [`STOP_BOUND`].
    pub(super) async fn stop(&mut self) {
        self.stop.notify_one();
        if tokio::time::timeout(STOP_BOUND, &mut self.handle).await.is_err() {
            tracing::debug!("work-context probe did not stop within {STOP_BOUND:?}; aborting it");
            self.handle.abort();
        }
    }
}

impl Drop for WorkContextProbe {
    fn drop(&mut self) {
        self.handle.abort();
    }
}
