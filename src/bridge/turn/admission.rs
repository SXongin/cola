//! The Turn admission handshake (ADR-0113, ADR-0128).
//!
//! Admission and the in-flight guard are one instant: a caller that claims the
//! Session's guard here is the Turn's only writer, and a refused claim is where
//! the bridge re-routes the same message as a Supplement. A runtime restart
//! shares the same lock (ADR-0128) so no Turn can be admitted between the
//! interruption recount that promised an idle runtime and the restart.

use super::{Admission, Turn};

/// What [`Turn::try_admit`] decided.
pub(crate) enum AdmitOutcome {
    /// The guard was free and is now the Turn's.
    Admitted(Admission),
    /// Another prompt holds the Session: re-route the message as a Supplement.
    Busy,
    /// A runtime restart is in flight (ADR-0128). A Turn admitted now would be
    /// killed by a restart the caller already counted as idle, so admission
    /// refuses; the caller refuses the message or waits for the flag to clear.
    Restarting,
}

impl Turn {
    /// Claim the Session's in-flight guard for a Turn about to start (#1086,
    /// ADR-0113), unless another prompt holds it — `Busy` means nothing was
    /// claimed and the caller still owns the message. This is the router's
    /// admission step: taking the guard HERE, before the context is consumed,
    /// is what lets a busy answer re-route the same message as a Supplement
    /// instead of losing it to [`Self::start`]'s refusal.
    ///
    /// `Restarting` is read under the same lock [`crate::bridge::restart::`
    /// `RestartClaim`] sets its flag under: a Turn that passes here before the
    /// claim is visible to the claim's recount, and one that arrives after is
    /// refused.
    pub(crate) async fn try_admit(
        waits: &crate::bridge::handles::WaitsHandle,
        session_id: &str,
    ) -> AdmitOutcome {
        let mut inflight = waits.inflight.lock().await;
        if waits
            .restart_in_progress
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return AdmitOutcome::Restarting;
        }
        if inflight.contains(session_id) {
            return AdmitOutcome::Busy;
        }
        inflight.insert(session_id.to_string());
        AdmitOutcome::Admitted(Admission(()))
    }
}
