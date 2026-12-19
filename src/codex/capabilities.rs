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

use super::client::CodexClient;
use super::error::{CodexError, Result as CodexResult};

/// The app-server method this module reads.
const METHOD: &str = "mcpServerStatus/list";

/// Bound the cursor walk. A real daemon returns every server in one page when
/// no `limit` is sent, so this is only a guard against a server that starts
/// paging or repeats a cursor.
const MAX_PAGES: usize = 16;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListResponse {
    #[serde(default)]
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

fn project_page(response: ListResponse) -> CodexResult<SessionCapabilities> {
    Ok(SessionCapabilities {
        servers: response
            .data
            .into_iter()
            .map(|server| CapabilityServer {
                state: project_state(server.runtime_status.as_deref()),
                name: server.name,
                runtime_status: server.runtime_status,
                tools_error: server.tools_error,
            })
            .collect(),
    })
}

/// Read one thread's capability servers. `threadId` scopes the answer to that
/// thread's effective configuration; the read never adopts or mutates the
/// thread.
pub(crate) async fn session_capabilities(
    client: &CodexClient,
    thread_id: &str,
) -> Result<SessionCapabilities> {
    let mut servers = Vec::new();
    let mut cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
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
        servers.append(&mut page.servers);
        match next {
            None => return Ok(SessionCapabilities { servers }),
            Some(next) => {
                if !cursors.insert(next.clone()) {
                    tracing::warn!(
                        "codex {METHOD} repeated cursor `{next}` for thread {thread_id}; \
                         reporting the servers read so far"
                    );
                    return Ok(SessionCapabilities { servers });
                }
                cursor = Some(next);
            }
        }
    }
    tracing::warn!(
        "codex {METHOD} did not finish in {MAX_PAGES} pages for thread {thread_id}; \
         reporting the servers read so far"
    );
    Ok(SessionCapabilities { servers })
}

fn decode_page(result: Value) -> CodexResult<(SessionCapabilities, Option<String>)> {
    let response: ListResponse = serde_json::from_value(result).map_err(|error| CodexError::Protocol {
        method: METHOD.to_string(),
        detail: error.to_string(),
    })?;
    let next = response.next_cursor.clone();
    Ok((project_page(response)?, next))
}

fn client_error(error: CodexError) -> BridgeError {
    BridgeError::Client {
        client: "codex",
        detail: error.to_string(),
    }
}
