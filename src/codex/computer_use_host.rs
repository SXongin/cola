//! Windows Computer Use helper host (#1469, spec #1466).
//!
//! The cola daemon keeps a deterministic local named pipe that `node_repl`
//! connects to through `SKY_CUA_NATIVE_PIPE=1`. The host spawns Desktop's
//! `codex-computer-use.exe` over stdio and relays requests and approval
//! callbacks, so `cua_repl` no longer needs `--disable-sandbox`. The protocol
//! is Desktop-internal and verified against `@oai/sky` 0.8.8; when the helper
//! is absent or reports another package version, the provisioning plan falls
//! back to the legacy `--disable-sandbox` mode.

#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Map, Value, json};

/// Prefix of cola's per-user Computer Use helper pipe.
pub(crate) const HELPER_PIPE_PREFIX: &str = r"\\.\pipe\cola-cua-helper-";
/// The probed `@oai/sky` helper package version this host understands.
pub(crate) const SUPPORTED_HELPER_VERSION: &str = "0.8.8";
const HELPER_RELATIVE_DIR: &str = "bin/node_modules/@oai/sky/bin/windows";
const HELPER_PACKAGE: &str = "bin/node_modules/@oai/sky/package.json";

/// Deterministic per-user pipe path: cola derives the name identically across
/// restarts, and only one cola process binds the first instance at a time.
pub(crate) fn helper_pipe_name() -> String {
    helper_pipe_name_for(&dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")))
}

pub(crate) fn helper_pipe_name_for(home: &Path) -> String {
    let normalized = home.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
    let normalized = normalized.trim_end_matches('\\');
    let hash = fnv1a64(normalized.as_bytes());
    format!("{HELPER_PIPE_PREFIX}{hash:016x}")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The helper binary path inside a discovered Computer Use runtime.
pub(crate) fn helper_path(runtime_root: &Path) -> PathBuf {
    let name = if cfg!(target_arch = "aarch64") {
        "codex-computer-use-arm64.exe"
    } else {
        "codex-computer-use.exe"
    };
    runtime_root.join(HELPER_RELATIVE_DIR).join(name)
}

/// The `@oai/sky` package version shipped beside the helper.
pub(crate) fn helper_package_version(runtime_root: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(runtime_root.join(HELPER_PACKAGE)).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    value.get("version").and_then(Value::as_str).map(str::to_string)
}

/// The helper executable when the runtime contains it at the probed package
/// version; a different version keeps the legacy fallback until re-probed.
pub(crate) fn existing_helper(runtime_root: &Path) -> Option<PathBuf> {
    let path = helper_path(runtime_root);
    if !path.is_file() {
        return None;
    }
    (helper_package_version(runtime_root).as_deref() == Some(SUPPORTED_HELPER_VERSION)).then_some(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HelperHostConfig {
    pub(crate) helper_command: PathBuf,
    pub(crate) codex_cli: PathBuf,
}

pub(crate) fn resolve_helper_host_config() -> Option<HelperHostConfig> {
    let environment = crate::codex::discovery::Environment::from_env().ok()?;
    helper_host_config_for_environment(
        &environment,
        crate::codex::computer_use::ComputerUsePlatform::current(),
    )
}

pub(crate) fn helper_host_config_for_environment(
    environment: &crate::codex::discovery::Environment,
    platform: crate::codex::computer_use::ComputerUsePlatform,
) -> Option<HelperHostConfig> {
    match crate::codex::computer_use::discover_environment(environment, platform) {
        crate::codex::computer_use::ProviderDiscovery::Available(provider) => {
            let helper_command = provider.helper_command.clone()?;
            Some(HelperHostConfig {
                helper_command,
                codex_cli: provider.codex_bundle.clone(),
            })
        }
        _ => None,
    }
}

use std::collections::HashMap;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const PIPE_RETRY: Duration = Duration::from_secs(15);
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const EXTENDED_TIMEOUT_MS: u64 = 15_000;
const BUDGET_META_KEY: &str = "x-oai-cua-request-budget-ms";
const APPROVED_APP_META_KEY: &str = "x-oai-cua-approved-app";
const HELPER_STOP_MESSAGE: &str = "Computer Use was stopped by the user with the physical Escape key. Stop your work, do not call further Computer Use tools in this turn, and send a final message noting that the user stopped Computer Use.";
const AUDIO_APP: &str = "computer-audio";
const HELPER_EXIT_FALLBACK: &str = "computer-use helper exited";

type PendingHelpers = Arc<Mutex<HashMap<u64, oneshot::Sender<HelperReply>>>>;

struct HostState {
    resolver: Box<dyn Fn() -> Option<HelperHostConfig> + Send + Sync>,
    helper: Mutex<Option<HelperChild>>,
    busy: AtomicBool,
    next_connection_id: std::sync::atomic::AtomicU64,
    active_connections: AtomicUsize,
    approvals: Mutex<HashMap<String, PendingApproval>>,
}

struct PendingApproval {
    connection_id: u64,
    sender: oneshot::Sender<Result<Value, String>>,
}

#[derive(Clone)]
struct Connection {
    id: u64,
    out: mpsc::UnboundedSender<Value>,
}

impl Connection {
    fn send(&self, message: Value) {
        let _ = self.out.send(message);
    }
}

#[derive(Clone)]
struct HelperChild {
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    pending: PendingHelpers,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    child: Arc<Mutex<Option<Child>>>,
    alive: Arc<AtomicBool>,
}

#[derive(Debug, Clone, PartialEq)]
enum HelperReply {
    Result(Value),
    Approval(HelperApproval),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HelperApproval {
    app: String,
    display_name: String,
    risk_level: Option<String>,
    allow_persistent_approval: bool,
}

struct BusyGuard<'a> {
    busy: &'a AtomicBool,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.busy.store(false, Ordering::SeqCst);
    }
}

struct FrameDecoder {
    buffer: Vec<u8>,
}

impl FrameDecoder {
    fn new() -> Self {
        Self { buffer: Vec::new() }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<Vec<Vec<u8>>, String> {
        self.buffer.extend_from_slice(bytes);
        let mut frames = Vec::new();
        loop {
            if self.buffer.len() < 4 {
                break;
            }
            let length =
                u32::from_le_bytes([self.buffer[0], self.buffer[1], self.buffer[2], self.buffer[3]]) as usize;
            if length > MAX_FRAME_BYTES {
                return Err(format!("Computer Use native pipe frame is too large: {length}"));
            }
            let end = 4 + length;
            if self.buffer.len() < end {
                break;
            }
            frames.push(self.buffer[4..end].to_vec());
            self.buffer.drain(..end);
        }
        Ok(frames)
    }
}

fn encode_frame(value: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec());
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    frame
}

fn parse_client_request(params: &Value) -> Result<(String, Value, Value), String> {
    let Some(object) = params.as_object() else {
        return Err("Computer Use request params must be an object".to_string());
    };
    let Some(method) = object
        .get("method")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty())
    else {
        return Err("Computer Use request method is required".to_string());
    };
    let inner_params = object.get("params").cloned().unwrap_or_else(|| json!({}));
    let metadata = object.get("codexTurnMetadata").cloned().unwrap_or(Value::Null);
    Ok((method.to_string(), inner_params, metadata))
}

fn timeout_for_method(method: &str) -> u64 {
    match method {
        "desktop_get_screenshot"
        | "desktop_type_text"
        | "desktop_paste"
        | "launch_app"
        | "get_window_state" => EXTENDED_TIMEOUT_MS,
        _ => DEFAULT_TIMEOUT_MS,
    }
}

fn helper_meta(base: &Value, timeout_ms: u64) -> Value {
    let mut meta = match base {
        Value::Object(object) => object.clone(),
        _ => Map::new(),
    };
    meta.insert(BUDGET_META_KEY.to_string(), json!(timeout_ms));
    Value::Object(meta)
}

fn with_approved_app(base: &Value, app: &str) -> Value {
    let mut meta = match base {
        Value::Object(object) => object.clone(),
        _ => Map::new(),
    };
    meta.insert(APPROVED_APP_META_KEY.to_string(), json!(app));
    Value::Object(meta)
}

fn parse_helper_reply(value: &Value) -> HelperReply {
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        return HelperReply::Result(value.get("result").cloned().unwrap_or(Value::Null));
    }
    if let Some(approval) = value.get("approvalRequest").and_then(parse_approval_request) {
        return HelperReply::Approval(approval);
    }
    let error = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("computer-use helper request failed");
    HelperReply::Error(error.to_string())
}

fn parse_approval_request(value: &Value) -> Option<HelperApproval> {
    let object = value.as_object()?;
    let app = object
        .get("app")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|app| !app.is_empty())?;
    let display_name = object
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(app);
    let risk_level = match object.get("riskLevel").and_then(Value::as_str) {
        Some("high") => Some("high".to_string()),
        Some("low") => Some("low".to_string()),
        _ => None,
    };
    let allow_persistent_approval = object
        .get("allowPersistentApproval")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Some(HelperApproval {
        app: app.to_string(),
        display_name: display_name.to_string(),
        risk_level,
        allow_persistent_approval,
    })
}

