//! ACP's JSON-RPC 2.0 over stdio transport: one spawned agent process, newline-
//! delimited JSON messages, one reader/writer pair, and pending calls that fail
//! when the process dies instead of hanging (ADR-0147).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

use super::error::{AcpError, Result};
use crate::config::AcpConfig;

const OUTGOING_CAPACITY: usize = 64;
const WATCH_INTERVAL: Duration = Duration::from_millis(20);
const STOP_GRACE: Duration = Duration::from_millis(200);
/// Default budget for an ordinary JSON-RPC request.
pub(crate) const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum newline-delimited JSON-RPC frame accepted from an ACP agent.
pub(crate) const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum stderr line prefix kept for logging; the rest is drained.
pub(crate) const MAX_STDERR_LINE_BYTES: usize = 16 * 1024;
/// Maximum malformed stdout-frame snippet kept in one warning log line.
pub(crate) const MAX_MALFORMED_LOG_SNIPPET_BYTES: usize = 512;
/// Number of detailed warnings logged for repeated malformed stdout frames.
pub(crate) const MAX_MALFORMED_FRAME_WARNINGS: usize = 3;
/// Maximum JSON payload snippet kept in one debug log line.
pub(crate) const MAX_DEBUG_LOG_SNIPPET_BYTES: usize = 512;

/// One pending JSON-RPC call waiting for its response.
struct Pending {
    method: String,
    reply: oneshot::Sender<Result<Value>>,
}

/// Sink the reader calls synchronously for every modelled agent notification
/// (`session/update`, `elicitation/complete`), so the adapter folds updates
/// before the `session/prompt` response that follows them wakes its waiter.
pub(crate) type NotificationHandler = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// A JSON-RPC error returned by a client-side request handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
}

impl RpcError {
    pub(crate) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("client method `{method}` is not supported"))
    }

    pub(crate) fn invalid_params(detail: impl Into<String>) -> Self {
        Self::new(-32602, detail)
    }

    pub(crate) fn failed(detail: impl Into<String>) -> Self {
        Self::new(-32000, detail)
    }
}

pub(crate) type RequestFuture = Pin<Box<dyn Future<Output = std::result::Result<Value, RpcError>> + Send>>;

pub(crate) type ResponseAck = oneshot::Sender<std::result::Result<(), String>>;

/// Wait handle for the transport's acknowledgement that one agent-request
/// response frame was written and flushed to the live process, or the detail
/// of the connection/process loss that prevented it.
pub(crate) struct ResponseDelivery {
    ack: oneshot::Receiver<std::result::Result<(), String>>,
}

impl ResponseDelivery {
    pub(crate) fn channel() -> (Self, ResponseAck) {
        let (ack, rx) = oneshot::channel();
        (Self { ack: rx }, ack)
    }

    /// Wait for the transport writer to flush the response frame, failing
    /// clearly on connection loss or an unbounded write stall.
    pub(crate) async fn wait(self) -> std::result::Result<(), String> {
        match tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, self.ack).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("ACP agent connection closed before the response was sent".to_string()),
            Err(_) => Err(format!(
                "timed out after {DEFAULT_REQUEST_TIMEOUT:?} waiting for the transport to write the response"
            )),
        }
    }
}

/// One frame queued for the transport writer. Agent-request responses carry an
/// acknowledgement resolved after the frame is written and flushed (or on
/// connection loss); ordinary outgoing requests do not wait.
struct OutgoingFrame {
    value: Value,
    ack: Option<ResponseAck>,
}

impl OutgoingFrame {
    fn plain(value: Value) -> Self {
        Self { value, ack: None }
    }

    fn acknowledged(value: Value, ack: ResponseAck) -> Self {
        Self {
            value,
            ack: Some(ack),
        }
    }

    fn resolve(mut self, result: std::result::Result<(), String>) {
        if let Some(ack) = self.ack.take() {
            let _ = ack.send(result);
        }
    }
}

/// A reserved outgoing slot carrying one frame for a conditional admission
/// closure. The closure decides whether to send while any caller-side lock it
/// needs is still held; dropping it releases the reserved slot without sending.
pub(crate) struct ReservedFrame {
    permit: mpsc::OwnedPermit<OutgoingFrame>,
    frame: OutgoingFrame,
    shared: Arc<ProcessShared>,
}

impl ReservedFrame {
    /// Admit the frame into the transport only while the connection is still
    /// open and its receiver is live. Returns false when the frame was dropped
    /// or the channel closed before it could be sent. Tokio's `OwnedPermit::send`
    /// returns the sender even after receiver close, so both the returned
    /// sender's closed state and the shared connection flag are checked.
    pub(crate) fn send(self) -> bool {
        if self.shared.closed.load(Ordering::SeqCst) {
            return false;
        }
        let sender = self.permit.send(self.frame);
        !sender.is_closed() && !self.shared.closed.load(Ordering::SeqCst)
    }
}

/// One URL elicitation frame's synchronous reservation: the agent-chosen id
/// plus a token this exact arrival owns, so rejection cleanup never strips a
/// concurrent valid create carrying the same id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UrlArrival {
    pub(crate) elicitation_id: String,
    pub(crate) token: u64,
}

/// One arrived agent request's ordered arrival stamp, taken synchronously at
/// frame receipt before any Session lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RequestArrival {
    pub(crate) epoch: u64,
    /// The initiating neutral Session captured synchronously for a
    /// request-scoped ACP elicitation whose `requestId` maps to an in-flight
    /// client request.
    pub(crate) origin_session: Option<String>,
    /// The initiating directory for a directory-scoped operation (a
    /// `session/new` auth flow with no Session yet).
    pub(crate) origin_directory: Option<String>,
    /// The auth request id when this outgoing request is an `authenticate`
    /// call, so a URL elicitation during auth can be intercepted for loopback
    /// fallback and instructions.
    pub(crate) origin_auth_request_id: Option<String>,
    /// The exact URL arrival reservation made by this frame, when its
    /// parameters already validate as a URL elicitation.
    pub(crate) url_arrival: Option<UrlArrival>,
    /// Whether the synchronous arrival hook already recorded a loopback
    /// fallback for this auth-scoped URL elicitation.
    pub(crate) loopback_recorded: bool,
}

/// The initiating context of one outgoing client request, attributed before
/// the frame reaches the agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OriginInfo {
    pub(crate) session_id: Option<String>,
    pub(crate) directory: Option<String>,
    pub(crate) auth_request_id: Option<String>,
}

impl OriginInfo {
    pub(crate) fn session(session_id: &str) -> Self {
        Self {
            session_id: (!session_id.is_empty()).then(|| session_id.to_string()),
            directory: None,
            auth_request_id: None,
        }
    }
}

/// One outgoing request's initiating attribution, token-scoped across every
/// process generation sharing the registry.
#[derive(Debug, Clone)]
struct RequestOriginEntry {
    info: OriginInfo,
    token: u64,
}

