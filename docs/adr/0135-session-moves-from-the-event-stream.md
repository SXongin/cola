# Session Sync also consumes V2 `session.moved` from the event stream

**Amends**: ADR-0011. Issue #1392.

## Context

ADR-0011's 2026-10-01 amendment admitted consuming V2's `GET /api/event`
stream "for one purpose only": overlaying ephemeral `session.tool.progress`
metadata onto running tool parts. Issue #1392 changes that premise: Session
Sync observed directory moves by walking the whole session list through the
shared 30 s cache, which cost up to 100 pages per expiry. V2 already publishes
a durable `session.moved` event on `/api/event` carrying the session id and its
new `location.directory`, and the stream's reconnect is the signal that events
may have been missed while disconnected.

## Decision

1. **The V2 event stream has two consumers of its events.** The existing
   progress overlay and Session Sync's pending session-move queue both read
   `/api/event` inside the V2 strategy: `session.moved` records a pending
   `(session_id, directory)` update, and an established stream ending bumps a
   monotonic reconnect epoch (retries that never established a connection do
   not). The backend owns that epoch across strategy replacements and advances
   it on reconnect, and dropping a strategy closes its open stream promptly
   through a shutdown channel. No other event type is consumed by Session
   Sync.
2. **The stream stays additive over polled truth.** Pending moves are drained
   once on the next Session Sync pass — an unmapped session id is a no-op —
   and an epoch change makes that pass reconcile every mapped session through
   `session_info`. A missed event or a failed apply is recovered by the same
   per-mapped-session `session_info` reconcile, throttled to 30 s: a failed
   event apply marks the reconcile due regardless of the throttle, and a failed
   reconcile retries on the next pass without starting the throttle window.
3. **V1 and Codex remain polling-only.** Their neutral backend surfaces report
   no pending moves and epoch `0`; they rely only on the throttled
   `session_info` reconcile and never walk the full store list during Session
   Sync.

## Consequences

- ADR-0011's "one purpose only" is narrowed to the progress overlay alone; the
  stream still cannot become render state, because the polled transcript and
  session info remain the source of truth and a lost stream degrades to the
  periodic reconcile, never to a wrong location.
- The event reader stays a single live-only `/api/event` connection per V2
  strategy; Session Sync gains no new background task.
- Move handling adds at most one Session Sync pass of latency (≤ the 8 s poll
  cadence); a move event does not need a `list_sessions` call or a
  `session_info` read for the moved session.