fn metadata_call_id(metadata: &Value) -> Option<&str> {
    let object = metadata.as_object()?;
    ["call_id", "item_id"].into_iter().find_map(|key| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

fn approval_request(approval: &HelperApproval, metadata: &Value) -> Value {
    let audio = approval.app == AUDIO_APP;
    let allow_persistent = approval.allow_persistent_approval && !audio;
    let persist = if allow_persistent {
        json!(["session", "always"])
    } else {
        json!(["session"])
    };
    let mut meta = Map::new();
    meta.insert("codex_approval_kind".to_string(), json!("mcp_tool_call"));
    if audio {
        meta.insert("codex_request_type".to_string(), json!("approval_request"));
    }
    meta.insert("connector_id".to_string(), json!("computer-use"));
    meta.insert("connector_name".to_string(), json!("Computer Use"));
    meta.insert("persist".to_string(), persist);
    meta.insert(
        "riskLevel".to_string(),
        json!(approval.risk_level.as_deref().unwrap_or("low")),
    );
    if audio {
        if let Some(call_id) = metadata_call_id(metadata) {
            meta.insert("tool_call_id".to_string(), json!(call_id));
        }
        meta.insert("tool_name".to_string(), json!("start_audio_recording"));
    } else {
        meta.insert("tool_params".to_string(), json!({ "app": approval.app }));
        meta.insert(
            "tool_params_display".to_string(),
            json!([{"name": "app", "display_name": "App", "value": approval.display_name}]),
        );
    }
    let message = if audio {
        "Allow Computer Use to record computer audio?".to_string()
    } else {
        format!("Allow Codex to use {}?", approval.display_name)
    };
    json!({ "message": message, "meta": Value::Object(meta) })
}

fn response_has_global_persist(response: &Value) -> bool {
    if response
        .get("_meta")
        .and_then(|meta| meta.get("persist"))
        .and_then(Value::as_str)
        == Some("always")
    {
        return true;
    }
    let Some(content) = response.get("content").and_then(Value::as_object) else {
        return false;
    };
    content.get("persist").and_then(Value::as_str) == Some("always")
        || (content.get("source").and_then(Value::as_str) == Some("computer-use-persisted-state")
            && content.get("scope").and_then(Value::as_str) == Some("global"))
}

fn validate_approval_response(response: &Value, approval: &HelperApproval) -> Result<(), String> {
    if response.get("action").and_then(Value::as_str) != Some("accept") {
        return Err(format!(
            "Computer Use was not approved to use {}",
            approval.display_name
        ));
    }
    let allow_persistent = approval.allow_persistent_approval && approval.app != AUDIO_APP;
    if !allow_persistent && response_has_global_persist(response) {
        return Err(format!(
            "Computer Use was not approved to use {}",
            approval.display_name
        ));
    }
    Ok(())
}

fn format_helper_exit(code: Option<i32>, signal: Option<i32>, stderr: &str) -> String {
    if code == Some(130) {
        return HELPER_STOP_MESSAGE.to_string();
    }
    let reason = match code {
        Some(code) => format!("exit code {code}"),
        None => match signal {
            Some(signal) => format!("signal {signal}"),
            None => "unknown status".to_string(),
        },
    };
    let stderr = stderr.trim();
    if stderr.is_empty() {
        format!("{HELPER_EXIT_FALLBACK} with {reason}")
    } else {
        format!("{HELPER_EXIT_FALLBACK} with {reason}: {stderr}")
    }
}

fn exit_code_signal(status: Option<&ExitStatus>) -> (Option<i32>, Option<i32>) {
    let Some(status) = status else {
        return (None, None);
    };
    let code = status.code();
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;
    (code, signal)
}

fn reject_pending(pending: &PendingHelpers, message: &str) {
    let senders: Vec<_> = pending
        .lock()
        .unwrap()
        .drain()
        .map(|(_, sender)| sender)
        .collect();
    for sender in senders {
        let _ = sender.send(HelperReply::Error(message.to_string()));
    }
}

impl HostState {
    fn new(resolver: Box<dyn Fn() -> Option<HelperHostConfig> + Send + Sync>) -> Self {
        Self {
            resolver,
            helper: Mutex::new(None),
            busy: AtomicBool::new(false),
            next_connection_id: std::sync::atomic::AtomicU64::new(1),
            active_connections: AtomicUsize::new(0),
            approvals: Mutex::new(HashMap::new()),
        }
    }

    fn get_helper(&self) -> Result<HelperChild, String> {
        let mut guard = self.helper.lock().unwrap();
        if let Some(helper) = guard.as_ref()
            && helper.alive.load(Ordering::SeqCst)
        {
            return Ok(helper.clone());
        }
        *guard = None;
        let config = (self.resolver)()
            .ok_or_else(|| "Computer Use helper is unavailable (Desktop runtime not resolved)".to_string())?;
        let helper = spawn_helper(&config)?;
        *guard = Some(helper.clone());
        Ok(helper)
    }

    fn close_helper(&self) {
        if let Some(helper) = self.helper.lock().unwrap().take() {
            helper.kill();
        }
    }

    async fn run_request(
        &self,
        connection: &Connection,
        method: &str,
        params: Value,
        turn_metadata: Value,
    ) -> Result<Value, String> {
        let timeout_ms = timeout_for_method(method);
        let mut meta = turn_metadata.clone();
        loop {
            let helper = self.get_helper()?;
            let request_meta = helper_meta(&meta, timeout_ms);
            let reply = helper
                .request(method, params.clone(), request_meta, timeout_ms)
                .await?;
            match reply {
                HelperReply::Result(result) => return Ok(result),
                HelperReply::Error(message) => return Err(message),
                HelperReply::Approval(approval) => {
                    let elicit = approval_request(&approval, &turn_metadata);
                    let response = self.request_approval(connection, elicit).await?;
                    validate_approval_response(&response, &approval)?;
                    meta = with_approved_app(&meta, &approval.app);
                }
            }
        }
    }

    async fn request_approval(&self, connection: &Connection, params: Value) -> Result<Value, String> {
        let id = format!("approval-{}", uuid::Uuid::new_v4());
        let (sender, receiver) = oneshot::channel();
        self.approvals.lock().unwrap().insert(
            id.clone(),
            PendingApproval {
                connection_id: connection.id,
                sender,
            },
        );
        connection.send(json!({
            "id": id,
            "jsonrpc": "2.0",
            "method": "requestComputerUseApproval",
            "params": params,
        }));
        match tokio::time::timeout(APPROVAL_TIMEOUT, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Computer Use native pipe client disconnected".to_string()),
            Err(_) => {
                self.approvals.lock().unwrap().remove(&id);
                Err("Computer Use app approval timed out".to_string())
            }
        }
    }

    fn register_connection(&self) -> u64 {
        let connection_id = self.next_connection_id.fetch_add(1, Ordering::SeqCst);
        self.active_connections.fetch_add(1, Ordering::SeqCst);
        connection_id
    }

    fn resolve_approval(&self, message: &Value) -> bool {
        let Some(id) = message.get("id").and_then(Value::as_str) else {
            return false;
        };
        let Some(pending) = self.approvals.lock().unwrap().remove(id) else {
            return true;
        };
        let outcome = if let Some(error) = message.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Computer Use approval failed");
            Err(message.to_string())
        } else {
            Ok(message.get("result").cloned().unwrap_or(Value::Null))
        };
        let _ = pending.sender.send(outcome);
        true
    }

    fn on_connection_closed(&self, connection_id: u64) {
        let rejected: Vec<_> = {
            let mut approvals = self.approvals.lock().unwrap();
            let ids: Vec<String> = approvals
                .iter()
                .filter(|(_, pending)| pending.connection_id == connection_id)
                .map(|(id, _)| id.clone())
                .collect();
            ids.into_iter()
                .filter_map(|id| approvals.remove(&id))
                .map(|pending| pending.sender)
                .collect()
        };
        for sender in rejected {
            let _ = sender.send(Err("Computer Use native pipe client disconnected".to_string()));
        }
        let remaining = self
            .active_connections
            .fetch_sub(1, Ordering::SeqCst)
            .saturating_sub(1);
        if remaining == 0 {
            self.close_helper();
        }
    }
}

impl HelperChild {
    async fn request(
        &self,
        method: &str,
        params: Value,
        meta: Value,
        timeout_ms: u64,
    ) -> Result<HelperReply, String> {
        if !self.alive.load(Ordering::SeqCst) {
            return Err(HELPER_EXIT_FALLBACK.to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, sender);
        let line = json!({ "id": id, "method": method, "params": params, "meta": meta });
        let mut payload = serde_json::to_vec(&line)
            .map_err(|error| format!("computer-use helper request encode failed: {error}"))?;
        payload.push(b'\n');
        let written = async {
            let mut stdin = self.stdin.lock().await;
            stdin.write_all(&payload).await?;
            stdin.flush().await
        }
        .await;
        if let Err(error) = written {
            self.pending.lock().unwrap().remove(&id);
            self.kill();
            return Err(format!("computer-use helper write failed: {error}"));
        }
        match tokio::time::timeout(Duration::from_millis(timeout_ms), receiver).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_)) => Err(HELPER_EXIT_FALLBACK.to_string()),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                self.kill();
                Err(format!("computer-use request timed out: {method}"))
            }
        }
    }

    fn kill(&self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.start_kill();
        }
    }
}

