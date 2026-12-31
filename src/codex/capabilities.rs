//! Session-scoped capability status (issue #1440).
//!
//! Codex's `mcpServerStatus/list` is the app-server's own report of which MCP
//! capability servers a thread has — `node_repl` / `cua_repl` (computer use and
//! the in-app browser host), `artifact_session`, `codex_app`, and any configured
//! third-party server. With `threadId` the server answers from that thread's
//! effective config/plugins, so a Desktop-created thread and a Cola/CLI-created
//! thread can honestly differ. cola asks with `detail = "toolsAndAuthOnly"` and
//! projects only the facts the card needs: server name, projected state, the raw
//! `runtimeStatus` label and `toolsError` detail.
//!
//! This read is **read-only**: it never copies Desktop's per-thread config/env,
//! never starts or restarts a server, and never approves anything. A failed read
//! is an `Err`; `None` from the Backend trait means the client does not publish
//! this surface at all.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::backend::types::{CapabilityServer, McpServerState, SessionCapabilities};
use crate::error::{BridgeError, Result};

use super::backend::client_error;
use super::client::CodexClient;
use super::error::{CodexError, Result as CodexResult};

/// The app-server method this module reads.
const METHOD: &str = "mcpServerStatus/list";

pub(crate) fn codex_capabilities() -> crate::backend::AgentCapabilities {
    crate::backend::AgentCapabilities {
        background_runs: false,
        child_agents: crate::backend::ChildAgentMode::ActivityReports,
        child_evidence: true,
        plan: crate::backend::PlanMode::TurnPlan,
        compaction: true,
        usage: crate::backend::UsageMode::PerTurn,
        questions: crate::backend::QuestionMode::Session,
        modes: false,

        models: true,

        settings: false,

        diffs: true,
        mcp: false,
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListResponse {
    data: Vec<RawServerStatus>,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawServerStatus {
    name: String,
    #[serde(default)]
    runtime_status: Option<String>,
    #[serde(default)]
    tools_error: Option<String>,
}

/// Project the app-server enum into the neutral state vocabulary. An unknown
/// value stays `Unknown` and is never treated as connected.
pub(crate) fn project_state(runtime_status: Option<&str>) -> McpServerState {
    match runtime_status {
        Some("connected") => McpServerState::Connected,
        Some("starting") | Some("notStarted") => McpServerState::Pending,
        Some("authenticationRequired") => McpServerState::NeedsAuth,
        Some("failed") => McpServerState::Failed,
        Some("disabled") => McpServerState::Disabled,
        _ => McpServerState::Unknown,
    }
}

fn project_page(response: ListResponse) -> CodexResult<Vec<CapabilityServer>> {
    Ok(response
        .data
        .into_iter()
        .map(|server| CapabilityServer {
            state: project_state(server.runtime_status.as_deref()),
            name: server.name,
            runtime_status: server.runtime_status,
            tools_error: server.tools_error,
        })
        .collect())
}

/// Read one thread's capability servers. `threadId` scopes the answer to that
/// thread's effective configuration; the read never adopts or mutates the
/// thread.
pub(crate) async fn session_capabilities(
    client: &CodexClient,
    thread_id: &str,
) -> Result<SessionCapabilities> {
    let enabled = client.computer_use_enabled();
    let mut servers = Vec::new();
    let mut cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut params = json!({
            "threadId": thread_id,
            "detail": "toolsAndAuthOnly",
        });
        if let Some(cursor) = cursor.as_deref() {
            params["cursor"] = json!(cursor);
        }
        let result = client
            .connection()
            .request(METHOD, params)
            .await
            .map_err(client_error)?;
        let (mut page, next) = decode_page(result).map_err(client_error)?;
        servers.append(&mut page);
        match next {
            None => {
                return Ok(SessionCapabilities {
                    servers,
                    computer_use_enabled: enabled,
                });
            }
            Some(next) => {
                if !cursors.insert(next.clone()) {
                    return Err(BridgeError::Client {
                        client: "codex",
                        detail: format!("codex {METHOD} repeated cursor `{next}` for thread {thread_id}"),
                    });
                }
                cursor = Some(next);
            }
        }
    }
}

fn decode_page(result: Value) -> CodexResult<(Vec<CapabilityServer>, Option<String>)> {
    let response: ListResponse = serde_json::from_value(result).map_err(|error| CodexError::Protocol {
        method: METHOD.to_string(),
        detail: error.to_string(),
    })?;
    let next = response.next_cursor.clone();
    Ok((project_page(response)?, next))
}
