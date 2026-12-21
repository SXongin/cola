//! The internal companion → cola handoff channel (issue #1442): a small
//! request/ack JSON pair under cola's home state directory, written atomically.
//! Companion uses it before launching Desktop in shared mode so cola releases
//! all idle mapped Codex subscriptions while keeping mappings and cards.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::state::StateLayout;

pub(crate) const VERSION: u32 = 1;
pub(crate) const ACTION_RELEASE_IDLE: &str = "release-idle-codex-subscriptions";
const REQUEST_POLL: Duration = Duration::from_millis(25);
const SERVE_POLL: Duration = Duration::from_millis(50);
/// How long companion waits for cola to acknowledge a handoff request.
pub(crate) const HANDOFF_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct HandoffRequest {
    pub version: u32,
    pub id: String,
    pub action: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct HandoffAck {
    pub version: u32,
    pub id: String,
    pub released: usize,
    pub skipped: usize,
    pub failed: usize,
}

/// Ask a running cola to release its idle mapped subscriptions and wait for
/// its acknowledgement. The caller only invokes this when cola holds the
/// singleton lock; an absent cola has no subscriptions to release.
pub(crate) async fn request_handoff(layout: &StateLayout, timeout: Duration) -> anyhow::Result<HandoffAck> {
    let request = HandoffRequest {
        version: VERSION,
        id: uuid::Uuid::new_v4().simple().to_string(),
        action: ACTION_RELEASE_IDLE.to_string(),
    };
    write_atomic(&layout.handoff_request(), &request)?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(ack) = read_json::<HandoffAck>(&layout.handoff_ack())
            && ack.version == VERSION
            && ack.id == request.id
        {
            remove_request_if_id(&layout.handoff_request(), &request.id);
            let _ = std::fs::remove_file(layout.handoff_ack());
            return Ok(ack);
        }
        if Instant::now() >= deadline {
            remove_request_if_id(&layout.handoff_request(), &request.id);
            anyhow::bail!(
                "cola did not acknowledge the Codex subscription handoff within {:?}",
                timeout
            );
        }
        tokio::time::sleep(REQUEST_POLL).await;
    }
}

/// Background loop in cola: process handoff requests until the core is gone.
pub(crate) async fn serve_handoff(
    core: std::sync::Weak<crate::bridge::core::SharedCore>,
    layout: StateLayout,
) -> anyhow::Result<()> {
    loop {
        tokio::time::sleep(SERVE_POLL).await;
        let Some(core) = core.upgrade() else {
            return Ok(());
        };
        handle_handoff_once(&core, &layout).await;
    }
}

/// Process one pending request file, if present. Returns the ack written.
pub(crate) async fn handle_handoff_once(
    core: &crate::bridge::core::SharedCore,
    layout: &StateLayout,
) -> Option<HandoffAck> {
    let request = read_json::<HandoffRequest>(&layout.handoff_request())?;
    if request.version != VERSION || request.action != ACTION_RELEASE_IDLE {
        tracing::warn!(
            version = request.version,
            action = %request.action,
            "ignoring an unknown companion handoff request"
        );
        remove_request_if_id(&layout.handoff_request(), &request.id);
        return None;
    }
    let ids: Vec<String> = {
        let store = core.sessions.lock().await;
        store
            .all_entries()
            .into_iter()
            .map(|entry| entry.session_id.clone())
            .collect()
    };
    let report = crate::bridge::idle_release::release_idle(&core.flow_handles(), &ids).await;
    let ack = HandoffAck {
        version: VERSION,
        id: request.id.clone(),
        released: report.released,
        skipped: report.skipped,
        failed: report.failed,
    };
    if let Err(error) = write_atomic(&layout.handoff_ack(), &ack) {
        tracing::warn!("could not write the companion handoff acknowledgement: {error}");
        return None;
    }
    remove_request_if_id(&layout.handoff_request(), &request.id);
    tracing::info!(
        released = ack.released,
        skipped = ack.skipped,
        failed = ack.failed,
        "companion handoff: released idle mapped subscriptions"
    );
    Some(ack)
}

fn read_json<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Option<T> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn remove_request_if_id(path: &std::path::Path, id: &str) {
    if let Some(current) = read_json::<HandoffRequest>(path)
        && current.id == id
    {
        let _ = std::fs::remove_file(path);
    }
}

fn write_atomic<T: Serialize>(path: &PathBuf, value: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(value)?;
    std::fs::write(&temp, bytes)?;
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}
