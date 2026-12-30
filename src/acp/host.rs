//! ACP host callbacks (ADR-0147 decision 4, ticket #1592): fs and terminal
//! methods, Root Set enforcement, and cola-initiated confirmation requests
//! routed through the neutral Permission model.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::backend::types::{PermissionDecision, PermissionRequest, default_permission_options};
use crate::error::BridgeError;

use super::paths::RootSet;
use super::session::AcpSessionStore;
use super::terminal::{HostTerminals, TerminalCreate};
use super::transport::RpcError;

struct PendingConfirmation {
    request: PermissionRequest,
    reply: oneshot::Sender<bool>,
}

#[derive(Default)]
struct Confirmations {
    pending: BTreeMap<String, PendingConfirmation>,
    closed: bool,
}

/// State shared by the ACP transport request handler and the backend's
/// permission seams for one agent process generation.
pub(crate) struct AcpHost {
    sessions: Arc<AcpSessionStore>,
    generation: u64,
    confirmations: Mutex<Confirmations>,
    next_confirmation: AtomicU64,
    terminals: HostTerminals,
}

impl AcpHost {
    pub(crate) fn new(sessions: Arc<AcpSessionStore>, generation: u64) -> Self {
        Self {
            sessions,
            generation,
            confirmations: Mutex::new(Confirmations::default()),
            next_confirmation: AtomicU64::new(0),
            terminals: HostTerminals::new(generation),
        }
    }

