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
    /// The configured command plus arguments for diagnostics and logs.
    pub fn command_line(&self) -> String {
        std::iter::once(self.command.as_str())
            .chain(self.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The neutral endpoint spelling used by status/preflight rows.
    pub fn endpoint(&self) -> String {
        format!("stdio://{}", self.command_line())
    }
}
