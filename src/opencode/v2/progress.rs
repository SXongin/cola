//! V2's live tool progress: the event-stream overlay (issue #470).
//!
//! V2 persists a running tool part with EMPTY metadata. `context.progress`
//! publishes `session.tool.progress` on the server's bus, and the message
//! projection never folds it into the part — only the terminal events write
//! metadata back (the projection's own comment: terminal events are
//! self-contained and never reach into ephemeral progress history). A polled
//! `GET /api/session/{id}/message` read therefore cannot see a live `subagent`
//! call's child session id, and ADR-0054's liveness (plus Code Mode's live
//! nested rows) would have no data until the call settles.
//!
//! This module consumes `GET /api/event` (SSE) and keeps the latest progress
//! metadata per `(session, call)`; [`Progress::apply`] merges the cache into
//! the RUNNING tool parts of a transcript read, which is exactly the shape the
//! generations' decoders produce for a durable part. The stream is volatile by
//! its own contract (a slow consumer overflows; events during a disconnect are
//! missed), and the overlay is strictly additive: final metadata always arrives
//! through the polled message, so a lost stream degrades to no live line, never
//! to a wrong one.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::watch;

use crate::backend::{Part, SessionTranscript};

use super::super::transport::Transport;

/// The server event stream (`GET /api/event`), SSE-framed.
const EVENT: &str = "/api/event";
/// Stop growing the cache this far past its live set — a safety valve for
/// missed terminal events, not a budget. Progress refills on the next event.
const MAX_ENTRIES: usize = 512;
/// Reconnect backoff after a stream end or failure.
const RECONNECT_MIN: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(10);

/// The live progress cache owned by one V2 strategy instance. Replacing the
/// strategy (reconnect) drops its cache and signals the reader through the
/// shutdown channel, so an open event stream closes instead of outliving the
/// attachment. The reconnect epoch is shared with the backend so a replacement
/// strategy continues the same monotonic clock (ADR-0135).
pub(crate) struct Progress {
    inner: Arc<Inner>,
}

struct Inner {
    /// `session -> call -> latest progress metadata`.
    entries: Mutex<HashMap<String, HashMap<String, Value>>>,
    /// `(session_id, directory)` pairs observed from `session.moved` events,
    /// drained by Session Sync on its next pass.
    pending_moves: Mutex<Vec<(String, String)>>,
    /// Shared reconnect epoch: bumped when an established stream ends so
    /// Session Sync reconciles mappings that changed while disconnected.
    reconnect_epoch: Arc<AtomicU64>,
    /// Dropping the sender closes the reader's shutdown watch.
    shutdown: watch::Sender<()>,
    /// One reader task per strategy instance.
    started: OnceLock<()>,
}

impl Progress {
    pub(crate) fn with_epoch(reconnect_epoch: Arc<AtomicU64>) -> Self {
        let (shutdown, _) = watch::channel(());
        Self {
            inner: Arc::new(Inner {
                entries: Mutex::new(HashMap::new()),
                pending_moves: Mutex::new(Vec::new()),
                reconnect_epoch,
                shutdown,
                started: OnceLock::new(),
            }),
        }
    }

