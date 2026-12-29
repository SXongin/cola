//! Runtime client-kind support checks owned by the composition root.

use crate::config;

/// The active Agent Client this build can actually construct. A declared kind
/// with no adapter in this build is refused before boot.
pub(crate) fn require_supported_client(active: &config::ActiveClient) -> anyhow::Result<()> {
    match active.kind {
        config::ClientKind::Opencode | config::ClientKind::Codex | config::ClientKind::Acp => Ok(()),
    }
}
