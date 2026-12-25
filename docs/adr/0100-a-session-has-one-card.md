# A session has one card, and `/card` is how you read it

> **Supersedes ADR-0028** (the Session Snapshot card). **Amends ADR-0043's
> `/card` rule**: the pull gains a second state.
>
> **Amended by ADR-0114** (issue #1103): the typed-answer freeze below no longer
> guards a box the card does not show, so a refused block arrival can be retried
> by the next pass.
>
> **Amended by ADR-0120**: a terminal card keeps its live Permission/Question
> controls only when its step may still be alive — `LostContact`. Every other
> terminal (`Error`, `Interrupted`, `Stopped`, `Done`, `FollowedUp`,
> `Unreceived`) retires them, so the not-supersedable exception below applies to
> `LostContact` alone.
>
> **Amended by ADR-0144**: any terminal card carrying a live Permission/Question
> keeps its answerable controls and stays un-supersedable until the request
> resolves; the `LostContact`-only exception above is superseded.
>
> **Amended (2026-12-06, issue #1294)**: the question block is one root-level
> `form` only when it holds a direct form submit. A folded question's switch is
> nested in a panel and does not count for Feishu; a Boolean / External /
> option-only block has no direct submit, and Feishu rejects a submit-less form
> (`230099`), so that block renders unwrapped and its switches become ordinary
> actions. The draft-on-switch rule is unchanged while a typed box is open.

## Context

ADR-0028 gave every session activation a read-only Session Snapshot card. It was
the first surface to answer "what happened while I was not looking", and it was
built without a renderer: a `SnapshotData` read, a bespoke card builder, and
`SnapshotClaims` — a registry that hosted adopt-time Permission/Question blocks
on the card and rebuilt it when one resolved.

Two things changed the calculus.

**The claim machinery grew a renderer's problems without a renderer.** #945
records five, and four are the second state machine: a rebuild from
`SnapshotQuestionState::new()` wipes a draft typed on a block nobody clicked; the
standalone switch paints from a state read taken outside the card write lock; the
state read and the rebuild do not share one lock; an ack can land after the
request settled. Every one is impossible by construction on a card that has no
live blocks. The fifth (`overflow` inside a root form) exists only because the
card renders an operable question.

**The snapshot is the only separate card path left.** An External Message's card
is a Turn: `start_reply_render` calls `Turn::arm_external_render`, and the
external loop runs `render_and_flush` — the same pass a cola prompt uses
(ADR-0059). Even the snapshot's busy-follow renders through it, as the static
lead the follow sets on its prepared accumulator. So the same `SnapshotData` is
assembled into card JSON twice, once by `snapshot_card.rs` when idle and once as
a static lead when busy, and the two can drift.

The premise to reject is that a session needs a second card type to report its
state. It needs a *read*. The card is the session's card.

## Decision

A session has one card, the **Session Card**, with two driving modes:

- **A renderer owns it** — a Turn, an external follow, a Wake continuation: it
  streams, and `/card` keeps its ADR-0043 meaning of splitting the chain and
  continuing at the bottom.
- **Nothing owns it**: `/card` reads the session once (`gather_snapshot`) and
  renders that read as a one-shot Session Card — a real `CardSession` in a new
  **`CardState::Idle`** (terminal, so the card's own `CardSession::is_running` is
  false and the handle-level `Turn::is_running` never admits it), built directly
  by `build_idle_card` and inserted by `record_idle_card`; no external arm runs
  for it. That insert writes **no Chain Record** and collects no predecessor, so
  a chain an earlier Turn still owns is left alone. No Wake, reap or ownership
  verdict may treat it as one, and an existing record still names the chain's
  card: the idle card is not the session's chain.

The idle card — a Session Card in `CardState::Idle` — is **read-only**. It
carries the status line (等待你的确认 > 等待后台任务 > 运行中 > 需要重试 > 空闲),
a count-only pointer naming how many requests wait on the user, and the 最近对话
tail (four messages; a Compaction's marker sits at its server position and
consumes no slot). It renders no operable
block: a Permission/Question always lives on a live card (inline on the Turn it
blocks) or on its own standalone card (ADR-0074). "Idle" and "interactive" are
mutually exclusive — an unanswered request *is* a session state — so a card that
renders one is not an idle card. This is what dissolves #945: there is no live
block on this card to rebuild, claim, or protect from a repaint. Its header is a
static 「📄 会话」 (grey, no phase timer), because it is a read with no run to
describe; #1003 renders its body under that header.

**A typed input sits at the card's end.** Feishu's `input` is its only free-text
component and must live inside a `form`; on Android, focusing one scrolls the
message's **bottom** to the keyboard's top, so more than about half a screen of
card below the box hides the caret and the typed text (#917). It is layout, not
a repaint race — a static, never-patched card reproduces it — and the threshold
is a rendered height: a folded panel contributes only its header. Every card
that collects text keeps its input at the card's end or within a couple of
elements of it. A question card opens **one question at a time** — the open one
carries the card's only input and the rest are folded headers — and one
predicate (`question::open_index`) resolves it for both the renderer and the
typed-answer freeze, so the freeze never guards an input the card does not
render. The list cards (`/switch`, `/dir`, `/sub`, the `/skill` picker) render
their search form **after** the rows and the pager; `/switch` keeps only its
＋新建会话 footer below. The Session Card's one-shot read carries no input; the
rule reaches it only through its folded 最近对话 tail, while a render-owned
follow that seeds a live question keeps that question's box at the card's end
(pitfall `card-inputs`).

**A question switch keeps the draft, and the block is one form.** The whole
question block is one root-level `form` **(unless it holds no submit control —
amended 2026-12-06, #1294)** — Feishu rejects a `form` nested inside
a `collapsible_panel` (ErrCode 200621), while a form wrapping panels is legal —
and switching the open question is a form **submit**, not a button: a submit
carries every input's text (including one inside a panel) and no `value`, so
routing rides the button `name`, and the handler files the text under the
input's own name (`custom_<i>`) before repainting the new box with
`default_value` — the one moment the client hands the text to the server
(#917). Option, confirm, skip and reject buttons stay non-submit. A switch is
honoured only while it still carries the box of the question that is open (the
name's last segment, repeated in the button's `value`); a client that sends only
a `value` falls back to the payload's input name; with no box at all, the switch
is dropped only when the question open now renders a typed box. A draft is dropped when its
question is finalized and cleared when a submit consumes it; a question with no
typed control opens without a box; and of two racing switches on one pre-switch
card the first to land wins. The paint a callback applies is read under the card
write lock at **apply** time, never carried from the moment it mutated the state:
an answer that commits while a switch waits for the lock would otherwise be
overwritten by the switch's older view, leaving the accumulator — and the
freeze's idea of which box is open — behind the state. A dropped switch does not repaint while a typed box
is open — that would erase what the client alone holds — and it does repaint on
the standalone and inline surfaces when none is, so a card whose ack Feishu
discarded can catch up. A stored draft is capped at its box's own `max_length`
(500 for free text, 40 for a number) because the client alone enforces that
limit, and a numeric answer is parsed after trimming surrounding whitespace.
The render pass writes nothing while an unanswered typed answer
renders (ADR-0038's 2026-10-31 update, pitfall `card-repaints`).

**Taking a session over no longer posts a card.** A first adoption confirms in
one text line carrying the same status summary, and that line is the Topic
Anchor. Only `/card` produces a Session Card. The switch-list op is not a post: it
patches the clicked list card **in place** to the compact 已切换 state
(`build_switched_state_card`), and ADR-0052's 返回列表 button rides that patch —
a text adoption from any other surface has no list to return to.

A second `/card` with nothing in between stamps the previous idle card
`TakenOver` — 「⏳ 已由新卡片接管 · 已停止更新」 — and only while that card is
still the session's current card. A Turn that ran in between has already
superseded it, so stamping it would only add noise. The stamp also covers an
**actionable terminal** (`Error`/`Unreceived`): the read replaces it in the
map, so its Retry/重新发起 control would otherwise stay visible while
`claim_recovery` could no longer find the card — the stamp strips the control
and says the card is superseded. If the card's view cannot be read, the bare
`TakenOver` header is stamped instead (the dead control outranks body
preservation); if the PATCH itself fails, the old card is left current so its
recovery action still works and the posted read stays untracked. The check, the
send and the current-card update run under the session's card **write lock** —
the same lock every flush takes — so two near-simultaneous commands serialize
and the later one stamps the card the earlier one posted. A terminal card that
still carries a **live, unanswered Permission/Question** is not supersedable at
all: `LostContact`/`StuckPanel` can end a Turn in `Error` with the block still
inline, so replacing it would strip the only answerable controls. `/card` posts
the read, leaves that card current, and stamps the posted read taken over.

When the read says the session is busy, or waiting on Background Tasks, **and
the newest user message is not cola-authored**, `/card` arms the existing external
renderer on the posted card (the busy-follow path) instead of freezing it, so the
run's continuation lands on the card the reader just asked for. Nothing new
renders it. A **cola-authored** newest message keeps the card static even while
the session reads busy: that run is cola's own, and its hand-off belongs to the
Chain Record and Session Sync (ADR-0063, ADR-0071), never to a Session Card that
would take the chain over. With cola's own renderer alive `/card` never reaches
this branch — it pulls — so the guard only covers a run cola lost its renderer
for. One recorded #1005 carve-out: an **untimed newest user message** has no
render anchor, so the follow cannot scope the run; `/card` posts the static read
rather than guess a window (the read is still always posted — never a dead end).
The gather reports the actual newest user message, timed or not, so an older
timed message is never substituted for the untimed one.

A **sub-task child never arms this follow** (and an inconclusive parent lookup
is treated as a child): its run is rendered by the nearest live ancestor's card,
and its pending requests surface through the ordinary sweep. `/card` on a child
either pulls a live ancestor or posts the static read — it never arms or seeds a
child card. This removes the case where a parent Turn installs while the child
command is in flight and both the sweep (under the parent's lock) and a child
follow (under the child's) would host the same request. The child's own read
still always answers; it just never becomes a renderer.

The post and the arm are **one commit**, ordered so a cancellation can never
publish a half-built card. Before taking the lock, the command reads the Session
and builds the follow's accumulator **off the card map**. Then, under the
session's card write lock, it filters the read's pendings with
`is_already_surfaced`, composes the static lead from that exact set (so the
count-only pointer names what will be attached), sends the card, inserts the
render-owned `CardSession` carrying the id the send returned, **spawns the
render loop** (a sync spawn, immediately after the insert and before any further
await), seeds the filtered requests and writes the chain record. Nothing
reaches `cards.cards` before that insert, so a command cancelled earlier leaves
no Idle card behind: the next sweep
surfaces the requests normally, and the sent card — if the send had already
returned — stays a static read, not a host. `RequestFlow::surface` takes the
same host lock (or, when no live host remains, the request Session's own) for
its decision: it resolves the standalone target and inline host before the lock,
then re-checks the host's liveness and sends under that Session's lock, so it
cannot observe the window either. Because the filter runs inside that one critical section, a
request the sweep had surfaced before `/card` began keeps its own card and is
simply not seeded, and a request that lands during the command cannot be counted
on a card that does not carry it. The loop waits on the same session write lock
until the command releases it, so it cannot render before the seed and chain
record are written; a cancellation at either of those later awaits drops the
guard but leaves the already-spawned loop alive, which settles the card normally.
An abort can therefore never leave a live `CardSession` with no render loop —
the insert and the spawn are indivisible to cancellation. The **send itself is
not wrapped in a request timeout**: Feishu's create carries no idempotency key,
so abandoning a create whose response is slow can orphan a card that did land,
and a retry would post a second one. The bounded reads and the bounded stamp
PATCH are the lock's long awaits; the create is one platform call, and a real
send error takes the existing failure path. Because the create holds the
Session's card write lock, a half-open Feishu response blocks that Session's
flush, sweep, install and next `/card` until it returns — accepted, because a
timeout could orphan a create that did land and the retry would duplicate it.

An armed follow ends on an **idle bound**, not a total budget: every poll that
makes observable progress resets the deadline — a new text or reasoning part, a
tool-panel revision, a live task's child activity, a ledger row's visible facts,
a context-token update — while the per-second header timer and a rendered
number's own cadence do not renew it. A run whose card shows nothing new for the
whole window ends under that rule: partial content finalises Done, and a message
that never produced is left untouched (#457). Every read in a poll is bounded,
and the renewal reads the accumulator's own progress mark — advanced as each
render stage produces — so content a pass had already rendered before its
timeout abandoned it still counts. A poll that rendered nothing counts as no
progress, whether it found nothing or failed or timed out, so a wedged Backend
cannot hold the card live forever. The Wake continuation's settle grace (the
shared loop's lost-contact / stuck-panel bound) is its own field, separate from
the renderer's idle bound, so retuning one cannot move the other. The ending
paths are anchor-guarded, so a
renderer whose bound fired after a successor replaced the accumulator never
finalises the successor's card.

One composition function turns the read into the body — the status line, the
pending pointer and the tail. Both drivers call it: the idle card renders it, and
the busy follow hands it to its prepared accumulator's static lead (set under the
card write lock, where the seed count is final). A test renders the same
`SnapshotData` through both and asserts the body text is equal, because today the
two are separate compositions that can drift. Two deliberate driver facts are
outside that equality: the **pending pointer** — an idle read names
「见原卡片」 because it carries no blocks, while a follow that seeds the counted
blocks is hint-free — and an **oversized read tail** — the one-shot card must
evict its oldest entries to fit one card and names the omission, while the live
lead renders all four (its card can split). The equality contract is asserted on
a fitting tail with `on_card == 0`; the pointer difference is the documented
driver fact for carried blocks.

## Consequences

- `src/feishu/snapshot_card.rs`, `src/bridge/snapshot.rs`'s build half and
  `src/bridge/snapshot_claims.rs` go, along with `SnapshotData`'s embedding
  fields (`pending_overflow`, `pending_elsewhere`), `claimable_pendings`,
  `SnapshotQuestionState`, `ClaimedSnapshot`, the claim registry's
  `claim`/`rebuild`/`resolve`/`drop_vanished` surface, tombstones, and
  `is_already_surfaced`'s snapshot arm. `pending` survives as the read's count
  for the pointer and as the follow's seed — it is no longer embedded in the card
  by the builder or claimed. The read survives as
  **Session Snapshot**, and `display_title` plus the body composition
  (`session_card_body`: status line, pending pointer, tail) move to
  `feishu::card::session`. The busy follow's `static_text` becomes a call to that
  same function, so the idle card and the follow cannot render different bodies
  for the same read.
- Every reader of the in-memory card map that means *the session's live card*
  asks `Turn::is_running` instead of "the map has an entry":
  `inline_host_session` and `resolve_card_target`'s in-flight arm
  (`src/bridge/pollers.rs`), and the click's inline-host decision
  (`RequestFlow::handle_card_action`, `src/bridge/request/flow.rs`).
  `ExternalFlow::wake_reply_target` asks `Turn::is_running` too: a Wake
  continues the Session's **Card Chain** on a **Fresh** card, and only a live
  card supplies its reply target. A card past its ending (Done/Stopped) or an
  Idle read therefore falls through to the topic anchor or top level, with the
  late content still carried on the Fresh continuation. `Turn::is_chain_card`
  stays for the flush/split/residual guards. `is_running` is
  `!is_terminal()`, so `Waiting` still counts (it is the chain's newest card) and
  `Restarted` still counts (deliberately not terminal). Without the live
  predicate, an idle card in the map would take a stale permission click down the
  inline path — the ack returns no replacement card and the idle card never
  repaints the block, the empty-ack class of pitfall `codex-request-ids`.
- An adopted session's pending requests surface through the ordinary sweep
  (`RequestFlow::sweep` lists every known directory's requests): inline on a live
  card, else their own. A **busy follow** seeds the read's pendings onto its own
  card instead — from the same read, filtered and attached inside the
  post-and-arm critical section above — so the acceptance is that they are on the
  follow card, not that a later sweep lands them. No registry claims anything;
  only the `pending_overflow` notice goes, because overflow is no longer a
  decision the card makes.
- ADR-0028's suppression heuristic dies with the card: `/card` always answers.
- `build_switched_state_card` moves to `feishu::card::session`; it carries
  ADR-0052's 返回列表 button, which must survive on the list card the switch-list
  op patches in place.
- The **External Message**'s card is out of scope. `build_external_message_card`
  and its `Turn` arm are already the shared path; this decision neither changes
  them nor folds them into the idle state.

## Considered options

- **Keep the snapshot card and give it the turn's repaint gate** (#945's
  proposed direction). It fixes today's five symptoms one at a time and leaves
  two state machines, one of which exists only because a card took on live state
  without a renderer.
- **A thin builder without a `CardSession`.** Cheaper, but keeps a second card
  builder and a separate record of the last idle card, and buys none of the
  shared flush, signature cache or typed-input freeze.
- **A persistent per-session card, patched forever.** Feishu cannot move a
  message; a card buried above the user's own replies stays buried, which is the
  problem `/card` exists to solve.

## Risks

- `/card` becomes the only way to learn an inactive session's state. An adoption
  used to answer it unprompted; now the Host must remember the command. The
  one-line confirmation carries the status summary to soften that.
- The idle card does not refresh itself. If the session moves on elsewhere, the
  card is stale until the next `/card` — which then follows a live run when there
  is one.
- The pending pointer is text, not a link: cola has no message-deep-link
  capability, so it can only say 「见原卡片」. After `/switch forget` and a
  re-adoption in another chat, that card may live in another chat — the same risk
  ADR-0028's `pending_elsewhere` already carried.
- An idle card joins no Chain Record, so a restart does not reap it: it stays in
  the chat as a static message. That is the intended meaning of a read.
- A **Wake-less** residual tail after `/card` has no anchor to scope it: it
  falls through to the Fresh gate with no Wake and decides nothing, so it is not
  rendered immediately. **While a Chain Record survives** — an owed ending, or a
  run that ended while cola was down — its Rendered Cursor seeds the next Turn's
  `seed_orphan_delta`, which renders the undelivered delta on that Turn's card.
  `release_spent` releases the record once a terminal ending's write is
  confirmed, so after a normal Done turn there is no record to seed the next
  Turn: the common case defers the tail to a later `/card` read. The read is
  never repainted and no per-tick warning is emitted while the tail waits.

## Reconciled references

Each ADR this decision touches carries its own banner or amendment; this is the
index, so a reader finds the change from either end. One term per status:
**superseded** retires an ADR, **retired** retires a rule, **kept** leaves a rule
standing.

- ADR-0038 rule 6 — the Session Snapshot's claimed blocks. **Retired**: the
  claim registry goes, so every Interaction Block lives on a live card or its own
  standalone card.
- ADR-0038 rule 8 — the card writer set. **Amended** (2026-11-07): `/card`'s
  follow makes `RequestFlow::surface` hold a card write lock across its whole
  surfacing decision too, including the standalone send, so the follow arm and
  the sweep cannot double-surface one request. The sweep takes exactly one
  Session's lock: the resolved HOST's for an inline block, or the request
  Session's own for the standalone fallback — never both, and never nested. The
  lock stays per-session, and the sweep's non-live-card patches stay lock-free.
- ADR-0094 — several pending blocks on one snapshot, and its no-repaint
  carve-out. **Retired** with the claimed block; its **draft** rule moved into
  this ADR's "A question switch keeps the draft".
- ADR-0040 — the Session Snapshot tail's fold ids. **Retired** with the rebuild
  path; the stable panel ids are **ADR-0104's** now.
- ADR-0093 — the Session Snapshot's folded receipt log. **Retired** with the
  snapshot card; its **layout** rule moved into this ADR's "A typed input sits
  at the card's end".
- ADR-0082 §3 — session-scoped exactly-once. **Narrowed** (2026-11-07): the
  live timeline still renders a compaction once, but the busy follow's static
  lead keeps the read tail's markers for #1002's equal-body contract, so a
  followed card may show the same marker twice — in the lead and in the
  timeline.
- ADR-0044 — "session snapshot cards never carry the Turn Footer." **Kept**: the
  Session Card's idle state carries no footer model either.
- ADR-0043 — the claimed-snapshot pin arm. **Retired**; a request's Message Pin
  follows the live card or the standalone card.

Source: #945, #999.

## Amendment (ADR-0114, issue #1103)

"A typed input sits at the card's end" and the draft rules stand unchanged, and
so does the freeze's rule: a card that **shows** an unanswered typed answer is
not written by the render pass. What changes is its premise — a live block whose
carrying write Feishu refused is not on the card at all, so the next pass may
write it (bounded by a `BLOCK_ARRIVAL_WINDOW` of 45 s, closed around every write
that can carry the block and re-opened only by a refusal that proves nothing was
written). Without it a refused arrival left the card titled 「等待你的回答」 with
the question's prose and no control to answer with.

## Amendment (issue #1294, 2026-12-06)

**A question block with no direct form submit is not wrapped in a `form`.** "The
block is one form" keeps its draft rule, but Feishu rejects a `form` container
that holds no submit button among its **own children** (`230099`, "there is no
submit button in the form container, at least one"). The only direct submit a
question block can carry is the open question's typed answer (or numeric)
submit; a folded question's switch is nested in a `collapsible_panel` and does
not count for the platform. A Boolean, External or option-only field renders
only plain action buttons (the skip and reject controls are deliberately
non-submit), so such a block is unwrapped; its folded switches become ordinary
actions because there is no draft to carry. The switch is a submit only while
the open question has a typed box, and that box's own submit is the direct child
that makes the form legal. The live failure that exposed the difference was a
two-Boolean elicitation whose only submit was a nested switch; the
single-question shape was the first one.
