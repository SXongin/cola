# A pending interaction stays answerable on its card

> **Amends ADR-0120 §4**: a live Permission/Question block is no longer retired
> when its step ends; the pending request stays answerable on that card until it
> resolves. **Amends ADR-0100's not-supersedable exception**: any terminal card
> carrying a live request keeps its controls, not only `LostContact`.
> **Amends ADR-0115/ADR-0116**: a terminal body rendering a live block is not
> claimable by the keyless drain; the card keeps that answerable body until the
> request resolves.

## Context

ADR-0120 §4 retired live permission/question controls on the six endings whose
step is over (`Error`, `Interrupted`, `Stopped`, `Done`, `FollowedUp`,
`Unreceived`), on the premise that the requests behind them died with the step.
The controls became prose plus 「已随运行结束失效」, while the card kept the block
spans for racing clicks.

That premise is false for a request that outlives its turn. #1297 observed a
two-question card answered once; the turn then ended `Done` while the second
request stayed pending on the Codex app-server. The card read as completed and
the Feishu answer controls were gone, so the request could only be answered in
Desktop until another client resolved it.

## Decision

**A still-pending Permission/Question keeps its live controls on its hosting
card, whatever that card's ending.** Retirement is not a property of the card
state: the accumulator's live blocks *are* the unresolved requests, and an
ending must not strip them while the request is still answerable. The six ended
states keep their status line, prose, recovery action and `step_ended` tool
panel treatment; only the interaction block stays live.

- **Resolution removes the controls.** The existing settlement seam turns a
  resolved block into its Interaction Receipt (click, remote resolution, a
  vanished request's sweep, turn-end leftover rejection). A terminal card with
  no live request renders no controls, and its recovery action works as before.
- **A card with a live request stays current.** A card carrying
  `live_request_ids` is not supersedable by `/card`, a Wake completion or the
  external render CAS, and that CAS refuses to replace it until the block
  resolves. A fresh Turn still installs its own card; the request sweep
  re-hosts the block onto it (ADR-0038 rule 1). `LostContact` keeps its
  additional run-liveness meaning (silent grey ending, Continue re-attach),
  which is no longer its justification for keeping controls.
- **The typed-answer freeze applies on terminal cards too.** A pending question
  with a typed box still guards the card from repaints, so ending a turn cannot
  wipe a draft the user is typing. Every ending write (turn finish, out-of-turn
  endings, collect, yielded settle, stale-Ending marks) defers behind the open
  typed box: the accumulator records the ending, marks `EndingWrite::Failed`
  and suppresses the Completion Notice, and the answer's resolution rebuilds
  and lands the full terminal body (error line, recovery action, footer,
  change index) in its callback ack or the sweep's flush.
- **A rate-limited terminal body carrying a live block is not queued.** ADR-0116
  already makes "renders no live block" the claim predicate; a terminal body
  that renders a pending Permission/Question now keeps its live controls and so
  is never handed to the freeze-blind drain, which could resurrect resolved
  controls or wipe a typed form. The card keeps the answerable body until the
  request resolves.
- **`step_ended` remains for tool panels.** A live tool call on an ended card
  still degrades to 「⚠️ 状态未知」; that is a separate fact from a pending
  interaction. The retirement prose renderer and 「已随运行结束失效」 line are
  removed.

## Consequences

- A pending question/permission is answerable from Feishu even when its turn
  already ended, without posting a second card.
- A terminal card may show live question/permission controls beside its ✅/⚠️
  header until the request resolves or a sweep learns it vanished; that is the
  true session state, and the resolution receipt then lands on the same card.
- No standalone fallback is needed for this case, avoiding the at-least-once
  create ambiguity where a timed-out send can neither be safely retried nor
  proven missing.
- ADR-0120 §4's retirement rule is superseded for pending interactions; its
  `LostContact` controls/Continue behavior and ADR-0100's card ownership rules
  remain, with the un-supersedable predicate generalized to any live request.

## Considered options

- **Re-surface as a standalone card when the hosting card goes terminal.** A
  create that times out after Feishu accepted it returns no message id: retrying
  can post a duplicate answer surface, while recording an uncertain marker can
  strand a request that never landed. Keeping the existing controls has neither
  failure mode.
- **Keep the typed-answer freeze off on ended cards.** A terminal card that
  keeps a live form would then be repainted and wipe the draft; the freeze must
  follow the rendered box, not the card state.