    /// Answer one agent-initiated request. Only the capabilities advertised in
    /// `client_capabilities()` are dispatched; every other method (including
    /// `session/request_permission`, which #1594 owns separately) stays
    /// unsupported.
    pub(crate) async fn handle_request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        if self.confirmations.lock().expect("acp host confirmations").closed {
            return Err(RpcError::failed("ACP host is shutting down"));
        }
        match method {
            "fs/read_text_file" => self.read_text_file(&params).await,
            "fs/write_text_file" => self.write_text_file(&params).await,
            "terminal/create" => self.terminal_create(&params).await,
            "terminal/output" => self.terminal_output(&params).await,
            "terminal/wait_for_exit" => self.terminal_wait_for_exit(&params).await,
            "terminal/kill" => self.terminal_kill(&params).await,
            "terminal/release" => self.terminal_release(&params).await,
            other => Err(RpcError::method_not_found(other)),
        }
    }

    pub(crate) fn list_permissions(&self, directory: Option<&str>) -> Vec<PermissionRequest> {
        let requests: Vec<PermissionRequest> = self
            .confirmations
            .lock()
            .expect("acp host confirmations")
            .pending
            .values()
            .map(|pending| pending.request.clone())
            .collect();
        let Some(directory) = directory else {
            return requests;
        };
        requests
            .into_iter()
            .filter(|request| {
                request
                    .session_id
                    .as_deref()
                    .and_then(|session_id| self.sessions.session_info(session_id))
                    .is_some_and(|info| directories_match(&info.directory, directory))
            })
            .collect()
    }

    pub(crate) fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        reply: &str,
    ) -> Result<(), BridgeError> {
        let mut confirmations = self.confirmations.lock().expect("acp host confirmations");
        let Some(pending) = confirmations.pending.get(request_id) else {
            return Err(BridgeError::NotFound(format!(
                "ACP host confirmation `{request_id}` is not pending"
            )));
        };
        if let Some(expected) = pending.request.session_id.as_deref()
            && expected != session_id
        {
            return Err(BridgeError::NotFound(format!(
                "ACP host confirmation `{request_id}` does not belong to session `{session_id}`"
            )));
        }
        let allow = pending
            .request
            .options
            .iter()
            .find(|option| option.option_id == reply)
            .map(|option| option.kind.is_allow())
            .ok_or_else(|| BridgeError::Client {
                client: "acp",
                detail: format!("unknown permission reply `{reply}` for ACP host confirmation"),
            })?;
        let Some(pending) = confirmations.pending.remove(request_id) else {
            return Err(BridgeError::NotFound(format!(
                "ACP host confirmation `{request_id}` is not pending"
            )));
        };
        drop(confirmations);
        pending.reply.send(allow).map_err(|_| {
            BridgeError::NotFound(format!(
                "ACP host confirmation `{request_id}` is no longer waiting for an answer"
            ))
        })
    }

    /// The current output of a terminal embedded in one of `session_id`'s tool
    /// calls (live, or the retained snapshot after release).
    pub(crate) fn terminal_snapshot(&self, session_id: &str, terminal_id: &str) -> Option<(String, bool)> {
        self.terminals.snapshot(terminal_id, session_id)
    }

    /// Clear pending prompts and reap every terminal owned by this process.
    pub(crate) async fn shutdown(&self) {
        {
            let mut state = self.confirmations.lock().expect("acp host confirmations");
            state.closed = true;
            state.pending.clear();
        }
        self.terminals.shutdown_all().await;
    }

    fn session_context(&self, params: &Value) -> Result<(String, String), RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        let wire_id = object
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RpcError::invalid_params("missing string `sessionId`"))?;
        let (neutral, cwd) = self
            .sessions
            .neutral_for_wire(self.generation, wire_id)
            .ok_or_else(|| RpcError::failed(format!("unknown ACP session `{wire_id}`")))?;
        Ok((neutral, cwd))
    }

    fn resolve_session(&self, params: &Value) -> Result<(String, RootSet), RpcError> {
        let (neutral, cwd) = self.session_context(params)?;
        let roots = RootSet::new(&cwd).map_err(RpcError::failed)?;
        Ok((neutral, roots))
    }

    async fn confirm(
        &self,
        session_id: &str,
        action: &str,
        target: String,
        metadata: Value,
        detail: String,
    ) -> Result<(), RpcError> {
        let sequence = self.next_confirmation.fetch_add(1, Ordering::SeqCst) + 1;
        let request_id = format!("acp-host-{}-{sequence}", self.generation);
        let request = PermissionRequest {
            request_id: request_id.clone(),
            session_id: Some(session_id.to_string()),
            permission: Some(action.to_string()),
            patterns: vec![target],
            metadata: Some(metadata),
            always: Vec::new(),
            options: default_permission_options(false),
            decision: PermissionDecision::Explicit,
        };
        let (reply, answer) = oneshot::channel();
        {
            let mut state = self.confirmations.lock().expect("acp host confirmations");
            if state.closed {
                return Err(RpcError::failed("ACP host is shutting down"));
            }
            state
                .pending
                .insert(request_id.clone(), PendingConfirmation { request, reply });
        }
        match answer.await {
            Ok(true) => Ok(()),
            Ok(false) => Err(RpcError::failed(format!("permission rejected by user: {detail}"))),
            Err(_) => Err(RpcError::failed(format!(
                "permission request cancelled before an answer: {detail}"
            ))),
        }
    }

    async fn read_text_file(&self, params: &Value) -> Result<Value, RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        let (session_id, roots) = self.resolve_session(params)?;
        let raw_path = required_string(object, "path")?;
        let line = optional_usize(object, "line")?;
        let limit = optional_usize(object, "limit")?;
        let resolved = roots.resolve(raw_path).map_err(RpcError::failed)?;
        let display = resolved.path.to_string_lossy().into_owned();
        let mut target = resolved.path.clone();
        if !resolved.in_root {
            self.confirm(
                &session_id,
                "read",
                display.clone(),
                json!({
                    "path": display,
                    "reason": "path is outside the session root set",
                }),
                format!("read `{display}`"),
            )
            .await?;
            let rechecked = roots.resolve(raw_path).map_err(RpcError::failed)?;
            if rechecked.path != resolved.path || rechecked.in_root != resolved.in_root {
                return Err(RpcError::failed(format!(
                    "path `{display}` changed after confirmation"
                )));
            }
            target = rechecked.path;
        }
        let anchor = roots.anchor_for(&target);
        let content =
            super::safe_fs::read_file_verified(&anchor, &target, line, limit).map_err(RpcError::failed)?;
        Ok(json!({ "content": content }))
    }

    async fn write_text_file(&self, params: &Value) -> Result<Value, RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        let (session_id, roots) = self.resolve_session(params)?;
        let raw_path = required_string(object, "path")?;
        let content = required_string(object, "content")?;
        let resolved = roots.resolve(raw_path).map_err(RpcError::failed)?;
        let display = resolved.path.to_string_lossy().into_owned();
        let controlling = roots.is_execution_controlling(&resolved.path);
        let mut target = resolved.path.clone();
        if !resolved.in_root || controlling {
            let reason = if !resolved.in_root {
                "path is outside the session root set"
            } else {
                "writes an execution-controlling file"
            };
            self.confirm(
                &session_id,
                "write",
                display.clone(),
                json!({
                    "path": display,
                    "reason": reason,
                }),
                format!("write `{display}`"),
            )
            .await?;
            let rechecked = roots.resolve(raw_path).map_err(RpcError::failed)?;
            if rechecked.path != resolved.path
                || rechecked.in_root != resolved.in_root
                || roots.is_execution_controlling(&rechecked.path) != controlling
            {
                return Err(RpcError::failed(format!(
                    "path `{display}` changed after confirmation"
                )));
            }
            target = rechecked.path;
        }
        let anchor = roots.anchor_for(&target);
        super::safe_fs::write_file_verified(&anchor, &target, content).map_err(RpcError::failed)?;
        Ok(json!({}))
    }

    async fn terminal_create(&self, params: &Value) -> Result<Value, RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        let (session_id, roots) = self.resolve_session(params)?;
        let command = required_string(object, "command")?.to_string();
        if command.trim().is_empty() {
            return Err(RpcError::invalid_params("terminal `command` must not be empty"));
        }
        let args = optional_string_array(object, "args")?;
        let env = parse_env(object.get("env"))?;
        let output_byte_limit = optional_u64(object, "outputByteLimit")?;
        let cwd = match optional_string(object, "cwd")? {
            Some(raw_cwd) => {
                let resolved = roots.resolve(raw_cwd).map_err(RpcError::failed)?;
                let display = resolved.path.to_string_lossy().into_owned();
                if !resolved.in_root {
                    self.confirm(
                        &session_id,
                        "command",
                        command.clone(),
                        json!({
                            "command": command,
                            "cwd": display,
                            "reason": "terminal cwd is outside the session root set",
                        }),
                        format!("run `{command}` in `{display}`"),
                    )
                    .await?;
                    let (_, rechecked_roots) = self.resolve_session(params)?;
                    let rechecked = rechecked_roots.resolve(raw_cwd).map_err(RpcError::failed)?;
                    if rechecked.path != resolved.path || rechecked.in_root != resolved.in_root {
                        return Err(RpcError::failed(format!(
                            "terminal cwd `{display}` changed after confirmation"
                        )));
                    }
                    rechecked.path
                } else {
                    resolved.path
                }
            }
            None => roots.resolve(".").map_err(RpcError::failed)?.path,
        };
        let anchor = roots.anchor_for(&cwd);
        let terminal_id = self
            .terminals
            .spawn(TerminalCreate {
                owner: session_id,
                anchor,
                command,
                args,
                env,
                cwd,
                output_byte_limit,
            })
            .map_err(RpcError::failed)?;
        Ok(json!({ "terminalId": terminal_id }))
    }

    fn terminal_id<'a>(&self, params: &'a Value) -> Result<(&'a str, String), RpcError> {
        let object = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be a JSON object"))?;
        // Terminal control only validates the session route; the Session cwd
        // may have been removed by the terminal command itself.
        let (session_id, _cwd) = self.session_context(params)?;
        let terminal_id = required_string(object, "terminalId")?;
        Ok((terminal_id, session_id))
    }

    async fn terminal_output(&self, params: &Value) -> Result<Value, RpcError> {
        let (terminal_id, session_id) = self.terminal_id(params)?;
        self.terminals
            .output(terminal_id, &session_id)
            .await
            .map_err(RpcError::failed)
    }

    async fn terminal_wait_for_exit(&self, params: &Value) -> Result<Value, RpcError> {
        let (terminal_id, session_id) = self.terminal_id(params)?;
        self.terminals
            .wait_for_exit(terminal_id, &session_id)
            .await
            .map_err(RpcError::failed)
    }

    async fn terminal_kill(&self, params: &Value) -> Result<Value, RpcError> {
        let (terminal_id, session_id) = self.terminal_id(params)?;
        self.terminals
            .kill(terminal_id, &session_id)
            .await
            .map_err(RpcError::failed)
    }

    async fn terminal_release(&self, params: &Value) -> Result<Value, RpcError> {
        let (terminal_id, session_id) = self.terminal_id(params)?;
        self.terminals
            .release(terminal_id, &session_id)
            .await
            .map_err(RpcError::failed)
    }
}

