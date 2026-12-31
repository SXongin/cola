use crate::bridge::EventSink;
use crate::feishu::Platform;
use crate::feishu::event::MessageReceiveEvent;
use crate::feishu::inbound::{self, Path};
use crate::feishu::message::{download_attachments, is_mentioned};
#[cfg(test)]
use crate::feishu::pbbp2::Routing;
use crate::feishu::pbbp2::{self, Frame};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;

mod dedupe;
mod liveness;
use self::dedupe::DedupeSet;
use self::liveness::{ConnectionLiveness, FrameOutcome, ReconnectGap, ReconnectState, STALE_EVENT_AGE_MS};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};
use tokio::time::{Duration, sleep};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::Instrument;

const MAX_RECONNECT_DELAY_SECS: u64 = 30;

/// A control write on the receive loop (ack / pong / card response / client
/// keepalive ping) must not park the loop forever on a half-dead socket whose
/// send buffer is full. The timeout surfaces as an error so `event_loop`
/// reconnects.
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Capacity of the receive-loop → writer queue. Every write is queued to the
/// spawned writer task, so the loop never awaits a socket write; a full queue
/// means the writer is stalled and the connection is torn down.
const WS_WRITE_QUEUE_CAP: usize = 64;
/// Proactive keepalive interval; a peer pong is the client's proof that the
/// outbound half of the connection actually reaches Feishu.
const PING_INTERVAL: Duration = Duration::from_secs(60);
/// A silent socket (no inbound frame at all) is caught here; this is the
/// last-resort bound, while the keepalive pong timeout catches a
/// connected-but-blackholed outbound path sooner.
const READ_TIMEOUT: Duration = Duration::from_secs(180);
/// Bound the lazy `bot/v3/info` read so a hung REST request can never stall a
/// mention-bearing event's handling.
const BOT_OPEN_ID_TIMEOUT: Duration = Duration::from_secs(3);
/// Bound each chat's ordered pre-processing backlog; a full queue tears the
/// connection down (the unacked event is forgotten from dedupe and Feishu
/// replays it) instead of retaining unbounded payloads.
const MESSAGE_QUEUE_CAP: usize = 64;
/// An idle per-chat preprocessing worker exits after this long, removing its
/// map entry so a long-lived connection does not retain one worker per chat.
const MESSAGE_WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Hard bound on one received binary frame's handling; the card-action ack
/// budget plus sync dispatch/queue work must always finish well inside it.
const FRAME_HANDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound the best-effort notice sent for a replayed stale message so a hung
/// REST request cannot leave one pending task per replay.
const STALE_REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// The reply sent for an `im.message.receive_v1` replayed past the 5-minute
/// window instead of dropping it silently.
const STALE_EVENT_NOTICE: &str = "⚠️ 这条消息到达时已超过 5 分钟，未自动处理。如需处理请重新发送。";

fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}
/// How long the WS loop waits for a card action's handler before answering
/// Feishu anyway. Feishu fails a card callback it does not hear back from
/// within 3 s, and 2 s leaves room for delivery while every legitimate handler
/// finishes in milliseconds. On expiry the handler keeps running; only its
/// final card update is forfeited (it must never hold the ack hostage).
///
/// `pub(crate)` because a callback's own store-write bound is derived from it
/// (`handler::CARD_STORE_BUDGET`, ADR-0089): the two must not drift apart.
pub(crate) const CARD_ACK_BUDGET: Duration = Duration::from_secs(2);

/// State the ws platform owns, folded out of the bridge core: event-id dedupe
/// (Feishu re-delivers at-least-once), cola's own open_id (needed to strip
/// the bot's own @mention from prompt text), and the card-action ack budget.
pub struct WsState {
    seen_event_ids: Mutex<DedupeSet>,
    bot_open_id: Mutex<Option<String>>,
    card_ack_budget: Duration,
    bot_open_id_timeout: Duration,
    stale_reply_timeout: Duration,
    ping_interval: Duration,
    ping_timeout: Duration,
    event_idle_timeout: Duration,
    message_queue_cap: usize,
    message_queues: Mutex<HashMap<String, ChatQueue>>,
    next_queue_id: std::sync::atomic::AtomicU64,
    reconnect: Mutex<ReconnectState>,
}

impl WsState {
    pub fn new() -> Self {
        Self::with_card_ack_budget(CARD_ACK_BUDGET)
    }

    /// The production budget unless a test shrinks it (a blocked handler must
    /// not stall the test for seconds).
    fn with_card_ack_budget(card_ack_budget: Duration) -> Self {
        Self {
            seen_event_ids: Mutex::new(DedupeSet::new(10_000)),
            bot_open_id: Mutex::new(None),
            card_ack_budget,
            bot_open_id_timeout: BOT_OPEN_ID_TIMEOUT,
            stale_reply_timeout: STALE_REPLY_TIMEOUT,
            ping_interval: PING_INTERVAL,
            ping_timeout: liveness::PING_TIMEOUT,
            event_idle_timeout: liveness::EVENT_IDLE_TIMEOUT,
            message_queue_cap: MESSAGE_QUEUE_CAP,
            message_queues: Mutex::new(HashMap::new()),
            next_queue_id: std::sync::atomic::AtomicU64::new(0),
            reconnect: Mutex::new(ReconnectState::default()),
        }
    }

    /// Forget a dedupe entry whose dispatch could not be queued.
    async fn forget_event_id(&self, event_id: Option<&str>) {
        if let Some(id) = event_id {
            self.seen_event_ids.lock().await.remove(id);
        }
    }

    /// Enqueue one message to its chat's persistent ordered preprocessing
    /// worker, spawning the worker on first use (or if a previous worker
    /// exited). The map lives in `WsState` so ordering survives reconnects;
    /// idle workers remove their own entry. Different chats run concurrently;
    /// messages in one chat are preprocessed in receipt order, then each
    /// delivery runs on its own task (ADR-0086). The bounded queue turns a
    /// stalled worker into a reconnect instead of unbounded retained payloads.
    async fn enqueue_message(
        self: &Arc<Self>,
        job: MessageJob,
        sink: &Arc<dyn EventSink>,
        feishu: &Arc<dyn Platform>,
    ) -> crate::error::Result<()> {
        let chat_id = job.msg_data.chat_id.clone();
        let mut job = Some(job);
        loop {
            // Hold the map lock through `try_send` so a worker's idle
            // cleanup (which removes under the same lock) can never race a
            // send into a channel about to be dropped.
            let send_result = {
                let mut queues = self.message_queues.lock().await;
                let stale = queues.get(&chat_id).is_none_or(|queue| queue.sender.is_closed());
                if stale {
                    queues.remove(&chat_id);
                    let id = self
                        .next_queue_id
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let (tx, mut rx) = mpsc::channel::<MessageJob>(self.message_queue_cap.max(1));
                    let worker_state = Arc::clone(self);
                    let worker_sink = Arc::clone(sink);
                    let worker_feishu = Arc::clone(feishu);
                    let worker_chat = chat_id.clone();
                    tokio::spawn(async move {
                        loop {
                            let job = match tokio::time::timeout(MESSAGE_WORKER_IDLE_TIMEOUT, rx.recv()).await
                            {
                                Ok(Some(job)) => job,
                                Ok(None) => {
                                    let mut queues = worker_state.message_queues.lock().await;
                                    if queues.get(&worker_chat).is_some_and(|queue| queue.id == id) {
                                        queues.remove(&worker_chat);
                                    }
                                    break;
                                }
                                Err(_) => {
                                    let mut queues = worker_state.message_queues.lock().await;
                                    let current =
                                        queues.get(&worker_chat).is_some_and(|queue| queue.id == id);
                                    if current && rx.is_empty() {
                                        queues.remove(&worker_chat);
                                        rx.close();
                                        break;
                                    }
                                    if !current {
                                        break;
                                    }
                                    drop(queues);
                                    continue;
                                }
                            };
                            process_message_job(job, &worker_sink, &worker_feishu, &worker_state).await;
                        }
                    });
                    queues.insert(chat_id.clone(), ChatQueue { id, sender: tx });
                }
                let sender = &queues.get(&chat_id).expect("queue just ensured").sender;
                sender.try_send(job.take().expect("job present"))
            };
            match send_result {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Closed(returned)) => {
                    // The worker died between the liveness check and the send.
                    job = Some(returned);
                    let mut queues = self.message_queues.lock().await;
                    if queues.get(&chat_id).is_some_and(|queue| queue.sender.is_closed()) {
                        queues.remove(&chat_id);
                    }
                }
                Err(mpsc::error::TrySendError::Full(_)) => {
                    return Err(crate::error::BridgeError::Feishu(format!(
                        "WS message queue full for chat {} (worker stalled)",
                        chat_id
                    )));
                }
            }
        }
    }

    /// cola's own Feishu open_id, fetched lazily once so @mentions of the bot
    /// can be recognised. `Ok(None)` means mention handling is disabled.
    async fn bot_open_id(&self, feishu: &Arc<dyn Platform>) -> Option<String> {
        {
            let cached = self.bot_open_id.lock().await;
            if cached.is_some() {
                return cached.clone();
            }
        }
        match tokio::time::timeout(self.bot_open_id_timeout, feishu.bot_open_id()).await {
            Ok(Ok(id)) => {
                tracing::info!("bot open_id: {}", id);
                *self.bot_open_id.lock().await = Some(id.clone());
                Some(id)
            }
            Ok(Err(e)) => {
                tracing::warn!("failed to fetch bot open_id, mention handling disabled: {}", e);
                None
            }
            Err(_) => {
                tracing::warn!(
                    "fetching bot open_id timed out after {}s, mention handling disabled",
                    self.bot_open_id_timeout.as_secs()
                );
                None
            }
        }
    }
}

impl Default for WsState {
    fn default() -> Self {
        Self::new()
    }
}

/// The reply headers for an event response: echo the request's headers and
/// append `biz_rt` (processing time ms), matching the Lark SDK.
fn reply_headers(request: &Frame) -> Vec<(&str, &str)> {
    let mut headers: Vec<(&str, &str)> = request
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    headers.push(("biz_rt", "1"));
    headers
}

/// Build a response frame for a received card action. Echoes the request
/// frame's fields (seq_id, log_id, service, method, headers, payload_*)
/// and sets the payload to the ack JSON, matching the Lark SDK's Response
/// format: {"code":200,"headers":null,"data":"<base64>"}.
fn build_response_frame(
    request: &Frame,
    result: Option<&crate::bridge::handler::CardActionResult>,
) -> Vec<u8> {
    use base64::Engine;

    // CardActionTriggerResponse: optionally show a Toast and/or update the card
    // with the result. Format: {"toast":{...},"card":{"type":"raw","data":{card json}}}
    let rsp_json = if let Some(result) = result {
        let mut obj = serde_json::json!({});
        if let Some(toast) = &result.toast {
            obj["toast"] = serde_json::json!({ "type": "success", "content": toast });
        }
        if let Some(card) = &result.card {
            obj["card"] = serde_json::json!({ "type": "raw", "data": card });
        }
        obj.to_string()
    } else {
        "{}".to_string()
    };
    // Response: {"code":200,"headers":null,"data":"<base64 of rsp>"}
    let data_b64 = base64::engine::general_purpose::STANDARD.encode(rsp_json.as_bytes());
    let payload = format!(r#"{{"code":200,"headers":null,"data":"{}"}}"#, data_b64);

    pbbp2::encode(&request.routing, &reply_headers(request), payload.as_bytes())
}

/// One string field of a card-action payload, `-` when absent. The click log
/// names the action and its subject without dumping form contents — those are
/// the user's answers.
fn card_action_field<'a>(value: &'a serde_json::Value, key: &str) -> &'a str {
    value.get(key).and_then(|v| v.as_str()).unwrap_or("-")
}

/// The receipt line one card click logs: the verb, its subject, the card the
/// click landed on and who clicked. Ids only, never form values. The card's own
/// message id is what a deferred Location Form withdraws (issue #1254), so it
/// must be recoverable from a user's report.
/// Redact user-entered form/answer fields before the debug card-action dump.
fn redacted_card_action_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(key, value)| match key.as_str() {
                "answer" | "form_value" => (key.clone(), serde_json::Value::String("<redacted>".to_string())),
                _ => (key.clone(), redacted_card_action_value(value)),
            })
            .collect(),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(redacted_card_action_value).collect())
        }
        other => other.clone(),
    }
}

fn card_action_receipt(value: &serde_json::Value) -> String {
    format!(
        "action={} reply={} request_id={} message_id={} principal={}",
        card_action_field(value, "action"),
        card_action_field(value, "reply"),
        card_action_field(value, "request_id"),
        card_action_field(value, "open_message_id"),
        card_action_field(value, "operator_open_id"),
    )
}

/// Build the ack frame Feishu requires for EVERY ordinary event (message
/// receive, bot added, ...). The Lark SDK sends this after handling each
/// `MessageTypeEvent`; without it Feishu re-delivers the event forever and
/// eventually stops pushing new ones. Same routing echo as the card response,
/// but the payload data is null (no card to update).
fn build_event_ack_frame(request: &Frame) -> Vec<u8> {
    pbbp2::encode(
        &request.routing,
        &reply_headers(request),
        br#"{"code":200,"headers":null,"data":null}"#,
    )
}

// --- WebSocket event loop ---

pub async fn event_loop(
    sink: &Arc<dyn EventSink>,
    feishu: &Arc<dyn Platform>,
    state: &Arc<WsState>,
) -> crate::error::Result<()> {
    let mut attempt = 0;
    loop {
        let result = connect_and_listen(sink, feishu, state).await;
        if state.take_connection_live().await {
            attempt = 0;
        }
        match result {
            Ok(()) => tracing::info!("WebSocket closed cleanly, reconnecting..."),
            Err(e) => tracing::warn!("WebSocket error: {}, reconnecting...", e),
        }
        let delay = (2u64.pow(attempt.min(5))).min(MAX_RECONNECT_DELAY_SECS);
        tracing::info!("Reconnecting in {}s (attempt {})", delay, attempt + 1);
        sleep(Duration::from_secs(delay)).await;
        attempt += 1;
    }
}

async fn connect_and_listen(
    sink: &Arc<dyn EventSink>,
    feishu: &Arc<dyn Platform>,
    state: &Arc<WsState>,
) -> crate::error::Result<()> {
    let ws_url = feishu.get_ws_endpoint().await?;
    let service_id = ws_service_id(&ws_url);
    tracing::info!("WS endpoint resolved");
    let (ws_stream, _) = connect_async(&ws_url)
        .await
        .map_err(|e| crate::error::BridgeError::Feishu(format!("WS connect failed: {}", e)))?;
    tracing::info!("Connected to Feishu WebSocket");
    state.note_connected(now_ms(), tokio::time::Instant::now()).await;
    // A reconnect may mean the REST path is back too: attempt the Pending Card
    // Updates at once (ADR-0067), ignoring their backoff. REST and WS
    // reachability are independent, so neither trigger alone suffices. Spawned,
    // not awaited: a slow or hung retry must not delay event processing.
    let drain_feishu = Arc::clone(feishu);
    tokio::spawn(async move {
        drain_feishu.delivery().drain_pending_card_updates(true).await;
    });
    let result = handle_connection(ws_stream, service_id, sink, feishu, state).await;
    state.note_disconnected().await;
    result
}

/// The `service_id` query parameter Feishu puts on the WS endpoint URL. Client
/// keepalive pings must carry it: Feishu routes control frames by service and
/// does not answer a ping sent with service 0.
fn ws_service_id(ws_url: &str) -> i32 {
    url::Url::parse(ws_url)
        .ok()
        .and_then(|url| {
            url.query_pairs()
                .find(|(key, _)| key == "service_id")
                .and_then(|(_, value)| value.parse().ok())
        })
        .unwrap_or(0)
}

/// The spawned receive-path step for one message: admit it (ADR-0035 — the
/// Principal is resolved BEFORE anything else happens), then hydrate the view's
/// one deferred read (a **Merged Forward**'s tree or a forwarded card's rendered
/// body), download its attachments and deliver the `Direct` render. Split out so
/// the gate-before-fetch order is directly testable: a denied message must never
/// fetch its file, its card view, or its forward tree. A system notice never
/// reaches either step — no prompt text and no reply (ADR-0131 §3).
///
/// The pre-hydration strip happened in `handle_binary_frame` for the text the
/// gate reads; hydration replaces those blocks (card prose or transcript), so
/// the same mention metadata is applied again before the final render.
async fn deliver_message(
    sink: &dyn EventSink,
    feishu: &Arc<dyn Platform>,
    mut incoming: crate::bridge::IncomingMessage,
    mentions: &[crate::feishu::event::Mention],
    bot_open_id: &str,
) {
    if incoming
        .view
        .as_ref()
        .is_some_and(|view| view.origin == inbound::Origin::Ignored)
    {
        return;
    }
    if !sink.admit(&incoming).await {
        return;
    }
    let Some(view) = incoming.view.as_mut() else {
        sink.handle_message(incoming).await;
        return;
    };
    // The direct path's longest read is the forward fetch; the per-type budget
    // inside `hydrate` caps a card view at its own 500 ms.
    inbound::hydrate(
        feishu,
        view,
        &incoming.message_id,
        None,
        tokio::time::Instant::now() + inbound::FORWARD_FETCH_BUDGET,
    )
    .await;
    // Hydration replaced the blocks (card prose or transcript), so apply the
    // message's mention names to the final view before it reaches the prompt.
    view.strip_mentions(mentions, bot_open_id);
    let rendered = inbound::render(view, Path::Direct);
    incoming.text = rendered.text;
    let attachments =
        download_attachments(feishu, &incoming.message_id, &rendered.images, &rendered.files).await;
    incoming.images = attachments.images;
    incoming.files = attachments.files;
    incoming.omitted = attachments.omitted;
    sink.handle_message(incoming).await;
}

/// Send one WS message within [`WS_WRITE_TIMEOUT`]. A timed-out write returns
/// an error so the writer task exits and `handle_connection` reconnects
/// instead of wedging on a half-dead socket with a full send buffer.
async fn send_ws_bounded<S>(
    sink: &mut S,
    message: tokio_tungstenite::tungstenite::Message,
    what: &str,
) -> crate::error::Result<()>
where
    S: futures_util::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Unpin,
{
    match tokio::time::timeout(WS_WRITE_TIMEOUT, sink.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(crate::error::BridgeError::Feishu(format!(
            "WS {} send failed: {}",
            what, e
        ))),
        Err(_) => Err(crate::error::BridgeError::Feishu(format!(
            "WS {} send timed out after {}s",
            what,
            WS_WRITE_TIMEOUT.as_secs()
        ))),
    }
}

/// The receive loop's handle to the spawned WS writer task. Queueing never
/// awaits the socket, so a blocked write cannot park frame reading; a full
/// queue means the writer is stalled and the connection must reconnect.
#[derive(Clone)]
struct WsWriter {
    tx: mpsc::Sender<tokio_tungstenite::tungstenite::Message>,
}

impl WsWriter {
    fn queue(
        &self,
        message: tokio_tungstenite::tungstenite::Message,
        what: &str,
    ) -> crate::error::Result<()> {
        self.tx.try_send(message).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => {
                crate::error::BridgeError::Feishu(format!("WS {} queue full (writer stalled)", what))
            }
            mpsc::error::TrySendError::Closed(_) => {
                crate::error::BridgeError::Feishu(format!("WS {} writer closed", what))
            }
        })
    }

    /// Queue an event ack; the spawned writer performs the socket write.
    fn event_ack(&self, frame: &Frame) -> crate::error::Result<()> {
        let ack_bytes = build_event_ack_frame(frame);
        self.queue(
            tokio_tungstenite::tungstenite::Message::Binary(ack_bytes.into()),
            "event ack",
        )
    }
}

enum ConnectionStep {
    Continue,
    Closed,
}

/// Handle one select result from the WS stream: read timeout, server close,
/// read error, or a decoded frame. The frame path queues acks/pongs through the
/// writer and dispatches messages to their chat worker without awaiting a
/// socket write.
async fn handle_next_frame(
    msg: Result<
        Option<Result<tokio_tungstenite::tungstenite::Message, tokio_tungstenite::tungstenite::Error>>,
        tokio::time::error::Elapsed,
    >,
    writer: &WsWriter,
    sink: &Arc<dyn EventSink>,
    feishu: &Arc<dyn Platform>,
    state: &Arc<WsState>,
    liveness: &mut ConnectionLiveness,
) -> crate::error::Result<ConnectionStep> {
    let msg = match msg {
        Err(_) => {
            // No frame at all for READ_TIMEOUT — the connection is half-dead
            // (TCP still ESTAB but server silent). Tear it down so event_loop
            // reconnects; otherwise cola wedges forever and stops receiving new
            // messages.
            tracing::warn!("WS read timeout after {}s, reconnecting", READ_TIMEOUT.as_secs());
            return Err(crate::error::BridgeError::Feishu(format!(
                "WS read timeout after {}s",
                READ_TIMEOUT.as_secs()
            )));
        }
        Ok(None) => {
            tracing::info!("WebSocket closed by server");
            return Ok(ConnectionStep::Closed);
        }
        Ok(Some(Err(e))) => {
            return Err(crate::error::BridgeError::Feishu(format!(
                "WebSocket error: {}",
                e
            )));
        }
        Ok(Some(Ok(msg))) => msg,
    };
    match msg {
        tokio_tungstenite::tungstenite::Message::Binary(data) => {
            let outcome = match tokio::time::timeout(
                FRAME_HANDLE_TIMEOUT,
                handle_binary_frame(&data, writer, sink, feishu, state),
            )
            .await
            {
                Ok(Ok(outcome)) => outcome,
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(crate::error::BridgeError::Feishu(format!(
                        "WS frame handling timed out after {}s",
                        FRAME_HANDLE_TIMEOUT.as_secs()
                    )));
                }
            };
            let healthy = outcome.peer_pong || outcome.event;
            let is_event = outcome.event;
            let now = tokio::time::Instant::now();
            liveness.observe(outcome, now);
            if healthy {
                state.note_live(now, is_event).await;
            }
            Ok(ConnectionStep::Continue)
        }
        tokio_tungstenite::tungstenite::Message::Ping(data) => {
            writer.queue(
                tokio_tungstenite::tungstenite::Message::Pong(data),
                "protocol pong",
            )?;
            Ok(ConnectionStep::Continue)
        }
        tokio_tungstenite::tungstenite::Message::Close(_) => {
            tracing::info!("WebSocket closed by server");
            Ok(ConnectionStep::Closed)
        }
        _ => Ok(ConnectionStep::Continue),
    }
}

