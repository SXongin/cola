# Compaction is a first-class card fact: generation-neutral, session-scoped, and never a silent vanish

> **Amended (2026-10-15)**: §3's exactly-once held only within a chain — the
> bound it leaned on was chain-scoped, while the fact is the Session's. See the
> amendment at the end.
>
> **Amended by ADR-0104**: §2's "at its server time" gains the
> Interaction Receipt floor; #1040 carries the exact rule. The split/restart
> delivery gap is #1049; §3 is otherwise unchanged.

> **Amended (2026-11-07)**: §3's exactly-once is a promise about the live
> timeline's own render. The busy follow's static lead repeats the read tail's
> Compaction markers for #1002's equal-body contract, so a followed card may
> show the same compaction twice — once in the lead, once in the timeline. See
> the amendment at the end.
>
> **Amended by ADR-0122**: §3's positional bound is backed by a revision-keyed
> delivery set, so a terminal revision a split or a restart outlived is owed
> again while an already delivered one is not. See the amendment at the end.

V2 persists a compaction as a first-class message (`status` running/completed/failed,
`reason` auto|manual, `summary`, `recent`, and the compaction request's own usage), and
V1 states the same event as a `CompactionPart` on a user message plus a paired assistant
message carrying the summary. cola modelled neither: `decode_body` mapped every
unmodelled kind — `compaction` included — to `Other` with one raw part, and both
`MessageRole::Other` and `Part::Other` are dropped by every projection. So a long
session auto-compacted in silence: the Turn Footer's context ratio dropped (ADR-0044
called that "an honest signal" — honest about *that* the context shrank, silent about
*why*), and a **failed** compaction was indistinguishable from a slow one. `/compact`
shared the blind spot: it submitted, answered "Compacting...", and showed no evidence
that a compaction ever ran. We decided to model a compaction as one generation-neutral
fact and render it.

## Context

- **Two spellings, one event.** V2: a message type. V1 (1.18.x): a `CompactionPart
  {auto, overflow?, tail_start_id?}` on the user message, with `summary:true,
  mode:"compaction"` on the paired assistant message. V1 has no `status` field, no usage
  on the compaction and no `failed` event, and its `overflow` is reported by V2 as
  `reason:"auto"`.
- **Nothing Wakes for a compaction.** cola's `WakeSource::Other("compaction")` mapping is
  a constructed test case: OpenCode publishes `synthetic` only for shell/subagent/
  restart/instructions/continue. A compaction reaches cola only through the transcript
  read (ADR-0011).
- **An in-flight compaction has no readable summary.** The projector writes the `running`
  row with `summary:""` and fills it only at `ended`; the live `session.compaction.delta`
  is ephemeral and not projected, so cola can never see a partial summary — only an empty
  running row, then the whole text at once.
- **The delivery gate.** ADR-0074's same-snapshot ending rule decides a terminal only on
  a read that rendered no new part content, and `renders_part` returns `false` for
  `Part::Other` — so today a Turn settles on the very read that carried the compaction,
  and the marker never gets a chance to render.

## Decision

1. **One neutral fact.** The **Session Transcript** gains a typed `Compaction` carrying
   `status` (optional — absent means completed, V1's shape), `reason`, `summary`
   (optional), `usage` (optional) and `error` (optional). V1 decodes its `CompactionPart`
   plus the paired assistant summary message into it, mapping `overflow` onto
   `reason: auto`. That paired assistant message stops being an answer of its Turn: it is
   the compaction's summary, it never feeds the Turn Footer's context figure, and a
   compaction alone never answers a Turn.
2. **It is renderable content.** A newly delivered compaction holds a card's settlement
   exactly as a new text part does — otherwise the marker is decided away on the read
   that carried it. An in-flight one renders a live row that updates in place when it
   ends. The marker takes its ordered place in the card body's **Timeline** at its server time: a
   completed one a folded panel naming its reason, summary and usage, a failed one a
   visible failure row with the Backend's error.
3. **Session-scoped, exactly once.** A compaction is a fact of the **Session**, not of a
   Turn: one that precedes a Turn's anchor still renders on that Turn's card, from a
   session-level source rather than the Turn window. The **Rendered Cursor** gains a
   `Compaction` kind so a chain whose newest fact is a compaction is consumed, not
   replayed by every restart projection (ADR-0071).
4. **Surface, don't notify.** An auto-compaction that lands while the session is idle
   pushes nothing: it rides the newest live card if there is one, otherwise it waits for
   the next Turn's card, and the **Session Snapshot**'s recent tail carries it either way
   — interleaved between messages, not consuming one of the tail's four slots.
5. **What is not shown.** `recent` (the verbatim tail kept beside the summary) is never
   rendered: it is history the reader already has. A `providerContext` compaction is not
   labelled differently from any other completed one — "checkpoint" is V2's mechanism
   name, not a domain term.
6. **Failures are loud, and passive.** A failed compaction renders a distinct failure row
   with the Backend's error and offers no retry action: `/compact` stays the user's
   trigger, and a compaction is not a Turn, so it has no Turn **Retry** semantics.
   `/compact`'s own reply stays a submit acknowledgement (now in Chinese, like every
   other command reply).