fn spawn_helper(config: &HelperHostConfig) -> Result<HelperChild, String> {
    let mut command = Command::new(&config.helper_command);
    command
        .arg("--parent-pid")
        .arg(std::process::id().to_string())
        .env("CODEX_CLI_PATH", &config.codex_cli)
        .env("SKY_ENABLE_AUDIO", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        command.creation_flags(crate::windows_flags::CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().map_err(|error| {
        format!(
            "failed to start Computer Use helper `{}`: {error}",
            config.helper_command.display()
        )
    })?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Computer Use helper stdin unavailable".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Computer Use helper stdout unavailable".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Computer Use helper stderr unavailable".to_string())?;
    let pending: PendingHelpers = Arc::new(Mutex::new(HashMap::new()));
    let alive = Arc::new(AtomicBool::new(true));
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    let child_slot = Arc::new(Mutex::new(Some(child)));
    tokio::spawn(read_helper_stderr(stderr, stderr_tail.clone()));
    tokio::spawn(read_helper_stdout(stdout, pending.clone()));
    tokio::spawn(watch_helper(
        child_slot.clone(),
        pending.clone(),
        alive.clone(),
        stderr_tail,
    ));
    Ok(HelperChild {
        stdin: Arc::new(tokio::sync::Mutex::new(stdin)),
        pending,
        next_id: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        child: child_slot,
        alive,
    })
}

async fn read_helper_stderr(mut stderr: tokio::process::ChildStderr, tail: Arc<Mutex<String>>) {
    let mut buffer = [0u8; 1024];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let mut guard = tail.lock().unwrap();
                guard.push_str(&String::from_utf8_lossy(&buffer[..read]));
                if guard.len() > 4096 {
                    let mut drain = guard.len() - 4096;
                    while !guard.is_char_boundary(drain) {
                        drain += 1;
                    }
                    guard.drain(..drain);
                }
            }
        }
    }
}