/// Shared map of outgoing client-request id → initiating context plus the
/// token allocator. The allocator lives here, not on one process, so a respawn
/// that restarts request ids at 1 can never reuse an older token.
#[derive(Default)]
pub(crate) struct OriginRegistry {
    entries: Mutex<HashMap<String, RequestOriginEntry>>,
    next_token: AtomicU64,
}

impl OriginRegistry {
    /// Attribute one outgoing request id to its full initiating context.
    pub(crate) fn register_origin(self: &Arc<Self>, request_id: u64, info: OriginInfo) -> RequestOrigin {
        let token = self.next_token.fetch_add(1, Ordering::SeqCst) + 1;
        self.entries
            .lock()
            .expect("acp request origins")
            .insert(request_id.to_string(), RequestOriginEntry { info, token });
        RequestOrigin {
            origins: Arc::clone(self),
            id: request_id.to_string(),
            token,
        }
    }

    pub(crate) fn lookup_origin(&self, request_id: &str) -> Option<OriginInfo> {
        self.entries
            .lock()
            .expect("acp request origins")
            .get(request_id)
            .map(|entry| entry.info.clone())
    }
}

/// Shared originating-Session registry for one ACP Agent Client across process
/// generations.
pub(crate) type RequestOrigins = Arc<OriginRegistry>;

/// Registration of one outgoing request id to its initiating neutral Session;
/// dropped when the request handle is gone, only if this exact registration
/// still owns the id.
pub(crate) struct RequestOrigin {
    origins: RequestOrigins,
    id: String,
    token: u64,
}

impl Drop for RequestOrigin {
    fn drop(&mut self) {
        let mut entries = self.origins.entries.lock().expect("acp request origins");
        if entries
            .get(&self.id)
            .is_some_and(|entry| entry.token == self.token)
        {
            entries.remove(&self.id);
        }
    }
}

pub(crate) type RequestArrivalHandler = Arc<dyn Fn(&str, &Value) -> RequestArrival + Send + Sync>;
pub(crate) type RequestHandleFn =
    Arc<dyn Fn(Value, String, Value, RequestArrival, ResponseDelivery) -> RequestFuture + Send + Sync>;

/// The arrival stamp and async handler for one agent-initiated JSON-RPC
/// request. The transport preserves the request id (number or string) and
/// writes the matching response through its writer queue.
#[derive(Clone)]
pub(crate) struct RequestHandler {
    /// Called synchronously when the request frame arrives, before the async
    /// handler is spawned, so a cancellation can be ordered against arrival.
    pub(crate) arrival: RequestArrivalHandler,
    pub(crate) handle: RequestHandleFn,
}

/// State shared with the reader, writer, stderr and watcher tasks.
struct ProcessShared {
    command: String,
    pending: Mutex<HashMap<u64, Pending>>,
    close_detail: Mutex<String>,
    closed: AtomicBool,
    closed_notify: tokio::sync::Notify,
    next_id: AtomicU64,
    outgoing: mpsc::Sender<OutgoingFrame>,
    /// Permission-request response tasks currently in flight, keyed by wire
    /// session id. A session control frame waits for the count to reach zero so
    /// its cancelled permission responses are already queued before it.
    inbound_permissions: Mutex<HashMap<String, usize>>,
    inbound_permissions_notify: tokio::sync::Notify,
    /// Number of permission-ordered enqueues currently waiting for an outgoing
    /// queue slot; lets deterministic tests observe admission backpressure.
    permission_ordered_waiters: AtomicUsize,
    notifications: NotificationHandler,
    requests: RequestHandler,
}

impl ProcessShared {
    fn fail_all(&self, detail: &str) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            *self.close_detail.lock().expect("acp close detail") = detail.to_string();
        }
        let pending: Vec<(u64, Pending)> = self
            .pending
            .lock()
            .expect("acp pending requests")
            .drain()
            .collect();
        for (_, call) in pending {
            let _ = call.reply.send(Err(AcpError::ProcessExited {
                command: self.command.clone(),
                method: call.method,
                detail: detail.to_string(),
            }));
        }
        self.closed_notify.notify_waiters();
    }

    fn current_close_detail(&self) -> String {
        let detail = self.close_detail.lock().expect("acp close detail");
        if detail.is_empty() {
            "connection closed".to_string()
        } else {
            detail.clone()
        }
    }

    fn pending_count(&self) -> usize {
        self.pending.lock().expect("acp pending requests").len()
    }
}

/// One in-flight permission-request response task, counted against its wire
/// session until its response frame has been queued for the writer.
struct ActivePermissionResponse {
    shared: Arc<ProcessShared>,
    session_id: String,
}

impl ActivePermissionResponse {
    fn begin(shared: Arc<ProcessShared>, session_id: String) -> Self {
        *shared
            .inbound_permissions
            .lock()
            .expect("acp inbound permissions")
            .entry(session_id.clone())
            .or_default() += 1;
        Self { shared, session_id }
    }
}

impl Drop for ActivePermissionResponse {
    fn drop(&mut self) {
        {
            let mut active = self
                .shared
                .inbound_permissions
                .lock()
                .expect("acp inbound permissions");
            if let Some(count) = active.get_mut(&self.session_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    active.remove(&self.session_id);
                }
            }
        }
        self.shared.inbound_permissions_notify.notify_waiters();
    }
}

/// The owned child process plus its owned process tree/group id: on Windows a
/// batch wrapper PID, on Unix the child's process group id.
struct ChildSlot {
    child: Child,
    tree_pid: Option<u32>,
    wrapper_exited: bool,
}

impl ChildSlot {
    fn disarm(&mut self) {
        self.tree_pid = None;
        self.wrapper_exited = false;
    }
}

