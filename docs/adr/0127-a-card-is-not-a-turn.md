# A card is not a Turn: the Turn Record is durable and session-scoped

> **Amends ADR-0120 §3** (the Continue freshness rule), **ADR-0069** (a new Chain
> Record section) and **ADR-0043** (what a Supplement is to its Turn). Issues
> #1282, #1284.
>
> **Amended 2026-12-05 (#1282 implementation)**: a Supplement the steer accepts
> before the Turn's first read captures the anchor waits in an in-memory queue
> and joins the entry that capture creates; a restart before the capture loses
> the queue, the same safe direction as §3's crash window.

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

The first version of this design also carried a **Turn Boundary** — the ending
assistant's identity and completion time — as a fallback for a Supplement whose
id write was lost. Review rejected it as self-defeating: a settle read can prove
a Boundary only when every post-anchor user message is already accounted for,
which is exactly the case the fallback exists for; and its time form would accept
a message another client queued while this Turn's assistant was still streaming.
The absorbed set is the complete fact. An unrecorded Supplement refuses.

## Decision

**1. The session's Turn Record is the durable fact.** The Chain Record gains a
session-scoped `turn` section (`CHAIN_RECORD_FORMAT_VERSION` 3; a version-2 file
reads with it defaulted empty and is rewritten once): the current Turn's anchor
(the landed user-message identity and its server time, once a read carries it)
and its **Absorbed Supplements** (the ids cola submitted). It outlives the
live-card record's release, like the Wake Watermark and Task Endings. One entry
per Session: a different anchor replaces it; the same anchor — a size split, a
continuation, a Wake that continues the Turn — keeps the absorbed set. `rename`
moves it with the Session.

**2. The card stops carrying Turn facts.** The accumulator keeps no recorded
supplements and no ending identity/time. The card keeps its anchor for rendering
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
is an Absorbed Supplement — resolved through `submissions`, so the submitted id
matches the item the client landed. Anything unproven is stale. A Session with no
Turn Record entry (a card from before this decision, or one cola never recorded)
is stale; every Turn started after it writes one.

**5. LostContact needs no ending fact.** Its final read failed, but the absorbed
set still decides. All post-anchor user messages absorbed means no new Turn
began, because a new Turn always starts with a user message. The click is
accepted; a post-anchor message not in the set refuses it. No client clock is
compared with anything.

**6. There is no Turn Boundary and no unrecorded-Supplement fallback.** A
boundary could only be recorded from a read whose post-anchor messages are all
accounted for, and such a read has no unaccounted message left to rescue; a time
comparison against the boundary would instead accept a message another client
queued during the streaming window. So the absorbed set is the whole fact, and a
Supplement whose id write was lost (a crash, a lost response) refuses. That is
the safe direction: injecting a stale continuation is worse than asking the user
to re-send.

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
- #1284's three shapes follow from the same record without a per-ending write:
  LostContact, a restart and a Wake/adopted/abandoned ending all decide from the
  Turn Record's anchor and absorbed set, because the record is written at Turn
  start and at the steer, not at the ending. A Wake continuation and a promptless
  external ending offer no Continue at all (`recovery_button`).
- One slice lands the decision: the `turn` section (v3), the two writes, the claim
  read and the deletion of the accumulator's Turn facts. #1284 closes with it;
  there is no second slice.

## Amendment (2026-12-05, #1282 implementation)

The startup window — a run live before its submitted user message is observed —
has no anchor to key the entry with, so an accepted Supplement's id waits in the
process's in-memory queue and `record_turn_anchor` drains it into the entry its
first capture creates. This is the §3 write point, merely ordered around the
anchor's availability; a process that dies before that read loses the queue and
the click refuses, exactly the unrecorded-Supplement direction §6 ratifies. Only
the immediately preceding format (version 2) migrates; a version-1 file is
refused by the ADR-0091 one-step rule. **Superseded by the 2026-12-18 amendment
below.**

## Amendment (2026-12-18): version 1 migrates directly to version 3

The 2026-12-05 note assumed every deployment passes through a version-2 build
once, but no such build ever shipped: 0.16.3 (the release before 0.17.0) wrote
Chain Record version 1, 0.17.0 is the first release with a chain-specific
version, and `/update` goes straight to the latest release. A version-1 file
would therefore be refused at startup and wedge the bot in a restart loop.
`ChainRecords::load_for` now widens the readable floor to version 1: both
version 1 and version 2 read with `delivered_compactions` and `turn` defaulted
empty and are rewritten once as version 3. Version 0 keeps its legacy fold;
versions above 3 remain refused.