## Considered options

- **Keep `Other` and special-case the renderer on the raw payload**: rejected. The domain
  fact would not exist, so the transcript filters, the cursor, Session Sync's content
  probe and the snapshot tail would each need their own peek.
- **A footer marker only** (flag the context drop): rejected. It cannot express the
  reason, the summary, or a failure.
- **Render `recent`**: rejected; it duplicates the messages already above the row.
- **Distinguish a provider-native checkpoint**: rejected. It changes nothing the user
  must do.
- **Push a notification for an idle auto-compaction**: rejected. It is background context
  management, not an answer to anyone; a chat message per compaction is noise.
- **V1 in a separate change**: rejected once its `CompactionPart` was confirmed — the
  event is generation-neutral, so only the decode is per-generation while rendering, the
  cursor and the snapshot are written once.
- **A retry action on the failure row**: rejected as out of scope.

## Consequences

- `CursorPartKind` gains a variant — a durable sidecar format addition; an older sidecar
  simply has no such frontier.
- The pinning test `unmodelled_message_types_keep_their_raw_payload` repoints to a
  genuinely unknown kind; the assertion that pins compaction to `Other` is replaced.
- V1's summary text stops rendering as ordinary assistant output (today it already shows,
  unlabelled); the two generations start from opposite places.
- A `running` compaction the server never resolves (a crash mid-compaction) leaves a
  permanent ⏳ row, but wedges nothing: settlement is held for the one read that newly
  delivered it, and the next read may decide an ending.
- The card body's **Timeline** gains a `TimelineKind::Compaction`; a `Receipt`-style plain line does
  not suffice, because the row is a fold.
- A row's fold body is clipped at `MAX_COMPACTION_SUMMARY_CHARS` (6000 characters — the
  card text budget) with an explicit `…（摘要已截断）` element: one row cannot be split
  across cards, so a row must cost at most one card's worth of text. Only what the card
  SHOWS is capped; the transcript keeps the summary whole. What the row is *charged* in
  the card splitter's budget is a deliberately conservative ceiling over everything the
  card layer can serialize for it — the sanitizer's markup escaping, the JSON encoding,
  the rejection fallback's fence and the table fence — rather than a measurement the
  splitter cannot make: a row with a large body therefore travels on a card of its own
  instead of risking a rejected write.
- The **Session Snapshot**'s recent tail has no aggregate size budget — its entries are
  chunked per element but never bounded as a whole, so an oversized tail is a card Feishu
  rejects silently. The gap predates this change and is tracked as issue #726.

## Domain note

`GLOSSARY.md` gains **Compaction**（压缩）; "checkpoint" is explicitly not the domain
term.

## Amendment (2026-10-15): the Session's delivered position outlives the chain's record

7. **Session-scoped, exactly once — the bound has to outlive the chain.** §3
   promised that a compaction renders **exactly once**, for the Session. The
   bound the render walk leaned on could not carry that promise: it was the
   chain's **Rendered Cursor**, and that cursor is chain-scoped by design
   (ADR-0071: "`release` drops it with the record"). Every Turn ends on a
   terminal card, `release_spent` drops the record, and the next Turn opens a
   card on a NEW chain whose record is cursorless — so a completed compaction
   was owed again by every later Turn and re-rendered on that Turn's **first**
   card (observed live 2026-10-15 on session `ses_ec20badc5ffeq4jL1RYFuN8PaR`:
   one manual compaction re-shown on each Turn after it). A fresh Turn's
   accumulator is cursorless too, so the walk found no bound on either side. The
   Chain Record gains a fourth, session-scoped section — **`delivered`**:
   `session_id → the message of the newest content a CONFIRMED card write
   surfaced for that Session`. `release`/`release_if_card` hand it over from the
   record's own confirmed cursor as they drop it (one atomic write; a cursorless
   record hands over nothing), written by nothing else and read by nothing else.
   The compaction walk's bound is the **newer** of it and the chain cursor's own
   frontier, resolved against the read; both advance only on a confirmed card
   write, so a refused or still-owed body leaves its compaction re-renderable,
   while one an earlier card surfaced is never replayed onto a later card.

Consequences:

- The invariant this section now stands for is **exactly-once for deliveries a
  card write confirmed by this build onward, while the sidecar held**: the
  Chain Record loads failing open and its write is best-effort, so a lost or
  corrupt sidecar can replay a surfaced compaction. Where it survived, a
  compaction a confirmed write has surfaced renders once and is never replayed
  onto a later card, apart from the paths named below.