fn writer_failure(
    res: Result<crate::error::Result<()>, tokio::task::JoinError>,
) -> crate::error::BridgeError {
    match res {
        Ok(Ok(())) => crate::error::BridgeError::Feishu("WS writer stopped unexpectedly".to_string()),
        Ok(Err(e)) => e,
        Err(e) => crate::error::BridgeError::Feishu(format!("WS writer task failed: {}", e)),
    }
}

async fn handle_connection(
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    service_id: i32,
    sink: &Arc<dyn EventSink>,
    feishu: &Arc<dyn Platform>,
    state: &Arc<WsState>,
) -> crate::error::Result<()> {
    // Proactive keepalive: send a control ping immediately and then
    // periodically (mirroring the Lark SDK's pingLoop), carrying the endpoint's
    // service id so Feishu answers it with a pong. A peer pong proves the
    // outbound half.
    let mut ping_ticker = tokio::time::interval(state.ping_interval);
    ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut liveness = ConnectionLiveness::new(
        tokio::time::Instant::now(),
        state.ping_timeout,
        state.event_idle_timeout,
    );

    let (mut sink_half, mut stream) = ws.split();
    let (tx, mut rx) = mpsc::channel::<tokio_tungstenite::tungstenite::Message>(WS_WRITE_QUEUE_CAP);
    let writer = WsWriter { tx };
    let mut writer_task = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            send_ws_bounded(&mut sink_half, message, "frame").await?;
        }
        Ok::<(), crate::error::BridgeError>(())
    });

    let result = async {
        loop {
            tokio::select! {
                _ = ping_ticker.tick() => {
                    let now = tokio::time::Instant::now();
                    liveness.check(now)?;
                    writer.queue(
                        tokio_tungstenite::tungstenite::Message::Binary(pbbp2::ping(service_id).into()),
                        "keepalive ping",
                    )?;
                }
                msg = tokio::time::timeout(READ_TIMEOUT, stream.next()) => {
                    match handle_next_frame(
                        msg,
                        &writer,
                        sink,
                        feishu,
                        state,
                        &mut liveness,
                    )
                    .await?
                    {
                        ConnectionStep::Continue => {}
                        ConnectionStep::Closed => return Ok(()),
                    }
                }
                res = &mut writer_task => {
                    return Err(writer_failure(res));
                }
            }
        }
    }
    .await;
    writer_task.abort();
    result
}

fn decode_card_action_name(name: &str) -> Option<serde_json::Value> {
    let parts: Vec<&str> = name.split('|').collect();
    decode_nav_name(&parts).or_else(|| decode_question_name(&parts))
}

/// Name-only routing for the search/browse cards: the button `name` carries
/// the destination when the callback did not deliver `action.value`.
fn decode_nav_name(parts: &[&str]) -> Option<serde_json::Value> {
    match parts {
        ["switchsearch", chat, thread, rest @ ..] => Some(serde_json::json!({
            "action": "switch",
            "op": "search",
            "chat_id": chat,
            "thread_id": thread,
            "scope": rest.first().copied().unwrap_or(""),
        })),
        ["dirsearch" | "subsearch" | "skillsearch", chat, thread] => {
            let action = match parts[0] {
                "dirsearch" => "dir",
                "subsearch" => "sub",
                _ => "skill",
            };
            Some(serde_json::json!({
                "action": action,
                "op": "search",
                "chat_id": chat,
                "thread_id": thread,
            }))
        }
        ["browsego" | "browsepick" | "browsefilter", chat, thread] => {
            let op = match parts[0] {
                "browsego" => "go",
                "browsepick" => "pick",
                _ => "filter",
            };
            Some(serde_json::json!({
                "action": "dir",
                "view": "browse",
                "op": op,
                "chat_id": chat,
                "thread_id": thread,
            }))
        }
        _ => None,
    }
}

/// Name-only routing for the question form submits: each name encodes its
/// routing so a value-less callback can rebuild it (the directory stays out
/// of the name under Feishu's 100-char cap and is re-resolved by the handler).
fn decode_question_name(parts: &[&str]) -> Option<serde_json::Value> {
    match parts {
        ["submitm", req, ses, qi, rest @ ..] if rest.len() <= 1 => {
            let mut val = serde_json::json!({
                "action": "question",
                "reply": "custom",
                "request_id": req,
                "session_id": ses,
                "question_index": qi.parse::<u64>().ok()?,
            });
            if let Some(dir) = rest.first() {
                val["directory"] = serde_json::Value::String((*dir).to_string());
            }
            Some(val)
        }
        ["open", req, ses, qi, rest @ ..] if rest.len() <= 1 => {
            let mut val = serde_json::json!({
                "action": "question",
                "reply": "open",
                "request_id": req,
                "session_id": ses,
                "question_index": qi.parse::<u64>().ok()?,
            });
            if let Some(from) = rest.first().and_then(|f| f.parse::<u64>().ok()) {
                val["from_index"] = serde_json::Value::from(from);
            }
            Some(val)
        }
        ["opage", req, ses, qi, page, rest @ ..] if rest.len() <= 1 => {
            let mut val = serde_json::json!({
                "action": "question",
                "reply": "option_page",
                "request_id": req,
                "session_id": ses,
                "question_index": qi.parse::<u64>().ok()?,
                "option_page": page.parse::<u64>().ok()?,
            });
            if let Some(from) = rest.first().and_then(|f| f.parse::<u64>().ok()) {
                val["from_index"] = serde_json::Value::from(from);
            }
            Some(val)
        }
        ["submit", req, ses, qi, rest @ ..] if rest.len() <= 1 => {
            let mut val = serde_json::json!({
                "action": "question",
                "reply": "answer",
                "request_id": req,
                "session_id": ses,
                "question_index": qi.parse::<u64>().ok()?,
            });
            if let Some(dir) = rest.first() {
                val["directory"] = serde_json::Value::String((*dir).to_string());
            }
            Some(val)
        }
        ["submitb", req, ses, from, rest @ ..] if rest.len() <= 1 => {
            let mut val = serde_json::json!({
                "action": "question",
                "reply": "submit",
                "request_id": req,
                "session_id": ses,
                "from_index": from.parse::<u64>().ok()?,
            });
            if let Some(dir) = rest.first() {
                val["directory"] = serde_json::Value::String((*dir).to_string());
            }
            Some(val)
        }
        _ => None,
    }
}

