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
    pub(super) async fn cancel_child_if_advertised(&self, session_id: &str) -> BridgeResult<()> {
        let session_lock = self.session_lock(session_id);
        let _operation = session_lock.lock().await;
        let Some((wire_id, generation, cancel, live)) = self.sessions.child_cancel_target(session_id) else {
            return Ok(());
        };
        if !cancel || !live {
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
        let _window = host.begin_cancellation_window_guard(session_id);
        let outcome: BridgeResult<()> = async {
            host.cancel_session_permissions(session_id).await?;
            host.cancel_session_elicitations(session_id).await?;
            process
                .notify_after_permissions(
                    "session/cancel",
                    json!({ "sessionId": &wire_id }),
                    &wire_id,
                    self.timeouts.request,
                )
                .await
                .map_err(AcpClient::client_error)?;
            Ok(())
        }
        .await;
        finish_cancellation_window_after_control(&host, session_id).await;
        outcome?;
        self.sessions.mark_child_cancelled_locally(session_id);
        Ok(())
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