async fn read_helper_stdout(stdout: tokio::process::ChildStdout, pending: PendingHelpers) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => {
                reject_pending(
                    &pending,
                    &format!("computer-use helper emitted invalid JSON: {line}"),
                );
                continue;
            }
        };
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let Some(sender) = pending.lock().unwrap().remove(&id) else {
            continue;
        };
        let _ = sender.send(parse_helper_reply(&value));
    }
}

async fn watch_helper(
    child: Arc<Mutex<Option<Child>>>,
    pending: PendingHelpers,
    alive: Arc<AtomicBool>,
    stderr_tail: Arc<Mutex<String>>,
) {
    let status: Option<ExitStatus> = loop {
        {
            let mut guard = child.lock().unwrap();
            let Some(process) = guard.as_mut() else {
                break None;
            };
            match process.try_wait() {
                Ok(Some(status)) => {
                    *guard = None;
                    break Some(status);
                }
                Ok(None) => {}
                Err(_) => {
                    let _ = process.start_kill();
                    *guard = None;
                    break None;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    alive.store(false, Ordering::SeqCst);
    let stderr = stderr_tail.lock().unwrap().clone();
    let (code, signal) = exit_code_signal(status.as_ref());
    reject_pending(&pending, &format_helper_exit(code, signal, &stderr));
}

async fn write_frames<W>(mut writer: W, mut receiver: mpsc::UnboundedReceiver<Value>)
where
    W: AsyncWrite + Unpin,
{
    while let Some(value) = receiver.recv().await {
        let frame = encode_frame(&value);
        if writer.write_all(&frame).await.is_err() || writer.flush().await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn serve_connection<S>(stream: S, state: Arc<HostState>, connection_id: u64)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, writer) = tokio::io::split(stream);
    let (sender, receiver) = mpsc::unbounded_channel();
    let writer_task = tokio::spawn(write_frames(writer, receiver));
    let connection = Connection {
        id: connection_id,
        out: sender,
    };
    let mut decoder = FrameDecoder::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        let frames = match decoder.push(&buffer[..read]) {
            Ok(frames) => frames,
            Err(error) => {
                tracing::debug!("computer-use native pipe read failed: {error}");
                break;
            }
        };
        for raw in frames {
            let message: Value = match serde_json::from_slice(&raw) {
                Ok(message) => message,
                Err(_) => continue,
            };
            if message.get("method").is_some() {
                tokio::spawn(handle_client_message(state.clone(), connection.clone(), message));
            } else {
                state.resolve_approval(&message);
            }
        }
    }
    writer_task.abort();
    state.on_connection_closed(connection_id);
}

async fn handle_client_message(state: Arc<HostState>, connection: Connection, message: Value) {
    let Some(id) = message.get("id").cloned() else {
        return;
    };
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return;
    };
    match method {
        "ping" => send_result(&connection, id, json!("pong")),
        "close" => {
            state.close_helper();
            send_result(&connection, id, Value::Null);
        }
        "request" => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let (inner_method, inner_params, metadata) = match parse_client_request(&params) {
                Ok(request) => request,
                Err(error) => {
                    send_error(&connection, id, -32000, &error);
                    return;
                }
            };
            let busy = inner_method != "end_turn";
            if busy
                && state
                    .busy
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
            {
                send_error(
                    &connection,
                    id,
                    -32000,
                    "Computer Use helper already has an active request",
                );
                return;
            }
            let _guard = busy.then(|| BusyGuard { busy: &state.busy });
            match state
                .run_request(&connection, &inner_method, inner_params, metadata)
                .await
            {
                Ok(result) => send_result(&connection, id, result),
                Err(error) => send_error(&connection, id, -32000, &error),
            }
        }
        other => send_error(
            &connection,
            id,
            -32601,
            &format!("Unsupported Computer Use native pipe method: {other}"),
        ),
    }
}

fn send_result(connection: &Connection, id: Value, result: Value) {
    connection.send(json!({ "id": id, "jsonrpc": "2.0", "result": result }));
}

fn send_error(connection: &Connection, id: Value, code: i64, message: &str) {
    connection.send(json!({
        "id": id,
        "jsonrpc": "2.0",
        "error": { "code": code, "message": message },
    }));
}

#[cfg(windows)]
async fn serve_pipe(pipe_name: &str, state: Arc<HostState>) -> std::io::Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut first = ServerOptions::new();
    first.first_pipe_instance(true);
    let mut server = first.create(pipe_name)?;
    let options = ServerOptions::new();
    loop {
        server.connect().await?;
        let connected = server;
        server = options.create(pipe_name)?;
        let connection_id = state.register_connection();
        let state = state.clone();
        tokio::spawn(async move {
            serve_connection(connected, state, connection_id).await;
        });
    }
}

