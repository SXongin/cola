# A card is not a Turn: the Turn Record is durable and session-scoped

> **Amends ADR-0120 §3** (the Continue freshness rule), **ADR-0069** (a new Chain
> Record section) and **ADR-0043** (what a Supplement is to its Turn). Issues
> #1282, #1284.

## Context

A Continue click is refused as stale when the Turn absorbed a Supplement after
its anchor (#1282). The first fix recorded the ending and the absorbed ids on the
card's `StreamAccumulator`, and each review round found another shape in which
the card carrying the fact is not the Turn the fact is about: a size split
replaces the card, a continuation carries a copy, a new Turn takes the session
over between the steer and its answer, a restart has no card at all, a
LostContact settle has no transcript to read an ending from, and a Wake, adopted
or abandoned ending stamps the state without a read.

The model already says what is wrong. `CardSession` is "one live card per
session", and its own chain-id comment states that the anchor alone cannot tell
two Turns apart (ADR-0059). The Chain Record already stores the Turn's anchor —
the user message's identity and server time — and is released when the card
reaches its terminal ending (`release_spent`), which is precisely when Continue
appears. The module's Task Ending section states the rule this decision applies
to Turns:

> the fact is about the run, not about the card that will show it.

Two further facts shape the fix. A client that assigns its own item ids (Codex)
does not write cola's `msg_cola_` id into the transcript; the read carries the
pairing in `SessionTranscript::submissions`, and `anchor_of_user` already resolves
through it. A predicate that compares transcript ids with the submitted ids
directly is therefore stale on Codex. And the Continue button is rendered only for
a card with a non-empty prompt (`recovery_button`), so a Wake continuation and a
promptless external ending never offer it.

## Decision

**1. The session's Turn Record is the durable fact.** The Chain Record gains a
session-scoped `turn` section (`CHAIN_RECORD_FORMAT_VERSION` 3; a version-2 file
reads with it defaulted empty and is rewritten once): the current Turn's anchor
(the landed user-message identity and its server time, once a read carries it),
its **Absorbed Supplements** (the ids cola submitted), and — later, #1284 — a
**Turn Boundary**. It outlives the live-card record's release, like the Wake
Watermark and Task Endings. One entry per Session: a different anchor replaces
it; the same anchor — a size split, a continuation, a Wake that continues the
Turn — keeps the absorbed set and boundary. `rename` moves it with the Session.

**2. The card stops carrying Turn facts.** The accumulator drops the recorded
supplements and the ending identity/time. The card keeps its anchor for rendering
and ownership; every Continue decision reads the Turn Record. `ContinueCardFacts`
carries display facts only.

**3. The write points are the Turn's lifecycle, not a card's.** The entry is
created or replaced when a Turn starts and its anchor is captured. A Supplement
id is added immediately after the steer answers `Merged` or `Unconfirmed` — before
the chain split and flush — and never after `Refused`, which proves nothing was
submitted (ADR-0113). A crash or lost response between the Backend's acceptance
and that write leaves the Supplement unrecorded, and the click keeps the safe
direction: stale.

**4. The predicate is anchor identity plus membership.** A click is current iff
the Turn Record's anchor is the clicked anchor, the read is not truncated and
still carries the anchor, and every user message after the anchor in read order
is either an Absorbed Supplement — resolved through `submissions`, so the
submitted id matches the item the client landed — or before a proven Turn
Boundary. Anything unproven is stale. A Session with no Turn Record entry (a card
from before this decision, or one cola never recorded) is stale; every Turn
started after it writes one.

**5. LostContact needs no invented boundary.** Its final read failed, so no
Boundary is recorded; the absorbed set still decides. All post-anchor user
messages absorbed means no new Turn began, because a new Turn always starts with a
user message. The click is accepted; a post-anchor message not in the set refuses
it. No client clock is compared with a server boundary.

**6. A Boundary is recorded only from a clean settle read, and only for #1284.**
When the Turn settles with a transcript, the Boundary is the newest assistant
message's identity and completion time, recorded only if every post-anchor user
message in that read resolves to an absorbed Supplement. A read carrying an
unaccounted user message may already include another client's Turn, so it records
nothing rather than lending that Turn's assistant to this anchor. The Boundary is
the fallback for a Supplement whose write was lost, never the primary fact.

## Consequences

- The stale/current decision becomes one pure predicate over the Turn Record and
  the transcript; split, continuation, owner switch, restart and LostContact stop
  being paths it must re-implement.
- A card from before this decision refuses Continue once, because it has no Turn
  Record; the user re-sends. A Turn started after it is covered, including across
  a restart.
- An unrecorded Supplement (the crash window) refuses. The trade is deliberate:
  injecting a stale continuation is worse than asking the user to re-send.
- The Codex test surface must submit through the real path: the id in `absorbed`
  is the submission id, and only the read's `submissions` pair proves membership.
- #1284 remains: the Boundary write on the other ending paths (a Wake settle, an
  abandon, an external render) and the read that proves a Turn Boundary. Those
  endings mostly offer no Continue (see Context); unifying them is model
  consistency, not acceptance.
- Two slices land the decision: #1282's fix is the absorbed-only model (the
  section, the two writes, the claim read, v3); #1284 adds the Boundary and the
  remaining ending paths.