impl Drop for ChildSlot {
    fn drop(&mut self) {
        let pid = self.tree_pid.take();
        #[cfg(windows)]
        {
            if let Some(pid) = pid {
                let root_exited = self.wrapper_exited || matches!(self.child.try_wait(), Ok(Some(_)));
                kill_process_tree(pid, root_exited);
            }
        }
        #[cfg(unix)]
        {
            if let Some(pid) = pid {
                kill_owned_process_tree(pid, self.wrapper_exited);
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = pid;
        }
    }
}

/// One live ACP agent process and its JSON-RPC transport.
pub(crate) struct AcpProcess {
    shared: Arc<ProcessShared>,
    child: Arc<Mutex<Option<ChildSlot>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Optional test seam: pauses a conditional frame admission after queue
    /// reservation and permission waits, immediately before the admission
    /// closure runs. `None` in production.
    pub(crate) admission_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

impl AcpProcess {
    /// Spawn the configured agent and start its transport tasks. This does not
    /// perform ACP `initialize`; [`crate::acp::client::AcpClient`] owns that
    /// handshake. `notifications` receives each `session/update` payload in
    /// arrival order from the reader task.
    pub(crate) async fn spawn(
        settings: &AcpConfig,
        notifications: NotificationHandler,
        requests: RequestHandler,
    ) -> Result<Arc<Self>> {
        let command_line = settings.command_line();
        let program = super::client::resolve_command(&settings.command, &settings.env).ok_or_else(|| {
            AcpError::Spawn {
                command: command_line.clone(),
                detail: format!(
                    "`{}` was not found as an executable file on the configured/ambient PATH",
                    settings.command
                ),
            }
        })?;
        let invocation =
            super::client::process_invocation(&program, settings).map_err(|detail| AcpError::Spawn {
                command: command_line.clone(),
                detail,
            })?;
        #[cfg(windows)]
        let batch_wrapped = matches!(&invocation, super::command::ProcessInvocation::WindowsBatch(_));
        let mut command = match invocation {
            super::command::ProcessInvocation::Direct { program, args } => {
                let mut command = Command::new(program);
                command.args(args);
                command
            }
            super::command::ProcessInvocation::WindowsBatch(invocation) => {
                let mut command = Command::new(&invocation.program);
                command.args(&invocation.flags);
                #[cfg(windows)]
                {
                    command.raw_arg(std::ffi::OsStr::new(&invocation.command_line));
                }
                #[cfg(not(windows))]
                {
                    let _ = &invocation.command_line;
                }
                command
            }
        };
        #[cfg(unix)]
        command.process_group(0);
        command
            .envs(&settings.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| AcpError::Spawn {
            command: command_line.clone(),
            detail: error.to_string(),
        })?;
        let stdin = child.stdin.take().ok_or_else(|| AcpError::Spawn {
            command: command_line.clone(),
            detail: "process did not expose a stdin pipe".to_string(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| AcpError::Spawn {
            command: command_line.clone(),
            detail: "process did not expose a stdout pipe".to_string(),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| AcpError::Spawn {
            command: command_line.clone(),
            detail: "process did not expose a stderr pipe".to_string(),
        })?;
        #[cfg(windows)]
        let tree_pid = if batch_wrapped { child.id() } else { None };
        #[cfg(unix)]
        let tree_pid = child.id();
        #[cfg(not(any(windows, unix)))]
        let tree_pid = None;
        let (outgoing, outgoing_rx) = mpsc::channel(OUTGOING_CAPACITY);
        let shared = Arc::new(ProcessShared {
            command: command_line.clone(),
            pending: Mutex::new(HashMap::new()),
            close_detail: Mutex::new(String::new()),
            closed: AtomicBool::new(false),
            closed_notify: tokio::sync::Notify::new(),
            next_id: AtomicU64::new(1),
            outgoing,
            inbound_permissions: Mutex::new(HashMap::new()),
            inbound_permissions_notify: tokio::sync::Notify::new(),
            permission_ordered_waiters: AtomicUsize::new(0),
            notifications,
            requests,
        });
        let child = Arc::new(Mutex::new(Some(ChildSlot {
            child,
            tree_pid,
            wrapper_exited: false,
        })));
        let weak = Arc::downgrade(&shared);
        let writer = tokio::spawn(write_loop(stdin, outgoing_rx, weak.clone()));
        let reader = tokio::spawn(read_loop(stdout, weak.clone()));
        let stderr_task = tokio::spawn(stderr_loop(stderr, command_line));
        let watcher = tokio::spawn(watch_child(Arc::clone(&child), weak));
        Ok(Arc::new(Self {
            shared,
            child,
            tasks: Mutex::new(vec![writer, reader, stderr_task, watcher]),
            admission_gate: Mutex::new(None),
        }))
    }

    /// Queue one JSON-RPC request within `timeout` and return its waiter. The
    /// frame is in the outgoing queue when this returns, so a later
    /// notification (for example `session/cancel`) is written after it. A full
    /// outgoing queue (a stalled agent) times out instead of hanging before
    /// the response budget begins.
    pub(crate) async fn start_request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<AcpRequest> {
        self.start_request_inner(method, params, None, None, timeout)
            .await
    }

    /// Queue one JSON-RPC request and remember its allocated id as originating
    /// from `session_id`, before the frame can reach the agent.
    pub(crate) async fn start_request_with_origin(
        &self,
        method: &str,
        params: Value,
        origins: RequestOrigins,
        session_id: &str,
        timeout: Duration,
    ) -> Result<AcpRequest> {
        self.start_request_with_origin_info(method, params, origins, OriginInfo::session(session_id), timeout)
            .await
    }

    /// Queue one JSON-RPC request with full initiating context.
    pub(crate) async fn start_request_with_origin_info(
        &self,
        method: &str,
        params: Value,
        origins: RequestOrigins,
        info: OriginInfo,
        timeout: Duration,
    ) -> Result<AcpRequest> {
        self.start_request_inner(method, params, None, Some((origins, info)), timeout)
            .await
    }

    /// [`Self::start_request_with_origin`] ordered after in-flight permission
    /// responses for one Session.
    pub(crate) async fn start_request_after_permissions_with_origin(
        &self,
        method: &str,
        params: Value,
        permissions_session: &str,
        origins: RequestOrigins,
        session_id: &str,
        timeout: Duration,
    ) -> Result<AcpRequest> {
        self.start_request_inner(
            method,
            params,
            Some(permissions_session),
            Some((origins, OriginInfo::session(session_id))),
            timeout,
        )
        .await
    }

    /// Queue one JSON-RPC request after every in-flight permission response for
    /// `permissions_session` has been queued, so a session control frame cannot
    /// overtake its cancelled permission responses.
    pub(crate) async fn start_request_after_permissions(
        &self,
        method: &str,
        params: Value,
        permissions_session: &str,
        timeout: Duration,
    ) -> Result<AcpRequest> {
        self.start_request_inner(method, params, Some(permissions_session), None, timeout)
            .await
    }

    async fn start_request_inner(
        &self,
        method: &str,
        params: Value,
        permissions_session: Option<&str>,
        origin: Option<(RequestOrigins, OriginInfo)>,
        timeout: Duration,
    ) -> Result<AcpRequest> {
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst);
        let request_origin = origin.map(|(origins, info)| origins.register_origin(id, info));
        let (reply, response) = oneshot::channel();
        {
            let mut pending = self.shared.pending.lock().expect("acp pending requests");
            if self.shared.closed.load(Ordering::SeqCst) {
                return Err(AcpError::NotRunning {
                    command: self.shared.command.clone(),
                    detail: self.shared.current_close_detail(),
                });
            }
            pending.insert(
                id,
                Pending {
                    method: method.to_string(),
                    reply,
                },
            );
        }
        let entry = PendingEntry {
            shared: Arc::clone(&self.shared),
            id,
        };
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        match permissions_session {
            Some(session) => {
                self.enqueue_after_permission_responses(frame, session, method, timeout)
                    .await?;
            }
            None => {
                let frame = OutgoingFrame::plain(frame);
                match tokio::time::timeout(timeout, self.shared.outgoing.send(frame)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => {
                        return Err(AcpError::NotRunning {
                            command: self.shared.command.clone(),
                            detail: "the outgoing queue closed".to_string(),
                        });
                    }
                    Err(_) => {
                        return Err(AcpError::Timeout {
                            command: self.shared.command.clone(),
                            method: method.to_string(),
                            millis: timeout.as_millis(),
                        });
                    }
                }
            }
        }
        Ok(AcpRequest {
            shared: Arc::clone(&self.shared),
            method: method.to_string(),
            response,
            _pending: entry,
            _origin: request_origin,
        })
    }

    async fn enqueue_after_permission_responses(
        &self,
        frame: Value,
        permissions_session: &str,
        method: &str,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.shared.closed.load(Ordering::SeqCst) {
                return Err(AcpError::NotRunning {
                    command: self.shared.command.clone(),
                    detail: self.shared.current_close_detail(),
                });
            }
            let permit =
                match tokio::time::timeout_at(deadline, self.shared.outgoing.clone().reserve_owned()).await {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        return Err(AcpError::NotRunning {
                            command: self.shared.command.clone(),
                            detail: "the outgoing queue closed".to_string(),
                        });
                    }
                    Err(_) => {
                        return Err(AcpError::Timeout {
                            command: self.shared.command.clone(),
                            method: method.to_string(),
                            millis: timeout.as_millis(),
                        });
                    }
                };
            {
                let active = self
                    .shared
                    .inbound_permissions
                    .lock()
                    .expect("acp inbound permissions");
                if active.get(permissions_session).copied().unwrap_or(0) == 0 {
                    if self.shared.closed.load(Ordering::SeqCst) {
                        return Err(AcpError::NotRunning {
                            command: self.shared.command.clone(),
                            detail: self.shared.current_close_detail(),
                        });
                    }
                    permit.send(OutgoingFrame::plain(frame.clone()));
                    return Ok(());
                }
            }
            let notified = self.shared.inbound_permissions_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let count = {
                let active = self
                    .shared
                    .inbound_permissions
                    .lock()
                    .expect("acp inbound permissions");
                active.get(permissions_session).copied().unwrap_or(0)
            };
            if count == 0 {
                continue;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(AcpError::Timeout {
                    command: self.shared.command.clone(),
                    method: method.to_string(),
                    millis: timeout.as_millis(),
                });
            }
        }
    }

