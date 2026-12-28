//! Connection liveness and reconnect-gap tracking for the Feishu WebSocket.

use super::WsState;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

/// Replays older than this are normally stale; Feishu retries an unacked event
/// ~315s after creation, so a replay from a reconnect gap is always past it.
pub(super) const STALE_EVENT_AGE_MS: i64 = 300_000;
/// The recoverable tail of a disconnect: each reconnect records at most the
/// final five minutes before it, so a slow outage still keeps the fresh tail.
const MAX_RECOVERABLE_GAP_MS: i64 = STALE_EVENT_AGE_MS;
/// Tolerate ordinary host/Feishu clock skew around a gap's wall-clock edges.
const RECONNECT_GAP_CLOCK_TOLERANCE_MS: i64 = 60_000;
/// Replays are normally delivered within Feishu's retry window; keep gaps long
/// enough for a queue-full retry to arrive and still find its gap.
const RECONNECT_GAP_RETENTION_MS: i64 = STALE_EVENT_AGE_MS * 3;
/// Two ping intervals without a pong tear the connection down even when
/// inbound heartbeats still reset the read timeout.
pub(super) const PING_TIMEOUT: Duration = Duration::from_secs(120);
/// A longer event-idle watchdog still replaces a ponging socket whose
/// subscription stopped delivering, without re-dialing normal idle chatter.
pub(super) const EVENT_IDLE_TIMEOUT: Duration = Duration::from_secs(3600);

/// What one received binary frame proved about the connection's liveness.
/// `peer_pong` is the answer to cola's own keepalive ping; `event` is any
/// application event frame (Feishu only pushes those to a live subscription).
#[derive(Default)]
pub(super) struct FrameOutcome {
    pub(super) peer_pong: bool,
    pub(super) event: bool,
}

/// One connection's keepalive and event-delivery liveness clock.
pub(super) struct ConnectionLiveness {
    last_pong_at: Instant,
    last_event_at: Instant,
    ping_timeout: Duration,
    event_idle_timeout: Duration,
    stream_live: bool,
}

impl ConnectionLiveness {
    pub(super) fn new(now: Instant, ping_timeout: Duration, event_idle_timeout: Duration) -> Self {
        Self {
            last_pong_at: now,
            last_event_at: now,
            ping_timeout,
            event_idle_timeout,
            stream_live: false,
        }
    }

    /// Check the two independent watchdog timers on the ping tick. A missing
    /// pong means the outbound half is dead even if inbound heartbeats flow; a
    /// missing event frame means the event subscription is dead even if
    /// ping/pong still answers.
    pub(super) fn check(&self, now: Instant) -> crate::error::Result<()> {
        let since_pong = now.duration_since(self.last_pong_at);
        if since_pong >= self.ping_timeout {
            tracing::warn!(
                "WS keepalive ping unanswered for {}s, reconnecting",
                since_pong.as_secs()
            );
            return Err(crate::error::BridgeError::Feishu(format!(
                "WS keepalive ping unanswered for {}s (connected, no pong)",
                since_pong.as_secs()
            )));
        }
        let since_event = now.duration_since(self.last_event_at);
        if since_event >= self.event_idle_timeout {
            tracing::warn!(
                "WS event stream idle for {}s, reconnecting",
                since_event.as_secs()
            );
            return Err(crate::error::BridgeError::Feishu(format!(
                "WS event stream idle for {}s (connected, no event)",
                since_event.as_secs()
            )));
        }
        Ok(())
    }

    pub(super) fn observe(&mut self, outcome: FrameOutcome, now: Instant) {
        if outcome.peer_pong {
            self.last_pong_at = now;
            self.mark_live("WS stream live (peer pong)");
        }
        if outcome.event {
            self.last_event_at = now;
            self.mark_live("WS stream live (event)");
        }
    }

    fn mark_live(&mut self, line: &str) {
        if !self.stream_live {
            self.stream_live = true;
            tracing::info!("{}", line);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ReconnectGap {
    pub(super) started_ms: i64,
    pub(super) ended_ms: i64,
}

impl ReconnectGap {
    pub(super) fn covers_replay(&self, create_time_ms: i64) -> bool {
        let start = self.started_ms.saturating_sub(RECONNECT_GAP_CLOCK_TOLERANCE_MS);
        let end = self.ended_ms.saturating_add(RECONNECT_GAP_CLOCK_TOLERANCE_MS);
        (start..=end).contains(&create_time_ms)
    }
}

struct StoredGap {
    gap: ReconnectGap,
    ended_at: Instant,
}

#[derive(Default)]
pub(super) struct ReconnectState {
    gap_started_at: Option<Instant>,
    last_event_at: Option<Instant>,
    gaps: VecDeque<StoredGap>,
    current_live: bool,
}

impl ReconnectState {
    pub(super) fn note_connected(&mut self, now_ms: i64, now: Instant) {
        self.current_live = false;
        self.last_event_at = Some(now);
        let retention = Duration::from_millis(RECONNECT_GAP_RETENTION_MS as u64);
        self.gaps
            .retain(|stored| now.saturating_duration_since(stored.ended_at) <= retention);
        if let Some(started_at) = self.gap_started_at.take() {
            let duration = now.saturating_duration_since(started_at);
            let max = Duration::from_millis(MAX_RECOVERABLE_GAP_MS as u64);
            let clipped = duration.min(max).as_millis() as i64;
            self.gaps.push_back(StoredGap {
                gap: ReconnectGap {
                    started_ms: now_ms.saturating_sub(clipped),
                    ended_ms: now_ms,
                },
                ended_at: now,
            });
        }
    }

    pub(super) fn note_disconnected(&mut self) {
        if let Some(started_at) = self.last_event_at {
            self.gap_started_at = Some(started_at);
        }
    }

    pub(super) fn note_live(&mut self, now: Instant, event: bool) {
        self.current_live = true;
        if event {
            self.last_event_at = Some(now);
        }
    }

    pub(super) fn take_connection_live(&mut self) -> bool {
        std::mem::replace(&mut self.current_live, false)
    }

    pub(super) fn recent_gaps(&self, now: Instant) -> Vec<ReconnectGap> {
        let retention = Duration::from_millis(RECONNECT_GAP_RETENTION_MS as u64);
        self.gaps
            .iter()
            .filter(|stored| now.saturating_duration_since(stored.ended_at) <= retention)
            .map(|stored| stored.gap)
            .collect()
    }
}

impl WsState {
    pub(super) async fn note_connected(&self, now_ms: i64, now: Instant) {
        self.reconnect.lock().await.note_connected(now_ms, now);
    }

    pub(super) async fn note_disconnected(&self) {
        self.reconnect.lock().await.note_disconnected();
    }

    pub(super) async fn note_live(&self, now: Instant, event: bool) {
        self.reconnect.lock().await.note_live(now, event);
    }

    pub(super) async fn take_connection_live(&self) -> bool {
        self.reconnect.lock().await.take_connection_live()
    }

    pub(super) async fn recent_reconnect_gaps(&self, now: Instant) -> Vec<ReconnectGap> {
        self.reconnect.lock().await.recent_gaps(now)
    }
}
