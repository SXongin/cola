//! Composition-root services the bridge receives rather than owning: the
//! target Agent Client Preflight probe and the process-restart action.
//!
//! Production injects the daemon's real adapter construction and supervisor /
//! re-exec action; tests observe both without exiting the test process.

use std::sync::Arc;

use async_trait::async_trait;

use crate::backend::Backend;
use crate::bridge::handles::{CommandHandles, FlowHandles};
use crate::config::{Config, ThreadKey};

/// Builds the read-only probe for an explicit target Agent Client from a
/// candidate configuration (the composition root supplies `main::target_client`).
pub(crate) type TargetProbeFactory = Arc<dyn Fn(&Config, &str) -> Option<Arc<dyn Backend>> + Send + Sync>;

/// Restarts the cola process after the caller wrote any restart-notice payload
/// and replied. Production detaches the runtime and re-execs (or exits for a
/// supervisor); `Err` means the successor could not be spawned, so the caller
/// reports it and this process keeps running.
#[async_trait]
pub(crate) trait RestartAction: Send + Sync {
    async fn restart(&self, flow: &FlowHandles) -> std::io::Result<()>;
}

/// The production restart action: hand back to a systemd supervisor when one
/// owns this process, else detach and re-exec with the original startup args
/// and inherited stdio (the log redirect).
pub(crate) struct ProcessRestart;

#[async_trait]
impl RestartAction for ProcessRestart {
    async fn restart(&self, flow: &FlowHandles) -> std::io::Result<()> {
        if let Some(code) = crate::update::supervisor_restart_code() {
            flow.detach_for_exit().await;
            std::process::exit(code);
        }
        flow.detach_for_exit().await;
        match crate::bridge::command::restart_process() {
            Ok(()) => std::process::exit(0),
            Err(error) => Err(error),
        }
    }
}

/// `/restart`: reply, record the successor announcement, and invoke the
/// injected process-restart action. Production exits/re-execs; a failed spawn
/// replies with the error and keeps this process running.
pub(crate) async fn handle_restart_command(
    handles: &CommandHandles,
    thread_key: &ThreadKey,
    message_id: &str,
) -> crate::error::Result<()> {
    handles
        .flow
        .platform
        .reply_text(message_id, "♻️ 正在重启，稍候…")
        .await?;
    crate::bridge::command::write_restart_notify(
        &handles.flow.layout,
        &crate::bridge::command::RestartNotify::new(thread_key, message_id),
    );
    if let Err(error) = handles.restart.restart(&handles.flow).await {
        tracing::error!("restart spawn failed: {error}");
        handles
            .flow
            .platform
            .reply_text(message_id, &format!("重启失败：{error}"))
            .await?;
    }
    Ok(())
}

/// The services supplied by the production composition root; tests substitute
/// a recording restart action and a scripted target probe through the same
/// production constructor.
#[derive(Clone)]
pub(crate) struct BridgeServices {
    pub(crate) target_probe: TargetProbeFactory,
    pub(crate) restart: Arc<dyn RestartAction>,
}

impl BridgeServices {
    /// The daemon's services: probe a target through `main::target_client` and
    /// restart through [`ProcessRestart`].
    pub(crate) fn production() -> Self {
        Self {
            target_probe: Arc::new(crate::target_client),
            restart: Arc::new(ProcessRestart),
        }
    }
}
