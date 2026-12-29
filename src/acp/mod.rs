//! The generic ACP Agent Client adapter (ADR-0147): explicit launch config,
//! one lazily spawned ACP v1 agent process per active client, JSON-RPC over
//! stdio, and process-level diagnostics/restart.

pub(crate) mod client;
mod error;
mod transport;

pub(crate) use client::{AcpClient, resolve_command};

pub(crate) async fn boot_client(
    active: &crate::config::ActiveClient,
) -> anyhow::Result<(std::sync::Arc<dyn crate::backend::Backend>, String)> {
    let settings = match &active.settings {
        crate::config::ClientSettings::Acp(settings) => settings.clone(),
        crate::config::ClientSettings::Opencode(_) | crate::config::ClientSettings::Codex(_) => {
            unreachable!("the arm selects acp settings")
        }
    };
    let client = AcpClient::new(settings);
    let never_busy = || false;
    let outcome = crate::backend::ServerLifecycle::ensure_attached(
        &client,
        crate::backend::EnsureAttached {
            allow_spawn: false,
            heal_when_busy: false,
            busy: &never_busy,
            boot: true,
        },
    )
    .await?;
    if !matches!(outcome, crate::backend::AttachOutcome::Attached) {
        tracing::info!("ACP Agent starts lazily on first demand (no process spawned at boot)");
    }
    Ok((std::sync::Arc::new(client), String::new()))
}

mod tests;
