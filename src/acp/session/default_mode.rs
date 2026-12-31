//! ACP session default-mode recording and persistence.

use crate::backend::types::SessionConfigOption;
use crate::error::Result as BridgeResult;

use super::super::config_options::{AcpLegacyModes, default_mode_from_initial};
use super::{AcpSessionStore, PersistedAcpSession, missing_session_record_error};

impl AcpSessionStore {
    #[allow(dead_code)]
    pub(crate) fn set_initial_config_options(
        &self,
        session_id: &str,
        options: Option<Vec<SessionConfigOption>>,
    ) {
        let mut state = self.state.lock().expect("acp sessions");
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.default_mode =
                default_mode_from_initial(options.as_deref(), session.legacy_modes.as_ref());
            session.config_options = options;
        }
    }

    /// Record the session/new initial config options + legacy modes and the
    /// server default mode reported with them, persisting the default with the
    /// Session metadata. Restore paths use the replace/set methods and never
    /// overwrite this recorded default.
    pub(crate) fn set_initial_surfaces(
        &self,
        session_id: &str,
        options: Option<Vec<SessionConfigOption>>,
        modes: Option<AcpLegacyModes>,
    ) -> BridgeResult<()> {
        let default_mode = default_mode_from_initial(options.as_deref(), modes.as_ref());
        let mut state = self.state.lock().expect("acp sessions");
        let Some(existing) = state.sessions.get(session_id) else {
            return Err(missing_session_record_error(session_id));
        };
        let old_record = state
            .persisted
            .get(&self.client_id, session_id)
            .cloned()
            .unwrap_or_else(|| PersistedAcpSession::from_session(existing));
        let mut record = old_record;
        record.default_mode = default_mode.clone();
        let mut persisted = state.persisted.clone();
        persisted.insert(&self.client_id, session_id, record);
        self.persist_records(&persisted)?;
        if let Some(session) = state.sessions.get_mut(session_id) {
            session.config_options = options;
            session.legacy_modes = modes;
            session.default_mode = default_mode;
        }
        state.persisted = persisted;
        Ok(())
    }

    pub(crate) fn set_legacy_modes(&self, session_id: &str, modes: Option<AcpLegacyModes>) {
        let mut state = self.state.lock().expect("acp sessions");
        if let Some(session) = state.sessions.get_mut(session_id)
            && modes.is_some()
        {
            session.legacy_modes = modes;
        }
    }

    pub(crate) fn default_mode(&self, session_id: &str) -> Option<String> {
        self.state
            .lock()
            .expect("acp sessions")
            .sessions
            .get(session_id)
            .and_then(|session| session.default_mode.clone())
    }
}