    async fn pause_admission_gate(&self) {
        let gate = self.admission_gate.lock().expect("acp admission gate").take();
        let Some((reached, release)) = gate else {
            return;
        };
        let _ = reached.send(());
        let _ = release.await;
    }

    async fn enqueue_after_permission_responses_admit<F>(
        &self,
        frame: Value,
        permissions_session: &str,
        method: &str,
        timeout: Duration,
        admit: F,
    ) -> Result<bool>
    where
        F: FnOnce(ReservedFrame) -> bool + Send,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.shared.closed.load(Ordering::SeqCst) {
                return Err(AcpError::NotRunning {
                    command: self.shared.command.clone(),
                    detail: self.shared.current_close_detail(),
                });
            }
            self.shared
                .permission_ordered_waiters
                .fetch_add(1, Ordering::SeqCst);
            let reserved =
                tokio::time::timeout_at(deadline, self.shared.outgoing.clone().reserve_owned()).await;
            self.shared
                .permission_ordered_waiters
                .fetch_sub(1, Ordering::SeqCst);
            let permit = match reserved {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) => {
                    return Err(AcpError::NotRunning {
                        command: self.shared.command.clone(),
                        detail: "the outgoing queue closed".to_string(),
                    });
                }
                Err(_) => {
                    return Err(AcpError::Timeout {
                        command: self.shared.command.clone(),
                        method: method.to_string(),
                        millis: timeout.as_millis(),
                    });
                }
            };
            let active_zero = self
                .shared
                .inbound_permissions
                .lock()
                .expect("acp inbound permissions")
                .get(permissions_session)
                .copied()
                .unwrap_or(0)
                == 0;
            if active_zero {
                if self.shared.closed.load(Ordering::SeqCst) {
                    return Err(AcpError::NotRunning {
                        command: self.shared.command.clone(),
                        detail: self.shared.current_close_detail(),
                    });
                }
                self.pause_admission_gate().await;
                if self.shared.closed.load(Ordering::SeqCst) {
                    return Err(AcpError::NotRunning {
                        command: self.shared.command.clone(),
                        detail: self.shared.current_close_detail(),
                    });
                }
                let reserved = ReservedFrame {
                    permit,
                    frame: OutgoingFrame::plain(frame),
                    shared: Arc::clone(&self.shared),
                };
                return Ok(admit(reserved));
            }
            let notified = self.shared.inbound_permissions_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let count = {
                let active = self
                    .shared
                    .inbound_permissions
                    .lock()
                    .expect("acp inbound permissions");
                active.get(permissions_session).copied().unwrap_or(0)
            };
            if count == 0 {
                continue;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return Err(AcpError::Timeout {
                    command: self.shared.command.clone(),
                    method: method.to_string(),
                    millis: timeout.as_millis(),
                });
            }
        }
    }

    /// Send one JSON-RPC request and await its response within the default
    /// request budget. A dropped process fails every pending waiter through
    /// [`ProcessShared::fail_all`].
    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.request_with_timeout(method, params, DEFAULT_REQUEST_TIMEOUT)
            .await
    }

    /// Send one JSON-RPC request and await its response within one total
    /// `timeout` budget that includes outgoing-queue admission.
    pub(crate) async fn request_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.request_with_timeout_origin(method, params, timeout, None)
            .await
    }

    /// [`Self::request_with_timeout`] while attributing the request to its
    /// initiating Session.
    pub(crate) async fn request_with_timeout_with_origin(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        origins: RequestOrigins,
        session_id: &str,
    ) -> Result<Value> {
        self.request_with_timeout_origin(
            method,
            params,
            timeout,
            Some((origins, OriginInfo::session(session_id))),
        )
        .await
    }

    async fn request_with_timeout_origin(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        origin: Option<(RequestOrigins, OriginInfo)>,
    ) -> Result<Value> {
        let started = tokio::time::Instant::now();
        let mut request = self
            .start_request_inner(method, params, None, origin, timeout)
            .await?;
        let remaining = timeout.saturating_sub(started.elapsed());
        match request.wait_step(remaining).await {
            WaitStep::Finished(result) => result,
            WaitStep::TimedOut => {
                let error = request.timeout_error(timeout);
                drop(request);
                Err(error)
            }
        }
    }

    pub(crate) fn pending_count(&self) -> usize {
        self.shared.pending_count()
    }

    #[allow(dead_code)]
    pub(crate) fn permission_ordered_waiters(&self) -> usize {
        self.shared.permission_ordered_waiters.load(Ordering::SeqCst)
    }

    pub(crate) fn close_watcher(&self) -> ProcessCloseWatcher {
        ProcessCloseWatcher {
            shared: Arc::downgrade(&self.shared),
        }
    }

    /// Send one JSON-RPC notification after every in-flight permission
    /// response for `permissions_session` has been queued.
    pub(crate) async fn notify_after_permissions(
        &self,
        method: &str,
        params: Value,
        permissions_session: &str,
        timeout: Duration,
    ) -> Result<()> {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(AcpError::NotRunning {
                command: self.shared.command.clone(),
                detail: self.shared.current_close_detail(),
            });
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.enqueue_after_permission_responses(frame, permissions_session, method, timeout)
            .await
    }

    /// Reserve a permission-ordered outgoing slot after every await and
    /// permission wait, then hand the reserved frame to `admit`. The closure
    /// performs its final state check and sends the frame while holding any
    /// caller-side state lock, with no transport lock held across it.
    pub(crate) async fn notify_after_permissions_admit<F>(
        &self,
        method: &str,
        params: Value,
        permissions_session: &str,
        timeout: Duration,
        admit: F,
    ) -> Result<bool>
    where
        F: FnOnce(ReservedFrame) -> bool + Send,
    {
        if self.shared.closed.load(Ordering::SeqCst) {
            return Err(AcpError::NotRunning {
                command: self.shared.command.clone(),
                detail: self.shared.current_close_detail(),
            });
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.enqueue_after_permission_responses_admit(frame, permissions_session, method, timeout, admit)
            .await
    }

    /// Whether the spawned process is still alive and its stream open.
    pub(crate) async fn is_alive(&self) -> bool {
        if self.shared.closed.load(Ordering::SeqCst) {
            return false;
        }
        let mut slot = self.child.lock().expect("acp child");
        let Some(state) = slot.as_mut() else {
            return false;
        };
        let tree_owned = state.tree_pid.is_some();
        match state.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_status)) if tree_owned => {
                // A wrapper (or process-group leader on Unix) may have launched
                // the real agent in the background and exited while stdio stays open.
                state.wrapper_exited = true;
                true
            }
            Ok(Some(status)) => {
                if let Some(mut exited) = slot.take() {
                    exited.disarm();
                }
                drop(slot);
                self.shared.fail_all(&format!("process exited with {status}"));
                false
            }
            Err(error) => {
                if let Some(mut exited) = slot.take() {
                    exited.disarm();
                }
                drop(slot);
                self.shared.fail_all(&format!("process status failed: {error}"));
                false
            }
        }
    }

    /// Stop the owned process: fail pending requests, close its stdin, give it
    /// a short grace to exit, then kill and reap it.
    pub(crate) async fn shutdown(&self) {
        let pending = self.pending_count();
        if pending > 0 {
            tracing::debug!(
                "stopping ACP agent `{}` with {pending} pending request(s)",
                self.shared.command
            );
        }
        self.shared.fail_all("process stopped");
        let taken = self.child.lock().expect("acp child").take();
        for task in self.tasks.lock().expect("acp process tasks").drain(..) {
            task.abort();
        }
        let Some(mut slot) = taken else {
            return;
        };
        #[cfg(windows)]
        {
            let wrapper_already_exited = slot.wrapper_exited || matches!(slot.child.try_wait(), Ok(Some(_)));
            if wrapper_already_exited && slot.tree_pid.is_some() {
                if let Some(pid) = slot.tree_pid.take() {
                    kill_process_tree(pid, true);
                }
                slot.disarm();
                return;
            }
            match tokio::time::timeout(STOP_GRACE, slot.child.wait()).await {
                Ok(_) => {
                    if let Some(pid) = slot.tree_pid.take() {
                        if has_live_descendants(pid) {
                            kill_process_tree(pid, true);
                        }
                    }
                    slot.disarm();
                }
                Err(_) => {
                    if let Some(pid) = slot.tree_pid.take() {
                        kill_process_tree(pid, false);
                    }
                    let _ = slot.child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(2), slot.child.wait()).await;
                }
            }
        }
        #[cfg(unix)]
        {
            terminate_unix_process_group(&mut slot).await;
            slot.disarm();
        }
        #[cfg(not(any(windows, unix)))]
        {
            match tokio::time::timeout(STOP_GRACE, slot.child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = slot.child.start_kill();
                    let _ = tokio::time::timeout(Duration::from_secs(2), slot.child.wait()).await;
                }
            }
            slot.disarm();
        }
    }
}
/// A weak watcher for one process generation's close signal. It never keeps
/// the process alive, so the client can spawn cleanup on natural death.
#[derive(Clone)]
pub(crate) struct ProcessCloseWatcher {
    shared: Weak<ProcessShared>,
}