/// Extract the `event.action.value` from a `card.action.trigger` payload, and
/// normalize the two non-button component shapes into the standard value cola's
/// handler expects:
/// - folding button groups / dropdowns deliver the chosen option as a string
///   (`action.option`, encoded "qi|label" by the card) → decoded into
///   `question_index` + `answer`;
/// - form containers deliver their inputs as `action.form_value` → the first
///   non-empty input value becomes `answer` (the typed custom answer).
///
/// It also threads the callback context (the card's message id, the clicking
/// Chat/Topic and the clicking user's identity — the Principal) into the
/// value. `pub(crate)` so the bridge tests can drive the real callback shape
/// through `handle_card_action`.
pub(crate) fn extract_card_action_value(payload: &[u8]) -> Option<serde_json::Value> {
    let v = serde_json::from_slice::<serde_json::Value>(payload).ok()?;
    let a = v.get("event")?.get("action")?;
    let mut val = match a.get("value").cloned() {
        Some(value) => value,
        None => decode_card_action_name(a.get("name").and_then(|n| n.as_str())?)?,
    };
    if let Some(opt) = a.get("option").and_then(|o| o.as_str()) {
        // "qi|label" from an overflow/select option. Question cards no longer
        // emit an `overflow` (#1280); this stays for cards already sent.
        if let Some((qi, label)) = opt.split_once('|') {
            if let Ok(qi_num) = qi.parse::<u64>() {
                val["question_index"] = serde_json::Value::from(qi_num);
            }
            val["answer"] = serde_json::Value::String(label.to_string());
        }
    }
    if let Some(fv) = a.get("form_value").and_then(|f| f.as_object()) {
        let is_switch = matches!(
            val.get("reply").and_then(|v| v.as_str()),
            Some("open" | "option_page")
        );
        // A switch carries the open question's typed draft, keyed by the input's
        // name (`custom_<index>`) so the handler files it under the right
        // question. It is forwarded verbatim — including an EMPTY box, which is
        // how the Host clears a draft — so it must not go through the
        // first-non-empty `answer` mapping below.
        if is_switch {
            val["form_value"] = serde_json::Value::Object(fv.clone());
        } else if val.get("answer").is_none() {
            // Typed custom answer: first non-empty input value. A value that
            // already carries an answer (an option click) keeps it: the click's
            // own answer is what the Host chose, and the draft beside it is
            // just the box's text — never let it overwrite the choice.
            for (_, v) in fv {
                if let Some(s) = v.as_str()
                    && !s.is_empty()
                {
                    val["answer"] = serde_json::Value::String(s.to_string());
                    break;
                }
            }
            // A single-string custom submit with an empty box is an explicit
            // empty answer (valid for a required string with no minLength).
            if val.get("answer").is_none()
                && val.get("reply").and_then(serde_json::Value::as_str) == Some("answer")
            {
                let index = val
                    .get("question_index")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                if let Some(s) = fv.get(&format!("custom_{index}")).and_then(|v| v.as_str()) {
                    val["answer"] = serde_json::Value::String(s.to_string());
                }
            }
        }
        // The blank bottom submit can carry typed text (including an empty box
        // that cleared a prefilled default); keep the keyed input so the
        // handler can absorb the exact field edit instead of falling back to
        // the snapshot's unanswered default.
        if val.get("reply").and_then(|v| v.as_str()) == Some("submit") {
            val["form_value"] = serde_json::Value::Object(fv.clone());
        }
        // `/switch` / `/dir` / `/sub` / `/skill` card search: the typed keyword
        // from the search input.
        let is_search = val.get("op").and_then(|v| v.as_str()) == Some("search")
            && matches!(
                val.get("action").and_then(|v| v.as_str()),
                Some("switch" | "dir" | "sub" | "skill")
            );
        if is_search && let Some(s) = fv.get("search").and_then(|v| v.as_str()) {
            val["keyword"] = serde_json::Value::String(s.to_string());
        }
        // `/dir` browse form (ADR-0078): 前往/选择 carry the typed path,
        // 过滤 the typed child filter.
        if val.get("view").and_then(|v| v.as_str()) == Some("browse") {
            match val.get("op").and_then(|v| v.as_str()) {
                Some("go" | "pick") => {
                    if let Some(s) = fv.get("path").and_then(|v| v.as_str()) {
                        val["path"] = serde_json::Value::String(s.to_string());
                    }
                }
                Some("filter") => {
                    if let Some(s) = fv.get("filter").and_then(|v| v.as_str()) {
                        val["keyword"] = serde_json::Value::String(s.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    // The card's own message id. In the schema 2.0 callback it lives on
    // `event.context.open_message_id`; older shapes carried it on the action
    // object. `/topic --adopt`'s card button needs it to `reply_in_thread` off
    // the card and create the topic (ADR-0016); without it there is no message
    // inside the new topic to anchor fallback cards on.
    let open_message_id = v
        .get("event")
        .and_then(|e| e.get("context"))
        .and_then(|c| c.get("open_message_id"))
        .and_then(|m| m.as_str())
        .or_else(|| a.get("open_message_id").and_then(|m| m.as_str()));
    if let Some(open_message_id) = open_message_id {
        val["open_message_id"] = serde_json::Value::String(open_message_id.to_string());
    }
    // A payload-supplied `open_chat_id` is untrusted: drop it before the
    // trusted callback source below inserts one, so a button value can never
    // spoof where the click happened (the bridge routes user activity by it).
    // `open_message_id` keeps its historical pass-through behavior.
    if let Some(object) = val.as_object_mut() {
        object.remove("open_chat_id");
    }
    // Where the click happened. In the schema 2.0 callback it lives on
    // `event.context.open_chat_id`; older shapes carried it on the action
    // object. The bridge counts a click as user activity in that Chat/Topic
    // (ADR-0043 amendment), and permission/question button payloads carry no
    // `chat_id` of their own — without this the click would not count.
    let open_chat_id = v
        .get("event")
        .and_then(|e| e.get("context"))
        .and_then(|c| c.get("open_chat_id"))
        .and_then(|m| m.as_str())
        .or_else(|| a.get("open_chat_id").and_then(|m| m.as_str()));
    if let Some(open_chat_id) = open_chat_id {
        val["open_chat_id"] = serde_json::Value::String(open_chat_id.to_string());
    }
    // The clicking user's identity (ADR-0035): the bridge gates every card
    // action on it, so thread it into the value. The callback carries it on
    // `event.operator.open_id`; a payload without one stays identity-less and
    // the gate refuses it (fail closed).
    let operator_open_id = v
        .get("event")
        .and_then(|e| e.get("operator"))
        .and_then(|o| o.get("open_id"))
        .and_then(|m| m.as_str());
    if let Some(open_id) = operator_open_id {
        val["operator_open_id"] = serde_json::Value::String(open_id.to_string());
    }
    Some(val)
}

/// What a WS frame needs from the connection handler, decided purely (no socket
/// I/O). The handler maps each outcome to the actual writes/reads.
pub enum FrameAction {
    /// Answer the server's heartbeat ping with a pong.
    Pong,
    /// The server answered cola's own keepalive ping — the one application
    /// proof that the outbound half of the connection reaches Feishu.
    PongReceived,
    /// Send the plain event ack (deduped / unparseable / non-message
    /// event) — Feishu re-delivers unacked events forever, so even a skipped
    /// event must be acked.
    Ack,
    /// Ack, log sender + preview, and tell the user the replayed message
    /// arrived past the 5-minute processing window.
    StaleMessage {
        event: Box<MessageReceiveEvent>,
        age_ms: i64,
    },
    /// Ack, then dispatch a `im.message.receive_v1` to the bridge.
    Message(Box<MessageReceiveEvent>),
    /// Dispatch a `card.action.trigger`; the ack's payload carries the sink
    /// result (built by the caller, which owns the socket).
    CardAction(serde_json::Value),
    /// Nothing to send (control/card/unknown frame types).
    None,
}

/// The pure per-frame decision: dedupe by event id, the 5-minute age filter,
/// type dispatch, a single typed parse, and the what-to-ack / what-to-dispatch
/// call. Everything except the socket reads/writes.
///
/// `seen` is the (bounded) dedupe set; `bot_open_id` lets the message parse
/// strip the bot's own @mention placeholder.
fn process_frame(frame: &Frame, seen: &mut DedupeSet, recent_gaps: &[ReconnectGap]) -> FrameAction {
    let msg_type = frame.headers.get("type").map(|s| s.as_str()).unwrap_or("unknown");
    match msg_type {
        "ping" => FrameAction::Pong,
        "pong" => FrameAction::PongReceived,
        "event" => {
            let payload = &frame.payload;
            // Single typed parse of the event header: type routing first.
            let Ok(v) = serde_json::from_slice::<serde_json::Value>(payload) else {
                // Unparseable event — still ack, so it stops being re-delivered.
                return FrameAction::Ack;
            };
            let event_type = v
                .get("header")
                .and_then(|h| h.get("event_type"))
                .and_then(|t| t.as_str())
                .unwrap_or_default();

            if event_type == "im.message.receive_v1" {
                // Dedup by event_id from the JSON payload (stable across retries).
                let event_id = v
                    .get("header")
                    .and_then(|h| h.get("event_id"))
                    .and_then(|e| e.as_str())
                    .map(|s| s.to_string());
                if let Some(ref eid) = event_id
                    && seen.check_and_insert(eid)
                {
                    tracing::info!("Deduped event_id={}", &eid[..eid.len().min(30)]);
                    return FrameAction::Ack;
                }
                // One typed parse — never re-parse the raw payload later, so
                // a stale event can still be logged and answered with its
                // sender and text preview instead of vanishing.
                let Ok(event) = serde_json::from_slice::<MessageReceiveEvent>(payload) else {
                    return FrameAction::Ack;
                };
                // Replayed past the 5-minute processing window (Feishu retries
                // an unacked event ~315s after it was created). Ack it so it
                // stops re-delivering, but report the drop instead of losing
                // the user's message silently. An event created while we were
                // in a known short reconnect gap is our own lost window, not an
                // old command: deliver it instead.
                let now_ms = now_ms();
                let create_time_ms = v
                    .get("header")
                    .and_then(|h| h.get("create_time"))
                    .and_then(|c| c.as_str())
                    .and_then(|s| s.parse::<i64>().ok());
                if let Some(create_time_ms) = create_time_ms
                    && now_ms.saturating_sub(create_time_ms) > STALE_EVENT_AGE_MS
                {
                    let age_ms = now_ms - create_time_ms;
                    if recent_gaps.iter().any(|gap| gap.covers_replay(create_time_ms)) {
                        tracing::info!(
                            "Recovered replayed event from reconnect gap (age={}s)",
                            age_ms / 1000
                        );
                    } else {
                        return FrameAction::StaleMessage {
                            event: Box::new(event),
                            age_ms,
                        };
                    }
                }
                FrameAction::Message(Box::new(event))
            } else if event_type == "card.action.trigger" {
                match extract_card_action_value(payload) {
                    Some(value) => FrameAction::CardAction(value),
                    None => FrameAction::Ack,
                }
            } else {
                // Any other event type (bot added, message recalled, ...) still
                // needs an ack, otherwise Feishu re-delivers it forever.
                FrameAction::Ack
            }
        }
        _ => FrameAction::None,
    }
}

/// A replayed event past the 5-minute processing window is acked but not
/// dispatched. It must not vanish: resolve the sender through the Principal
/// gate (ADR-0035) before any reply, log under the message span (ADR-0048),
/// then tell the user on Feishu — bounded, so a hung request cannot leave a
/// pending task behind.
fn handle_stale_message(
    event: MessageReceiveEvent,
    age_ms: i64,
    feishu: &Arc<dyn Platform>,
    sink: &Arc<dyn EventSink>,
    reply_timeout: Duration,
) {
    let Some(event_data) = event.event else {
        return;
    };
    let sender = event_data
        .sender
        .as_ref()
        .and_then(|s| s.sender_id.as_ref())
        .and_then(|i| i.open_id.clone());
    let Some(msg_data) = event_data.message else {
        return;
    };
    let view = inbound::read_payload(&msg_data.message_type, &msg_data.content);
    // ADR-0131 §3: a system notice is not user content and must not trigger a
    // reply, even when it is a stale replay.
    if view.origin == inbound::Origin::Ignored {
        return;
    }
    let text = inbound::render(&view, Path::Direct).text;
    let preview: String = text.chars().take(50).collect();
    let sender_label = sender.clone().unwrap_or_else(|| "-".to_string());
    let span = crate::bridge::span::message(&crate::config::ThreadKey::from_message(
        &msg_data.chat_id,
        msg_data.thread_id.as_deref(),
    ));
    let feishu = Arc::clone(feishu);
    let sink = Arc::clone(sink);
    let message_id = msg_data.message_id.clone();
    let incoming = crate::bridge::IncomingMessage {
        message_id: message_id.clone(),
        chat_id: msg_data.chat_id,
        chat_type: msg_data.chat_type,
        thread_id: msg_data.thread_id,
        parent_id: msg_data.parent_id,
        // The stale replay is never processed as a message: pass neutral
        // text to the Admission gate so a `/claim` command cannot mutate the
        // Host claim from a replay, while the Principal check still runs.
        text: String::new(),
        view: None,
        images: Vec::new(),
        files: Vec::new(),
        omitted: Vec::new(),
        requester_open_id: sender,
    };
    tokio::spawn(
        async move {
            tracing::warn!(
                "Skipping old event (age={}s): sender={} message_id={} text={}",
                age_ms / 1000,
                sender_label,
                message_id,
                preview
            );
            // ADR-0035: resolve the Principal before acting. A denial/claim
            // is already answered by the gate; never send the stale notice on
            // top of it. Bound the gate too, since its refusal reply is REST.
            let admitted = match tokio::time::timeout(reply_timeout, sink.admit(&incoming)).await {
                Ok(admitted) => admitted,
                Err(_) => {
                    tracing::warn!(
                        "stale message admission timed out after {}s for {}",
                        reply_timeout.as_secs(),
                        message_id
                    );
                    return;
                }
            };
            if !admitted {
                return;
            }
            match tokio::time::timeout(reply_timeout, feishu.reply_text(&message_id, STALE_EVENT_NOTICE))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    tracing::warn!("stale message notice failed for {}: {}", message_id, e)
                }
                Err(_) => tracing::warn!(
                    "stale message notice timed out after {}s for {}",
                    reply_timeout.as_secs(),
                    message_id
                ),
            }
        }
        .instrument(span),
    );
}

/// One received `im.message.receive_v1`, queued to its chat's ordered worker.
struct MessageJob {
    msg_data: crate::feishu::event::MessageData,
    event_id: Option<String>,
    sender_open_id: Option<String>,
    payload: Vec<u8>,
}

/// One chat's persistent preprocessing queue entry.
struct ChatQueue {
    id: u64,
    sender: mpsc::Sender<MessageJob>,
}

/// Process one message job inside its inbound message span. A chat's worker
/// calls this sequentially, so a stalled mention lookup cannot let a later
/// message in the same chat overtake it and reverse prompt order.
async fn process_message_job(
    job: MessageJob,
    sink: &Arc<dyn EventSink>,
    feishu: &Arc<dyn Platform>,
    state: &Arc<WsState>,
) {
    let MessageJob {
        msg_data,
        event_id,
        sender_open_id,
        payload,
    } = job;
    // ADR-0048: the inbound message path enters its chat/topic span at
    // receipt. No Session exists yet, so the span carries only those fields —
    // a lobby message records no topic, its thread id is its chat id — and the
    // Turn's own span nests under it once a Session is chosen.
    let span = crate::bridge::span::message(&crate::config::ThreadKey::from_message(
        &msg_data.chat_id,
        msg_data.thread_id.as_deref(),
    ));
    let deliver_span = span.clone();
    async move {
        let payload_str = String::from_utf8_lossy(&payload);
        // ADR-0048: the whole event is a payload dump — DEBUG only. The
        // receipt line below stays INFO: it is the session trace's entry
        // point.
        tracing::debug!(
            "WS event payload: {}",
            &payload_str.chars().take(300).collect::<String>()
        );
        tracing::info!("WS event: type=im.message.receive_v1");

        let mut view = inbound::read_payload(&msg_data.message_type, &msg_data.content);
        let bot_id = if msg_data.mentions.is_empty() {
            String::new()
        } else {
            state.bot_open_id(feishu).await.unwrap_or_default()
        };
        // Replace @mention placeholders (`@_user_N`) with real names so the
        // AI sees who was referenced; the bot's own mention is dropped.
        // Feishu otherwise leaks opaque `@_user_1` tokens into the prompt.
        if !msg_data.mentions.is_empty() {
            if let Some(eid) = event_id.as_deref()
                && is_mentioned(&msg_data.mentions, &bot_id)
            {
                tracing::info!("event {} mentions bot", eid);
            }
            view.strip_mentions(&msg_data.mentions, &bot_id);
        }
        let thread_id = msg_data.thread_id.clone();
        // The pre-hydration `Direct` render is what the access gate reads;
        // `deliver_message` replaces it after the one deferred read (ADR-0131
        // §1).
        let text = inbound::render(&view, Path::Direct).text;
        tracing::info!(
            "Message: chat={} type={} thread={} text={}",
            msg_data.chat_id,
            msg_data.chat_type,
            thread_id.as_deref().unwrap_or("-"),
            &text.chars().take(50).collect::<String>()
        );
        let msg_id = msg_data.message_id.clone();
        let chat_id = msg_data.chat_id.clone();
        let chat_type = msg_data.chat_type.clone();
        let parent_id = msg_data.parent_id.clone();
        let mentions = msg_data.mentions.clone();
        let sink = Arc::clone(sink);
        let feishu = Arc::clone(feishu);
        // ADR-0086: each inbound message runs its own task, so a long command
        // in this chat cannot hold the next message's preprocessing worker.
        tokio::spawn(
            async move {
                deliver_message(
                    &*sink,
                    &feishu,
                    crate::bridge::IncomingMessage {
                        message_id: msg_id,
                        chat_id,
                        chat_type,
                        thread_id,
                        parent_id,
                        text,
                        view: Some(view),
                        images: Vec::new(),
                        files: Vec::new(),
                        omitted: Vec::new(),
                        requester_open_id: sender_open_id,
                    },
                    &mentions,
                    &bot_id,
                )
                .await;
            }
            .instrument(deliver_span),
        );
    }
    .instrument(span)
    .await;
}

async fn handle_binary_frame(
    data: &[u8],
    writer: &WsWriter,
    sink: &Arc<dyn EventSink>,
    feishu: &Arc<dyn Platform>,
    state: &Arc<WsState>,
) -> crate::error::Result<FrameOutcome> {
    let frame = match Frame::decode(data) {
        Some(v) => v,
        None => {
            tracing::warn!("Failed to parse WS binary frame (len={})", data.len());
            return Ok(FrameOutcome::default());
        }
    };
    let mut outcome = FrameOutcome {
        event: frame.headers.get("type").map(String::as_str) == Some("event"),
        ..FrameOutcome::default()
    };

    let recent_gaps = state.recent_reconnect_gaps(tokio::time::Instant::now()).await;
    let action = {
        let mut seen = state.seen_event_ids.lock().await;
        process_frame(&frame, &mut seen, &recent_gaps)
    };

    match action {
        FrameAction::Pong => {
            tracing::debug!("WS ping (heartbeat)");
            // Answer the server's keepalive ping so it doesn't consider the
            // connection dead. The Lark SDK sends a pong for every ping.
            let pong_bytes = pbbp2::pong(&frame);
            writer.queue(
                tokio_tungstenite::tungstenite::Message::Binary(pong_bytes.into()),
                "pong",
            )?;
        }
        FrameAction::PongReceived => {
            tracing::debug!("WS pong (keepalive answer)");
            outcome.peer_pong = true;
        }
        FrameAction::Ack => writer.event_ack(&frame)?,
        FrameAction::StaleMessage { event, age_ms } => {
            let ack = writer.event_ack(&frame);
            handle_stale_message(*event, age_ms, feishu, sink, state.stale_reply_timeout);
            ack?;
        }
        FrameAction::Message(event) => {
            // Snapshot the ack bytes before `frame.payload` moves into the job;
            // the ack is queued only after the message is accepted by its
            // chat queue.
            let ack_bytes = build_event_ack_frame(&frame);
            // The Event id only names the bot-mention line below; taken out
            // before `event` is consumed so the handling block can take the
            // event body by value.
            let event_id = event.header.as_ref().and_then(|h| h.event_id.clone());
            let Some(event_data) = event.event else {
                writer.queue(
                    tokio_tungstenite::tungstenite::Message::Binary(ack_bytes.into()),
                    "event ack",
                )?;
                return Ok(outcome);
            };
            // Who sent the message: needed for the group completion notice.
            let sender_open_id = event_data
                .sender
                .as_ref()
                .and_then(|s| s.sender_id.as_ref())
                .and_then(|i| i.open_id.clone());
            let Some(msg_data) = event_data.message else {
                writer.queue(
                    tokio_tungstenite::tungstenite::Message::Binary(ack_bytes.into()),
                    "event ack",
                )?;
                return Ok(outcome);
            };
            // Enqueue before acking: if the bounded per-chat queue is full the
            // message is not acked, its dedupe entry is forgotten, and the
            // error reconnects so Feishu replays it. Conversely, once it is
            // queued a failed ack write still lets it dispatch; the replay is
            // then treated as a duplicate of an already-dispatched message.
            let dedupe_id = event_id.clone();
            if let Err(e) = state
                .enqueue_message(
                    MessageJob {
                        msg_data,
                        event_id,
                        sender_open_id,
                        payload: frame.payload,
                    },
                    sink,
                    feishu,
                )
                .await
            {
                state.forget_event_id(dedupe_id.as_deref()).await;
                return Err(e);
            }
            writer.queue(
                tokio_tungstenite::tungstenite::Message::Binary(ack_bytes.into()),
                "event ack",
            )?;
        }
        FrameAction::CardAction(value) => {
            // Ack ALWAYS — even an unparseable card action must be acked,
            // otherwise Feishu re-delivers it forever (pitfall `ws-lifecycle`) — and always
            // within CARD_ACK_BUDGET: Feishu fails a callback it does not hear
            // back from within 3 s. The handler runs detached so a slow backend
            // cannot hold the ack hostage; only a result that beats the budget
            // rides the response.
            tracing::debug!(
                "card action value: {:?}",
                redacted_card_action_value(&value).to_string()
            );
            tracing::info!("card action: {}", card_action_receipt(&value));
            let started = std::time::Instant::now();
            let mut handler = tokio::spawn({
                let sink = sink.clone();
                async move { sink.handle_card_action(value).await }
            });
            let resp_bytes = match tokio::time::timeout(state.card_ack_budget, &mut handler).await {
                Ok(Ok(result)) => build_response_frame(&frame, result.as_ref()),
                Ok(Err(e)) => {
                    // The handler panicked: the click still needs an answer.
                    tracing::error!("card action handler failed: {}", e);
                    build_response_frame(&frame, None)
                }
                Err(_) => {
                    // The handler is stuck. Answer now and drop its late result;
                    // the handler keeps running, because cancelling it would
                    // strand whatever it already mutated mid-settle. The next
                    // render poll repaints the current card; a standalone or
                    // non-current clicked card keeps its controls until the
                    // settled result re-serves on a second click. (A late card
                    // write cannot help here: it would race newer writes and
                    // would also be undone by this ack when it lands first.)
                    tracing::warn!(
                        "card action exceeded the {}ms ack budget; answered early",
                        state.card_ack_budget.as_millis()
                    );
                    tokio::spawn(async move {
                        match handler.await {
                            Ok(result) => {
                                let (card, toast) = result
                                    .as_ref()
                                    .map(|r| (r.card.is_some(), r.toast.as_deref()))
                                    .unwrap_or((false, None));
                                tracing::info!(
                                    "late card action result dropped (card={card}, toast={toast:?})"
                                );
                            }
                            Err(e) => tracing::error!("late card action handler failed: {}", e),
                        }
                    });
                    let pending = crate::bridge::handler::CardActionResult {
                        card: None,
                        toast: Some("处理中…".to_string()),
                    };
                    build_response_frame(&frame, Some(&pending))
                }
            };
            writer.queue(
                tokio_tungstenite::tungstenite::Message::Binary(resp_bytes.into()),
                "card response",
            )?;
            // ADR-0048: an ack-timing line is noise — DEBUG, while the
            // "card action:" receipt above (which action was clicked)
            // stays INFO (state transition).
            tracing::debug!("Sent card action ack ({}ms)", started.elapsed().as_millis());
        }
        FrameAction::None => {
            tracing::debug!("WS frame ignored (type={:?})", frame.headers.get("type"));
        }
    }

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full v1 event payload (as extracted from a frame) must deserialize
    /// into MessageReceiveEvent and reach the message fields the handler uses.
    #[test]
    fn frame_payload_deserializes_to_receive_v1() {
        let payload = br#"{
            "schema": "2.0",
            "header": {
                "event_id": "e1",
                "event_type": "im.message.receive_v1",
                "create_time": "1609295409000",
                "token": "t",
                "app_id": "cli_1",
                "tenant_key": "tk"
            },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_1" } },
                "message": {
                    "message_id": "om_1",
                    "chat_id": "oc_1",
                    "chat_type": "p2p",
                    "message_type": "text",
                    "content": "{\"text\":\"hi\"}"
                }
            }
        }"#;

        let event: MessageReceiveEvent = serde_json::from_slice(payload).unwrap();
        let event_data = event.event.expect("event present");
        let msg = event_data.message.expect("message present");

        // This mirrors handle_binary_frame's routing decision.
        assert_eq!(msg.thread_id, None);
        assert_eq!(
            inbound::read_payload(&msg.message_type, &msg.content).body(),
            "hi"
        );

        // And the dedup key used by the handler:
        let event_id = event.header.as_ref().and_then(|h| h.event_id.clone());
        assert_eq!(event_id.as_deref(), Some("e1"));
    }

    /// build_response_frame must echo the request's routing fields so Feishu
    /// can match the ack to the original card action.
    #[test]
    fn response_frame_echoes_request_fields() {
        let bytes = pbbp2::encode(
            &Routing {
                seq_id: 99,
                log_id: 5,
                service: 12,
                method: 2,
                payload_encoding: Some("json".to_string()),
                payload_type: Some("event".to_string()),
                log_id_new: Some("log-new-9".to_string()),
            },
            &[("type", "card")],
            b"{}",
        );

        let request = Frame::decode(&bytes).unwrap();
        let resp = build_response_frame(&request, None);

        let parsed = Frame::decode(&resp).expect("response parses");
        assert_eq!(parsed.routing.seq_id, 99);
        assert_eq!(parsed.routing.log_id, 5);
        assert_eq!(parsed.routing.service, 12);
        assert_eq!(parsed.routing.method, 2);
        assert_eq!(parsed.routing.log_id_new.as_deref(), Some("log-new-9"));
        // payload is a JSON string {"code":200,"headers":null,"data":"<b64>"}
        let payload_str = String::from_utf8_lossy(&parsed.payload);
        let v: serde_json::Value = serde_json::from_str(&payload_str).unwrap();
        assert_eq!(v["code"], 200);
        assert!(v["data"].as_str().map(|s| !s.is_empty()).unwrap_or(false));
        // headers echoed back (plus biz_rt)
        assert!(parsed.headers.len() >= 2);
    }

    /// A card callback ack carries an optional Toast (instant client feedback)
    /// plus the JSON 2.0 result card that replaces the interactive buttons.
    #[test]
    fn card_response_includes_toast_and_2_0_card() {
        use base64::Engine;

        let bytes = pbbp2::encode(
            &Routing {
                seq_id: 1,
                service: 12,
                method: 2,
                ..Routing::default()
            },
            &[("type", "card")],
            b"{}",
        );

        let request = Frame::decode(&bytes).unwrap();
        let result = crate::bridge::handler::CardActionResult {
            card: Some(serde_json::json!({
                "schema": "2.0",
                "header": { "title": { "tag": "plain_text", "content": "✅ 已允许一次" }, "template": "green" },
                "body": { "elements": [] }
            })),
            toast: Some("已允许本次执行".to_string()),
        };
        let resp = build_response_frame(&request, Some(&result));

        let parsed = Frame::decode(&resp).expect("response parses");
        let payload_str = String::from_utf8_lossy(&parsed.payload);
        let v: serde_json::Value = serde_json::from_str(&payload_str).unwrap();
        let data_b64 = v["data"].as_str().unwrap();
        let decoded = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(data_b64)
                .unwrap(),
        )
        .unwrap();
        let inner: serde_json::Value = serde_json::from_str(&decoded).unwrap();
        assert_eq!(inner["toast"]["type"], "success");
        assert_eq!(inner["toast"]["content"], "已允许本次执行");
        assert_eq!(inner["card"]["type"], "raw");
        assert_eq!(inner["card"]["data"]["schema"], "2.0");
        assert_eq!(
            inner["card"]["data"]["header"]["title"]["content"],
            "✅ 已允许一次"
        );
    }

    /// Every WS event (message receive, bot added, ...) must be acked with a
    /// code-200 frame, exactly like the Lark SDK does for each event. Feishu
    /// re-delivers events it never sees an ack for, then stops pushing.
    #[test]
    fn event_ack_frame_has_code_200_and_null_data() {
        let bytes = pbbp2::encode(
            &Routing {
                seq_id: 7,
                log_id: 3,
                service: 12,
                method: 1,
                ..Routing::default()
            },
            &[("type", "event")],
            br#"{"header":{"event_type":"im.message.receive_v1"}}"#,
        );

        let request = Frame::decode(&bytes).unwrap();
        let ack = build_event_ack_frame(&request);

        let parsed = Frame::decode(&ack).expect("ack parses");
        assert_eq!(parsed.routing.seq_id, 7);
        assert_eq!(parsed.routing.service, 12);
        // payload must be {"code":200,"headers":null,"data":null}
        let payload_str = String::from_utf8_lossy(&parsed.payload);
        let v: serde_json::Value = serde_json::from_str(&payload_str).unwrap();
        assert_eq!(v["code"], 200);
        assert_eq!(v["data"], serde_json::Value::Null);
    }

    /// A URL consent card's accept button uses behaviors (open_url + callback);
    /// its callback value carries the same routing payload as `value`, and the
    /// extractor must decode that realistic callback shape into the accept
    /// action.
    #[test]
    fn url_accept_behavior_callback_value_decodes_to_accept_action() {
        let req = crate::backend::types::QuestionRequest {
            id: "acp-elicitation-url-1".into(),
            session_id: "ses_1".into(),
            title: "授权".into(),
            url: Some("https://auth.example.test/connect".into()),
            ..Default::default()
        };
        let card = crate::feishu::card::question::build_url_elicitation_card(&req, "/work");
        let accept = crate::bridge::test_support::card_buttons(&card)
            .into_iter()
            .find(|button| button["value"]["reply"] == serde_json::json!("accept"))
            .expect("accept button");
        let callback_value = accept["behaviors"]
            .as_array()
            .expect("behaviors")
            .iter()
            .find(|behavior| behavior["type"] == serde_json::json!("callback"))
            .expect("callback behavior")["value"]
            .clone();
        assert_eq!(callback_value, accept["value"]);
        let payload = serde_json::json!({
            "schema": "2.0",
            "event": { "action": { "tag": "button", "value": callback_value } }
        });
        let value = extract_card_action_value(payload.to_string().as_bytes())
            .expect("the behavior callback payload decodes");
        assert_eq!(value["action"], "question");
        assert_eq!(value["reply"], "accept");
        assert_eq!(value["request_id"], "acp-elicitation-url-1");
        assert_eq!(value["session_id"], "ses_1");
        assert_eq!(value["directory"], "/work");
    }

    /// A folding button group (overflow) click delivers `action.option` as the
    /// encoded "qi|label" string; it must decode back into the standard answer.
    #[test]
    fn overflow_option_decodes_into_question_answer() {
        let payload = br#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "overflow",
                    "value": {
                        "action": "question",
                        "reply": "answer",
                        "request_id": "que_1",
                        "session_id": "ses_1"
                    },
                    "option": "2|/a2"
                }
            }
        }"#;
        let value = extract_card_action_value(payload).expect("value extracted");
        assert_eq!(value["question_index"], 2);
        assert_eq!(value["answer"], "/a2");
        assert_eq!(value["request_id"], "que_1");
    }

    #[test]
    fn card_action_debug_value_redacts_answers_and_form_values() {
        let raw = serde_json::json!({
            "action": "question",
            "reply": "answer",
            "answer": "hunter2",
            "form_value": { "custom_0": "hunter2" }
        });
        let logged = redacted_card_action_value(&raw).to_string();
        assert!(!logged.contains("hunter2"), "{logged}");
        assert!(logged.contains("<redacted>"), "{logged}");
    }

    /// A form-submitted custom answer arrives as `action.form_value`; the typed
    /// text must become `answer` on the button's routing payload.
    #[test]
    fn form_custom_answer_becomes_answer() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "submit_0",
                    "value": {
                        "action": "question",
                        "reply": "answer",
                        "request_id": "que_1",
                        "session_id": "ses_1",
                        "question_index": 0
                    },
                    "form_value": {
                        "custom_0": "自己写的答案"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["answer"], "自己写的答案");
        assert_eq!(value["question_index"], 0);
        assert_eq!(value["request_id"], "que_1");
    }

    /// A single-string custom submit with an empty box forwards an explicit
    /// empty `answer`, so a required string with no minLength can submit it.
    #[test]
    fn form_custom_answer_empty_is_an_explicit_answer() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "submit|que_1|ses_1|0",
                    "form_value": { "custom_0": "" }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["reply"], "answer");
        assert_eq!(value["question_index"], 0);
        assert_eq!(value["answer"], "");
    }

    /// The blank bottom submit preserves the keyed `form_value` beside the
    /// convenience `answer`, so the handler can absorb the exact edited field
    /// even when its text is empty.
    #[test]
    fn a_blank_submit_forwards_its_keyed_form_value() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "value": {
                        "action": "question",
                        "reply": "submit",
                        "request_id": "que_1",
                        "session_id": "ses_1"
                    },
                    "form_value": { "custom_0": "改过的值" }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["reply"], "submit");
        assert_eq!(value["form_value"]["custom_0"], "改过的值");
        assert_eq!(value["answer"], "改过的值");
    }

    /// A real blank-submit form callback may omit `action.value` and deliver
    /// only the button `name` plus `form_value`; the name rebuilds the routing
    /// (`reply: submit`, the open box index) and the empty value survives for
    /// the handler to treat as a cleared prefilled default.
    #[test]
    fn a_blank_submit_without_value_rebuilds_routing_from_name() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "submitb|que_1|ses_1|0",
                    "form_value": { "custom_0": "" }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["action"], "question");
        assert_eq!(value["reply"], "submit");
        assert_eq!(value["request_id"], "que_1");
        assert_eq!(value["session_id"], "ses_1");
        assert_eq!(value["from_index"], 0);
        assert_eq!(value["form_value"]["custom_0"], "");
        assert!(
            value.get("answer").is_none(),
            "empty value is not an answer: {value}"
        );
    }

    /// A switch between questions is a form SUBMIT, so it may carry no
    /// `action.value`; the routing is in the button `name` and the typed draft
    /// rides `form_value` — including an EMPTY box, which is how the Host
    /// clears a draft. It must not be folded into `answer`.
    #[test]
    fn a_switch_submit_forwards_the_drafts_verbatim() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "open|que_1|ses_1|2",
                    "form_value": {
                        "custom_0": "打到一半"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["reply"], "open");
        assert_eq!(value["question_index"], 2, "the fold names its target");
        assert_eq!(value["request_id"], "que_1");
        assert_eq!(value["session_id"], "ses_1");
        assert_eq!(value["form_value"]["custom_0"], "打到一半");
        assert!(
            value.get("answer").is_none(),
            "a switch carries drafts, not an answer: {value}"
        );
        // The name's fifth segment is the box the switch rode — the guard needs
        // it even when an empty box delivers no `form_value` at all.
        let named = r#"{
            "schema": "2.0",
            "event": {
                "action": { "tag": "button", "name": "open|que_1|ses_1|2|1" }
            }
        }"#;
        let value = extract_card_action_value(named.as_bytes()).expect("value extracted");
        assert_eq!(value["reply"], "open");
        assert_eq!(value["question_index"], 2, "the target is the fourth segment");
        assert_eq!(value["from_index"], 1, "the origin is the fifth");
        assert!(
            value.get("form_value").is_none(),
            "an empty box may deliver nothing: {value}"
        );

        // Clearing the box before switching forwards the empty string.
        let cleared = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "open|que_1|ses_1|2",
                    "form_value": { "custom_0": "" }
                }
            }
        }"#;
        let value = extract_card_action_value(cleared.as_bytes()).expect("value extracted");
        assert_eq!(value["form_value"]["custom_0"], "");

        // An OPTION click's own answer is never replaced by the box's draft,
        // even if a client ever sent both: the click is what the Host chose.
        let both = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "value": {
                        "action": "question",
                        "reply": "answer",
                        "request_id": "que_1",
                        "session_id": "ses_1",
                        "question_index": 0,
                        "answer": "/a"
                    },
                    "form_value": { "custom_0": "打到一半" }
                }
            }
        }"#;
        let value = extract_card_action_value(both.as_bytes()).expect("value extracted");
        assert_eq!(
            value["answer"], "/a",
            "an option click keeps its own answer: {value}"
        );
    }

    /// #1283: an option-page submit carries its routing in the name
    /// (`opage|req|ses|qi|page|from`) and forwards the open question's draft
    /// verbatim, never folding it into `answer`.
    #[test]
    fn an_option_page_submit_decodes_and_forwards_the_drafts() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "opage|que_1|ses_1|0|1|0",
                    "form_value": {
                        "custom_0": "选项草稿"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["action"], "question");
        assert_eq!(value["reply"], "option_page");
        assert_eq!(value["request_id"], "que_1");
        assert_eq!(value["session_id"], "ses_1");
        assert_eq!(value["question_index"], 0);
        assert_eq!(value["option_page"], 1, "the target page is the fifth segment");
        assert_eq!(value["from_index"], 0, "the origin box is the sixth segment");
        assert_eq!(value["form_value"]["custom_0"], "选项草稿");
        assert!(
            value.get("answer").is_none(),
            "an option page turn carries drafts, not an answer: {value}"
        );
    }

    /// Form submit callbacks may omit `action.value` entirely — the routing
    /// payload is then rebuilt from the button `name`. The directory is no
    /// longer part of the name (Feishu caps `name` at 100 chars), so the rebuilt
    /// value carries no `directory`; the handler re-resolves it.
    #[test]
    fn form_submit_without_value_rebuilds_routing_from_name() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "submit|que_1|ses_1|0",
                    "form_value": {
                        "custom_0": "自定义答案"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["answer"], "自定义答案");
        assert_eq!(value["question_index"], 0);
        assert_eq!(value["request_id"], "que_1");
        assert_eq!(value["session_id"], "ses_1");
        assert!(value.get("directory").is_none(), "directory dropped from name");
        assert_eq!(value["reply"], "answer");
    }

    /// Legacy cards still carry the directory as a 5th name segment; keep
    /// parsing them so in-flight cards from before the change keep working.
    #[test]
    fn form_submit_without_value_accepts_legacy_directory_segment() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "submit|que_1|ses_1|0|/tmp/proj",
                    "form_value": {
                        "custom_0": "自定义答案"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["answer"], "自定义答案");
        assert_eq!(value["directory"], "/tmp/proj");
        assert_eq!(value["session_id"], "ses_1");
    }

    /// The `/dir` card's search form mirrors `/switch`'s: a submit callback may
    /// omit `action.value`, so the routing is rebuilt from the button `name`
    /// ("dirsearch|<chat>|<thread>") and the typed keyword is attached from
    /// `form_value.search` (ADR-0051).
    #[test]
    fn dir_search_form_submit_rebuilds_routing_and_keyword() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "dirsearch|chat_1|chat_1",
                    "form_value": {
                        "search": "work a"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["action"], "dir");
        assert_eq!(value["op"], "search");
        assert_eq!(value["chat_id"], "chat_1");
        assert_eq!(value["thread_id"], "chat_1");
        assert_eq!(value["keyword"], "work a");
    }

    /// The normal form-submit path (with `action.value` present) also attaches
    /// the typed keyword to the `/dir` search payload.
    #[test]
    fn dir_search_form_submit_with_value_attaches_keyword() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "value": {
                        "action": "dir",
                        "op": "search",
                        "chat_id": "chat_1",
                        "thread_id": "chat_1"
                    },
                    "form_value": {
                        "search": "auth"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["action"], "dir");
        assert_eq!(value["op"], "search");
        assert_eq!(value["keyword"], "auth");
    }

    /// The `/dir` browse card's form (ADR-0078): 前往/选择 rebuild the routing
    /// from the button `name` and attach the typed path from `form_value.path`.
    #[test]
    fn browse_form_submit_rebuilds_routing_and_path() {
        for (name, op) in [
            ("browsego|chat_1|chat_1", "go"),
            ("browsepick|chat_1|chat_1", "pick"),
        ] {
            let payload = format!(
                r#"{{"schema":"2.0","event":{{"action":{{"tag":"button","name":"{name}","form_value":{{"path":"~/work"}}}}}}}}"#
            );
            let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
            assert_eq!(value["action"], "dir");
            assert_eq!(value["view"], "browse", "browse view routing");
            assert_eq!(value["op"], op);
            assert_eq!(value["path"], "~/work", "typed path attached");
            assert_eq!(value["chat_id"], "chat_1");
        }
    }

    /// The browse form's 过滤 submit attaches the typed filter as the keyword;
    /// with `action.value` present its browse routing (dir/hidden) survives too.
    #[test]
    fn browse_form_filter_submit_attaches_keyword() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "browsefilter|chat_1|chat_1",
                    "value": {
                        "action": "dir",
                        "view": "browse",
                        "op": "filter",
                        "chat_id": "chat_1",
                        "thread_id": "chat_1",
                        "dir": "/work",
                        "show_hidden": true
                    },
                    "form_value": { "filter": "proj" }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["view"], "browse");
        assert_eq!(value["op"], "filter");
        assert_eq!(value["dir"], "/work");
        assert_eq!(value["keyword"], "proj");
    }

    /// The `/sub` child-session card's search form mirrors `/dir`'s: the
    /// routing is rebuilt from the button `name` ("subsearch|<chat>|<thread>")
    /// and the typed keyword is attached from `form_value.search` (spec #344).
    #[test]
    fn sub_search_form_submit_rebuilds_routing_and_keyword() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "subsearch|chat_1|chat_1",
                    "form_value": {
                        "search": "渲染"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["action"], "sub");
        assert_eq!(value["op"], "search");
        assert_eq!(value["chat_id"], "chat_1");
        assert_eq!(value["thread_id"], "chat_1");
        assert_eq!(value["keyword"], "渲染");
    }

    /// The `/skill` picker's search form mirrors `/dir`'s: the routing is
    /// rebuilt from the button `name` ("skillsearch|<chat>|<thread>") and the
    /// typed keyword is attached from `form_value.search` (#664).
    #[test]
    fn skill_search_form_submit_rebuilds_routing_and_keyword() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": "skillsearch|chat_1|chat_1",
                    "form_value": {
                        "search": "foreman"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["action"], "skill");
        assert_eq!(value["op"], "search");
        assert_eq!(value["chat_id"], "chat_1");
        assert_eq!(value["thread_id"], "chat_1");
        assert_eq!(value["keyword"], "foreman");
    }

    /// The normal form-submit path (with `action.value` present) keeps the
    /// `/skill` picker's extra routing (`chat_type` / `reply_message_id`) AND
    /// attaches the typed keyword, so a rebuild can re-stamp its rows (#664).
    #[test]
    fn skill_search_form_submit_with_value_keeps_the_extras_and_keyword() {
        let payload = r#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "value": {
                        "action": "skill",
                        "op": "search",
                        "chat_id": "chat_1",
                        "thread_id": "chat_1",
                        "chat_type": "p2p",
                        "reply_message_id": "msg_src"
                    },
                    "form_value": {
                        "search": "spec"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload.as_bytes()).expect("value extracted");
        assert_eq!(value["action"], "skill");
        assert_eq!(value["op"], "search");
        assert_eq!(value["chat_type"], "p2p");
        assert_eq!(value["reply_message_id"], "msg_src");
        assert_eq!(value["keyword"], "spec");
    }

    /// A plain button click keeps its value untouched (no option/form_value).
    #[test]
    fn plain_button_value_unchanged() {
        let payload = br#"{
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "value": {
                        "action": "question",
                        "reply": "answer",
                        "request_id": "que_1",
                        "session_id": "ses_1",
                        "question_index": 1,
                        "answer": "/b"
                    }
                }
            }
        }"#;
        let value = extract_card_action_value(payload).expect("value extracted");
        assert_eq!(value["answer"], "/b");
        assert_eq!(value["question_index"], 1);
    }

    /// A sink that records the delivered prompt text as well as admittance.
    struct TextSink {
        admits: bool,
        text: std::sync::Arc<tokio::sync::Mutex<Option<String>>>,
    }

    #[async_trait::async_trait]
    impl crate::bridge::EventSink for TextSink {
        async fn admit(&self, _msg: &crate::bridge::IncomingMessage) -> bool {
            self.admits
        }
        async fn handle_message(&self, msg: crate::bridge::IncomingMessage) {
            *self.text.lock().await = Some(msg.text);
        }
        async fn handle_card_action(
            &self,
            _value: serde_json::Value,
        ) -> Option<crate::bridge::handler::CardActionResult> {
            None
        }
    }

    /// A sink that records both renders: the `text` the access gate decides on
    /// (pre-hydration) and the `text` the handler receives (hydrated).
    struct GateSink {
        gate: std::sync::Arc<tokio::sync::Mutex<Option<String>>>,
        text: std::sync::Arc<tokio::sync::Mutex<Option<String>>>,
    }

    #[async_trait::async_trait]
    impl crate::bridge::EventSink for GateSink {
        async fn admit(&self, msg: &crate::bridge::IncomingMessage) -> bool {
            *self.gate.lock().await = Some(msg.text.clone());
            true
        }
        async fn handle_message(&self, msg: crate::bridge::IncomingMessage) {
            *self.text.lock().await = Some(msg.text);
        }
        async fn handle_card_action(
            &self,
            _value: serde_json::Value,
        ) -> Option<crate::bridge::handler::CardActionResult> {
            None
        }
    }

    /// A forwarded parent message built from the get-message response shape.
    fn merged_forward(
        items: Vec<crate::feishu::client::FetchedItem>,
    ) -> crate::feishu::client::FeishuMessage {
        crate::feishu::client::FeishuMessage {
            msg_type: "merge_forward".into(),
            content: "{}".into(),
            mentions: vec![],
            items,
        }
    }

    fn forward_row(id: &str, parent: Option<&str>, text: &str) -> crate::feishu::client::FetchedItem {
        crate::feishu::client::FetchedItem {
            message_id: id.into(),
            upper_message_id: parent.map(str::to_string),
            parent_id: None,
            msg_type: "text".into(),
            content: serde_json::json!({ "text": text }).to_string(),
            mentions: vec![],
            sender_id: Some("ou_a".into()),
            sender_type: Some("user".into()),
            create_time: Some(crate::feishu::card::test_local_ms(2026, 1, 2, 3, 4)),
        }
    }

    /// A merged forward received directly renders its transcript through the same
    /// function the quote path uses (#1350).
    #[tokio::test]
    async fn a_received_merged_forward_renders_its_transcript() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = Arc::new(RecordingPlatform::new());
        platform.quoted_messages.lock().unwrap().insert(
            "om_fwd".into(),
            merged_forward(vec![
                forward_row("om_fwd", None, "不可见的根"),
                forward_row("om_c1", Some("om_fwd"), "第一条"),
                forward_row("om_c2", Some("om_fwd"), "继续"),
            ]),
        );
        let feishu: Arc<dyn Platform> = platform.clone();
        let text = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let sink = TextSink {
            admits: true,
            text: text.clone(),
        };

        deliver_message(
            &sink,
            &feishu,
            crate::bridge::IncomingMessage {
                message_id: "om_fwd".into(),
                chat_id: "oc_1".into(),
                chat_type: "p2p".into(),
                thread_id: None,
                parent_id: None,
                view: Some(inbound::read_payload("merge_forward", "{}")),
                text: "[合并转发]".into(),
                images: Vec::new(),
                files: Vec::new(),
                omitted: Vec::new(),
                requester_open_id: Some("ou_1".into()),
            },
            &[],
            "",
        )
        .await;

        assert_eq!(
            text.lock().await.as_deref(),
            Some("[合并转发]\n[01-02 03:04] 成员 1: 第一条\n[01-02 03:04] 成员 1: 继续\n（共 2 条）")
        );
        assert_eq!(
            platform.get_message_calls.lock().unwrap().clone(),
            vec!["om_fwd".to_string()]
        );
    }

    /// A failed (or timed-out) forward fetch leaves the placeholder, never a
    /// dropped message.
    #[tokio::test]
    async fn a_failed_forward_fetch_keeps_the_placeholder() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = Arc::new(RecordingPlatform::new());
        let feishu: Arc<dyn Platform> = platform.clone();
        let text = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let sink = TextSink {
            admits: true,
            text: text.clone(),
        };

        deliver_message(
            &sink,
            &feishu,
            crate::bridge::IncomingMessage {
                message_id: "om_missing".into(),
                chat_id: "oc_1".into(),
                chat_type: "p2p".into(),
                thread_id: None,
                parent_id: None,
                view: Some(inbound::read_payload("merge_forward", "{}")),
                text: "[合并转发]".into(),
                images: Vec::new(),
                files: Vec::new(),
                omitted: Vec::new(),
                requester_open_id: Some("ou_1".into()),
            },
            &[],
            "",
        )
        .await;

        assert_eq!(text.lock().await.as_deref(), Some("[合并转发]"));
    }

    /// A denied forwarded message is never fetched: the gate is asked before any
    /// read (ADR-0035), the forward tree included.
    #[tokio::test]
    async fn a_denied_merged_forward_is_not_fetched() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = Arc::new(RecordingPlatform::new());
        let feishu: Arc<dyn Platform> = platform.clone();
        let sink = TextSink {
            admits: false,
            text: std::sync::Arc::new(tokio::sync::Mutex::new(None)),
        };

        deliver_message(
            &sink,
            &feishu,
            crate::bridge::IncomingMessage {
                message_id: "om_fwd".into(),
                chat_id: "oc_1".into(),
                chat_type: "p2p".into(),
                thread_id: None,
                parent_id: None,
                view: Some(inbound::read_payload("merge_forward", "{}")),
                text: "[合并转发]".into(),
                images: Vec::new(),
                files: Vec::new(),
                omitted: Vec::new(),
                requester_open_id: Some("ou_1".into()),
            },
            &[],
            "",
        )
        .await;

        assert!(
            platform.get_message_calls.lock().unwrap().is_empty(),
            "a denied message must never fetch its forward tree"
        );
    }

    /// A card's gate sees the pre-hydration placeholder and the handler sees
    /// the rendered prose; the view is read exactly once, after admission
    /// (ADR-0131 §1).
    #[tokio::test]
    async fn a_card_view_hydrates_after_the_gate() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = Arc::new(RecordingPlatform::new());
        platform.given_card_view(
            "om_card",
            serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [ { "tag": "markdown", "content": "卡片正文" } ] }
            }),
        );
        let feishu: Arc<dyn Platform> = platform.clone();
        let gate = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let text = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let sink = GateSink {
            gate: gate.clone(),
            text: text.clone(),
        };
        let view = inbound::read_payload("interactive", r#"{"json_card":"{}"}"#);
        assert_eq!(inbound::render(&view, Path::Direct).text, inbound::UNREADABLE);

        deliver_message(
            &sink,
            &feishu,
            crate::bridge::IncomingMessage {
                message_id: "om_card".into(),
                chat_id: "oc_1".into(),
                chat_type: "p2p".into(),
                thread_id: None,
                parent_id: None,
                view: Some(view),
                text: inbound::UNREADABLE.into(),
                images: Vec::new(),
                files: Vec::new(),
                omitted: Vec::new(),
                requester_open_id: Some("ou_1".into()),
            },
            &[],
            "",
        )
        .await;

        assert_eq!(
            gate.lock().await.as_deref(),
            Some(inbound::UNREADABLE),
            "the gate reads the pre-hydration render"
        );
        assert_eq!(
            text.lock().await.as_deref(),
            Some("[卡片] 卡片正文"),
            "the handler reads the hydrated render"
        );
        assert_eq!(
            platform.card_view_reads.lock().unwrap().clone(),
            vec!["om_card".to_string()],
            "one view read, after admission"
        );
    }

    /// A directly received card's rendered prose carries `@_user_N`; the
    /// post-hydration strip applies the message mentions so the token becomes
    /// `@名字` instead of reaching the prompt (ADR-0131 §3).
    #[tokio::test]
    async fn a_direct_card_view_replaces_mentions_after_hydration() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = Arc::new(RecordingPlatform::new());
        platform.given_card_view(
            "om_card",
            serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "markdown", "content": "@_user_1 看这里" }
                ] }
            }),
        );
        let feishu: Arc<dyn Platform> = platform.clone();
        let text = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let sink = TextSink {
            admits: true,
            text: text.clone(),
        };
        let view = inbound::read_payload("interactive", r#"{"json_card":"{}"}"#);
        let mentions = vec![crate::feishu::event::Mention {
            key: Some("@_user_1".into()),
            id: Some(crate::feishu::event::MentionId {
                open_id: Some("ou_li".into()),
            }),
            name: Some("李明".into()),
        }];

        deliver_message(
            &sink,
            &feishu,
            crate::bridge::IncomingMessage {
                message_id: "om_card".into(),
                chat_id: "oc_1".into(),
                chat_type: "p2p".into(),
                thread_id: None,
                parent_id: None,
                view: Some(view),
                text: inbound::UNREADABLE.into(),
                images: Vec::new(),
                files: Vec::new(),
                omitted: Vec::new(),
                requester_open_id: Some("ou_1".into()),
            },
            &mentions,
            "ou_bot",
        )
        .await;

        assert_eq!(
            text.lock().await.as_deref(),
            Some("[卡片] @李明 看这里"),
            "the hydrated card prose learns the mention name"
        );
    }

    /// A forward's gate sees `[合并转发]` and the handler sees the transcript,
    /// from exactly one `get_message` after admission.
    #[tokio::test]
    async fn a_forward_hydrates_after_the_gate() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = Arc::new(RecordingPlatform::new());
        platform.quoted_messages.lock().unwrap().insert(
            "om_fwd".into(),
            merged_forward(vec![
                forward_row("om_fwd", None, "不可见的根"),
                forward_row("om_c1", Some("om_fwd"), "第一条"),
            ]),
        );
        let feishu: Arc<dyn Platform> = platform.clone();
        let gate = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let text = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let sink = GateSink {
            gate: gate.clone(),
            text: text.clone(),
        };

        deliver_message(
            &sink,
            &feishu,
            crate::bridge::IncomingMessage {
                message_id: "om_fwd".into(),
                chat_id: "oc_1".into(),
                chat_type: "p2p".into(),
                thread_id: None,
                parent_id: None,
                view: Some(inbound::read_payload("merge_forward", "{}")),
                text: "[合并转发]".into(),
                images: Vec::new(),
                files: Vec::new(),
                omitted: Vec::new(),
                requester_open_id: Some("ou_1".into()),
            },
            &[],
            "",
        )
        .await;

        assert_eq!(
            gate.lock().await.as_deref(),
            Some("[合并转发]"),
            "the gate reads the pre-hydration render"
        );
        assert_eq!(
            text.lock().await.as_deref(),
            Some("[合并转发]\n[01-02 03:04] 成员 1: 第一条\n（共 1 条）"),
            "the handler reads the hydrated transcript"
        );
        assert_eq!(
            platform.get_message_calls.lock().unwrap().clone(),
            vec!["om_fwd".to_string()],
            "one tree fetch, after admission"
        );
    }

    /// A `system` notice is never admitted or delivered: no prompt text and no
    /// reply (ADR-0131 §3, §C's 不读 cells).
    #[tokio::test]
    async fn a_system_notice_is_not_delivered() {
        use crate::bridge::test_support::RecordingPlatform;

        let platform = Arc::new(RecordingPlatform::new());
        let feishu: Arc<dyn Platform> = platform.clone();
        let gate = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let text = std::sync::Arc::new(tokio::sync::Mutex::new(None));
        let sink = GateSink {
            gate: gate.clone(),
            text: text.clone(),
        };
        let view = inbound::read_payload("system", r#"{"content":"{\"text\":\"群公告\"}"}"#);
        assert_eq!(inbound::render(&view, Path::Direct).text, "");

        deliver_message(
            &sink,
            &feishu,
            crate::bridge::IncomingMessage {
                message_id: "om_notice".into(),
                chat_id: "oc_1".into(),
                chat_type: "p2p".into(),
                thread_id: None,
                parent_id: None,
                view: Some(view),
                text: String::new(),
                images: Vec::new(),
                files: Vec::new(),
                omitted: Vec::new(),
                requester_open_id: Some("ou_1".into()),
            },
            &[],
            "",
        )
        .await;

        assert_eq!(gate.lock().await.as_deref(), None);
        assert!(
            text.lock().await.is_none(),
            "a notice is never handed to the handler"
        );
        assert!(
            platform.card_view_reads.lock().unwrap().is_empty(),
            "a notice triggers no read"
        );
    }
}

