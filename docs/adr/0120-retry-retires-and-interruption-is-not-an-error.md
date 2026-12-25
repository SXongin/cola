# Retry retires in favour of Continue, and an interrupted step is not an error

> **Retires ADR-0058** — its retry state → action matrix and the generation-aware
> id policy — together with the `Retry` glossary entry. An interruption, cola's
> lost contact and a crash-orphaned tool panel stop being `Error`.
>
> **Amends ADR-0100** — its not-supersedable terminal card is now exactly the
> `LostContact` one: every other terminal retires its live controls, because its
> step is over and the requests behind them are dead. **Amends ADR-0026** — no
> submission reuses a previous `msg_cola_` id for a retry: Continue always mints
> a fresh one.
>
> **Amended by ADR-0127**: §3's "older than the Session's newest user message"
> test is the Turn Record's current-Turn predicate. An **Absorbed Supplement**
> does not make the click stale; a message that begins another Turn does. The rule
> reads the durable Turn Record's anchor and absorbed set, never
> per-card facts, so a split, a new owner, a restart and LostContact decide the
> same way. Issues #1282, #1284.
>
> **Amended by ADR-0129**: a run the server finalized as `aborted` after a
> restart is an **Interrupted** step by the aborted-kind rule below, and a
> server before 2.4.5 that leaves it unfinished still ends `Done`. Issue #1331.
>
> **Amended by ADR-0144**: §4's retirement rule no longer applies to a live
> Permission/Question. A pending request keeps its answerable controls on the
> card whatever the ending, until it resolves; `LostContact` is no longer the
> only terminal card that keeps controls. Tool panels still use `step_ended`.

## Context

ADR-0058 made 重试 mean "re-ask the failed Turn's question on the same Session",
with a generation-aware id matrix. It fixed "retry retried nothing", but it left
**one** action for every way a Turn can stop.

A Turn stopped by another client's interrupt, by a declined permission, or by a
dismissed question is not a failure. OpenCode's own TUI renders `Step interrupted`
as a muted `· interrupted`, not an error
(`packages/tui/src/routes/session/index.tsx:1914`), and upstream marks a decline
and a cancelled question with the same `STEP_INTERRUPTED`
(`packages/core/src/session/runner/step.ts:211-221`). cola painted all of them
red and offered to re-ask the original question — which, on a long Turn, may
predate mid-run Supplements and invites the model to redo side effects already
applied. Images were deliberately excluded from that re-ask.

`Error` also carried cola's own blindness (`LostContact`) and a crash-orphaned
tool panel (`StuckPanel`), so a tool's own state could fail the whole card.

The retry fixture lived in the render accumulator: after a cola restart the
button was dead and the click silent (#510), and the four refusal reasons shared
one misleading WARN.

## Decision

**1. Three endings replace one.** `CardState::Interrupted` (「⏸ 已中断」) is an
`aborted` step — an interrupt, a declined permission, a dismissed question —
terminal, grey, silent. `CardState::LostContact` (「📡 已失去联系」) is cola's own
observation failing, likewise terminal, grey, silent. `Error` keeps only a
genuine agent/provider failure. `StuckPanel` stops being an ending: a call that
never settled renders 「⚠️ 状态未知」 on its panel and the card ends by the Turn's
own facts.

**2. One recovery action, and it is not a re-ask.** `Continue` submits a fixed
synthetic prompt (resume from where the run stopped, do not repeat finished
steps, re-raise a question or authorization that never got an answer). It runs
the existing bounded read pair first: a live run is **re-attached**, never
prompted. The id matrix goes with the re-ask — Continue always submits a fresh
`msg_cola_` id. The continued card becomes `FollowedUp` (「↩️ 已继续」) and the
attempt renders on a new card below it.

**3. The click carries its own identity.** The button value carries the session,
the Turn's anchor and the directory — no prompt, no skills, no reply target.
Continue therefore survives a restart, and the accumulator fixture #510 died on
disappears. A click whose anchor is older than the Session's newest user message
is refused with a toast and repaints the card without the button; a pending
request is never stranded that way, because re-adoption surfaces it on the
current card.

**4. Endings tell the truth about controls and notices.** A card whose step is
over — `Error`, `Interrupted`, `Stopped`, `Done`, `FollowedUp`, `Unreceived` —
retires its live permission/question controls (prose kept, 「已随运行结束失效」
added), because the requests behind them died with the step. `LostContact` keeps
theirs: cola lost sight of a run that may still be alive, so an unanswered
request may still be answerable, and ADR-0100's not-supersedable exception
survives for exactly that ending. Such a card may show the request's controls
and Continue together; the click's read decides (a live run is re-attached,
never prompted). The failure notice is neutral (「❌ 上一条请求
处理出错了。」); Interrupted and Lost contact are silent.

**5. The error kind becomes a neutral fact.** `TranscriptMessage.error` carries
`{kind, message}`: V2's `type`, V1's `name` through the upstream V1→V2 table
(`packages/core/src/database/v1-migration.bun.ts:1010`), and Codex's
`turn.status` mapped onto the same kind — Codex otherwise loses the status and
reads an interrupted Turn as ✅.

## Consequences

- `Retry` leaves the glossary; `Continue` enters, with `Interrupted`,
  `Lost contact` and `Tool state unknown`.
- A restart is no longer a recovery loss (#510 cannot recur), and the refusal
  reasons are typed instead of one WARN.
- Images stop being a retry gap: Continue works on the Session's history.
- "Ask the exact same question again from scratch" no longer exists as an
  action; the user re-sends the visible message.
- The id-reuse protection leaves with the re-ask. The only path that promotes a
  queued message is `Unreceived`'s 「重新发起」, unchanged.
- A card can say ✅ while a panel says 「⚠️ 状态未知」. That is two facts, not a
  contradiction: the Turn ended, the call's fate is unknown.
- Per-provider explanatory copy (auth/quota versus transient) is a follow-up;
  the kind is carried now, the copy is not.

## Considered options

- **Keep Retry and add Continue** — two actions on one card, and the re-ask is
  rarely what an interruption wanted.
- **Keep Retry only for a Turn that produced nothing** — a rule the user cannot
  see, and Continue covers that case from history.
- **Persist the retry fixture** — it would amend ADR-0063 to buy a capability
  Continue makes unnecessary.
- **Keep `Error` and only change its copy** — a red ❌ asserts a failure that did
  not happen; the colour is the misleading part.
- **Let a stuck panel keep failing the card** — it makes a tool's state the
  Session's verdict; the panel can say 「状态未知」 instead.

## Verification

The criteria are spec #1237's AC1–AC10 and land with its implementation tickets
(#1238–#1242); this change records them and adds no runtime test. No new server
contract, so no new live chain.

Manual smoke for the #510 incident the design removes: start a Turn that raises a
permission, interrupt it from another client (`POST /api/session/{id}/interrupt`),
restart cola, then click the card's recovery action. Before: the click is silent
(`retry: no Error card`). After: it submits Continue (or re-attaches a live run),
and a card older than the Session's newest user message is refused with a toast
and loses its button.