impl ProcessCloseWatcher {
    pub(crate) async fn wait_closed(&self) {
        loop {
            let Some(shared) = self.shared.upgrade() else {
                return;
            };
            let notified = shared.closed_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if shared.closed.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

/// One pending JSON-RPC request whose frame has been queued.
pub(crate) struct AcpRequest {
    shared: Arc<ProcessShared>,
    method: String,
    response: oneshot::Receiver<Result<Value>>,
    _pending: PendingEntry,
    _origin: Option<RequestOrigin>,
}

/// One non-blocking wait result for a pending ACP request.
pub(crate) enum WaitStep {
    Finished(Result<Value>),
    TimedOut,
}

impl AcpRequest {
    /// Wait up to `timeout` for the next response without consuming the
    /// request. On timeout the waiter can stay alive for a timed-out turn's
    /// late settlement; callers that drop the request release its pending
    /// entry through the `_pending` guard.
    pub(crate) async fn wait_step(&mut self, timeout: Duration) -> WaitStep {
        match tokio::time::timeout(timeout, &mut self.response).await {
            Ok(Ok(result)) => WaitStep::Finished(result),
            Ok(Err(_)) => WaitStep::Finished(Err(AcpError::ProcessExited {
                command: self.shared.command.clone(),
                method: self.method.clone(),
                detail: self.shared.current_close_detail(),
            })),
            Err(_) => WaitStep::TimedOut,
        }
    }

    pub(crate) fn timeout_error(&self, timeout: Duration) -> AcpError {
        AcpError::Timeout {
            command: self.shared.command.clone(),
            method: self.method.clone(),
            millis: timeout.as_millis(),
        }
    }

    /// Detach this request's origin attribution so a timed-out auth request can
    /// keep its request-id origin alive beyond the request handle's lifetime.
    pub(crate) fn take_origin(&mut self) -> Option<RequestOrigin> {
        self._origin.take()
    }
}

impl Drop for AcpProcess {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
        if let Ok(mut slot) = self.child.lock() {
            drop(slot.take());
        }
        self.shared.fail_all("process dropped");
    }
}

/// Terminate the whole Unix process group and reap the spawned root. The group
/// leader may already have exited after launching a background agent, so this
/// waits on group membership rather than only the root child.
#[cfg(unix)]
async fn terminate_unix_process_group(slot: &mut ChildSlot) {
    let pgid = slot.tree_pid;
    if process_group_alive(pgid) {
        signal_unix_process_group(pgid, rustix::process::Signal::TERM);
    }
    let mut root_exited = false;
    let grace = tokio::time::Instant::now() + STOP_GRACE;
    loop {
        if !root_exited {
            root_exited = match slot.child.try_wait() {
                Ok(Some(_)) | Err(_) => true,
                Ok(None) => false,
            };
        }
        if root_exited && !process_group_alive(pgid) {
            return;
        }
        if tokio::time::Instant::now() >= grace {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    signal_unix_process_group(pgid, rustix::process::Signal::KILL);
    let confirm = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if !root_exited {
            root_exited = match slot.child.try_wait() {
                Ok(Some(_)) | Err(_) => true,
                Ok(None) => false,
            };
        }
        if root_exited && !process_group_alive(pgid) {
            return;
        }
        if tokio::time::Instant::now() >= confirm {
            if process_group_alive(pgid) {
                tracing::warn!("ACP agent process group {pgid:?} still has members after SIGKILL");
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    if !root_exited {
        let _ = slot.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_millis(200), slot.child.wait()).await;
    }
}

/// Kill an owned process tree/group. Unix signals the child's dedicated process
/// group; Windows uses the wrapper tree cleanup.
fn kill_owned_process_tree(pid: u32, root_exited: bool) {
    #[cfg(windows)]
    kill_process_tree(pid, root_exited);
    #[cfg(unix)]
    {
        let _ = root_exited;
        signal_unix_process_group(Some(pid), rustix::process::Signal::KILL);
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (pid, root_exited);
    }
}

/// The `Pid` a Unix process group is signalled through. `process_group(0)`
/// makes the spawned agent its own group leader, so its pid is the group id.
/// Pid 0/1 would address cola's own group or init.
#[cfg(unix)]
fn unix_group_pid(pgid: Option<u32>) -> Option<rustix::process::Pid> {
    let pgid = pgid.filter(|pid| *pid > 1)?;
    let pid = i32::try_from(pgid).ok()?;
    rustix::process::Pid::from_raw(pid)
}

/// Whether any process still belongs to the owned group (`kill(-pgid, 0)`).
#[cfg(unix)]
fn process_group_alive(pgid: Option<u32>) -> bool {
    let Some(group) = unix_group_pid(pgid) else {
        return false;
    };
    match rustix::process::test_kill_process_group(group) {
        Ok(()) => true,
        Err(error) => error != rustix::io::Errno::SRCH,
    }
}

/// Signal a live Unix process group through rustix's safe wrapper. Guarding on
/// membership first avoids signalling an empty group whose id was reused.
#[cfg(unix)]
fn signal_unix_process_group(pgid: Option<u32>, signal: rustix::process::Signal) {
    let Some(group) = unix_group_pid(pgid) else {
        return;
    };
    if !process_group_alive(pgid) {
        return;
    }
    if let Err(error) = rustix::process::kill_process_group(group, signal)
        && error != rustix::io::Errno::SRCH
    {
        tracing::warn!("ACP agent process group {pgid:?} signal failed: {error}");
    }
}

/// The `taskkill` arguments that terminate a batch wrapper and its descendants.
#[cfg(any(windows, test))]
pub(crate) fn taskkill_tree_args(pid: u32) -> Vec<String> {
    vec![
        "/F".to_string(),
        "/T".to_string(),
        "/PID".to_string(),
        pid.to_string(),
    ]
}

/// The PowerShell arguments used to terminate descendants of a recorded
/// ancestor PID after the wrapper process itself has exited.
#[cfg(any(windows, test))]
pub(crate) fn powershell_command_args(script: &str) -> Vec<String> {
    vec![
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
        "-ExecutionPolicy".to_string(),
        "Bypass".to_string(),
        "-Command".to_string(),
        script.to_string(),
    ]
}

/// Build the PowerShell script that walks `Win32_Process.ParentProcessId` from
/// `root_pid` and force-stops descendants. When the root is already known gone,
/// the script refuses to run if that PID is now occupied (PID-reuse guard).
#[cfg(any(windows, test))]
pub(crate) fn descendant_kill_powershell_script(root_pid: u32, root_exited: bool) -> String {
    let mut script = format!(
        "$root = {root_pid}; $rootExited = ${}; ",
        if root_exited { "true" } else { "false" }
    );
    script.push_str("$procs = @(Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId); ");
    script.push_str(
        "if ($rootExited -and $null -ne ($procs | Where-Object { [int]$_.ProcessId -eq $root })) { return }; ",
    );
    script.push_str("$seen = New-Object System.Collections.Generic.HashSet[int]; [void]$seen.Add($root); ");
    script.push_str("$queue = New-Object System.Collections.Generic.Queue[int]; $queue.Enqueue($root); ");
    script.push_str("$targets = New-Object System.Collections.Generic.List[int]; ");
    script.push_str("if (-not $rootExited) { $targets.Add($root) }; ");
    script.push_str("while ($queue.Count -gt 0) { $parent = $queue.Dequeue(); foreach ($proc in $procs) { ");
    script.push_str(
        "$child = [int]$proc.ProcessId; if ([int]$proc.ParentProcessId -eq $parent -and -not $seen.Contains($child)) { ",
    );
    script.push_str(
        "[void]$seen.Add($child); $queue.Enqueue($child); if ($child -ne $PID) { $targets.Add($child) } } } }; ",
    );
    script.push_str(
        "foreach ($target in $targets) { Stop-Process -Id $target -Force -ErrorAction SilentlyContinue }",
    );
    script
}

/// Whether any live process remains below `root_pid` (used to avoid spawning a
/// fallback killer on the normal wrapper-waits-for-child path).
#[cfg(windows)]
fn has_live_descendants(root_pid: u32) -> bool {
    let Ok(mut system) = sysinfo::System::new() else {
        return true;
    };
    system.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let mut seen = std::collections::HashSet::from([root_pid]);
    let mut added = true;
    let mut found = false;
    while added {
        added = false;
        for (pid, process) in system.processes() {
            let child = pid.as_u32();
            if seen.contains(&child) {
                continue;
            }
            if process
                .parent()
                .is_some_and(|parent| seen.contains(&parent.as_u32()))
            {
                seen.insert(child);
                added = true;
                found = true;
            }
        }
    }
    found
}

/// Terminate a Windows process tree rooted at a batch wrapper. When the root
/// has exited, `taskkill /T /PID` cannot reach its surviving descendants, so
/// fall back to the ancestor-PID PowerShell walk.
#[cfg(windows)]
pub(crate) fn kill_process_tree(pid: u32, root_exited: bool) {
    use std::os::windows::process::CommandExt;

    if !root_exited {
        let args = taskkill_tree_args(pid);
        let status = std::process::Command::new("taskkill")
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::windows_flags::CREATE_NO_WINDOW)
            .status();
        match status {
            Ok(status) if status.success() => return,
            Ok(status) => tracing::warn!("taskkill /F /T /PID {pid} failed: {status}"),
            Err(error) => tracing::warn!("taskkill /F /T /PID {pid} could not run: {error}"),
        }
    }
    let script = descendant_kill_powershell_script(pid, root_exited);
    let args = powershell_command_args(&script);
    for program in ["powershell.exe", "pwsh.exe"] {
        let status = std::process::Command::new(program)
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(crate::windows_flags::CREATE_NO_WINDOW)
            .status();
        match status {
            Ok(status) if status.success() => return,
            Ok(status) => tracing::warn!("{program} descendant cleanup failed: {status}"),
            Err(error) => tracing::warn!("{program} descendant cleanup could not run: {error}"),
        }
    }
}

/// Removes a cancelled request from the pending table so a dropped future
/// cannot leak an entry.
struct PendingEntry {
    shared: Arc<ProcessShared>,
    id: u64,
}

impl Drop for PendingEntry {
    fn drop(&mut self) {
        self.shared
            .pending
            .lock()
            .expect("acp pending requests")
            .remove(&self.id);
    }
}

async fn write_loop(
    mut stdin: ChildStdin,
    mut outgoing: mpsc::Receiver<OutgoingFrame>,
    shared: Weak<ProcessShared>,
) {
    while let Some(frame) = outgoing.recv().await {
        let Some(shared) = shared.upgrade() else {
            frame.resolve(Err("ACP agent process dropped".to_string()));
            break;
        };
        if shared.closed.load(Ordering::SeqCst) {
            frame.resolve(Err(shared.current_close_detail()));
            break;
        }
        let mut line = match serde_json::to_vec(&frame.value) {
            Ok(line) => line,
            Err(error) => {
                let detail = format!("could not encode JSON-RPC request: {error}");
                frame.resolve(Err(detail.clone()));
                shared.fail_all(&detail);
                break;
            }
        };
        line.push(b'\n');
        if let Err(error) = async {
            stdin.write_all(&line).await?;
            stdin.flush().await
        }
        .await
        {
            let detail = format!("writing to agent stdin failed: {error}");
            frame.resolve(Err(detail.clone()));
            shared.fail_all(&detail);
            break;
        }
        if shared.closed.load(Ordering::SeqCst) {
            frame.resolve(Err(shared.current_close_detail()));
            break;
        }
        frame.resolve(Ok(()));
    }
}

enum BoundedLine {
    Eof,
    Line(Vec<u8>),
    TooLong,
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<BoundedLine> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            return Ok(BoundedLine::Line(line));
        }
        if let Some(pos) = available.iter().position(|byte| *byte == b'\n') {
            if line.len().saturating_add(pos) > max {
                return Ok(BoundedLine::TooLong);
            }
            line.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            return Ok(BoundedLine::Line(line));
        }
        if line.len().saturating_add(available.len()) > max {
            return Ok(BoundedLine::TooLong);
        }
        line.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

async fn read_bounded_stderr_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<Option<(Vec<u8>, bool)>> {
    let mut line = Vec::new();
    let mut truncated = false;
    let mut any = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(any.then_some((line, truncated)));
        }
        any = true;
        let pos = available.iter().position(|byte| *byte == b'\n');
        let chunk_end = pos.unwrap_or(available.len());
        let chunk = &available[..chunk_end];
        if !truncated {
            let room = max.saturating_sub(line.len());
            if chunk.len() > room {
                line.extend_from_slice(&chunk[..room]);
                truncated = true;
            } else {
                line.extend_from_slice(chunk);
            }
        }
        let consume = pos.map_or(available.len(), |index| index + 1);
        reader.consume(consume);
        if pos.is_some() {
            return Ok(Some((line, truncated)));
        }
    }
}

fn bounded_log_snippet(line: &str, max_bytes: usize) -> String {
    if line.len() <= max_bytes {
        return line.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} bytes total)", &line[..end], line.len())
}

#[derive(Default)]
struct MalformedFrameLog {
    count: usize,
}

impl MalformedFrameLog {
    fn record(&mut self, shared: &ProcessShared, reason: &str, frame: &str) {
        self.count += 1;
        if self.count <= MAX_MALFORMED_FRAME_WARNINGS {
            let snippet = bounded_log_snippet(frame, MAX_MALFORMED_LOG_SNIPPET_BYTES);
            tracing::warn!(
                "ACP agent `{}` wrote malformed stdout frame #{} ({}): {}",
                shared.command,
                self.count,
                reason,
                snippet
            );
        } else if self.count == MAX_MALFORMED_FRAME_WARNINGS + 1 {
            tracing::warn!(
                "ACP agent `{}` suppressed further malformed stdout frame warnings after {} frames",
                shared.command,
                MAX_MALFORMED_FRAME_WARNINGS
            );
        }
    }
}

fn bounded_json_snippet(value: &Value, max_bytes: usize) -> String {
    bounded_log_snippet(&value.to_string(), max_bytes)
}

async fn read_loop(stdout: ChildStdout, shared: Weak<ProcessShared>) {
    let mut reader = BufReader::new(stdout);
    let mut malformed_log = MalformedFrameLog::default();
    loop {
        match read_bounded_line(&mut reader, MAX_FRAME_BYTES).await {
            Ok(BoundedLine::Eof) => {
                if let Some(shared) = shared.upgrade() {
                    shared.fail_all("agent stdout closed");
                }
                return;
            }
            Ok(BoundedLine::TooLong) => {
                if let Some(shared) = shared.upgrade() {
                    let detail = format!("agent stdout frame exceeded the {MAX_FRAME_BYTES}-byte limit");
                    tracing::warn!("ACP agent `{}` {detail}; closing connection", shared.command);
                    shared.fail_all(&detail);
                }
                return;
            }
            Ok(BoundedLine::Line(buffer)) => {
                let line = String::from_utf8_lossy(&buffer);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(line) {
                    Ok(value) => match value.as_object() {
                        Some(object) => handle_inbound(&shared, object),
                        None => {
                            if let Some(shared) = shared.upgrade() {
                                malformed_log.record(&shared, "non-object JSON message", line);
                            }
                        }
                    },
                    Err(error) => {
                        if let Some(shared) = shared.upgrade() {
                            malformed_log.record(&shared, &format!("invalid JSON: {error}"), line);
                        }
                    }
                }
            }
            Err(error) => {
                if let Some(shared) = shared.upgrade() {
                    shared.fail_all(&format!("reading agent stdout failed: {error}"));
                }
                return;
            }
        }
    }
}

fn spawn_inbound_request(shared: &Arc<ProcessShared>, id: Value, method: &str, params: Value) {
    let (delivery, ack) = ResponseDelivery::channel();
    let permission_guard = (method == "session/request_permission")
        .then(|| {
            params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .flatten()
        .map(|session_id| ActivePermissionResponse::begin(Arc::clone(shared), session_id));
    let arrival = (shared.requests.arrival)(method, &params);
    let future = (shared.requests.handle)(id.clone(), method.to_string(), params, arrival, delivery);
    let sender = shared.outgoing.clone();
    let command = shared.command.clone();
    let shared = Arc::downgrade(shared);
    tokio::spawn(async move {
        let _permission_guard = permission_guard;
        let result = future.await;
        let response = match result {
            Ok(result) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result,
            }),
            Err(error) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": error.code, "message": error.message },
            }),
        };
        let closed = match shared.upgrade() {
            Some(shared) if shared.closed.load(Ordering::SeqCst) => Some(shared.current_close_detail()),
            Some(_) => None,
            None => Some("ACP agent process dropped".to_string()),
        };
        if let Some(detail) = closed {
            tracing::debug!(
                "ACP agent `{command}` connection closed before a client response could be sent: {detail}"
            );
            let _ = ack.send(Err(detail));
            return;
        }
        if let Err(error) = sender.send(OutgoingFrame::acknowledged(response, ack)).await {
            let detail = shared
                .upgrade()
                .map(|shared| shared.current_close_detail())
                .unwrap_or_else(|| "ACP agent process dropped".to_string());
            tracing::debug!(
                "ACP agent `{command}` connection closed before a client response could be sent: {detail}"
            );
            error.0.resolve(Err(detail));
        }
    });
}