/// Run the Windows helper-pipe service for the life of the cola daemon. A
/// second cola process that finds the pipe already owned retries quietly so it
/// can take over when the owner exits.
#[cfg(windows)]
pub(crate) fn spawn() -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move { run_forever(helper_pipe_name(), resolve_helper_host_config).await })
}

/// Start the pipe service from the main daemon when this client enabled
/// Computer Use (Windows only; a no-op elsewhere).
pub(crate) fn spawn_if_enabled(enabled: bool) {
    #[cfg(windows)]
    if enabled {
        let _ = spawn();
    }
    #[cfg(not(windows))]
    let _ = enabled;
}

#[cfg(windows)]
async fn run_forever<F>(pipe_name: String, resolver: F)
where
    F: Fn() -> Option<HelperHostConfig> + Send + Sync + 'static,
{
    let state = Arc::new(HostState::new(Box::new(resolver)));
    let mut logged_unavailable = false;
    loop {
        match serve_pipe(&pipe_name, state.clone()).await {
            Ok(()) => {}
            Err(error) => {
                if !logged_unavailable {
                    tracing::debug!(
                        pipe = %pipe_name,
                        "Computer Use helper pipe unavailable (owned elsewhere or bind failed): {error}"
                    );
                    logged_unavailable = true;
                }
            }
        }
        state.close_helper();
        tokio::time::sleep(PIPE_RETRY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_pipe_name_is_deterministic_per_home() {
        let a = helper_pipe_name_for(Path::new(r"C:\Users\Alice"));
        let a_again = helper_pipe_name_for(Path::new("c:/users/alice/"));
        let b = helper_pipe_name_for(Path::new(r"C:\Users\Bob"));
        assert!(a.starts_with(HELPER_PIPE_PREFIX), "{a}");
        assert_eq!(a, a_again);
        assert_ne!(a, b);
    }

    #[test]
    fn helper_path_is_under_the_desktop_runtime_sky_windows_dir() {
        let runtime = Path::new("runtime-root");
        let path = helper_path(runtime);
        let components: Vec<_> = path
            .strip_prefix(runtime)
            .expect("helper path stays under the runtime root")
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect();
        let expected_name = if cfg!(target_arch = "aarch64") {
            "codex-computer-use-arm64.exe"
        } else {
            "codex-computer-use.exe"
        };
        assert_eq!(
            components,
            vec![
                "bin",
                "node_modules",
                "@oai",
                "sky",
                "bin",
                "windows",
                expected_name
            ]
        );
    }

    #[test]
    fn frame_decoder_accepts_partial_and_multiple_frames() {
        let first = encode_frame(&json!({"id": 1, "method": "ping"}));
        let second = encode_frame(&json!({"id": 2, "result": "pong"}));
        let mut decoder = FrameDecoder::new();
        assert!(decoder.push(&first[..2]).unwrap().is_empty());
        let mut combined = first[2..].to_vec();
        combined.extend_from_slice(&second);
        let frames = decoder.push(&combined).unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(
            serde_json::from_slice::<Value>(&frames[0]).unwrap()["method"],
            "ping"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&frames[1]).unwrap()["result"],
            "pong"
        );
    }

    #[test]
    fn frame_decoder_rejects_a_frame_above_the_incoming_budget() {
        let mut decoder = FrameDecoder::new();
        let mut bytes = ((MAX_FRAME_BYTES as u32) + 1).to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0]);
        let error = decoder.push(&bytes).unwrap_err();
        assert!(error.contains("too large"), "{error}");
    }

    #[test]
    fn helper_reply_parses_result_and_approval_and_error_shapes() {
        assert_eq!(
            parse_helper_reply(&json!({"id": 1, "ok": true, "result": {"x": 1}})),
            HelperReply::Result(json!({"x": 1}))
        );
        assert_eq!(
            parse_helper_reply(&json!({
                "id": 2,
                "ok": false,
                "approvalRequest": {
                    "app": "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App",
                    "displayName": "Notepad"
                }
            })),
            HelperReply::Approval(HelperApproval {
                app: "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App".to_string(),
                display_name: "Notepad".to_string(),
                risk_level: None,
                allow_persistent_approval: true,
            })
        );
        assert_eq!(
            parse_helper_reply(&json!({"id": 3, "ok": false, "error": "boom"})),
            HelperReply::Error("boom".to_string())
        );
        assert_eq!(
            parse_helper_reply(&json!({"id": 4, "ok": false})),
            HelperReply::Error("computer-use helper request failed".to_string())
        );
    }

    #[test]
    fn approval_request_builds_the_existing_permission_card_shape() {
        let approval = HelperApproval {
            app: "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_string(),
            display_name: "Calculator".to_string(),
            risk_level: Some("low".to_string()),
            allow_persistent_approval: true,
        };
        let request = approval_request(&approval, &json!({ "call_id": "call-1" }));
        assert_eq!(request["message"], "Allow Codex to use Calculator?");
        let meta = &request["meta"];
        assert_eq!(meta["codex_approval_kind"], "mcp_tool_call");
        assert_eq!(meta["connector_id"], "computer-use");
        assert_eq!(meta["persist"], json!(["session", "always"]));
        assert_eq!(meta["riskLevel"], "low");
        assert_eq!(
            meta["tool_params"]["app"],
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"
        );
        assert_eq!(meta["tool_params_display"][0]["value"], "Calculator");
    }

    #[test]
    fn approval_validation_requires_accept_and_rejects_global_persist_when_offered_session_only() {
        let approval = HelperApproval {
            app: "app".to_string(),
            display_name: "App".to_string(),
            risk_level: None,
            allow_persistent_approval: false,
        };
        assert!(validate_approval_response(&json!({"action": "accept"}), &approval).is_ok());
        let rejected = validate_approval_response(&json!({"action": "decline"}), &approval)
            .expect_err("decline must be rejected");
        assert!(rejected.contains("was not approved"), "{rejected}");
        let global = validate_approval_response(
            &json!({"action": "accept", "_meta": {"persist": "always"}}),
            &approval,
        )
        .expect_err("global persist when not offered must be rejected");
        assert!(global.contains("was not approved"), "{global}");
    }

    #[test]
    fn helper_meta_adds_budget_app_and_preserves_call_metadata() {
        let meta = helper_meta(&json!({"session_id": "s", "turn_id": "t"}), 10_000);
        assert_eq!(meta["session_id"], "s");
        assert_eq!(meta[BUDGET_META_KEY], 10_000);
        let approved = with_approved_app(&meta, "App");
        assert_eq!(approved[APPROVED_APP_META_KEY], "App");
        assert_eq!(approved["session_id"], "s");
        let from_null = with_approved_app(&Value::Null, "App");
        assert_eq!(from_null[APPROVED_APP_META_KEY], "App");
    }

    #[test]
    fn timeout_selection_matches_launch_and_window_state_budgets() {
        assert_eq!(timeout_for_method("list_apps"), DEFAULT_TIMEOUT_MS);
        assert_eq!(timeout_for_method("launch_app"), EXTENDED_TIMEOUT_MS);
        assert_eq!(timeout_for_method("get_window_state"), EXTENDED_TIMEOUT_MS);
        assert_eq!(timeout_for_method("type_text"), DEFAULT_TIMEOUT_MS);
    }

    #[test]
    fn helper_exit_130_is_the_escape_stop_message_and_other_exits_keep_stderr() {
        let stop = format_helper_exit(Some(130), None, "");
        assert!(stop.contains("physical Escape key"), "{stop}");
        let code = format_helper_exit(Some(1), None, "  failed  ");
        assert!(code.contains("exit code 1"), "{code}");
        assert!(code.contains("failed"), "{code}");
    }

    #[cfg(unix)]
    fn fake_helper_script(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join("fake-codex-computer-use.sh");
        let body = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"x-oai-cua-approved-app":"approval-app"'*)
      printf '{"id":%s,"ok":true,"result":{"approved":true}}\n' "$id" ;;
    *'"method":"needs_approval"'*)
      printf '{"id":%s,"ok":false,"approvalRequest":{"app":"approval-app","displayName":"Test App"}}\n' "$id" ;;
    *'"method":"list_apps"'*)
      printf '{"id":%s,"ok":true,"result":[]}\n' "$id" ;;
  esac
