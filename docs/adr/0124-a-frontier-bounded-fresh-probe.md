# A frontier-bounded Fresh wake probe

**Amends**: ADR-0069 (the Chain Record module). Issue #1089.

## Context

#1087 made an absorbed completion Wake's handoff (`handed_over_wakes`) a fact
of the card that rendered it, and #659's evidence ending suppresses the run's
own completion entry — and with it the durable Wake Watermark. Both are right on
their own; together they leave one narrow hole. The handoff dies with the
process, the Watermark never covered the Wake, and once the Turn's card ends ✅
its Chain Record is **spent**: every release path drops the record (ADR-0063).

The replay is real, not theoretical: a `/restart` at 23:05:00 re-posted the
22:53 ✅ card at 23:05:15 — same title, same image key — because the Fresh gate
found no record, no watermark, no newer user message, and its empty accumulator
read the delivered work as a Fresh continuation.

What survives the release is the fact this decision reuses: `release` hands the
record's confirmed cursor frontier to the Session-scoped `delivered` map
(`note_delivered`, ADR-0082 §3), which outlives the record. Every release path
keeps it: `release_spent` (the flush's settled ending, the same-card reap), the
reap's landed and permanently-refused endings (`release_if_card`), and
`ChainDisposition::CollectThenRelease`'s raw `release` when the successor
settled or has no anchor. `rendered_bound` reads it back after a restart.

## Decision

**1. The Fresh probe is bounded by the durable delivered position.**
`fresh_renders_new_content` walks the Wake's Turn window and skips a message
whose read position is at or below `delivery.bound` (from `rendered_bound`): a
confirmed card write surfaced it, so a restart owes none of it. Work past the
frontier still renders; a session with no delivered position — a genuine restart
whose previous life rendered nothing, or rendered through a cardless path — has
no bound and behaves exactly as before.

**2. The bound is scoped to the Fresh call site.** `renders_new_content`'s
live-chain and settled-read callers keep their unbounded walk: they judge a card
that may still owe the frontier message's own tail, which a message-granular
skip would swallow. The compaction walk keeps its own rule — a confirmed
revision survives the release in its own section (ADR-0122), and the positional
bound it falls back to is the same `delivered` position (ADR-0082 §3).

**3. Message granularity is safe because a record is spent only by a card that
owed nothing.** `release_spent` refuses a card with a pending gap or a queued
card update, the reap releases only a settled ending, and a size split re-points
the record with its cursor carried instead of releasing it. A partially
delivered frontier message therefore keeps its record, and a Fresh post never
meets one.

**4. A permanently refused ending advances no frontier.** Only confirmed writes
reach `delivered`, so work whose write never landed still re-renders — the
fail-safe direction.

## Consequences

- A restart opens a continuation only for work past the delivered frontier; the
  absorbed-completion replay is closed, and a terminal card's own work is never
  re-posted.
- The genuine restart paths are unchanged: `a_wake_after_a_done_card_continues_on_a_new_card`
  (the Wake's work is past the finished card's frontier) and
  `a_wake_after_a_restart_posts_a_continuation_card` (nothing delivered → no
  bound).
- As with the pre-existing compaction positional bound, a delivered message that
  drops out of the read (a compaction, a page cap) yields no position, so the
  bound degrades to `None` for that read. A backend appending to an already
  settled message inside the frontier would slip under the bound; the release
  invariant above is what makes that outside this model, and the exposure is the
  same bounded replay window ADR-0082 §3 already accepts.
- The regression lives in `src/bridge/tests/wake.rs`
  (`an_absorbed_wake_is_not_re_posted_after_a_restart`), which reproduces the
  restart on a shared store and asserts neither a post nor a repaint.

Related: #1089, #1087, #659, ADR-0061, ADR-0063, ADR-0066, ADR-0069, ADR-0071,
ADR-0082 §3, ADR-0122.