fn handle_inbound(shared: &Weak<ProcessShared>, object: &serde_json::Map<String, Value>) {
    let Some(shared) = shared.upgrade() else {
        return;
    };
    let id_value = object.get("id").filter(|value| !value.is_null()).cloned();
    if let Some(method) = object.get("method").and_then(Value::as_str) {
        let method_log = bounded_log_snippet(method, MAX_DEBUG_LOG_SNIPPET_BYTES);
        if let Some(id) = id_value.clone() {
            let params = object.get("params").cloned().unwrap_or(Value::Null);
            spawn_inbound_request(&shared, id, method, params);
        } else {
            let params = object
                .get("params")
                .map(|value| bounded_json_snippet(value, MAX_DEBUG_LOG_SNIPPET_BYTES))
                .unwrap_or_else(|| "null".to_string());
            tracing::debug!(
                "ACP agent `{}` sent notification `{method_log}` with params {params}",
                shared.command
            );
            if matches!(method, "session/update" | "elicitation/complete")
                && let Some(params) = object.get("params")
            {
                (shared.notifications)(method, params.clone());
            }
        }
        return;
    }
    let Some(id) = id_value.and_then(|value| value.as_u64()) else {
        return;
    };
    let Some(call) = shared.pending.lock().expect("acp pending requests").remove(&id) else {
        tracing::debug!("ACP agent `{}` answered unknown request id {id}", shared.command);
        return;
    };
    if let Some(error) = object.get("error") {
        let code = error.get("code").and_then(Value::as_i64);
        let detail = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("JSON-RPC error")
            .to_string();
        let _ = call.reply.send(Err(AcpError::Rpc {
            command: shared.command.clone(),
            method: call.method,
            code,
            detail,
        }));
        return;
    }
    let result = object.get("result").cloned().unwrap_or(Value::Null);
    let _ = call.reply.send(Ok(result));
}