// --- process_frame: pure dedupe / age / dispatch decisions ---

/// Build a frame whose payload is the given JSON, typed "event".
#[cfg(test)]
fn event_frame(payload: &[u8]) -> Frame {
    let bytes = pbbp2::encode(
        &Routing {
            seq_id: 1,
            service: 1,
            method: 1,
            ..Routing::default()
        },
        &[("type", "event")],
        payload,
    );
    Frame::decode(&bytes).expect("frame parses")
}

/// Build a header-only frame of the given `type` (control / unknown frames).
#[cfg(test)]
fn header_frame(kind: &str) -> Frame {
    let bytes = pbbp2::encode(&Routing::default(), &[("type", kind)], b"");
    Frame::decode(&bytes).expect("frame parses")
}

#[cfg(test)]
fn receive_payload(event_id: &str, create_time_ms: i64) -> Vec<u8> {
    format!(
            r#"{{"header":{{"event_id":"{}","event_type":"im.message.receive_v1","create_time":"{}"}},"event":{{"sender":{{"sender_id":{{"open_id":"ou_1"}}}},"message":{{"message_id":"om_1","chat_id":"oc_1","chat_type":"p2p","message_type":"text","content":"{{\"text\":\"hi\"}}"}}}}}}"#,
            event_id, create_time_ms
        )
        .into_bytes()
}

#[test]
fn process_frame_routes_ping_and_unknown() {
    // ping → Pong.
    let frame = header_frame("ping");
    assert!(matches!(
        process_frame(&frame, &mut DedupeSet::new(10), &[]),
        FrameAction::Pong
    ));

    // The peer's pong answers cola's keepalive ping.
    let frame = header_frame("pong");
    assert!(matches!(
        process_frame(&frame, &mut DedupeSet::new(10), &[]),
        FrameAction::PongReceived
    ));

    // Unknown type → None (no ack, no dispatch).
    let frame = header_frame("card");
    assert!(matches!(
        process_frame(&frame, &mut DedupeSet::new(10), &[]),
        FrameAction::None
    ));
}

