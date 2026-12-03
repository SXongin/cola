//! The mid-turn work-context probe (#1219, ADR-0123).

use tracing::Instrument;

use super::Turn;
use crate::bridge::handles::TurnHandles;
use crate::bridge::span;
use crate::config::ThreadKey;

/// The mid-turn work-context probe, on its own cadence. It must not share the
/// drain loop: a drain read stalled at its bound would otherwise delay the
/// next probe past the footer's refresh promise. Dropping the guard ends the
/// loop; the abort also drops an in-flight git child (`kill_on_drop`).
pub(super) struct WorkContextProbe {
    done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl WorkContextProbe {
    pub(super) fn spawn(handles: &TurnHandles, session_id: &str, thread_key: &ThreadKey) -> Self {
        use std::sync::atomic::Ordering;

        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&done);
        let cards = handles.cards.clone();
        let sid = session_id.to_string();
        let every = std::time::Duration::from_millis(handles.config.work_context_probe_ms());
        // A spawned task does not inherit the drain's span (ADR-0048), so it
        // is instrumented explicitly with the turn's session fields.
        let span = span::turn(session_id, thread_key, None);
        let handle = tokio::spawn(
            async move {
                loop {
                    tokio::time::sleep(every).await;
                    if flag.load(Ordering::SeqCst) {
                        return;
                    }
                    Turn::probe_work_context(&cards, &sid).await;
                }
            }
            .instrument(span),
        );
        Self { done, handle }
    }

    /// Stop the probe task. Idempotent — `Drop` calls it too, so an explicit
    /// stop before a read that must not race (finalization, the recreate
    /// restart) is enough.
    pub(super) fn stop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::SeqCst);
        self.handle.abort();
    }
}

impl Drop for WorkContextProbe {
    fn drop(&mut self) {
        self.stop();
    }
}