fn directories_match(left: &str, right: &str) -> bool {
    if crate::bridge::session::same_directory(left, right) {
        return true;
    }
    let (left, right) = (Path::new(left), Path::new(right));
    let left = std::fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let right = std::fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
    left == right
}

fn required_string<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Result<&'a str, RpcError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params(format!("missing string `{key}`")))
}

fn optional_string<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, RpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(RpcError::invalid_params(format!("`{key}` must be a string"))),
    }
}

fn optional_u64(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u64>, RpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a non-negative integer"))),
    }
}

fn optional_usize(object: &serde_json::Map<String, Value>, key: &str) -> Result<Option<usize>, RpcError> {
    match optional_u64(object, key)? {
        None => Ok(None),
        Some(value) => usize::try_from(value)
            .map(Some)
            .map_err(|_| RpcError::invalid_params(format!("`{key}` is out of range"))),
    }
}

fn optional_string_array(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, RpcError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| RpcError::invalid_params(format!("`{key}` entries must be strings")))
            })
            .collect(),
        Some(_) => Err(RpcError::invalid_params(format!(
            "`{key}` must be an array of strings"
        ))),
    }
}

fn parse_env(value: Option<&Value>) -> Result<Vec<(String, String)>, RpcError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                let object = item
                    .as_object()
                    .ok_or_else(|| RpcError::invalid_params("`env` entries must be objects"))?;
                let name = required_string(object, "name")?.to_string();
                let value = required_string(object, "value")?.to_string();
                Ok((name, value))
            })
            .collect(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(name, value)| {
                value
                    .as_str()
                    .map(|value| (name.clone(), value.to_string()))
                    .ok_or_else(|| RpcError::invalid_params("`env` values must be strings"))
            })
            .collect(),
        Some(_) => Err(RpcError::invalid_params(
            "`env` must be an object of string values or an array of name/value objects",
        )),
    }
}
