//! ACP Agent Client options: the explicit launch configuration for
//! `kind = "acp"` (ADR-0147).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Flat keys a `kind = "acp"` client accepts.
pub(super) const ACP_CLIENT_KEYS: &[&str] = &["command", "args", "env"];

/// The explicit launch configuration for one ACP agent process.
///
/// cola never discovers an agent on PATH or installs one: the user names the
/// executable, its arguments and its extra environment here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpConfig {
    /// The agent executable (a path or a name resolved on PATH).
    pub command: String,
    /// Arguments passed verbatim after `command`.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables layered over cola's own environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl AcpConfig {
    /// The configured executable for diagnostics and reports; raw arguments
    /// are never included because they may carry credentials.
    pub fn command_line(&self) -> String {
        self.command.clone()
    }

    /// The neutral endpoint spelling used by status/preflight rows.
    pub fn endpoint(&self) -> String {
        format!("stdio://{}", self.command_line())
    }
}