done
"#;
        std::fs::write(&script, body).expect("write fake helper");
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    #[cfg(unix)]
    async fn read_wire_frame<R>(reader: &mut R) -> Value
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        use tokio::io::AsyncReadExt;

        let mut header = [0u8; 4];
        reader.read_exact(&mut header).await.expect("frame header");
        let length = u32::from_le_bytes(header) as usize;
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).await.expect("frame body");
        serde_json::from_slice(&body).expect("frame JSON")
    }

    #[cfg(unix)]
    async fn write_wire_frame<W>(writer: &mut W, value: &Value)
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncWriteExt;

        writer.write_all(&encode_frame(value)).await.expect("write frame");
        writer.flush().await.expect("flush frame");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn helper_host_relays_a_request_and_approval_round_trip_over_the_pipe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let helper = fake_helper_script(dir.path());
        let config = HelperHostConfig {
            helper_command: helper,
            codex_cli: PathBuf::from("/bin/true"),
        };
        let state = Arc::new(HostState::new(Box::new(move || Some(config.clone()))));
        let (client, server) = tokio::io::duplex(64 * 1024);
        let connection_id = state.register_connection();
        let server_task = tokio::spawn(serve_connection(server, state, connection_id));
        let (mut reader, mut writer) = tokio::io::split(client);

        write_wire_frame(
            &mut writer,
            &json!({
                "id": 1,
                "jsonrpc": "2.0",
                "method": "request",
                "params": {
                    "codexTurnMetadata": {"session_id": "s1"},
                    "method": "list_apps",
                    "params": {}
                }
            }),
        )
        .await;
        let response = read_wire_frame(&mut reader).await;
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"], json!([]));

        write_wire_frame(
            &mut writer,
            &json!({
                "id": 2,
                "jsonrpc": "2.0",
                "method": "request",
                "params": {
                    "codexTurnMetadata": {"session_id": "s1"},
                    "method": "needs_approval",
                    "params": {}
                }
            }),
        )
        .await;
        let approval = read_wire_frame(&mut reader).await;
        assert_eq!(approval["method"], "requestComputerUseApproval");
        assert_eq!(approval["params"]["message"], "Allow Codex to use Test App?");
        assert_eq!(approval["params"]["meta"]["tool_params"]["app"], "approval-app");
        write_wire_frame(
            &mut writer,
            &json!({
                "id": approval["id"],
                "jsonrpc": "2.0",
                "result": {"action": "accept", "_meta": {"persist": "session"}}
            }),
        )
        .await;
        let approved = read_wire_frame(&mut reader).await;
        assert_eq!(approved["id"], 2);
        assert_eq!(approved["result"], json!({"approved": true}));

        drop(writer);
        drop(reader);
        server_task.abort();
        let _ = server_task.await;
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires Windows ChatGPT Desktop Computer Use helper"]
    async fn windows_named_pipe_relays_real_helper_requests_and_approval() {
        use tokio::net::windows::named_pipe::ClientOptions;

        async fn read_frame<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> Value {
            use tokio::io::AsyncReadExt;

            let mut header = [0u8; 4];
            reader.read_exact(&mut header).await.expect("frame header");
            let mut body = vec![0u8; u32::from_le_bytes(header) as usize];
            reader.read_exact(&mut body).await.expect("frame body");
            serde_json::from_slice(&body).expect("frame JSON")
        }
        async fn write_frame<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
            use tokio::io::AsyncWriteExt;

            writer.write_all(&encode_frame(value)).await.expect("frame");
            writer.flush().await.expect("flush");
        }

        let desktop = crate::codex::installation::detect_desktop();
        let home = tempfile::tempdir().expect("temp home");
        let environment =
            crate::codex::discovery::Environment::at_home(home.path().to_path_buf()).with_desktop(desktop);
        let config = helper_host_config_for_environment(
            &environment,
            crate::codex::computer_use::ComputerUsePlatform::Windows,
        )
        .expect("Desktop helper must be discoverable for the live probe");
        let state = Arc::new(HostState::new(Box::new(move || Some(config.clone()))));
        let pipe_name = format!(r"\\.\pipe\cola-cua-helper-probe-{}", std::process::id());
        let server_pipe = pipe_name.clone();
        let server = tokio::spawn(async move {
            let _ = serve_pipe(&server_pipe, state).await;
        });
        let mut client = None;
        for _ in 0..50 {
            match ClientOptions::new().open(&pipe_name) {
                Ok(opened) => {
                    client = Some(opened);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        let client = client.expect("connect to the local helper pipe");
        let (mut reader, mut writer) = tokio::io::split(client);
        let metadata = json!({"session_id": "live-probe", "turn_id": "turn-1"});

        write_frame(
            &mut writer,
            &json!({
                "id": 1,
                "jsonrpc": "2.0",
                "method": "request",
                "params": {"codexTurnMetadata": metadata, "method": "list_apps", "params": {}}
            }),
        )
        .await;
        let apps = read_frame(&mut reader).await;
        assert_eq!(apps["id"], 1, "{apps}");
        assert!(
            apps["result"].as_array().is_some_and(|apps| !apps.is_empty()),
            "helper must return installed apps: {apps}"
        );

        write_frame(
            &mut writer,
            &json!({
                "id": 2,
                "jsonrpc": "2.0",
                "method": "request",
                "params": {"codexTurnMetadata": metadata, "method": "list_windows", "params": {}}
            }),
        )
        .await;
        let windows = read_frame(&mut reader).await;
        assert_eq!(windows["id"], 2, "{windows}");
        if let Some(window) = windows["result"].as_array().and_then(|windows| windows.first()) {
            write_frame(
                &mut writer,
                &json!({
                    "id": 3,
                    "jsonrpc": "2.0",
                    "method": "request",
                    "params": {
                        "codexTurnMetadata": metadata,
                        "method": "get_window_state",
                        "params": {
                            "window": {"app": window["app"], "id": window["id"]},
                            "include_screenshot": false,
                            "include_text": true
                        }
                    }
                }),
            )
            .await;
            let mut saw_approval = false;
            let result = loop {
                let message = read_frame(&mut reader).await;
                if message.get("method").and_then(Value::as_str) == Some("requestComputerUseApproval") {
                    saw_approval = true;
                    write_frame(
                        &mut writer,
                        &json!({
                            "id": message["id"],
                            "jsonrpc": "2.0",
                            "result": {"action": "accept", "_meta": {"persist": "session"}}
                        }),
                    )
                    .await;
                    continue;
                }
                break message;
            };
            assert!(
                saw_approval,
                "helper app state must round-trip approval: {result}"
            );
            assert_eq!(result["id"], 3, "{result}");
            assert!(
                result.get("error").is_none(),
                "approved app state failed: {result}"
            );
        }

        drop(writer);
        drop(reader);
        server.abort();
        let _ = server.await;
    }
}
