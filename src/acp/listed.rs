//! `session/list` wire rows and pagination bound.

/// Safety bound on `session/list` pagination (the agent should enforce its own
/// page sizes; this only keeps a pathological stream from looping forever).
pub(super) const SESSION_LIST_PAGE_CAP: usize = 100;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireListedSessions {
    pub(super) sessions: Vec<WireListedSession>,
    #[serde(default)]
    pub(super) next_cursor: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireListedSession {
    pub(super) session_id: String,
    pub(super) cwd: String,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) updated_at: Option<String>,
}