#[test]
fn process_frame_dispatches_fresh_message() {
    let frame = event_frame(&receive_payload(
        "e_fresh",
        jiff::Timestamp::now().as_millisecond(),
    ));
    let mut seen = DedupeSet::new(10);
    match process_frame(&frame, &mut seen, &[]) {
        FrameAction::Message(ev) => {
            let msg = ev.event.unwrap().message.unwrap();
            assert_eq!(
                inbound::read_payload(&msg.message_type, &msg.content).body(),
                "hi"
            );
        }
        other => panic!("expected Message, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn process_frame_dedupes_a_replayed_event_but_acks_it() {
    let frame = event_frame(&receive_payload("e_dup", jiff::Timestamp::now().as_millisecond()));
    let mut seen = DedupeSet::new(10);
    // First delivery: dispatched.
    assert!(matches!(
        process_frame(&frame, &mut seen, &[]),
        FrameAction::Message(_)
    ));
    // Re-delivery: acked (so Feishu stops) but NOT dispatched again.
    assert!(matches!(process_frame(&frame, &mut seen, &[]), FrameAction::Ack));
}

#[test]
fn process_frame_routes_stale_events_without_dispatch() {
    let old = jiff::Timestamp::now().as_millisecond() - 400_000;
    let frame = event_frame(&receive_payload("e_old", old));
    let mut seen = DedupeSet::new(10);
    match process_frame(&frame, &mut seen, &[]) {
        FrameAction::StaleMessage { event, age_ms } => {
            assert!(age_ms >= 400_000);
            let msg = event.event.unwrap().message.unwrap();
            assert_eq!(msg.chat_id, "oc_1");
        }
        other => panic!("expected StaleMessage, got {:?}", std::mem::discriminant(&other)),
    }
    // A re-delivery of the same stale id is acked without another notice.
    assert!(matches!(process_frame(&frame, &mut seen, &[]), FrameAction::Ack));
}

#[test]
fn process_frame_recovers_a_replay_created_in_a_reconnect_gap() {
    let create_time_ms = now_ms() - 315_000;
    let gap = ReconnectGap {
        started_ms: create_time_ms - 10_000,
        ended_ms: create_time_ms + 10_000,
    };
    let frame = event_frame(&receive_payload("e_gap", create_time_ms));
    let mut seen = DedupeSet::new(10);
    match process_frame(&frame, &mut seen, &[gap]) {
        FrameAction::Message(ev) => {
            let msg = ev.event.unwrap().message.unwrap();
            assert_eq!(
                inbound::read_payload(&msg.message_type, &msg.content).body(),
                "hi"
            );
        }
        other => panic!("expected Message, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn process_frame_keeps_a_stale_event_outside_the_reconnect_gap_stale() {
    let create_time_ms = now_ms() - 400_000;
    let gap = ReconnectGap {
        started_ms: create_time_ms - 120_000,
        ended_ms: create_time_ms - 70_000,
    };
    let frame = event_frame(&receive_payload("e_gap_miss", create_time_ms));
    let mut seen = DedupeSet::new(10);
    assert!(matches!(
        process_frame(&frame, &mut seen, &[gap]),
        FrameAction::StaleMessage { .. }
    ));
}

#[test]
fn process_frame_recovers_a_replay_within_clock_skew_tolerance() {
    let create_time_ms = now_ms() - 315_000;
    let gap = ReconnectGap {
        started_ms: create_time_ms + 50_000,
        ended_ms: create_time_ms + 80_000,
    };
    let frame = event_frame(&receive_payload("e_gap_skew", create_time_ms));
    let mut seen = DedupeSet::new(10);
    assert!(matches!(
        process_frame(&frame, &mut seen, &[gap]),
        FrameAction::Message(_)
    ));
}

#[cfg(test)]
mod reconnect_tests {
    use super::*;

    #[tokio::test]
    async fn ws_state_records_a_short_reconnect_gap_from_the_last_event() {
        let state = WsState::new();
        let base = tokio::time::Instant::now();
        state.note_connected(1_000, base).await;
        state.note_live(base + Duration::from_secs(1), true).await;
        state.note_disconnected().await;
        state.note_connected(3_000, base + Duration::from_secs(2)).await;
        assert_eq!(
            state.recent_reconnect_gaps(base + Duration::from_secs(3)).await,
            vec![ReconnectGap {
                started_ms: 2_000,
                ended_ms: 3_000,
            }]
        );
    }

    #[tokio::test]
    async fn ws_state_keeps_the_last_event_anchor_across_pongs() {
        let state = WsState::new();
        let base = tokio::time::Instant::now();
        state.note_connected(1_000, base).await;
        state.note_live(base + Duration::from_secs(1), true).await;
        state.note_live(base + Duration::from_secs(3), false).await;
        state.note_disconnected().await;
        state.note_connected(5_000, base + Duration::from_secs(4)).await;
        assert_eq!(
            state.recent_reconnect_gaps(base + Duration::from_secs(5)).await,
            vec![ReconnectGap {
                started_ms: 2_000,
                ended_ms: 5_000,
            }]
        );
    }

    #[tokio::test]
    async fn ws_state_clips_a_long_reconnect_gap_to_the_recovery_window() {
        let state = WsState::new();
        let base = tokio::time::Instant::now();
        state.note_connected(1_000, base).await;
        state.note_disconnected().await;
        state
            .note_connected(700_000, base + Duration::from_secs(700))
            .await;
        assert_eq!(
            state.recent_reconnect_gaps(base + Duration::from_secs(701)).await,
            vec![ReconnectGap {
                started_ms: 400_000,
                ended_ms: 700_000,
            }]
        );
    }

    #[tokio::test]
    async fn ws_state_keeps_a_reconnect_gap_through_a_queue_full_retry() {
        let state = WsState::new();
        let base = tokio::time::Instant::now();
        state.note_connected(1_000, base).await;
        state.note_disconnected().await;
        state.note_connected(3_000, base + Duration::from_secs(2)).await;
        let retry = base + Duration::from_secs(2 + 625);
        assert_eq!(
            state.recent_reconnect_gaps(retry).await.len(),
            1,
            "an unacked replay after a queue-full reconnect must still find its gap"
        );
    }

    #[tokio::test]
    async fn ws_state_expires_reconnect_gaps_after_retention() {
        let state = WsState::new();
        let base = tokio::time::Instant::now();
        state.note_connected(1_000, base).await;
        state.note_disconnected().await;
        state.note_connected(3_000, base + Duration::from_secs(2)).await;
        let expired =
            base + Duration::from_secs(2) + Duration::from_millis((STALE_EVENT_AGE_MS * 3 + 1) as u64);
        assert!(
            state.recent_reconnect_gaps(expired).await.is_empty(),
            "a gap past retention must not make an old replay current"
        );
    }

    #[tokio::test]
    async fn ws_state_keeps_more_than_eight_short_reconnect_gaps() {
        let state = WsState::new();
        let base = tokio::time::Instant::now();
        state.note_connected(1_000, base).await;
        for i in 1..=9u64 {
            state.note_live(base + Duration::from_secs(i * 2 - 1), true).await;
            state.note_disconnected().await;
            state
                .note_connected(1_000 + (i * 2_000) as i64, base + Duration::from_secs(i * 2 + 1))
                .await;
        }
        assert_eq!(
            state
                .recent_reconnect_gaps(base + Duration::from_secs(19))
                .await
                .len(),
            9
        );
    }
}

/// The receive path's download wiring: images and files come back as payloads
/// (the file under the right message id and name), a folder entry is reported
/// unsupported rather than downloaded, and a failed download is reported as
/// `下载失败` — nothing dropped silently (ADR-0076's inbound amendment).
#[tokio::test]
async fn download_attachments_downloads_files_and_reports_every_unresolved_ref() {
    use crate::bridge::OmitReason;
    use crate::bridge::OmittedAttachment;
    use crate::bridge::test_support::RecordingPlatform;
    use crate::feishu::message::FileRef;
    let platform = Arc::new(RecordingPlatform::new());
    // The third file's download fails: it must surface as a `下载失败` omission.
    platform
        .downloaded_files
        .lock()
        .unwrap()
        .insert("fk_bad".into(), None);
    let feishu: Arc<dyn Platform> = platform.clone();
    let file_refs = vec![
        FileRef {
            key: "fk_pdf".into(),
            name: "P3173R0.pdf".into(),
            folder: false,
        },
        FileRef {
            key: String::new(),
            name: "docs".into(),
            folder: true,
        },
        FileRef {
            key: "fk_bad".into(),
            name: "broken.pdf".into(),
            folder: false,
        },
    ];

    let collected = download_attachments(&feishu, "om_x", &["img_1".to_string()], &file_refs).await;

    assert_eq!(collected.images.len(), 1);
    assert_eq!(collected.files.len(), 1);
    assert_eq!(collected.files[0].name, "P3173R0.pdf");
    assert_eq!(
        collected.omitted,
        vec![
            OmittedAttachment {
                name: Some("docs".into()),
                reason: OmitReason::Unsupported,
            },
            OmittedAttachment {
                name: Some("broken.pdf".into()),
                reason: OmitReason::DownloadFailed,
            },
        ]
    );
    assert_eq!(
        platform.download_file_calls.lock().unwrap().clone(),
        vec![
            (
                "om_x".to_string(),
                "fk_pdf".to_string(),
                "P3173R0.pdf".to_string()
            ),
            ("om_x".to_string(), "fk_bad".to_string(), "broken.pdf".to_string()),
        ]
    );
}

/// The receive path resolves the Principal BEFORE downloading (ADR-0035): a
/// denied sender's message is neither downloaded nor delivered, an admitted
/// one is both.
#[tokio::test]
async fn a_denied_message_is_not_downloaded() {
    use crate::bridge::handler::CardActionResult;
    use crate::bridge::test_support::RecordingPlatform;
    use crate::bridge::{EventSink, IncomingMessage};

    struct Sink {
        admits: bool,
        delivered: std::sync::Arc<tokio::sync::Mutex<bool>>,
    }
    #[async_trait::async_trait]
    impl EventSink for Sink {
        async fn admit(&self, _msg: &IncomingMessage) -> bool {
            self.admits
        }
        async fn handle_message(&self, _msg: IncomingMessage) {
            *self.delivered.lock().await = true;
        }
        async fn handle_card_action(&self, _value: serde_json::Value) -> Option<CardActionResult> {
            None
        }
    }

    let platform = Arc::new(RecordingPlatform::new());
    let feishu: Arc<dyn Platform> = platform.clone();
    let delivered = std::sync::Arc::new(tokio::sync::Mutex::new(false));
    let incoming = || IncomingMessage {
        message_id: "om_1".into(),
        chat_id: "oc_1".into(),
        chat_type: "p2p".into(),
        thread_id: None,
        parent_id: None,
        view: Some(inbound::read_payload(
            "interactive",
            r#"{"json_card":"{}","files":[{"file_key":"fk","file_name":"a.pdf","is_folder":false}]}"#,
        )),
        text: "hi".into(),
        images: Vec::new(),
        files: Vec::new(),
        omitted: Vec::new(),
        requester_open_id: Some("ou_1".into()),
    };

    // Denied: no download, no delivery, and no card view either — the gate is
    // asked before anything is fetched (ADR-0035).
    let denied = Sink {
        admits: false,
        delivered: delivered.clone(),
    };
    deliver_message(&denied, &feishu, incoming(), &[], "").await;
    assert!(
        platform.download_file_calls.lock().unwrap().is_empty(),
        "a denied message must never download its attachments"
    );
    assert!(
        platform.card_view_reads.lock().unwrap().is_empty(),
        "a denied message must never read its card view"
    );
    assert!(!*delivered.lock().await, "a denied message is not delivered");

    // Admitted: the download happens and the message is delivered.
    let allowed = Sink {
        admits: true,
        delivered: delivered.clone(),
    };
    deliver_message(&allowed, &feishu, incoming(), &[], "").await;
    assert_eq!(
        platform.download_file_calls.lock().unwrap().clone(),
        vec![("om_1".to_string(), "fk".to_string(), "a.pdf".to_string())]
    );
    assert!(*delivered.lock().await, "an admitted message is delivered");
}

#[test]
fn process_frame_acks_unparseable_and_unknown_events() {
    // Unparseable payload → ack (stop re-delivery), no dispatch.
    let frame = event_frame(b"not json");
    assert!(matches!(
        process_frame(&frame, &mut DedupeSet::new(10), &[]),
        FrameAction::Ack
    ));
    // Parseable but a non-message event type → ack, no dispatch.
    let payload = br#"{"header":{"event_type":"bot.added_v1"}}"#;
    let frame = event_frame(payload);
    assert!(matches!(
        process_frame(&frame, &mut DedupeSet::new(10), &[]),
        FrameAction::Ack
    ));
}

#[test]
fn process_frame_routes_card_actions() {
    let payload = br#"{
            "header": { "event_type": "card.action.trigger", "event_id": "e_card" },
            "event": {
                "action": {
                    "tag": "button",
                    "value": { "action": "perm", "reply": "once", "request_id": "p1", "session_id": "s1" }
                }
            }
        }"#;
    let frame = event_frame(payload);
    match process_frame(&frame, &mut DedupeSet::new(10), &[]) {
        FrameAction::CardAction(v) => assert_eq!(v["request_id"], "p1"),
        other => panic!("expected CardAction, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn card_action_carries_open_message_id_from_context() {
    // `/topic --adopt`'s card button (ADR-0016) anchors the new topic on the
    // card's own message id; the schema 2.0 callback carries it on
    // `event.context.open_message_id`. The same context carries where the
    // click happened (`open_chat_id`), which the bridge counts as user
    // activity (ADR-0043 amendment).
    let payload = br#"{
            "header": { "event_type": "card.action.trigger", "event_id": "e_card" },
            "event": {
                "action": {
                    "tag": "button",
                    "value": { "action": "switch", "op": "topic_adopt", "chat_id": "oc_1", "thread_id": "oc_1", "session_id": "ses_abc" }
                },
                "context": { "open_message_id": "om_switch_card", "open_chat_id": "oc_1" }
            }
        }"#;
    let frame = event_frame(payload);
    match process_frame(&frame, &mut DedupeSet::new(10), &[]) {
        FrameAction::CardAction(v) => {
            assert_eq!(v["op"], "topic_adopt");
            assert_eq!(v["open_message_id"], "om_switch_card");
            assert_eq!(v["open_chat_id"], "oc_1");
        }
        other => panic!("expected CardAction, got {:?}", std::mem::discriminant(&other)),
    }
}

/// A permission/question button's payload carries no routing `chat_id`; the
/// click's Chat/Topic must still reach the value, from the callback context
/// (or, on older shapes, the action object) — the bridge needs it to count
/// the click as user activity (ADR-0043 amendment).
#[test]
fn card_action_carries_open_chat_id_without_a_payload_chat_id() {
    let payload = br#"{
            "header": { "event_type": "card.action.trigger", "event_id": "e_card" },
            "event": {
                "action": {
                    "tag": "button",
                    "value": { "action": "perm", "reply": "once", "request_id": "p1", "session_id": "s1" }
                },
                "context": { "open_message_id": "om_perm", "open_chat_id": "oc_perm" }
            }
        }"#;
    let frame = event_frame(payload);
    match process_frame(&frame, &mut DedupeSet::new(10), &[]) {
        FrameAction::CardAction(v) => {
            assert!(
                v.get("chat_id").is_none(),
                "the permission payload has no chat_id"
            );
            assert_eq!(v["open_chat_id"], "oc_perm");
        }
        other => panic!("expected CardAction, got {:?}", std::mem::discriminant(&other)),
    }

    // Older shape: the action object itself carries it.
    let payload = br#"{
            "header": { "event_type": "card.action.trigger", "event_id": "e_card" },
            "event": {
                "action": {
                    "tag": "button",
                    "open_chat_id": "oc_old",
                    "value": { "action": "question", "reply": "answer", "request_id": "q1", "session_id": "s1" }
                }
            }
        }"#;
    let frame = event_frame(payload);
    match process_frame(&frame, &mut DedupeSet::new(10), &[]) {
        FrameAction::CardAction(v) => assert_eq!(v["open_chat_id"], "oc_old"),
        other => panic!("expected CardAction, got {:?}", std::mem::discriminant(&other)),
    }
}

/// A payload-supplied `open_chat_id` is untrusted and dropped: only Feishu's
/// callback context/action supplies the click's Chat/Topic, so a button value
/// can never spoof it (the bridge routes user activity by that value). A real
/// context value still wins over the payload's.
#[test]
fn card_action_drops_a_payload_supplied_open_chat_id() {
    // No trusted source: the payload's own `open_chat_id` must not survive.
    let payload = br#"{
            "header": { "event_type": "card.action.trigger", "event_id": "e_card" },
            "event": {
                "action": {
                    "tag": "button",
                    "value": {
                        "action": "perm", "reply": "once", "request_id": "p1", "session_id": "s1",
                        "open_chat_id": "oc_spoofed"
                    }
                }
            }
        }"#;
    let frame = event_frame(payload);
    match process_frame(&frame, &mut DedupeSet::new(10), &[]) {
        FrameAction::CardAction(v) => assert!(
            v.get("open_chat_id").is_none(),
            "a payload-supplied open_chat_id must be dropped: {v}"
        ),
        other => panic!("expected CardAction, got {:?}", std::mem::discriminant(&other)),
    }

    // The trusted context wins over the payload's value.
    let payload = br#"{
            "header": { "event_type": "card.action.trigger", "event_id": "e_card" },
            "event": {
                "action": {
                    "tag": "button",
                    "value": {
                        "action": "perm", "reply": "once", "request_id": "p1", "session_id": "s1",
                        "open_chat_id": "oc_spoofed"
                    }
                },
                "context": { "open_chat_id": "oc_real" }
            }
        }"#;
    let frame = event_frame(payload);
    match process_frame(&frame, &mut DedupeSet::new(10), &[]) {
        FrameAction::CardAction(v) => assert_eq!(v["open_chat_id"], "oc_real"),
        other => panic!("expected CardAction, got {:?}", std::mem::discriminant(&other)),
    }
}

/// A real-shaped `card.action.trigger` callback carries the clicking user on
/// `event.operator.open_id`. The bridge gates every card action on that
/// identity (ADR-0035), so extraction must thread it into the value as
/// `operator_open_id`.
#[test]
fn card_action_carries_operator_open_id() {
    let payload = br#"{
            "schema": "2.0",
            "header": {
                "event_id": "e_card",
                "event_type": "card.action.trigger",
                "create_time": "1609295409000",
                "token": "t",
                "app_id": "cli_1",
                "tenant_key": "tk"
            },
            "event": {
                "operator": {
                    "tenant_key": "tk",
                    "user_id": "u_1",
                    "open_id": "ou_alice",
                    "union_id": "on_1"
                },
                "token": "card_token",
                "action": {
                    "tag": "button",
                    "value": { "action": "perm", "reply": "once", "request_id": "per_1", "session_id": "ses_1" }
                },
                "context": { "open_message_id": "om_card_1", "open_chat_id": "oc_1" }
            }
        }"#;
    let frame = event_frame(payload);
    match process_frame(&frame, &mut DedupeSet::new(10), &[]) {
        FrameAction::CardAction(v) => {
            assert_eq!(v["operator_open_id"], "ou_alice");
            assert_eq!(v["request_id"], "per_1");
        }
        other => panic!("expected CardAction, got {:?}", std::mem::discriminant(&other)),
    }
}

#[test]
fn card_action_falls_back_to_open_message_id_on_action() {
    // Older callback shapes put the message id on the action object; the
    // extraction still threads it through.
    let payload = br#"{
            "header": { "event_type": "card.action.trigger", "event_id": "e_card2" },
            "event": {
                "action": {
                    "tag": "button",
                    "open_message_id": "om_switch_card",
                    "value": { "action": "switch", "op": "topic_adopt", "chat_id": "oc_1", "thread_id": "oc_1", "session_id": "ses_abc" }
                }
            }
        }"#;
    let frame = event_frame(payload);
    match process_frame(&frame, &mut DedupeSet::new(10), &[]) {
        FrameAction::CardAction(v) => assert_eq!(v["open_message_id"], "om_switch_card"),
        other => panic!("expected CardAction, got {:?}", std::mem::discriminant(&other)),
    }
}

// --- DedupeSet: bounded, evicts on overflow ---

#[test]
fn dedupe_set_evicts_only_the_oldest_id_when_over_cap() {
    let mut seen = DedupeSet::new(3);
    assert!(!seen.check_and_insert("a"));
    assert!(!seen.check_and_insert("b"));
    assert!(!seen.check_and_insert("c"));
    assert!(!seen.check_and_insert("d"));
    // The newest and middle ids still dedupe; only the oldest was evicted.
    assert!(seen.check_and_insert("d"));
    assert!(seen.check_and_insert("b"));
    assert!(seen.check_and_insert("c"));
    assert!(!seen.check_and_insert("a"));
    assert!(seen.check_and_insert("a"));
}

/// Transport-level tests: cola's real WS client dials a local fake Feishu
/// (the endpoint URL comes from the fake HTTP server), so the socket read/write
/// loop — pong, acks, dispatch, card response, close, reconnect — runs against
/// a real connection in CI with no credentials and no external network.
#[cfg(test)]
mod transport_tests {
    use super::*;
    use crate::bridge::handler::CardActionResult;
    use crate::bridge::{EventSink, IncomingMessage};
    use crate::config::FeishuConfig;
    use crate::feishu::client::Client;
    use crate::test_http::TestHttpServer;
    use crate::test_ws::TestWsServer;
    use base64::Engine as _;
    use tokio::sync::Notify;

    /// An `EventSink` that records what reached the bridge side of the socket.
    #[derive(Default)]
    struct RecordingSink {
        texts: Mutex<Vec<String>>,
        actions: Mutex<Vec<serde_json::Value>>,
        /// Each dispatched message's downloaded file names, in dispatch order.
        files: Mutex<Vec<Vec<String>>>,
        /// Each dispatched message's downloaded image count, in dispatch order.
        images: Mutex<Vec<usize>>,
        deliveries: Mutex<Vec<(String, Vec<String>, usize)>>,
    }

    #[async_trait::async_trait]
    impl EventSink for RecordingSink {
        async fn handle_message(&self, msg: IncomingMessage) {
            let files: Vec<String> = msg.files.iter().map(|file| file.name.clone()).collect();
            let images = msg.images.len();
            self.deliveries
                .lock()
                .await
                .push((msg.text.clone(), files.clone(), images));
            self.images.lock().await.push(images);
            self.files.lock().await.push(files);
            self.texts.lock().await.push(msg.text);
        }

        async fn handle_card_action(&self, value: serde_json::Value) -> Option<CardActionResult> {
            self.actions.lock().await.push(value);
            Some(CardActionResult {
                card: Some(serde_json::json!({ "schema": "2.0" })),
                toast: Some("已处理".into()),
            })
        }
    }

    /// A sink whose card handler blocks until the test releases it — the shape
    /// of a handler stuck on a slow backend.
    struct BlockingSink {
        started: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl EventSink for BlockingSink {
        async fn handle_message(&self, _msg: IncomingMessage) {}

        async fn handle_card_action(&self, _value: serde_json::Value) -> Option<CardActionResult> {
            self.started.notify_one();
            self.release.notified().await;
            Some(CardActionResult {
                card: Some(serde_json::json!({ "schema": "2.0", "late": true })),
                toast: Some("late".into()),
            })
        }
    }

    /// A sink whose card handler panics — the detached task must contain it.
    struct PanickingSink;