    /// Drain the `session.moved` events observed since the last call.
    pub(crate) fn take_moves(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.inner.pending_moves.lock().expect("moved cache lock"))
    }

    /// The shared reconnect epoch: `0` until an established stream ends, then
    /// one bump per lost connection.
    pub(crate) fn reconnect_epoch(&self) -> u64 {
        self.inner.reconnect_epoch.load(Ordering::SeqCst)
    }

    /// Start the reader task on first use — it needs the live transport (whose
    /// client carries the auth headers). Without a tokio runtime there is no
    /// task; the cache stays empty and reads behave exactly as before.
    pub(crate) fn ensure_started(&self, transport: &Transport) {
        if self.inner.started.set(()).is_err() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = Arc::downgrade(&self.inner);
        let shutdown = self.inner.shutdown.subscribe();
        let transport = transport.clone();
        handle.spawn(async move { read_stream(weak, shutdown, transport).await });
    }

    /// Merge the cached progress into every RUNNING tool part of `transcript`.
    /// Settled parts keep their durable metadata; a part with no cached entry
    /// is left untouched.
    pub(crate) fn apply(&self, session_id: &str, transcript: &mut SessionTranscript) {
        let entries = self.inner.entries.lock().expect("progress cache lock");
        let Some(calls) = entries.get(session_id) else {
            return;
        };
        if calls.is_empty() {
            return;
        }
        for message in &mut transcript.messages {
            for part in &mut message.parts {
                let Part::Tool(call) = part else {
                    continue;
                };
                if !call.status.is_live() {
                    continue;
                }
                let Some(progress) = calls.get(&call.identity.call_id) else {
                    continue;
                };
                call.metadata = Some(merge_metadata(call.metadata.take(), progress));
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn cached(&self, session_id: &str, call_id: &str) -> Option<Value> {
        self.inner
            .entries
            .lock()
            .expect("progress cache lock")
            .get(session_id)?
            .get(call_id)
            .cloned()
    }
}

/// The reader loop: reconnect with capped backoff while the cache is alive.
/// A clean stream end (server restart, proxy) resets the backoff; the next
/// connect re-reads nothing (the stream is live-only), which is safe because
/// the polled message remains the source of truth.
async fn read_stream(inner: std::sync::Weak<Inner>, mut shutdown: watch::Receiver<()>, transport: Transport) {
    let mut backoff = RECONNECT_MIN;
    loop {
        if inner.upgrade().is_none() {
            break;
        }
        match consume(&inner, &mut shutdown, &transport).await {
            Ok(()) => {
                // A connection was established and then ended: events may have
                // been missed until the next successful connection.
                let Some(current) = inner.upgrade() else {
                    break;
                };
                current.reconnect_epoch.fetch_add(1, Ordering::SeqCst);
                backoff = RECONNECT_MIN;
            }
            Err(error) if error.stopped => break,
            Err(error) => {
                if error.connected {
                    // The stream had been established before this attempt
                    // failed: one lost-connection signal, not one per failing
                    // retry before any connection (review on #1430).
                    let Some(current) = inner.upgrade() else {
                        break;
                    };
                    current.reconnect_epoch.fetch_add(1, Ordering::SeqCst);
                }
                tracing::debug!("tool progress stream: {}; reconnecting", error.message);
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
        if inner.upgrade().is_none() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                let _ = changed;
                break;
            }
            _ = tokio::time::sleep(backoff) => {}
        }
    }
}

/// Why one stream attempt failed: whether an HTTP event stream had already
/// been established (`connected`), whether the strategy was dropped
/// (`stopped`), plus the error text for the debug log.
struct StreamError {
    connected: bool,
    stopped: bool,
    message: String,
}

impl StreamError {
    fn before_connect(error: impl std::fmt::Display) -> Self {
        Self {
            connected: false,
            stopped: false,
            message: error.to_string(),
        }
    }

    fn after_connect(error: impl std::fmt::Display) -> Self {
        Self {
            connected: true,
            stopped: false,
            message: error.to_string(),
        }
    }

    fn stopped() -> Self {
        Self {
            connected: false,
            stopped: true,
            message: "strategy dropped".to_string(),
        }
    }
}

/// One connection: read SSE lines and absorb every `data:` payload. A dropped
/// progress cache closes an open connection promptly through `shutdown`.
async fn consume(
    inner: &std::sync::Weak<Inner>,
    shutdown: &mut watch::Receiver<()>,
    transport: &Transport,
) -> Result<(), StreamError> {
    let request = transport
        .client()
        .get(transport.url(EVENT))
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send();
    let response = tokio::select! {
        biased;
        changed = shutdown.changed() => {
            let _ = changed;
            return Err(StreamError::stopped());
        }
        response = request => response.map_err(StreamError::before_connect)?,
    };
    if !response.status().is_success() {
        return Err(StreamError::before_connect(format!("HTTP {}", response.status())));
    }
    let mut stream = response.bytes_stream();
    let mut pending = String::new();
    loop {
        let chunk = tokio::select! {
            biased;
            changed = shutdown.changed() => {
                let _ = changed;
                return Err(StreamError::stopped());
            }
            chunk = stream.next() => chunk,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk.map_err(StreamError::after_connect)?;
        pending.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(newline) = pending.find('\n') {
            let line: String = pending.drain(..=newline).collect();
            let line = line.trim_end_matches(['\n', '\r']);
            if let Some(data) = line.strip_prefix("data:")
                && let Some(inner) = inner.upgrade()
            {
                absorb(&inner, data.trim_start());
            }
        }
    }
    Ok(())
}

/// One event's payload into the cache: the latest `session.tool.progress`
/// metadata wins; terminal events drop their call; a session's idle drops the
/// session. Unknown events and unparseable payloads are ignored — the stream
/// carries far more than cola needs.
fn absorb(inner: &Inner, data: &str) {
    let Ok(event) = serde_json::from_str::<Value>(data) else {
        return;
    };
    let Some(kind) = event.get("type").and_then(Value::as_str) else {
        return;
    };
    let data = event.get("data");
    let session = data
        .and_then(|data| data.get("sessionID"))
        .and_then(Value::as_str);
    let call = data.and_then(|data| data.get("id")).and_then(Value::as_str);
    let mut entries = inner.entries.lock().expect("progress cache lock");
    match kind {
        "session.tool.progress" => {
            let (Some(session), Some(call), Some(metadata)) =
                (session, call, data.and_then(|data| data.get("metadata")))
            else {
                return;
            };
            if entries.values().map(HashMap::len).sum::<usize>() >= MAX_ENTRIES {
                entries.clear();
            }
            entries
                .entry(session.to_string())
                .or_default()
                .insert(call.to_string(), metadata.clone());
        }
        "session.tool.success" | "session.tool.failed" => {
            let (Some(session), Some(call)) = (session, call) else {
                return;
            };
            if let Some(calls) = entries.get_mut(session) {
                calls.remove(call);
            }
        }
        "session.idle" => {
            if let Some(session) = session {
                entries.remove(session);
            }
        }
        "session.moved" => {
            let (Some(session), Some(directory)) = (
                session,
                data.and_then(|data| data.get("location"))
                    .and_then(|location| location.get("directory"))
                    .and_then(Value::as_str),
            ) else {
                return;
            };
            if !directory.is_empty() {
                inner
                    .pending_moves
                    .lock()
                    .expect("moved cache lock")
                    .push((session.to_string(), directory.to_string()));
            }
        }
        _ => {}
    }
}

/// Merge one progress snapshot over a running part's persisted metadata. Both
/// sides are objects in practice (the running part persists `{}`); a non-object
/// persisted value is never clobbered.
fn merge_metadata(base: Option<Value>, progress: &Value) -> Value {
    match (base, progress) {
        (Some(Value::Object(mut base)), Value::Object(extra)) => {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
            Value::Object(base)
        }
        (Some(base), _) => base,
        (None, progress) => progress.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn new_progress() -> Progress {
        Progress::with_epoch(Arc::new(AtomicU64::new(0)))
    }

    fn event(kind: &str, data: Value) -> String {
        json!({ "type": kind, "data": data }).to_string()
    }

    /// The exact live payload (captured from 2.0.18): a `session.tool.progress`
    /// for a foreground subagent names its child session.
    fn subagent_progress() -> String {
        event(
            "session.tool.progress",
            json!({
                "sessionID": "ses_parent",
                "assistantMessageID": "msg_1",
                "id": "call_1",
                "metadata": {"sessionID": "ses_child", "status": "running"},
            }),
        )
    }

    fn transcript_with_tool(
        name: &str,
        status: crate::backend::ToolStatus,
        metadata: Value,
    ) -> SessionTranscript {
        super::super::wire::decode_messages(&[json!({
            "id": "msg_1",
            "type": "assistant",
            "content": [{
                "type": "tool",
                "id": "call_1",
                "name": name,
                "state": {"status": status_spelling(&status), "input": {}, "metadata": metadata},
            }],
        })])
    }

    fn status_spelling(status: &crate::backend::ToolStatus) -> &'static str {
        use crate::backend::ToolStatus;
        match status {
            ToolStatus::Pending => "pending",
            ToolStatus::Running => "running",
            ToolStatus::Completed => "completed",
            ToolStatus::Error => "error",
            _ => "weird",
        }
    }

    fn tool_of(transcript: &SessionTranscript) -> &crate::backend::ToolCall {
        match &transcript.messages[0].parts[0] {
            Part::Tool(call) => call,
            other => panic!("expected a tool part: {other:?}"),
        }
    }

    /// The overlay's whole point: a running subagent part gets its child
    /// session id from the event stream, which is what ADR-0054's liveness and
    /// `execute`'s live rows read.
    #[test]
    fn a_progress_event_fills_a_running_tool_call() {
        let progress = new_progress();
        absorb(&progress.inner, &subagent_progress());
        let mut transcript = transcript_with_tool("subagent", crate::backend::ToolStatus::Running, json!({}));
        progress.apply("ses_parent", &mut transcript);
        assert_eq!(
            tool_of(&transcript).metadata.as_ref().unwrap()["sessionID"],
            "ses_child"
        );
    }

    /// A settled call keeps its durable metadata: cached progress is live-only,
    /// and an entry that outlives its terminal event (a disconnect dropped it)
    /// must never overwrite a finished call.
    #[test]
    fn a_settled_tool_call_is_never_overlaid() {
        let progress = new_progress();
        absorb(&progress.inner, &subagent_progress());
        let mut transcript = transcript_with_tool(
            "subagent",
            crate::backend::ToolStatus::Completed,
            json!({"sessionID": "ses_child", "status": "completed"}),
        );
        progress.apply("ses_parent", &mut transcript);
        let metadata = tool_of(&transcript).metadata.clone().unwrap();
        assert_eq!(metadata["status"], "completed");
    }

    /// The terminal events drop their call, so a later poll of a still-running
    /// part (an id the server reused — never, but the cache must not leak)
    /// stops contributing, and `session.idle` clears the session whole.
    #[test]
    fn terminal_and_idle_events_drop_entries() {
        let progress = new_progress();
        absorb(&progress.inner, &subagent_progress());
        assert!(progress.cached("ses_parent", "call_1").is_some());

        let idle = event("session.idle", json!({"sessionID": "ses_parent"}));
        absorb(&progress.inner, &idle);
        assert!(progress.cached("ses_parent", "call_1").is_none());

        absorb(&progress.inner, &subagent_progress());
        let success = event(
            "session.tool.success",
            json!({"sessionID": "ses_parent", "assistantMessageID": "msg_1", "id": "call_1"}),
        );
        absorb(&progress.inner, &success);
        assert!(progress.cached("ses_parent", "call_1").is_none());
    }

    /// Other sessions' progress never leaks into this transcript, and an
    /// unrelated event type is ignored.
    #[test]
    fn unrelated_events_and_sessions_are_ignored() {
        let progress = new_progress();
        absorb(&progress.inner, &subagent_progress());
        absorb(
            &progress.inner,
            &event(
                "session.tool.called",
                json!({"sessionID": "ses_parent", "id": "call_1", "metadata": {"sessionID": "ses_other"}}),
            ),
        );
        let mut transcript = transcript_with_tool("subagent", crate::backend::ToolStatus::Running, json!({}));
        progress.apply("ses_other", &mut transcript);
        assert!(
            tool_of(&transcript)
                .metadata
                .as_ref()
                .unwrap()
                .get("sessionID")
                .is_none(),
            "another session's cache must not overlay"
        );
    }

    /// Issue #1392: a durable `session.moved` event records one pending
    /// `(session_id, directory)` update, drained once by Session Sync.
    #[test]
    fn a_session_moved_event_becomes_a_pending_move() {
        let progress = new_progress();
        absorb(
            &progress.inner,
            &event(
                "session.moved",
                json!({
                    "sessionID": "ses_moved",
                    "location": {"directory": "/work/.worktrees/next"},
                    "projectID": "proj",
                }),
            ),
        );
        absorb(
            &progress.inner,
            &event("session.moved", json!({"sessionID": "ses_no_location"})),
        );
        assert_eq!(
            progress.take_moves(),
            vec![("ses_moved".to_string(), "/work/.worktrees/next".to_string())]
        );
        assert!(progress.take_moves().is_empty(), "the pending move drains once");
    }

    /// Issue #1392: a reader reconnect bumps the epoch exactly after the first
    /// connection ends.
    #[tokio::test]
    async fn reconnecting_the_event_stream_bumps_the_reconnect_epoch() {
        let server = crate::test_http::TestHttpServer::start().await;
        server.route_sequence(
            "GET",
            "/api/event",
            vec![
                crate::test_http::MockResponse::json(format!("data: {}\n\n", subagent_progress())),
                crate::test_http::MockResponse::json(format!("data: {}\n\n", subagent_progress())),
            ],
        );
        let transport = Transport::new(Some("opencode"), Some("secret"), server.base_url());
        transport.disable_env_proxy(Some("opencode"), Some("secret"));
        let epoch = Arc::new(AtomicU64::new(0));
        let progress = Progress::with_epoch(Arc::clone(&epoch));
        progress.ensure_started(&transport);

        let mut bumped = false;
        for _ in 0..300 {
            let requests = server
                .requests()
                .iter()
                .filter(|request| request.path == "/api/event")
                .count();
            if requests >= 2 && progress.reconnect_epoch() >= 1 {
                bumped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(bumped, "a stream reconnect bumps the epoch");
        let replacement = Progress::with_epoch(Arc::clone(&epoch));
        assert!(
            replacement.reconnect_epoch() >= 1,
            "a replacement strategy continues the shared monotonic epoch"
        );
    }

    /// Review on #1430: failed attempts before any event stream connection was
    /// established must not bump the epoch, or Session Sync would bypass its
    /// 30 s throttle on every poll while the server is down.
    #[tokio::test]
    async fn failed_initial_event_stream_attempts_do_not_bump_the_reconnect_epoch() {
        let server = crate::test_http::TestHttpServer::start().await;
        server.route("GET", "/api/event", 500, r#"{"error":"down"}"#);
        let transport = Transport::new(Some("opencode"), Some("secret"), server.base_url());
        transport.disable_env_proxy(Some("opencode"), Some("secret"));
        let progress = new_progress();
        progress.ensure_started(&transport);

        let mut attempts = 0;
        for _ in 0..300 {
            attempts = server
                .requests()
                .iter()
                .filter(|request| request.path == "/api/event")
                .count();
            if attempts >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(attempts >= 2, "the reader retried the failed connection");
        assert_eq!(
            progress.reconnect_epoch(),
            0,
            "failed attempts before the first established connection never bump the epoch"
        );
    }

    /// Review on #1430: dropping the strategy's progress cache closes an open
    /// event stream instead of leaving the old reader task alive forever.
    #[tokio::test]
    async fn dropping_progress_closes_an_open_event_stream() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (opened_tx, opened_rx) = tokio::sync::oneshot::channel();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let read = socket.read(&mut buf).await.unwrap_or(0);
                if read == 0 {
                    return;
                }
                request.extend_from_slice(&buf[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            socket.flush().await.unwrap();
            let _ = opened_tx.send(());
            let mut byte = [0u8; 1];
            let _ = socket.read(&mut byte).await;
            let _ = closed_tx.send(());
        });

        let transport = Transport::new(Some("opencode"), Some("secret"), format!("http://{addr}"));
        transport.disable_env_proxy(Some("opencode"), Some("secret"));
        let progress = new_progress();
        progress.ensure_started(&transport);
        tokio::time::timeout(Duration::from_secs(2), opened_rx)
            .await
            .expect("the event stream opened")
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        drop(progress);
        tokio::time::timeout(Duration::from_secs(2), closed_rx)
            .await
            .expect("dropping progress closes the open event stream")
            .unwrap();
    }

    /// End to end over a socket: the reader consumes a real SSE body (auth
    /// header included) and fills the cache.
    #[tokio::test]
    async fn the_event_stream_fills_the_cache_over_http() {
        let server = crate::test_http::TestHttpServer::start().await;
        server.route_raw(
            "GET",
            "/api/event",
            200,
            "text/event-stream",
            format!("data: {}\n\n: heartbeat\n\n", subagent_progress()),
        );
        let transport = Transport::new(Some("opencode"), Some("secret"), server.base_url());
        transport.disable_env_proxy(Some("opencode"), Some("secret"));
        let progress = new_progress();
        progress.ensure_started(&transport);

        let mut cached = None;
        for _ in 0..200 {
            if let Some(value) = progress.cached("ses_parent", "call_1") {
                cached = Some(value);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let cached = cached.expect("the stream's progress event reaches the cache");
        assert_eq!(cached["sessionID"], "ses_child");
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.path == "/api/event" && request.header("authorization").is_some()),
            "the event stream must carry Basic auth"
        );
    }
}
