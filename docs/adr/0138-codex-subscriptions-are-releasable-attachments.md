# Codex subscriptions are releasable attachments

**Amends**: ADR-0090, ADR-0096.

Issue #1442 (probe recorded there; this implements the accepted direction).

## Context

`thread/resume` is both cola's live-event subscription and the operation that
applies per-thread config overrides. Codex core applies an override to a loaded
thread only when it is idle, has no active turn and has **zero subscribers**;
otherwise it logs the override ignored and keeps the old config. A permanently
held cola subscription therefore pins Desktop's stale per-thread config (dead
browser/computer-use pipes) until a thread unloads. Pending server requests are
not replayed to a new subscriber (#1298) — amended by ADR-0142's 2026-12-27
update: pinned 0.166 replays on `thread/resume` while loaded, not promised on
every server — so dropping subscriptions naively can lose cards.

## Decision

1. **Idle mapped subscriptions detach with their cache retained.** Cola keeps
   `thread/resume` only for its own active turn, a pending permission/question,
   or a live card renderer. Session Sync releases an idle mapping after a short
   grace (the companion handoff bypasses the grace). The mapping, card and
   projection cache stay; the consumer sends `thread/unsubscribe`.
2. **Detached observation is read-only.** While detached, reads use
   `thread/read` and `thread/turns/list` (not `thread/resume`), and status uses
   the server-broadcast `thread/status/changed`. An active broadcast on a
   detached thread triggers a best-effort on-demand re-attach and history
   backfill.
3. **Re-attachment preserves another client's config.** The next Feishu prompt
   or interaction re-subscribes without carrying cola's config overrides, so a
   Desktop-applied per-thread config survives. A configured resume still cannot
   apply behind an existing subscriber.
4. **Companion handoff is an internal file channel.** Before launching Desktop
   in shared mode the companion ensures the daemon and bridge are ready, then
   writes an atomic request under `~/.cola` and waits for cola's matching ack.
   Cola releases all idle mapped subscriptions through the same bridge checks.
   There is no user-facing `/handoff` command in this version.

## Consequences

- Zero-subscriber loaded idle threads apply fresh resume config immediately;
  waiting for the daemon's 60 s unload is not required.
- Active turns and pending requests never detach; a request raised while cola
  is detached is only recoverable where the server replays it on reattach
  (pinned 0.166 does, not promised everywhere; #1298), and a cold-unloaded
  thread still loses Desktop's per-thread config (diagnosed by #1440, tracked
  upstream in #1295).
- The bridge stays ignorant of the wire: `Backend::release_idle_session`
  defaults to a no-op, and only the Codex adapter implements detach and
  read-only observation.