    #[async_trait::async_trait]
    impl EventSink for PanickingSink {
        async fn handle_message(&self, _msg: IncomingMessage) {}

        async fn handle_card_action(&self, _value: serde_json::Value) -> Option<CardActionResult> {
            panic!("card handler exploded");
        }
    }

    /// A sink whose message handler blocks on its first `!` command until
    /// released, recording every message that reaches it.
    struct BlockingMessageSink {
        started: Notify,
        release: Notify,
        texts: Mutex<Vec<String>>,
    }

    impl BlockingMessageSink {
        fn new() -> Self {
            Self {
                started: Notify::new(),
                release: Notify::new(),
                texts: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl EventSink for BlockingMessageSink {
        async fn handle_message(&self, msg: IncomingMessage) {
            if msg.text.starts_with('!') {
                self.started.notify_one();
                self.release.notified().await;
            }
            self.texts.lock().await.push(msg.text);
        }

        async fn handle_card_action(&self, _value: serde_json::Value) -> Option<CardActionResult> {
            None
        }
    }

    /// A sink that refuses every admission (a non-Host / unclaimed Principal),
    /// recording that the gate ran and the text it was asked to judge.
    struct DenyStaleSink {
        admissions: std::sync::atomic::AtomicUsize,
        texts: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl EventSink for DenyStaleSink {
        async fn admit(&self, msg: &IncomingMessage) -> bool {
            self.admissions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.texts.lock().await.push(msg.text.clone());
            false
        }

        async fn handle_message(&self, _msg: IncomingMessage) {}

        async fn handle_card_action(&self, _value: serde_json::Value) -> Option<CardActionResult> {
            None
        }
    }

    /// The fake HTTP response serving a WS endpoint, in Feishu's shape
    /// (`data.URL` is uppercase on the wire).
    fn ws_endpoint_route(url: &str) -> String {
        serde_json::json!({
            "code": 0,
            "msg": "ok",
            "data": { "URL": url },
        })
        .to_string()
    }

    fn test_client(base_url: String) -> Arc<dyn Platform> {
        Arc::new(Client::for_test_server(
            FeishuConfig {
                app_id: "cli_test".into(),
                app_secret: "secret_test".into(),
            },
            base_url,
        ))
    }

    /// The two fake servers wired into one another, plus the client and WS
    /// state the transport tests drive. `_http` must outlive the test: dropping
    /// it aborts its accept task, and the dial-in fetches its token first.
    struct TestRig {
        http: TestHttpServer,
        ws: TestWsServer,
        feishu: Arc<dyn Platform>,
        state: Arc<WsState>,
    }

    async fn rig() -> TestRig {
        rig_with_budget(CARD_ACK_BUDGET).await
    }

    async fn rig_with_budget(card_ack_budget: Duration) -> TestRig {
        let http = TestHttpServer::start().await;
        let ws = TestWsServer::start().await;
        http.route("POST", "/callback/ws/endpoint", 200, ws_endpoint_route(&ws.url()));
        TestRig {
            feishu: test_client(http.base_url()),
            state: Arc::new(WsState::with_card_ack_budget(card_ack_budget)),
            http,
            ws,
        }
    }

    /// A rig whose keepalive/event-idle clocks are scaled down so a real-time
    /// test can exercise a reconnect without waiting an hour or racing paused
    /// virtual time against a real socket.
    async fn rig_with_liveness(
        ping_interval: Duration,
        ping_timeout: Duration,
        event_idle_timeout: Duration,
    ) -> TestRig {
        let mut rig = rig().await;
        let mut state = WsState::with_card_ack_budget(CARD_ACK_BUDGET);
        state.ping_interval = ping_interval;
        state.ping_timeout = ping_timeout;
        state.event_idle_timeout = event_idle_timeout;
        rig.state = Arc::new(state);
        rig
    }

    /// Encode a "type: event" frame holding `payload`, the way Feishu sends one.
    fn event_bytes(payload: &[u8]) -> Vec<u8> {
        pbbp2::encode(
            &Routing {
                seq_id: 42,
                service: 1,
                method: 1,
                ..Routing::default()
            },
            &[("type", "event")],
            payload,
        )
    }

    /// A group-topic `im.message.receive_v1` payload: the message carries a
    /// `thread_id`, so the inbound path's span must record both chat and topic.
    fn topic_receive_payload(event_id: &str, create_time_ms: i64) -> Vec<u8> {
        format!(
            r#"{{"header":{{"event_id":"{}","event_type":"im.message.receive_v1","create_time":"{}"}},"event":{{"sender":{{"sender_id":{{"open_id":"ou_1"}}}},"message":{{"message_id":"om_topic","chat_id":"oc_topic","chat_type":"group","thread_id":"omt_topic","message_type":"text","content":"{{\"text\":\"hi\"}}"}}}}}}"#,
            event_id, create_time_ms
        )
        .into_bytes()
    }

    /// An `im.message.receive_v1` payload for `msg_type`, carrying `content`
    /// verbatim — the shapes the inbound file paths must read.
    fn media_receive_payload(
        event_id: &str,
        create_time_ms: i64,
        message_id: &str,
        msg_type: &str,
        content: &str,
    ) -> Vec<u8> {
        let content = serde_json::to_string(content).expect("content is a JSON string");
        format!(
            r#"{{"header":{{"event_id":"{}","event_type":"im.message.receive_v1","create_time":"{}"}},"event":{{"sender":{{"sender_id":{{"open_id":"ou_1"}}}},"message":{{"message_id":"{message_id}","chat_id":"oc_1","chat_type":"p2p","message_type":"{msg_type}","content":{content}}}}}}}"#,
            event_id, create_time_ms
        )
        .into_bytes()
    }

    /// The `user_card_content` read(s) the receive path made — its
    /// rendered-view follow-up (#1353). Text, image and file messages must
    /// leave this empty: the guard is structural, not a runtime guess.
    fn card_view_reads(rig: &TestRig) -> Vec<String> {
        rig.http
            .requests()
            .into_iter()
            .filter(|request| {
                request.query_param("card_msg_content_type").as_deref() == Some("user_card_content")
            })
            .map(|request| request.path)
            .collect()
    }

    /// The fake `GET /messages/{id}?card_msg_content_type=user_card_content`
    /// answer: Feishu's envelope carrying the rendered card JSON as a string.
    fn card_view_body(view: serde_json::Value) -> String {
        serde_json::json!({
            "code": 0,
            "msg": "ok",
            "data": { "items": [ { "body": { "content": view.to_string() } } ] }
        })
        .to_string()
    }

    /// A `raw_card_content` `interactive` event's content: the CardKit wrapper
    /// the extractor cannot read, so the receive path degrades to `[其他消息]`
    /// without the rendered view.
    const FORWARDED_CARD_CONTENT: &str =
        r#"{"json_card":"{\"schema\":\"2.0\",\"body\":{\"id\":\"_1\",\"property\":{\"elements\":[]}}}"}"#;

    /// The raw content a directly forwarded Card JSON 2.0 message actually
    /// carries: Feishu's legacy 1.0 fallback copy — a title, the upgrade
    /// placeholder `img`, and 「请升级至最新版本客户端，以查看内容」 (#1355).
    const LEGACY_FALLBACK_CARD_CONTENT: &str = r#"{"title":"✅ 完成\n自动重启是否出现黑窗 · d9cd53b · 12-11","elements":[[{"tag":"img","image_key":"img_placeholder"},{"tag":"text","text":"请升级至最新版本客户端，以查看内容"},{"tag":"text","text":""}]]}"#;

    /// A readable 1.0 card's own raw content: one real image, no fallback copy
    /// (#1355).
    const LEGACY_CARD_CONTENT: &str =
        r#"{"title":"截图","elements":[[{"tag":"img","image_key":"img_real"}]]}"#;

    /// Register the tenant-token fetch every real `Client` call starts with.
    fn serve_token(rig: &TestRig) {
        rig.http.route(
            "POST",
            "/open-apis/auth/v3/tenant_access_token/internal",
            200,
            r#"{"code":0,"msg":"ok","tenant_access_token":"t-abc","expire":7200}"#,
        );
    }

    fn card_action_payload() -> Vec<u8> {
        serde_json::json!({
            "header": { "event_type": "card.action.trigger", "event_id": "e_card" },
            "event": {
                "context": { "open_message_id": "om_1", "open_chat_id": "c1" },
                "action": {
                    "tag": "button",
                    "value": {
                        "action": "perm",
                        "reply": "once",
                        "request_id": "p1",
                        "session_id": "s1"
                    }
                }
            }
        })
        .to_string()
        .into_bytes()
    }

    /// Poll (bounded) until `want` messages reached the sink; the dispatch runs
    /// on a spawned task after the ack is written.
    async fn wait_for_texts(sink: &RecordingSink, want: usize) {
        wait_for_texts_within(sink, want, Duration::from_secs(1)).await;
    }

    /// [`wait_for_texts`] with an explicit budget — for a step that must first
    /// wait out a bound of its own (the forwarded card's view-read degrade).
    async fn wait_for_texts_within(sink: &RecordingSink, want: usize, budget: Duration) {
        let deadline = tokio::time::Instant::now() + budget;
        while tokio::time::Instant::now() < deadline {
            if sink.texts.lock().await.len() >= want {
                return;
            }
            sleep(Duration::from_millis(5)).await;
        }
        panic!("only {} messages were dispatched", sink.texts.lock().await.len());
    }

    #[test]
    fn ws_endpoint_service_id_is_read_from_the_query() {
        assert_eq!(
            ws_service_id("wss://msg.example/ws/v2?device_id=d&service_id=42&x=1"),
            42
        );
        assert_eq!(ws_service_id("wss://msg.example/ws/v2?device_id=d"), 0);
        assert_eq!(ws_service_id("not a url"), 0);
    }

    #[tokio::test]
    async fn transport_answers_heartbeats_acks_and_dispatches() {
        let rig = rig().await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();

        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });

        let mut socket = rig.ws.accept().await;

        // The client's keepalive ping carries the service id from the endpoint
        // URL; Feishu routes control frames by it and ignores service 0.
        let ping = socket
            .next_client_ping(Duration::from_secs(5))
            .await
            .expect("client keepalive ping");
        let ping = Frame::decode(&ping).expect("client ping decodes");
        assert_eq!(ping.headers.get("type").map(String::as_str), Some("ping"));
        assert_eq!(ping.routing.service, 1234);
        assert_eq!(ping.routing.method, 0);

        // The server's protocol heartbeat ping must be answered with a pong.
        socket.send_binary(pbbp2::ping(1)).await;
        let pong = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("pong decodes");
        assert_eq!(pong.headers.get("type").map(String::as_str), Some("pong"));

        // A message event is acked (code 200, null data, echoed routing) and
        // then dispatched to the sink.
        let payload = receive_payload("e_transport", jiff::Timestamp::now().as_millisecond());
        let frame_bytes = event_bytes(&payload);
        socket.send_binary(frame_bytes.clone()).await;
        let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).expect("ack json");
        assert_eq!(ack_json["code"], 200);
        assert_eq!(ack_json["data"], serde_json::Value::Null);
        assert_eq!(ack.routing.seq_id, 42, "the ack must echo the request routing");
        wait_for_texts(&recorder, 1).await;
        assert_eq!(recorder.texts.lock().await[0], "hi");
        assert!(
            card_view_reads(&rig).is_empty(),
            "a text receive never reads a card view: {:?}",
            card_view_reads(&rig)
        );

        // A re-delivery of the same event id is acked but not dispatched twice.
        socket.send_binary(frame_bytes).await;
        let dup = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("dup ack decodes");
        let dup_json: serde_json::Value = serde_json::from_slice(&dup.payload).unwrap();
        assert_eq!(dup_json["code"], 200);
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            recorder.texts.lock().await.len(),
            1,
            "a duplicate must not dispatch twice"
        );

        // A card action is dispatched and answered on the same socket with the
        // result card + toast, base64-wrapped like the Lark SDK does.
        socket.send_binary(event_bytes(&card_action_payload())).await;
        let resp =
            Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("card response decodes");
        let resp_json: serde_json::Value = serde_json::from_slice(&resp.payload).unwrap();
        assert_eq!(resp_json["code"], 200);
        assert_eq!(
            resp.routing.seq_id, 42,
            "the card response must echo the request routing"
        );
        assert_eq!(resp.routing.service, 1);
        assert_eq!(resp.routing.method, 1);
        let data = base64::engine::general_purpose::STANDARD
            .decode(resp_json["data"].as_str().expect("data is base64"))
            .expect("data decodes");
        let inner: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(inner["toast"]["content"], "已处理");
        assert_eq!(inner["card"]["data"]["schema"], "2.0");
        assert_eq!(recorder.actions.lock().await[0]["request_id"], "p1");

        // A clean server close ends the loop with Ok.
        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// The whole receive path for a media attachment: a `file` event, a
    /// rich-text `post` event with a top-level `files[]`, and an `image` event
    /// each reach the sink with their payload downloaded and the named body
    /// (ADR-0076's inbound amendment). None of them may take the forwarded
    /// card's rendered-view read (#1353): the guard is structural. This is the
    /// seam the bridge-mock tests bypass — if the wiring stopped passing the
    /// refs, the file would silently vanish again.
    #[tokio::test]
    async fn media_events_download_their_attachments_through_the_receive_path() {
        let rig = rig().await;
        rig.http.route(
            "POST",
            "/open-apis/auth/v3/tenant_access_token/internal",
            200,
            r#"{"code":0,"msg":"ok","tenant_access_token":"t-abc","expire":7200}"#,
        );
        rig.http.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_file/resources/file_v3_1",
            200,
            "application/pdf",
            b"%PDF-1.7".to_vec(),
        );
        rig.http.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_post/resources/file_v3_2",
            200,
            "application/octet-stream",
            b"# notes".to_vec(),
        );
        rig.http.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_image/resources/img_msg",
            200,
            "image/png",
            b"\x89PNG\r\n".to_vec(),
        );

        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;

        // A `file` message: the body names it, and the file is downloaded.
        socket
            .send_binary(event_bytes(&media_receive_payload(
                "e_file",
                jiff::Timestamp::now().as_millisecond(),
                "om_file",
                "file",
                r#"{"file_key":"file_v3_1","file_name":"P3173R0.pdf"}"#,
            )))
            .await;
        // A rich-text `post` whose top-level `files[]` carries a text file.
        socket
            .send_binary(event_bytes(&media_receive_payload(
                "e_post",
                jiff::Timestamp::now().as_millisecond(),
                "om_post",
                "post",
                r#"{"content":[[{"tag":"text","text":"我发这个文件吧"}]],"files":[{"file_key":"file_v3_2","file_name":"notes.md","is_folder":false}]}"#,
            )))
            .await;
        // A standalone image message: its image is downloaded from its own key.
        socket
            .send_binary(event_bytes(&media_receive_payload(
                "e_image",
                jiff::Timestamp::now().as_millisecond(),
                "om_image",
                "image",
                r#"{"image_key":"img_msg"}"#,
            )))
            .await;

        wait_for_texts(&recorder, 3).await;
        let deliveries = recorder.deliveries.lock().await.clone();
        assert_eq!(deliveries.len(), 3, "{deliveries:?}");
        for (text, expected_files, expected_images) in [
            ("[文件: P3173R0.pdf]", vec!["P3173R0.pdf".to_string()], 0),
            (
                "我发这个文件吧\n[文件: notes.md]",
                vec!["notes.md".to_string()],
                0,
            ),
            ("[图片]", vec![], 1),
        ] {
            assert!(
                deliveries.iter().any(|(actual, files, images)| actual == text
                    && files == &expected_files
                    && *images == expected_images),
                "missing delivery {text:?} with files {expected_files:?} and {expected_images} image(s): {deliveries:?}"
            );
        }
        assert!(
            card_view_reads(&rig).is_empty(),
            "file/post/image receive paths never read a card view: {:?}",
            card_view_reads(&rig)
        );