async fn stderr_loop(stderr: tokio::process::ChildStderr, command: String) {
    let mut reader = BufReader::new(stderr);
    loop {
        match read_bounded_stderr_line(&mut reader, MAX_STDERR_LINE_BYTES).await {
            Ok(None) => return,
            Ok(Some((buffer, truncated))) => {
                let line = String::from_utf8_lossy(&buffer);
                let line = line.trim_end_matches(['\r', '\n']);
                if truncated {
                    tracing::warn!(
                        "ACP agent `{command}` stderr (truncated at {MAX_STDERR_LINE_BYTES} bytes): {line}"
                    );
                } else if !line.is_empty() {
                    tracing::warn!("ACP agent `{command}` stderr: {line}");
                }
            }
            Err(_) => return,
        }
    }
}

/// The state of the watched child when the watcher last polled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChildWaitState {
    Running,
    Exited,
    PollError,
}

/// What the watcher should do next for one child state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WatchAction {
    Wait,
    RecordWrapperExitAndWait,
    KillTreeThenRoot,
    KillRoot,
    KillTreeThenExit,
    CleanupExitedTreeAndExit,
    Exit,
}

pub(crate) fn child_watch_action(
    pipes_closed: bool,
    batch_wrapped: bool,
    wrapper_exited: bool,
    wait: ChildWaitState,
) -> WatchAction {
    match wait {
        ChildWaitState::Running => {
            if !pipes_closed {
                WatchAction::Wait
            } else if batch_wrapped {
                WatchAction::KillTreeThenRoot
            } else {
                WatchAction::KillRoot
            }
        }
        ChildWaitState::Exited => {
            if pipes_closed {
                if batch_wrapped {
                    WatchAction::CleanupExitedTreeAndExit
                } else {
                    WatchAction::Exit
                }
            } else if !batch_wrapped {
                WatchAction::Exit
            } else if wrapper_exited {
                WatchAction::Wait
            } else {
                WatchAction::RecordWrapperExitAndWait
            }
        }
        ChildWaitState::PollError => {
            if !pipes_closed || !batch_wrapped {
                WatchAction::Exit
            } else if wrapper_exited {
                WatchAction::CleanupExitedTreeAndExit
            } else {
                WatchAction::KillTreeThenExit
            }
        }
    }
}

