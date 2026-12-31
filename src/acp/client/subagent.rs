//! Child-session cancel gating and evidence reads for the ACP adapter.

use std::sync::Arc;

use serde_json::json;

use crate::backend::ChildEvidence;
use crate::error::Result as BridgeResult;

use crate::acp::client::AcpClient;
use crate::acp::request::finish_cancellation_window_after_control;

impl AcpClient {
    pub(super) fn reject_child_request(&self, session_id: &str, method: &str) -> BridgeResult<()> {
        if !self.sessions.is_child(session_id) {
            return Ok(());
        }
        Err(super::unsupported(&format!(
            "ACP child sessions are observed only; {method} is not permitted for a child"
        )))
    }

    /// Cancel one child's foreground work only when the child advertised a
    /// `capabilities.cancel` object; a child without it is never sent
    /// `session/cancel`. The parent's own cancellation never targets a child.
    /// The child's live state is revalidated at each await boundary and
    /// immediately before sending, so a child that finished while a cancel was
    /// being prepared is skipped without failing `interrupt`.
    pub(super) async fn cancel_child_if_advertised(&self, session_id: &str) -> BridgeResult<()> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        let Some((wire_id, generation, cancel, live)) = self.sessions.child_cancel_target(session_id) else {
            return Ok(());
        };
        if !cancel || !live {
            return Ok(());
        }
        self.pause_child_cancel_gate().await;
        if !self.child_cancel_still_matches(session_id, &wire_id, generation) {
            return Ok(());
        }
        let (process, host) = {
            let slot = self.attached.lock().await;
            let Some(attached) = slot.as_ref() else {
                return Ok(());
            };
            if attached.generation != generation || !attached.process.is_alive().await {
                return Ok(());
            }
            (Arc::clone(&attached.process), Arc::clone(&attached.host))
        };
        if !self.child_cancel_still_matches(session_id, &wire_id, generation) {
            return Ok(());
        }
        let _window = host.begin_cancellation_window_guard(session_id);
        let outcome: BridgeResult<bool> = async {
            host.cancel_session_permissions(session_id).await?;
            host.cancel_session_elicitations(session_id).await?;
            if !self.child_cancel_still_matches(session_id, &wire_id, generation) {
                return Ok(false);
            }
            let sessions = Arc::clone(&self.sessions);
            let admission_gate = &self.child_cancel_admission_gate;
            let session = session_id.to_string();
            let wire = wire_id.clone();
            let sent = process
                .notify_after_permissions_admit(
                    "session/cancel",
                    json!({ "sessionId": &wire_id }),
                    &wire_id,
                    self.timeouts.request,
                    move |reserved| {
                        sessions
                            .with_child_cancel_match(&session, &wire, generation, || {
                                pause_child_cancel_admission_gate(admission_gate);
                                reserved.send()
                            })
                            .unwrap_or(false)
                    },
                )
                .await
                .map_err(AcpClient::client_error)?;
            Ok(sent)
        }
        .await;
        finish_cancellation_window_after_control(&host, session_id).await;
        if outcome? {
            self.sessions.mark_child_cancelled_locally(session_id);
        }
        Ok(())
    }

    fn child_cancel_still_matches(&self, session_id: &str, wire_id: &str, generation: u64) -> bool {
        self.sessions
            .child_cancel_matches(session_id, wire_id, generation)
    }

    async fn pause_child_cancel_gate(&self) {
        let gate = self
            .child_cancel_gate
            .lock()
            .expect("acp child cancel gate")
            .take();
        let Some((reached, release)) = gate else {
            return;
        };
        let _ = reached.send(());
        let _ = release.await;
    }

    pub(super) async fn child_evidence_for_connection(&self, child_id: &str) -> BridgeResult<ChildEvidence> {
        let live_generation = {
            let slot = self.attached.lock().await;
            match slot.as_ref() {
                Some(attached) if attached.process.is_alive().await => Some(attached.generation),
                _ => None,
            }
        };
        self.sessions.child_evidence(child_id, live_generation)
    }
}

fn pause_child_cancel_admission_gate(
    gate: &std::sync::Mutex<Option<(tokio::sync::oneshot::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
) {
    let gate = gate.lock().expect("acp child cancel admission gate").take();
    let Some((reached, release)) = gate else {
        return;
    };
    let _ = reached.send(());
    let _ = release.recv();
}