        socket.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
    }

    /// A directly forwarded Card JSON 2.0 message arrives as a NEW `interactive`
    /// event whose raw content is the CardKit wrapper. The receive path must
    /// read the rendered view and hand the model the body, not `[其他消息]`
    /// (#1353).
    #[tokio::test]
    async fn a_forwarded_card_yields_its_rendered_body() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "GET",
            "/open-apis/im/v1/messages/om_forward",
            200,
            card_view_body(serde_json::json!({
                "schema": "2.0",
                "header": { "title": { "tag": "plain_text", "content": "✍️ responding" } },
                "body": { "elements": [
                    { "tag": "markdown", "content": "**改动已合入**" }
                ] }
            })),
        );

        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;

        socket
            .send_binary(event_bytes(&media_receive_payload(
                "e_forward",
                jiff::Timestamp::now().as_millisecond(),
                "om_forward",
                "interactive",
                FORWARDED_CARD_CONTENT,
            )))
            .await;
        let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).expect("ack json");
        assert_eq!(ack_json["code"], 200);

        wait_for_texts(&recorder, 1).await;
        assert_eq!(
            recorder.texts.lock().await.as_slice(),
            ["[卡片] **改动已合入**"],
            "the prompt carries the rendered body behind §6's label, never the CardKit wrapper"
        );
        assert_eq!(
            card_view_reads(&rig),
            vec!["/open-apis/im/v1/messages/om_forward".to_string()]
        );

        socket.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
    }

    /// A forwarded card's image is attached, not merely marked: the view's
    /// `img_key` joins the message's own keys so `[图片]` and the prompt
    /// attachment agree (#1353). The raw wrapper carries no key, so the served
    /// resource under `img_view` proves the view was the source.
    #[tokio::test]
    async fn a_forwarded_card_attaches_the_views_image() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "GET",
            "/open-apis/im/v1/messages/om_forward",
            200,
            card_view_body(serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "markdown", "content": "截图如下" },
                    { "tag": "img", "img_key": "img_view" }
                ] }
            })),
        );
        rig.http.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_forward/resources/img_view",
            200,
            "image/png",
            b"\x89PNG\r\n".to_vec(),
        );

        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;

        socket
            .send_binary(event_bytes(&media_receive_payload(
                "e_forward_img",
                jiff::Timestamp::now().as_millisecond(),
                "om_forward",
                "interactive",
                FORWARDED_CARD_CONTENT,
            )))
            .await;
        wait_for_texts(&recorder, 1).await;

        assert_eq!(
            recorder.texts.lock().await.as_slice(),
            ["[卡片] 截图如下\n[图片]"],
            "the marker and the attachment come from the same rendered view"
        );
        assert_eq!(*recorder.images.lock().await, vec![1], "one prompt attachment");
        assert!(
            rig.http
                .requests()
                .iter()
                .any(|request| request.path.ends_with("/resources/img_view")),
            "the image download names the view's img_key, not a raw-wrapper key"
        );

        socket.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
    }

    /// The raw legacy fallback copy a forwarded Card JSON 2.0 message carries
    /// is decoration, not the card: the prompt takes the view's prose and the
    /// fallback's upgrade-placeholder `img` never becomes an attachment. The
    /// placeholder resource IS served, so a path that still walks the raw copy
    /// downloads it and fails here (#1355, ADR-0131 §5.2).
    #[tokio::test]
    async fn a_legacy_fallback_card_does_not_attach_its_placeholder_image() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "GET",
            "/open-apis/im/v1/messages/om_legacy",
            200,
            card_view_body(serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "markdown", "content": "**改动已合入**\n自动重启不再出现黑窗" }
                ] }
            })),
        );
        rig.http.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_legacy/resources/img_placeholder",
            200,
            "image/png",
            b"\x89PNG\r\n".to_vec(),
        );

        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;

        socket
            .send_binary(event_bytes(&media_receive_payload(
                "e_legacy_placeholder",
                jiff::Timestamp::now().as_millisecond(),
                "om_legacy",
                "interactive",
                LEGACY_FALLBACK_CARD_CONTENT,
            )))
            .await;
        wait_for_texts(&recorder, 1).await;

        assert_eq!(
            recorder.texts.lock().await.as_slice(),
            ["[卡片] **改动已合入**\n自动重启不再出现黑窗"],
            "the prompt carries the rendered view's prose"
        );
        assert_eq!(
            recorder.images.lock().await.as_slice(),
            [0],
            "the fallback's upgrade-placeholder illustration is decoration, not a ref"
        );
        assert!(
            !rig.http
                .requests()
                .iter()
                .any(|request| request.path.ends_with("/resources/img_placeholder")),
            "the placeholder image is never downloaded"
        );
        assert_eq!(
            card_view_reads(&rig),
            vec!["/open-apis/im/v1/messages/om_legacy".to_string()],
            "the guard filters refs the message already carried; it adds no read"
        );

        socket.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
    }

    /// A readable 1.0 raw card of the same `interactive` shape carries no
    /// fallback copy, so its own image is real and still attaches — the guard
    /// only filters the legacy placeholder (#1355).
    #[tokio::test]
    async fn a_readable_legacy_card_still_attaches_its_own_image() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "GET",
            "/open-apis/im/v1/messages/om_legacy",
            200,
            card_view_body(serde_json::json!({
                "config": {},
                "elements": [
                    { "tag": "markdown", "content": "截图如下" }
                ]
            })),
        );
        rig.http.route_raw(
            "GET",
            "/open-apis/im/v1/messages/om_legacy/resources/img_real",
            200,
            "image/png",
            b"\x89PNG\r\n".to_vec(),
        );

        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;

        socket
            .send_binary(event_bytes(&media_receive_payload(
                "e_legacy_image",
                jiff::Timestamp::now().as_millisecond(),
                "om_legacy",
                "interactive",
                LEGACY_CARD_CONTENT,
            )))
            .await;
        wait_for_texts(&recorder, 1).await;

        assert_eq!(
            recorder.texts.lock().await.as_slice(),
            ["[卡片] 截图如下"],
            "the prompt carries the rendered view's prose"
        );
        assert_eq!(
            recorder.images.lock().await.as_slice(),
            [1],
            "a real 1.0 raw image is part of the card and still attaches"
        );
        assert!(
            rig.http
                .requests()
                .iter()
                .any(|request| request.path.ends_with("/resources/img_real")),
            "the download names the raw card's own image key"
        );

        socket.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
    }

    /// A parked rendered-view read neither holds the ack/next frame nor escapes
    /// its 500ms bound: the forwarded message degrades to `[其他消息]`, and a
    /// follow-up text event is still acked and delivered while the read hangs.
    #[tokio::test]
    async fn a_parked_card_view_read_degrades_without_holding_the_ws_loop() {
        let rig = rig().await;
        serve_token(&rig);
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let handler_entered = Arc::clone(&entered);
        let handler_release = Arc::clone(&release);
        let body = card_view_body(serde_json::json!({
            "schema": "2.0",
            "body": { "elements": [ { "tag": "markdown", "content": "迟到的正文" } ] }
        }));
        rig.http
            .route_async_dynamic("GET", "/open-apis/im/v1/messages/om_forward", move |_request| {
                let entered = Arc::clone(&handler_entered);
                let release = Arc::clone(&handler_release);
                let body = body.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    crate::test_http::DynamicResponse::new(200, "application/json", body)
                }
            });

        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;

        socket
            .send_binary(event_bytes(&media_receive_payload(
                "e_forward_parked",
                jiff::Timestamp::now().as_millisecond(),
                "om_forward",
                "interactive",
                FORWARDED_CARD_CONTENT,
            )))
            .await;
        let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).expect("ack json");
        assert_eq!(ack_json["code"], 200);
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the rendered-view read started");

        // While the read is parked, the next event's ack must still flow.
        socket
            .send_binary(event_bytes(&receive_payload(
                "e_after_parked",
                jiff::Timestamp::now().as_millisecond(),
            )))
            .await;
        let next_ack = Frame::decode(
            &tokio::time::timeout(Duration::from_secs(2), socket.next_binary(Duration::from_secs(5)))
                .await
                .expect("the next event's ack must not wait for the parked read"),
        )
        .expect("next ack decodes");
        let next_json: serde_json::Value = serde_json::from_slice(&next_ack.payload).expect("ack json");
        assert_eq!(next_json["code"], 200);

        // Both messages land: the follow-up immediately, the forwarded card's
        // placeholder once the read's own bound expires.
        wait_for_texts_within(&recorder, 2, Duration::from_secs(5)).await;
        let texts = recorder.texts.lock().await.clone();
        assert!(
            texts.contains(&"hi".to_string()),
            "the follow-up prompt is not held by the parked read: {texts:?}"
        );
        assert_eq!(
            texts.iter().filter(|text| text.as_str() == "[其他消息]").count(),
            1,
            "the parked read degrades to the placeholder inside the bound: {texts:?}"
        );

        release.notify_one();
        socket.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
    }

    /// A failed rendered-view read degrades to the placeholder and logs at
    /// DEBUG: the raw CardKit wrapper never reaches a prompt (#1353).
    #[tokio::test]
    async fn a_failed_forwarded_card_read_stays_a_placeholder() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "GET",
            "/open-apis/im/v1/messages/om_forward",
            403,
            r#"{"code":230002,"msg":"no card view"}"#,
        );
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();

        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let listener = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { connect_and_listen(&sink, &feishu, &state).await }
            });
            let mut socket = rig.ws.accept().await;
            socket
                .send_binary(event_bytes(&media_receive_payload(
                    "e_forward_failed",
                    jiff::Timestamp::now().as_millisecond(),
                    "om_forward",
                    "interactive",
                    FORWARDED_CARD_CONTENT,
                )))
                .await;
            wait_for_texts(&recorder, 1).await;
            socket.close().await;
            let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
        })
        .await;

        let text = recorder.texts.lock().await[0].clone();
        assert_eq!(text, "[其他消息]", "a failed read keeps the per-type placeholder");
        assert!(
            !text.contains("json_card"),
            "raw card JSON must never reach a prompt: {text}"
        );
        crate::bridge::test_support::assert_line_level(&logs, "view fetch failed", "DEBUG");
    }

    /// A view that fetched fine but folds to no prose (controls only) keeps the
    /// placeholder: the receive path has no body to inject (#1353).
    #[tokio::test]
    async fn a_forwarded_card_with_only_controls_keeps_the_placeholder() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "GET",
            "/open-apis/im/v1/messages/om_forward",
            200,
            card_view_body(serde_json::json!({
                "schema": "2.0",
                "body": { "elements": [
                    { "tag": "button", "text": { "tag": "plain_text", "content": "允许" } }
                ] }
            })),
        );
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();

        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let listener = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { connect_and_listen(&sink, &feishu, &state).await }
            });
            let mut socket = rig.ws.accept().await;
            socket
                .send_binary(event_bytes(&media_receive_payload(
                    "e_forward_controls",
                    jiff::Timestamp::now().as_millisecond(),
                    "om_forward",
                    "interactive",
                    FORWARDED_CARD_CONTENT,
                )))
                .await;
            wait_for_texts(&recorder, 1).await;
            socket.close().await;
            let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
        })
        .await;

        assert_eq!(
            recorder.texts.lock().await[0],
            "[其他消息]",
            "a view with no prose keeps the per-type placeholder"
        );
        crate::bridge::test_support::assert_line_level(&logs, "has no readable prose", "DEBUG");
    }

    /// ADR-0048: the inbound message path enters its chat/topic span at receipt
    /// — before any Session exists (this sink resolves none) — so even the
    /// transport lines are retrievable by the conversation. The receipt lines
    /// carry no chat of their own: their fields can only come from the span.
    #[tokio::test]
    async fn inbound_message_receipt_carries_chat_and_topic() {
        let rig = rig().await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();

        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let listener = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { connect_and_listen(&sink, &feishu, &state).await }
            });

            let mut socket = rig.ws.accept().await;
            socket
                .send_binary(event_bytes(&topic_receive_payload(
                    "e_topic",
                    jiff::Timestamp::now().as_millisecond(),
                )))
                .await;
            let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("ack decodes");
            let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).expect("ack json");
            assert_eq!(ack_json["code"], 200);
            wait_for_texts(&recorder, 1).await;

            socket.close().await;
            let result = tokio::time::timeout(Duration::from_secs(5), listener)
                .await
                .expect("listener task did not finish after close")
                .expect("listener task panicked");
            assert!(result.is_ok(), "a clean close should end the loop with Ok");
        })
        .await;

        let receipt = logs
            .lines()
            .find(|line| line.contains("WS event: type=im.message.receive_v1"))
            .unwrap_or_else(|| panic!("no inbound receipt line was captured:\n{logs}"));
        assert!(
            receipt.contains("chat=oc_topic"),
            "the receipt carries the chat: {receipt}"
        );
        assert!(
            receipt.contains("topic=omt_topic"),
            "the receipt carries the topic: {receipt}"
        );
    }

    /// ADR-0048: the full WS event payload is a payload dump — DEBUG, never
    /// INFO. The receipt line beside it stays INFO: it is the session trace's
    /// entry point.
    #[tokio::test]
    async fn the_ws_event_payload_dump_is_debug_not_info() {
        let rig = rig().await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();

        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let listener = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { connect_and_listen(&sink, &feishu, &state).await }
            });

            let mut socket = rig.ws.accept().await;
            socket
                .send_binary(event_bytes(&topic_receive_payload(
                    "e_payload",
                    jiff::Timestamp::now().as_millisecond(),
                )))
                .await;
            let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("ack decodes");
            let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).expect("ack json");
            assert_eq!(ack_json["code"], 200);
            wait_for_texts(&recorder, 1).await;

            socket.close().await;
            let result = tokio::time::timeout(Duration::from_secs(5), listener)
                .await
                .expect("listener task did not finish after close")
                .expect("listener task panicked");
            assert!(result.is_ok(), "a clean close should end the loop with Ok");
        })
        .await;

        let dump = crate::bridge::test_support::assert_line_level(&logs, "WS event payload:", "DEBUG");
        assert!(
            dump.contains("im.message.receive_v1"),
            "the dump carries the raw payload: {dump}"
        );
    }

    /// ADR-0048: the card-action ack-timing line is noise — DEBUG. The receipt
    /// that names the clicked action stays INFO (state transition).
    #[tokio::test]
    async fn the_card_action_ack_timing_is_debug_not_info() {
        let rig = rig().await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();

        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let listener = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { connect_and_listen(&sink, &feishu, &state).await }
            });

            let mut socket = rig.ws.accept().await;
            socket.send_binary(event_bytes(&card_action_payload())).await;
            let resp = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
                .expect("card response decodes");
            let resp_json: serde_json::Value = serde_json::from_slice(&resp.payload).unwrap();
            assert_eq!(resp_json["code"], 200);

            socket.close().await;
            let result = tokio::time::timeout(Duration::from_secs(5), listener)
                .await
                .expect("listener task did not finish after close")
                .expect("listener task panicked");
            assert!(result.is_ok(), "a clean close should end the loop with Ok");
        })
        .await;

        crate::bridge::test_support::assert_line_level(&logs, "Sent card action ack", "DEBUG");
        let receipt = crate::bridge::test_support::assert_line_level(&logs, "card action: action=", "INFO");
        // The clicked card's own message id is what a deferred Location Form's
        // ack paints (issue #1254), so the receipt must name it.
        assert!(
            receipt.contains("message_id=om_1"),
            "the click receipt names the card it landed on: {receipt}"
        );
    }

    /// A card action stuck in its handler must still be answered before Feishu's
    /// 3 s callback budget: the ack goes out at the budget and the handler's
    /// late result is dropped, never sent as a second frame.
    #[tokio::test]
    async fn slow_card_action_is_acked_before_the_handler_finishes() {
        let rig = rig_with_budget(Duration::from_millis(50)).await;
        let recorder = Arc::new(BlockingSink {
            started: Notify::new(),
            release: Notify::new(),
        });
        let sink: Arc<dyn EventSink> = recorder.clone();

        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });

        let mut socket = rig.ws.accept().await;
        socket.send_binary(event_bytes(&card_action_payload())).await;
        tokio::time::timeout(Duration::from_secs(5), recorder.started.notified())
            .await
            .expect("the handler is in flight");
        let resp = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("ack decodes");
        let resp_json: serde_json::Value = serde_json::from_slice(&resp.payload).unwrap();
        assert_eq!(resp_json["code"], 200);
        let data = base64::engine::general_purpose::STANDARD
            .decode(resp_json["data"].as_str().expect("data is base64"))
            .expect("data decodes");
        let inner: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(
            inner["toast"]["content"], "处理中…",
            "the budget ack must tell the user it is still working"
        );
        assert!(inner["card"].is_null(), "the original card must stay untouched");

        // Releasing the handler must not send its result frame after the ack.
        recorder.release.notify_one();
        assert!(
            socket.try_next_binary(Duration::from_millis(200)).await.is_none(),
            "the late card result must be dropped, not sent as a second frame"
        );

        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// A panicking handler must not take the connection down with it: the click
    /// is still answered (keeping the current card) and the next frame flows.
    #[tokio::test]
    async fn panicking_card_action_is_acked_and_the_connection_survives() {
        let rig = rig().await;
        let sink: Arc<dyn EventSink> = Arc::new(PanickingSink);

        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });

        let mut socket = rig.ws.accept().await;
        socket.send_binary(event_bytes(&card_action_payload())).await;
        let resp = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("ack decodes");
        let resp_json: serde_json::Value = serde_json::from_slice(&resp.payload).unwrap();
        assert_eq!(resp_json["code"], 200);
        let data = base64::engine::general_purpose::STANDARD
            .decode(resp_json["data"].as_str().expect("data is base64"))
            .expect("data decodes");
        let inner: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert!(
            inner.as_object().is_some_and(|o| o.is_empty()),
            "a panicking handler must keep the card, got: {inner}"
        );

        // The loop must still answer the next frame.
        socket
            .send_binary(event_bytes(&receive_payload(
                "e_after_panic",
                jiff::Timestamp::now().as_millisecond(),
            )))
            .await;
        let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("next ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_json["code"], 200);

        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    #[tokio::test]
    async fn event_loop_reconnects_after_the_server_drops_the_connection() {
        let rig = rig().await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();

        let reconnect = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { event_loop(&sink, &feishu, &state).await }
        });

        // First connection: drop it like a server restart would.
        let mut first = rig.ws.accept().await;
        first.close().await;

        // event_loop must dial again (backoff ~1s) and the new socket must be
        // fully operational, not merely connected.
        let mut second = tokio::time::timeout(Duration::from_secs(10), rig.ws.accept())
            .await
            .expect("event_loop did not reconnect");
        second.send_binary(pbbp2::ping(1)).await;
        let pong = Frame::decode(&second.next_binary(Duration::from_secs(5)).await).expect("pong decodes");
        assert_eq!(pong.headers.get("type").map(String::as_str), Some("pong"));

        // An event on the reconnected socket is acked and dispatched too.
        second
            .send_binary(event_bytes(&receive_payload(
                "e_reconnect",
                jiff::Timestamp::now().as_millisecond(),
            )))
            .await;
        let ack = Frame::decode(&second.next_binary(Duration::from_secs(5)).await).expect("ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_json["code"], 200);
        wait_for_texts(&recorder, 1).await;
        assert_eq!(recorder.texts.lock().await[0], "hi");

        reconnect.abort();
    }

    /// A connection that proved live resets the reconnect backoff, so a later
    /// drop reconnects after 1s instead of inheriting the previous attempt's
    /// 2s/4s/30s delay.
    #[tokio::test]
    async fn a_live_connection_resets_the_reconnect_backoff() {
        let rig = rig().await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let ((), logs) = crate::bridge::test_support::capture_logs(async {
            let reconnect = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { event_loop(&sink, &feishu, &state).await }
            });

            let mut first = rig.ws.accept().await;
            first.close().await;

            let mut second = tokio::time::timeout(Duration::from_secs(5), rig.ws.accept())
                .await
                .expect("first reconnect missed");
            second
                .send_binary(event_bytes(&receive_payload("e_live", now_ms())))
                .await;
            let _ = Frame::decode(&second.next_binary(Duration::from_secs(5)).await)
                .expect("live event ack decodes");
            wait_for_texts(&recorder, 1).await;
            second.close().await;

            let _third = tokio::time::timeout(Duration::from_secs(5), rig.ws.accept())
                .await
                .expect("second reconnect missed");
            reconnect.abort();
        })
        .await;

        let reconnects: Vec<&str> = logs
            .lines()
            .filter(|line| line.contains("Reconnecting in"))
            .collect();
        assert_eq!(
            reconnects.len(),
            2,
            "expected two reconnect attempts in the log: {logs}"
        );
        assert!(
            reconnects
                .iter()
                .all(|line| line.contains("Reconnecting in 1s (attempt 1)")),
            "a live connection must reset attempt: {reconnects:?}"
        );
    }

    /// A real disconnect/reconnect through `event_loop` records the gap that
    /// the replay policy later consults.
    #[tokio::test]
    async fn event_loop_records_a_reconnect_gap() {
        let rig = rig().await;
        let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());
        let reconnect = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { event_loop(&sink, &feishu, &state).await }
        });

        let mut first = rig.ws.accept().await;
        let event_time = now_ms();
        first
            .send_binary(event_bytes(&receive_payload("e_gap_live", event_time)))
            .await;
        let ack =
            Frame::decode(&first.next_binary(Duration::from_secs(5)).await).expect("live event ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_json["code"], 200);
        first.close().await;

        let _second = tokio::time::timeout(Duration::from_secs(5), rig.ws.accept())
            .await
            .expect("reconnect missed");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !rig
                    .state
                    .recent_reconnect_gaps(tokio::time::Instant::now())
                    .await
                    .is_empty()
                {
                    return;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("event_loop must record the reconnect gap");
        let gaps = rig.state.recent_reconnect_gaps(tokio::time::Instant::now()).await;
        assert_eq!(gaps.len(), 1);
        assert!(
            (gaps[0].started_ms - event_time).abs() <= 1_000,
            "the gap must start at the last live event, got {:?} for event {event_time}",
            gaps[0]
        );
        assert!(gaps[0].started_ms <= gaps[0].ended_ms);
        assert!(gaps[0].ended_ms <= now_ms());
        reconnect.abort();
    }

    /// ADR-0067: a successful (re)connect attempts the Pending Card Updates at
    /// once — the REST half of Feishu reachability is independent of the WS
    /// half, so the reconnect is the earliest moment a restored REST path can
    /// be used. The first PATCH is transiently refused; the connect's drain
    /// retries and delivers it.
    #[tokio::test]
    async fn a_ws_connect_drains_pending_card_updates() {
        let rig = rig().await;
        // The drain's retry needs a working token fetch: the rig's HTTP server
        // only answers the WS-endpoint route by default.
        rig.http.route(
            "POST",
            "/open-apis/auth/v3/tenant_access_token/internal",
            200,
            r#"{"code":0,"msg":"ok","tenant_access_token":"t-abc","expire":7200}"#,
        );
        let patch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&patch_calls);
        rig.http
            .route_dynamic("PATCH", "/open-apis/im/v1/messages/om_pending", move |_| {
                if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    crate::test_http::DynamicResponse::new(
                        503,
                        "application/json",
                        r#"{"code":99999,"msg":"service unavailable"}"#,
                    )
                } else {
                    crate::test_http::DynamicResponse::new(
                        200,
                        "application/json",
                        r#"{"code":0,"msg":"ok"}"#,
                    )
                }
            });

        let delivery = Arc::new(crate::feishu::delivery::CardDelivery::new(rig.feishu.clone()));
        let card = serde_json::json!({ "elements": [] });
        let _ = delivery.update_message("om_pending", &card).await;
        assert!(delivery.pending("om_pending"), "the 503 is remembered");

        let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());
        let listener = tokio::spawn({
            let feishu: Arc<dyn Platform> = delivery.clone();
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;

        // The connect's drain delivered the pending update.
        tokio::time::timeout(Duration::from_secs(5), async {
            while delivery.pending("om_pending") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the connect drain must deliver the pending update");
        assert_eq!(
            patch_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the PATCH was retried exactly once"
        );

        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// An `im.message.receive_v1` payload carrying one @mention, so the receive
    /// path has to resolve the bot's open_id through REST.
    fn mention_receive_payload(event_id: &str, create_time_ms: i64) -> Vec<u8> {
        format!(
            r#"{{"header":{{"event_id":"{}","event_type":"im.message.receive_v1","create_time":"{}"}},"event":{{"sender":{{"sender_id":{{"open_id":"ou_1"}}}},"message":{{"message_id":"om_mention","chat_id":"oc_1","chat_type":"group","message_type":"text","content":"{{\"text\":\"@_user_1 hi\"}}","mentions":[{{"key":"@_user_1","id":{{"open_id":"ou_test_bot"}},"name":"cola"}}]}}}}}}"#,
            event_id, create_time_ms
        )
        .into_bytes()
    }

    /// A plain text `im.message.receive_v1` for an arbitrary chat and text.
    fn plain_receive_payload(event_id: &str, chat_id: &str, text: &str, create_time_ms: i64) -> Vec<u8> {
        serde_json::json!({
            "header": {
                "event_id": event_id,
                "event_type": "im.message.receive_v1",
                "create_time": create_time_ms.to_string(),
            },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_1" } },
                "message": {
                    "message_id": "om_plain",
                    "chat_id": chat_id,
                    "chat_type": "p2p",
                    "message_type": "text",
                    "content": serde_json::json!({ "text": text }).to_string(),
                }
            }
        })
        .to_string()
        .into_bytes()
    }

    /// The second incident signature: TCP stays up, inbound heartbeats keep
    /// resetting the read timeout, but no pong ever answers cola's own ping and
    /// no event arrives. A live connection must be replaced within two ping
    /// intervals; the read timeout alone never fires here.
    #[tokio::test]
    async fn a_connected_socket_whose_pings_go_unanswered_is_replaced() {
        let rig = rig_with_liveness(
            Duration::from_millis(10),
            Duration::from_millis(40),
            Duration::from_secs(5),
        )
        .await;
        let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());
        let loop_task = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { event_loop(&sink, &feishu, &state).await }
        });

        let mut first = rig.ws.accept().await;
        let mut heartbeats = tokio::time::interval(Duration::from_millis(10));
        let replaced = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    _ = heartbeats.tick() => {
                        // Server heartbeats arrive, but the server never answers
                        // the client's ping (outbound is blackholed). The client
                        // may close the old socket when it replaces it.
                        let _ = first.try_send_binary(pbbp2::ping(1)).await;
                    }
                    _ = rig.ws.accept() => return,
                }
            }
        })
        .await;
        assert!(
            replaced.is_ok(),
            "a socket with inbound heartbeats but no pong was never replaced"
        );
        loop_task.abort();
    }

    /// A healthy idle connection stays connected through the old five-minute
    /// threshold: pongs keep it live and a later event still works.
    #[tokio::test]
    async fn a_ponging_socket_with_five_minutes_of_silence_stays_connected() {
        let rig = rig_with_liveness(
            Duration::from_millis(10),
            Duration::from_secs(2),
            Duration::from_secs(5),
        )
        .await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let loop_task = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { event_loop(&sink, &feishu, &state).await }
        });

        let mut socket = rig.ws.accept().await;
        let silence = tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                tokio::select! {
                    ping = socket.next_client_ping(Duration::from_secs(1)) => {
                        let bytes = ping.expect("the client keeps sending keepalive pings");
                        let request = Frame::decode(&bytes).expect("client ping decodes");
                        socket.send_binary(pbbp2::pong(&request)).await;
                    }
                    _ = rig.ws.accept() => {
                        panic!("an idle ponging socket must not be replaced");
                    }
                }
            }
        })
        .await;
        assert!(
            silence.is_err(),
            "the 330s silence must elapse without a reconnect"
        );

        socket
            .send_binary(event_bytes(&receive_payload("e_after_idle", now_ms())))
            .await;
        let ack = Frame::decode(&socket.next_binary(Duration::from_secs(2)).await)
            .expect("event after idle silence ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_json["code"], 200);
        wait_for_texts(&recorder, 1).await;
        assert_eq!(recorder.texts.lock().await[0], "hi");

        loop_task.abort();
    }

    /// The longer event-idle watchdog still replaces a ponging socket whose
    /// event subscription silently stopped delivering.
    #[tokio::test]
    async fn a_ponging_socket_with_no_events_is_replaced_after_event_idle_timeout() {
        let rig = rig_with_liveness(
            Duration::from_millis(10),
            Duration::from_millis(200),
            Duration::from_millis(80),
        )
        .await;
        let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());
        let loop_task = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { event_loop(&sink, &feishu, &state).await }
        });

        let mut first = rig.ws.accept().await;
        let (ponged_tx, ponged_rx) = tokio::sync::oneshot::channel();
        let responder = tokio::spawn(async move {
            let mut ponged_tx = Some(ponged_tx);
            while let Some(bytes) = first.next_client_ping(Duration::from_secs(1)).await {
                let request = Frame::decode(&bytes).expect("client ping decodes");
                if first.try_send_binary(pbbp2::pong(&request)).await.is_err() {
                    break;
                }
                if let Some(tx) = ponged_tx.take() {
                    let _ = tx.send(());
                }
            }
        });
        tokio::time::timeout(Duration::from_secs(2), ponged_rx)
            .await
            .expect("the responder answered a ping")
            .expect("the responder sent a pong");
        let replaced = tokio::time::timeout(Duration::from_secs(5), rig.ws.accept()).await;
        assert!(
            replaced.is_ok(),
            "a ponging socket with no events was never replaced"
        );
        responder.abort();
        loop_task.abort();
    }

    /// The first incident's inline REST trap: resolving the bot open_id for a
    /// mention happens on the receive loop, so one hung `bot/v3/info` request
    /// stops every later event (and its ack) forever.
    #[tokio::test]
    async fn a_hung_bot_info_read_does_not_stall_later_events() {
        let mut rig = rig().await;
        serve_token(&rig);
        rig.http
            .route_async_dynamic("GET", "/open-apis/bot/v3/info", |_| async {
                std::future::pending::<crate::test_http::DynamicResponse>().await
            });
        let mut state = WsState::with_card_ack_budget(CARD_ACK_BUDGET);
        state.bot_open_id_timeout = Duration::from_millis(50);
        rig.state = Arc::new(state);
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });

        let mut socket = rig.ws.accept().await;
        let now = jiff::Timestamp::now().as_millisecond();
        socket
            .send_binary(event_bytes(&mention_receive_payload("e_mention", now)))
            .await;
        let first_ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
            .expect("mention event ack decodes");
        let first_ack_json: serde_json::Value = serde_json::from_slice(&first_ack.payload).unwrap();
        assert_eq!(first_ack_json["code"], 200);

        // The loop must keep reading/acking/dispatching the next event even
        // though the mention's bot-info read is still hung.
        socket
            .send_binary(event_bytes(&topic_receive_payload("e_after", now)))
            .await;
        let ack = Frame::decode(&socket.next_binary(Duration::from_secs(2)).await)
            .expect("the event after the hung bot-info read must still be acked");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_json["code"], 200);
        wait_for_texts_within(&recorder, 2, Duration::from_secs(2)).await;
        assert!(
            recorder.texts.lock().await.iter().any(|text| text == "hi"),
            "both the later message and the timed-out mention must reach the sink"
        );

        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// The bot open_id is fetched once and cached across later mentions.
    #[tokio::test]
    async fn a_resolved_bot_open_id_is_cached_across_mentions() {
        let rig = rig().await;
        serve_token(&rig);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        rig.http.route_dynamic("GET", "/open-apis/bot/v3/info", move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            crate::test_http::DynamicResponse::new(
                200,
                "application/json",
                r#"{"code":0,"msg":"ok","bot":{"open_id":"ou_test_bot"}}"#,
            )
        });
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });

        let mut socket = rig.ws.accept().await;
        let now = jiff::Timestamp::now().as_millisecond();
        for event_id in ["e_mention_1", "e_mention_2"] {
            socket
                .send_binary(event_bytes(&mention_receive_payload(event_id, now)))
                .await;
            let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
                .expect("mention ack decodes");
            let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
            assert_eq!(ack_json["code"], 200);
        }
        wait_for_texts(&recorder, 2).await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second mention must hit the cached bot open_id"
        );

        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// A mention whose bot-info lookup stalls must hold a later message in the
    /// same chat behind it — prompt order is receipt order.
    #[tokio::test]
    async fn a_stalled_mention_does_not_let_a_later_message_overtake_it() {
        let rig = rig().await;
        serve_token(&rig);
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let handler_entered = Arc::clone(&entered);
        let handler_release = Arc::clone(&release);
        rig.http
            .route_async_dynamic("GET", "/open-apis/bot/v3/info", move |_| {
                let entered = Arc::clone(&handler_entered);
                let release = Arc::clone(&handler_release);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    crate::test_http::DynamicResponse::new(
                        200,
                        "application/json",
                        r#"{"code":0,"msg":"ok","bot":{"open_id":"ou_test_bot"}}"#,
                    )
                }
            });
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });

        let mut socket = rig.ws.accept().await;
        let now = jiff::Timestamp::now().as_millisecond();
        socket
            .send_binary(event_bytes(&mention_receive_payload("e_first", now)))
            .await;
        let _ = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("first ack decodes");
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the mention's bot-info read started");

        socket
            .send_binary(event_bytes(&plain_receive_payload(
                "e_second", "oc_1", "second", now,
            )))
            .await;
        let _ = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("second ack decodes");
        sleep(Duration::from_millis(100)).await;
        assert!(
            recorder.texts.lock().await.is_empty(),
            "the later message must not overtake the stalled earlier one"
        );

        release.notify_one();
        wait_for_texts(&recorder, 2).await;
        let texts = recorder.texts.lock().await.clone();
        assert_eq!(texts.len(), 2);
        assert_eq!(
            texts[1], "second",
            "the earlier mention must reach the sink first: {texts:?}"
        );

        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// A write that never drains must time out instead of parking forever.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_ws_write_times_out() {
        struct PendingSink;
        impl futures_util::Sink<tokio_tungstenite::tungstenite::Message> for PendingSink {
            type Error = tokio_tungstenite::tungstenite::Error;
            fn poll_ready(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Pending
            }
            fn start_send(
                self: std::pin::Pin<&mut Self>,
                _item: tokio_tungstenite::tungstenite::Message,
            ) -> Result<(), Self::Error> {
                unreachable!("a pending poll_ready never reaches start_send")
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Pending
            }
            fn poll_close(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Result<(), Self::Error>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let mut sink = PendingSink;
        let err = send_ws_bounded(
            &mut sink,
            tokio_tungstenite::tungstenite::Message::Binary(Vec::new().into()),
            "test",
        )
        .await
        .expect_err("a stalled write must time out");
        assert!(
            err.to_string().contains("timed out after 5s"),
            "unexpected timeout error: {err}"
        );
    }

    /// A replayed event older than the 5-minute cutoff must not vanish: the log
    /// names who sent what, and the user is told it was too late to process.
    #[tokio::test]
    async fn a_stale_replayed_message_is_logged_and_answered() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "POST",
            "/open-apis/im/v1/messages/om_1/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_notice"}}"#,
        );
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();

        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let listener = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { connect_and_listen(&sink, &feishu, &state).await }
            });
            let mut socket = rig.ws.accept().await;
            let stale_ms = jiff::Timestamp::now().as_millisecond() - 315_000;
            socket
                .send_binary(event_bytes(&receive_payload("e_stale", stale_ms)))
                .await;
            let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
                .expect("stale event ack decodes");
            let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
            assert_eq!(ack_json["code"], 200);

            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if rig
                        .http
                        .requests()
                        .iter()
                        .any(|request| request.path.ends_with("/om_1/reply"))
                    {
                        return;
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the stale message must be answered on Feishu");
            sleep(Duration::from_millis(20)).await;
            assert!(
                recorder.texts.lock().await.is_empty(),
                "a stale event must not be dispatched as a fresh prompt"
            );

            socket.close().await;
            let result = tokio::time::timeout(Duration::from_secs(5), listener)
                .await
                .expect("listener task did not finish after close")
                .expect("listener task panicked");
            assert!(result.is_ok(), "a clean close should end the loop with Ok");
        })
        .await;

        let skipped = crate::bridge::test_support::line_with(&logs, "Skipping old event");
        assert!(
            skipped.contains("message{chat=oc_1}"),
            "the stale-event log must carry chat context in the message span: {skipped}"
        );
        assert!(
            skipped.contains("sender=ou_1") && skipped.contains("text=hi"),
            "the stale-event log must name the sender and text preview: {skipped}"
        );
        let reply = rig
            .http
            .requests()
            .into_iter()
            .find(|request| request.path.ends_with("/om_1/reply"))
            .expect("reply request");
        assert!(
            reply.body.contains("超过 5 分钟") && reply.body.contains("重新发送"),
            "the reply must tell the user the message was too late: {}",
            reply.body
        );
    }

    /// A message created during a known short reconnect gap and replayed after
    /// Feishu's ~315s retry is delivered, not rejected by the 5-minute cutoff.
    #[tokio::test]
    async fn a_replay_created_during_a_reconnect_gap_is_dispatched() {
        let rig = rig().await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let create_time_ms = now_ms() - 315_000;
        let base = tokio::time::Instant::now();
        rig.state.note_connected(create_time_ms - 20_000, base).await;
        rig.state.note_live(base + Duration::from_secs(5), true).await;
        rig.state.note_disconnected().await;
        rig.state
            .note_connected(create_time_ms + 10_000, base + Duration::from_secs(20))
            .await;

        let listener = tokio::spawn({
            let sink = Arc::clone(&sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;
        socket
            .send_binary(event_bytes(&receive_payload("e_gap_replay", create_time_ms)))
            .await;
        let ack =
            Frame::decode(&socket.next_binary(Duration::from_secs(5)).await).expect("gap replay ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_json["code"], 200);
        wait_for_texts(&recorder, 1).await;
        assert_eq!(recorder.texts.lock().await[0], "hi");

        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// A reply request that never returns must time out instead of leaving a
    /// pending task behind for every stale replay.
    #[tokio::test]
    async fn a_hung_stale_notice_reply_is_bounded() {
        let mut rig = rig().await;
        serve_token(&rig);
        rig.http
            .route_async_dynamic("POST", "/open-apis/im/v1/messages/om_1/reply", |_| async {
                std::future::pending::<crate::test_http::DynamicResponse>().await
            });
        let mut state = WsState::with_card_ack_budget(CARD_ACK_BUDGET);
        state.stale_reply_timeout = Duration::from_millis(50);
        rig.state = Arc::new(state);
        let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());

        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let listener = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { connect_and_listen(&sink, &feishu, &state).await }
            });
            let mut socket = rig.ws.accept().await;
            let stale_ms = jiff::Timestamp::now().as_millisecond() - 315_000;
            socket
                .send_binary(event_bytes(&receive_payload("e_stale_hung", stale_ms)))
                .await;
            let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
                .expect("stale event ack decodes");
            let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
            assert_eq!(ack_json["code"], 200);

            sleep(Duration::from_millis(300)).await;
            socket.close().await;
            let result = tokio::time::timeout(Duration::from_secs(5), listener)
                .await
                .expect("listener task did not finish after close")
                .expect("listener task panicked");
            assert!(result.is_ok(), "a clean close should end the loop with Ok");
        })
        .await;

        let timed_out =
            crate::bridge::test_support::assert_line_level(&logs, "stale message notice timed out", "WARN");
        assert!(timed_out.contains("om_1"));
    }

    /// A stale replay from a refused Principal must go through the Access
    /// gate (ADR-0035) and must not send the late-arrival notice on top of a
    /// denial.
    #[tokio::test]
    async fn a_stale_replay_from_a_refused_principal_gets_no_notice() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "POST",
            "/open-apis/im/v1/messages/om_plain/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_notice"}}"#,
        );
        let sink = Arc::new(DenyStaleSink {
            admissions: std::sync::atomic::AtomicUsize::new(0),
            texts: Mutex::new(Vec::new()),
        });
        let trait_sink: Arc<dyn EventSink> = sink.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&trait_sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;
        let stale_ms = jiff::Timestamp::now().as_millisecond() - 315_000;
        socket
            .send_binary(event_bytes(&plain_receive_payload(
                "e_stale_denied",
                "oc_1",
                "/claim SECRET",
                stale_ms,
            )))
            .await;
        let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
            .expect("stale event ack decodes");
        let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(ack_json["code"], 200);
        sleep(Duration::from_millis(100)).await;
        assert_eq!(
            sink.admissions.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the stale replay must pass through the Access gate"
        );
        assert_eq!(
            sink.texts.lock().await.as_slice(),
            [String::new()],
            "a stale /claim text must be neutralized before the Claim gate"
        );
        assert!(
            !rig.http
                .requests()
                .iter()
                .any(|request| request.path.ends_with("/om_plain/reply")),
            "a refused Principal must not receive the stale notice"
        );

        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// A full writer queue fails the ack but must not skip dispatch: the event
    /// id is already in the shared dedupe set, so a replay after reconnect is
    /// acked as a duplicate and would otherwise lose the message forever.
    #[tokio::test]
    async fn a_full_writer_queue_still_dispatches_a_message_and_dedupes_its_replay() {
        let rig = rig().await;
        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let (tx, _rx) = mpsc::channel(1);
        let writer = WsWriter { tx };
        let now = jiff::Timestamp::now().as_millisecond();

        // First event fills the one-slot write queue with its ack.
        let first = event_bytes(&plain_receive_payload("e_full_1", "oc_1", "first", now));
        let first_outcome = handle_binary_frame(&first, &writer, &sink, &rig.feishu, &rig.state).await;
        assert!(first_outcome.is_ok(), "the first message is accepted");

        // The second message's ack cannot be queued, but its dispatch must
        // still happen before the ack error tears the connection down.
        let second = event_bytes(&plain_receive_payload("e_full_2", "oc_1", "second", now));
        let second_outcome = handle_binary_frame(&second, &writer, &sink, &rig.feishu, &rig.state).await;
        assert!(second_outcome.is_err(), "a full writer queue errors the loop");
        wait_for_texts(&recorder, 2).await;
        assert_eq!(
            recorder.texts.lock().await.as_slice(),
            ["first".to_string(), "second".to_string()]
        );

        // Feishu replays the unacked second event on the reconnected socket:
        // dedupe acks it as a duplicate, and the message is not lost because
        // it was already dispatched above.
        let (tx2, _rx2) = mpsc::channel(1);
        let writer2 = WsWriter { tx: tx2 };
        let replay = handle_binary_frame(&second, &writer2, &sink, &rig.feishu, &rig.state).await;
        assert!(replay.is_ok(), "the replay is acked");
        sleep(Duration::from_millis(50)).await;
        assert_eq!(
            recorder.texts.lock().await.len(),
            2,
            "the replay must not dispatch the message twice"
        );
    }

    /// A stale system notice is not user content (ADR-0131 §3): it must not
    /// trigger the late-arrival reply or the stale-event log.
    #[tokio::test]
    async fn a_stale_system_notice_is_not_answered() {
        let rig = rig().await;
        serve_token(&rig);
        rig.http.route(
            "POST",
            "/open-apis/im/v1/messages/om_system/reply",
            200,
            r#"{"code":0,"msg":"ok","data":{"message_id":"om_notice"}}"#,
        );
        let sink: Arc<dyn EventSink> = Arc::new(RecordingSink::default());

        let (_, logs) = crate::bridge::test_support::capture_logs(async {
            let listener = tokio::spawn({
                let sink = Arc::clone(&sink);
                let feishu = Arc::clone(&rig.feishu);
                let state = Arc::clone(&rig.state);
                async move { connect_and_listen(&sink, &feishu, &state).await }
            });
            let mut socket = rig.ws.accept().await;
            let stale_ms = jiff::Timestamp::now().as_millisecond() - 315_000;
            let payload = serde_json::json!({
                "header": {
                    "event_id": "e_stale_system",
                    "event_type": "im.message.receive_v1",
                    "create_time": stale_ms.to_string(),
                },
                "event": {
                    "sender": { "sender_id": { "open_id": "ou_1" } },
                    "message": {
                        "message_id": "om_system",
                        "chat_id": "oc_1",
                        "chat_type": "p2p",
                        "message_type": "system",
                        "content": "{}",
                    }
                }
            })
            .to_string()
            .into_bytes();
            socket.send_binary(event_bytes(&payload)).await;
            let ack = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
                .expect("stale system event ack decodes");
            let ack_json: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
            assert_eq!(ack_json["code"], 200);
            sleep(Duration::from_millis(100)).await;
            assert!(
                !rig.http
                    .requests()
                    .iter()
                    .any(|request| request.path.ends_with("/om_system/reply")),
                "a stale system notice must not be answered"
            );

            socket.close().await;
            let result = tokio::time::timeout(Duration::from_secs(5), listener)
                .await
                .expect("listener task did not finish after close")
                .expect("listener task panicked");
            assert!(result.is_ok(), "a clean close should end the loop with Ok");
        })
        .await;

        assert!(
            !logs.lines().any(|line| line.contains("Skipping old event")),
            "a stale system notice must not be logged as a stale user event:\n{logs}"
        );
    }

    /// A long-running message (ADR-0086's `!sleep`) runs on its own delivery
    /// task and must not block a later message in the same chat.
    #[tokio::test]
    async fn a_long_command_does_not_block_the_next_message_in_its_chat() {
        let rig = rig().await;
        let sink = Arc::new(BlockingMessageSink::new());
        let trait_sink: Arc<dyn EventSink> = sink.clone();
        let listener = tokio::spawn({
            let sink = Arc::clone(&trait_sink);
            let feishu = Arc::clone(&rig.feishu);
            let state = Arc::clone(&rig.state);
            async move { connect_and_listen(&sink, &feishu, &state).await }
        });
        let mut socket = rig.ws.accept().await;
        let now = jiff::Timestamp::now().as_millisecond();
        socket
            .send_binary(event_bytes(&plain_receive_payload(
                "e_long",
                "oc_1",
                "! sleep 24h",
                now,
            )))
            .await;
        let _ = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
            .expect("long command ack decodes");
        tokio::time::timeout(Duration::from_secs(5), sink.started.notified())
            .await
            .expect("the long command reached the sink");

        socket
            .send_binary(event_bytes(&plain_receive_payload(
                "e_next", "oc_1", "second", now,
            )))
            .await;
        let _ = Frame::decode(&socket.next_binary(Duration::from_secs(5)).await)
            .expect("next message ack decodes");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if sink.texts.lock().await.iter().any(|text| text == "second") {
                    return;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a later message must not wait for the long command to finish");

        sink.release.notify_one();
        socket.close().await;
        let result = tokio::time::timeout(Duration::from_secs(5), listener)
            .await
            .expect("listener task did not finish after close")
            .expect("listener task panicked");
        assert!(result.is_ok(), "a clean close should end the loop with Ok");
    }

    /// The bounded per-chat preprocessing queue turns a full backlog into a
    /// reconnect and forgets the unacked event id so its replay is dispatched.
    #[tokio::test]
    async fn a_full_message_queue_forgets_the_event_for_replay() {
        let mut rig = rig().await;
        serve_token(&rig);
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let handler_entered = Arc::clone(&entered);
        let handler_release = Arc::clone(&release);
        rig.http
            .route_async_dynamic("GET", "/open-apis/bot/v3/info", move |_| {
                let entered = Arc::clone(&handler_entered);
                let release = Arc::clone(&handler_release);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    crate::test_http::DynamicResponse::new(
                        200,
                        "application/json",
                        r#"{"code":0,"msg":"ok","bot":{"open_id":"ou_test_bot"}}"#,
                    )
                }
            });
        let mut state = WsState::with_card_ack_budget(CARD_ACK_BUDGET);
        state.message_queue_cap = 1;
        rig.state = Arc::new(state);

        let recorder = Arc::new(RecordingSink::default());
        let sink: Arc<dyn EventSink> = recorder.clone();
        let (tx, mut rx) = mpsc::channel(8);
        let writer = WsWriter { tx };
        let now = jiff::Timestamp::now().as_millisecond();

        let first = event_bytes(&mention_receive_payload("e_queue_a", now));
        let first_outcome = handle_binary_frame(&first, &writer, &sink, &rig.feishu, &rig.state).await;
        assert!(first_outcome.is_ok(), "the first message is queued");
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the worker picked up the first message");

        // The worker is busy with A; B fills the one-slot queue.
        let second = event_bytes(&plain_receive_payload("e_queue_b", "oc_1", "second", now));
        let second_outcome = handle_binary_frame(&second, &writer, &sink, &rig.feishu, &rig.state).await;
        assert!(second_outcome.is_ok(), "the second message fits the queue");

        // C finds the queue full: no ack, dedupe forgotten, and the read loop
        // gets an error so the connection reconnects.
        let third = event_bytes(&plain_receive_payload("e_queue_c", "oc_1", "third", now));
        let third_outcome = handle_binary_frame(&third, &writer, &sink, &rig.feishu, &rig.state).await;
        assert!(third_outcome.is_err(), "a full message queue errors the loop");
        // Only A and B were acked; C was not.
        assert!(rx.try_recv().is_ok(), "first ack was queued");
        assert!(rx.try_recv().is_ok(), "second ack was queued");
        assert!(rx.try_recv().is_err(), "the full-queue event must not be acked");

        release.notify_one();
        wait_for_texts(&recorder, 2).await;
        let texts = recorder.texts.lock().await.clone();
        assert_eq!(texts.len(), 2);
        assert_eq!(
            texts[0].trim(),
            "hi",
            "the mention message was delivered: {texts:?}"
        );
        assert_eq!(texts[1], "second");

        // Replaying C after reconnect must dispatch it: its dedupe entry was
        // forgotten when the queue rejected it.
        let (tx2, _rx2) = mpsc::channel(8);
        let writer2 = WsWriter { tx: tx2 };
        let replay = handle_binary_frame(&third, &writer2, &sink, &rig.feishu, &rig.state).await;
        assert!(replay.is_ok(), "the replay is accepted");
        wait_for_texts(&recorder, 3).await;
        assert_eq!(recorder.texts.lock().await[2], "third");
    }

    /// A frame handler that stalls past its bound is surfaced as an error so
    /// the connection can reconnect.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_frame_handler_times_out() {
        let rig = rig().await;
        let mut state = WsState::with_card_ack_budget(Duration::from_secs(20));
        state.message_queue_cap = 1;
        let state = Arc::new(state);
        let sink: Arc<dyn EventSink> = Arc::new(BlockingSink {
            started: Notify::new(),
            release: Notify::new(),
        });
        let (tx, _rx) = mpsc::channel(1);
        let writer = WsWriter { tx };
        let mut liveness = ConnectionLiveness::new(
            tokio::time::Instant::now(),
            state.ping_timeout,
            state.event_idle_timeout,
        );
        let msg = Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(
            event_bytes(&card_action_payload()).into(),
        ))));
        let result = handle_next_frame(msg, &writer, &sink, &rig.feishu, &state, &mut liveness).await;
        let err = match result {
            Ok(_) => panic!("a stalled frame handler must time out"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("frame handling timed out"),
            "unexpected error: {err}"
        );
    }
}