- **One-time migration replay.** A Session whose compaction a pre-fix build
  already surfaced has no recovered position — the `delivered` section defaults
  empty for a sidecar written before this change — so the upgrade replays that
  compaction **once**, on the first card after it. That card's own confirmed
  write gives the Session its position and the replay cannot repeat. This is the
  one-release migration seam the cursor family already carries (ADR-0071: a
  cursor written by an older release resolves nothing, and the first confirmed
  write after the upgrade gives it a digest).
- **Takeover-lost is duplicate-not-lost, and it is one of the paths where the
  invariant is not enforced.** A projection whose create landed while its
  confirmation could no longer be taken — the session was replaced or the chain
  moved, so the landed body has no cursor to hand over — records what it can
  prove, the rendered endings, and deliberately no cursor: its landing path does
  not invent a frontier it cannot confirm, and the card's ending cannot hand over
  a record naming another card (`release_if_card` declines it). That body's compaction is
  therefore not marked delivered and renders once more rather than being
  swallowed — the same duplicate-over-loss trade the Rendered Cursor itself
  ratifies (ADR-0071: an ambiguous create is never retried).
- **A stage-evicted landing that still succeeded replays too, by a different
  route.** When the armed Session is still current and only the stage is gone,
  the landing goes through `track_landing`, which carries the record's OLD
  cursor while pointing it at the landed card; a terminal projection then
  releases that record (`release_spent`) and hands over the cursor it carried —
  the old frontier, not the new body's. So that body's compaction is not marked
  delivered and renders once more. The outcome is the takeover-lost path's
  (replay, never a swallow); the mechanism is the carried cursor, not
  `release_if_card` declining a record that names another card.
- **An unplaceable bound is duplicate-not-loss as well.** The bound is resolved
  against the read: when a later read carries neither stored frontier message, it
  resolves to none, the walk then has no bound and renders the row again. That is
  the family's documented fallback, the one `cursor_bound` names — a cut-at-0
  seed renders everything rather than guess where delivery ended. The row replays;
  it is never swallowed.
- The cursor stays chain-level, exactly as ADR-0071 decided. The new fact is the
  Session's, like the Wake Watermark and the run records: `release` drops the
  chain's record, not the Session's delivered past. No reader other than the
  compaction walk uses it.
- The sidecar grows a `delivered` section; an older sidecar has none and reads
  as "nothing surfaced", which is what it meant before (the record's cursor
  still binds while the record lives).
- `rename` carries the section with the recreated Session id, like the
  announcement and the run records.
- The `Compaction` frontier kind (#722) is unchanged: it still consumes a chain
  whose newest fact is a compaction for the restart projection. It is just no
  longer the only thing standing between a compaction and a re-render.

## Amendment (2026-11-07): the follow's static lead repeats the read's tail markers

§3's session-scoped **exactly-once** is a promise about the live timeline's own
render: a compaction consumes the Rendered Cursor once and is never replayed
onto a later card. It was not a promise that the same compaction can appear at
most once anywhere on one card.

The busy follow (ADR-0100) composes the Session Card body from the same
`SnapshotData` read the idle card renders, and #1002's equal-body contract
requires the two drivers to produce the same text — including the 最近对话 tail's
**Compaction** markers at their server positions. The live lead is static text
inside that card, so when the followed run's own timeline also renders a
compaction row, the same marker can appear twice on the card: once in the static
lead and once in the streamed timeline. That duplication is deliberate and
accepted here; the alternative — dropping markers from the lead — broke the
equal-body contract and was the reason for this amendment.

The cursor's exactly-once guarantee is unchanged: a marker surfaced by the live
timeline still advances the Rendered Cursor once, and no later card or restart
projection replays it. The static lead's copy is presentation of the same read,
not a second delivery.

## Amendment (2026-12-03): a delivered revision outlives the positional bound

§3's exactly-once leaned on the Session's positional `delivered` frontier. That
bound cannot distinguish a terminal revision updating the `running` row an
earlier card showed from the same row replaying: the confirmed running write
advances the bound past the position either way. A split finalizes the row
before the successor exists, and a restart begins with no row at all, so in
both cases the terminal revision was silently suppressed.

ADR-0122 adds a session-scoped `delivered_compactions` set: the revision
(status plus a fingerprint of the row's rendered fields) a **confirmed** card
write delivered, keyed by part position. The walk consults it before the
positional bound — an identical revision is a replay, a different terminal
revision is owed, a delivered terminal read back as `running` is stale — and
falls back to the bound for a position it does not know (a version-1 sidecar, or
one evicted past the set's cap). The row's presence in the Timeline is not
delivery: a finalized or sealed entry is not "carried", and a split's successor
seats a fresh row rather than updating one an earlier card already shows.

The exactly-once contract is unchanged in spirit: a confirmed delivered
revision still renders once. The bounded trade is explicit — an evicted
position falls back to the positional bound, and an evicted stage's queued
payload may replay its row once after a restart (duplicate, never a swallow).
