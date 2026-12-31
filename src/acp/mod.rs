//! The generic ACP Agent Client adapter (ADR-0147): explicit launch config,
//! one lazily spawned ACP v1 agent process per active client, JSON-RPC over
//! stdio, and process-level diagnostics/restart.

mod attachments;
pub(crate) mod auth;
pub(crate) mod client;
mod command;
mod compaction;
mod config_options;
mod elicitation;
mod error;
mod host;
mod listed;
mod paths;
mod plan;
mod prompt;
mod request;
mod safe_fs;
mod session;
mod terminal;
mod timeouts;
mod tool;
mod transport;
mod usage;

pub(crate) use client::{AcpClient, AcpTimeouts, resolve_command};

pub(crate) async fn boot_client(
    active: &crate::config::ActiveClient,
    layout: &crate::state::StateLayout,
) -> anyhow::Result<(std::sync::Arc<dyn crate::backend::Backend>, String)> {
    let settings = match &active.settings {
        crate::config::ClientSettings::Acp(settings) => settings.clone(),
        crate::config::ClientSettings::Opencode(_) | crate::config::ClientSettings::Codex(_) => {
            unreachable!("the arm selects acp settings")
        }
    };
    let authored = crate::codex::Authorship::open(layout.authored_turns(), &active.id)?;
    let client = AcpClient::with_sessions_file(settings, authored, layout.acp_sessions(), &active.id)?
        .with_timeouts(AcpTimeouts::default());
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