async fn watch_child(child: Arc<Mutex<Option<ChildSlot>>>, shared: Weak<ProcessShared>) {
    loop {
        tokio::time::sleep(WATCH_INTERVAL).await;
        let pipes_closed = shared
            .upgrade()
            .is_none_or(|shared| shared.closed.load(Ordering::SeqCst));
        let status = {
            let mut slot = child.lock().expect("acp child");
            let Some(state) = slot.as_mut() else {
                return;
            };
            let batch_wrapped = state.tree_pid.is_some();
            let background_alive = batch_wrapped && state.wrapper_exited && !pipes_closed;
            let (wait, detail) = if background_alive {
                (ChildWaitState::Running, None)
            } else {
                match state.child.try_wait() {
                    Ok(None) => (ChildWaitState::Running, None),
                    Ok(Some(status)) => (
                        ChildWaitState::Exited,
                        Some(format!("process exited with {status}")),
                    ),
                    Err(error) => (
                        ChildWaitState::PollError,
                        Some(format!("process status failed: {error}")),
                    ),
                }
            };
            let action = child_watch_action(pipes_closed, batch_wrapped, state.wrapper_exited, wait);
            match action {
                WatchAction::Wait => continue,
                WatchAction::RecordWrapperExitAndWait => {
                    state.wrapper_exited = true;
                    continue;
                }
                WatchAction::KillTreeThenRoot => {
                    if let Some(pid) = state.tree_pid.take() {
                        kill_owned_process_tree(pid, false);
                    }
                    let _ = state.child.start_kill();
                    continue;
                }
                WatchAction::KillRoot => {
                    let _ = state.child.start_kill();
                    continue;
                }
                WatchAction::KillTreeThenExit => {
                    if let Some(pid) = state.tree_pid.take() {
                        kill_owned_process_tree(pid, false);
                    }
                    if let Some(mut exited) = slot.take() {
                        exited.disarm();
                    }
                    detail.unwrap_or_else(|| "process ended".to_string())
                }
                WatchAction::CleanupExitedTreeAndExit => {
                    if let Some(pid) = state.tree_pid.take() {
                        kill_owned_process_tree(pid, true);
                    }
                    if let Some(mut exited) = slot.take() {
                        exited.disarm();
                    }
                    detail.unwrap_or_else(|| "process ended".to_string())
                }
                WatchAction::Exit => {
                    if let Some(mut exited) = slot.take() {
                        exited.disarm();
                    }
                    detail.unwrap_or_else(|| "process ended".to_string())
                }
            }
        };
        if let Some(shared) = shared.upgrade() {
            shared.fail_all(&status);
        }
        return;
    }
}
