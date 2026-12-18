# A compaction's delivered revision outlives its position

**Amends**: ADR-0082 §3 (the positional delivered bound) and ADR-0091 (the
Chain Record's format version). Issue #1049, found while designing the Timeline
module (#1040, ADR-0104) and deliberately left out of its batch.

> **Amended by ADR-0127 (and its 2026-12-18 amendment)**: the Chain Record is
> now version 3 (the `turn` section). No version-2 release ever shipped, so both
> version 1 and version 2 migrate directly to version 3; the v1→v2 reader
> described below is historical.

## Context

ADR-0082 §3 promised a Compaction row renders **exactly once** for the Session.
The bound that promise leaned on — the positional `delivered` frontier — cannot
tell two facts apart that must not be conflated:

- a terminal revision **updating** the `running` row an earlier card already
  showed, which must render; and
- the same row **replaying** onto a later card, which must not.

Both arrive at a position at or before the bound, because the earlier card's
confirmed `running` write advanced the bound past the position. Two holes
follow:

1. **Split.** The `running` row is confirmed on card A; the body splits
   (`render_from` advances); the compaction ends. The finalized slice is not
   part of the successor body, so the terminal revision has no live row to
   update, and the positional bound suppresses it. The successor never shows
   the end.
2. **Restart.** A confirmed `running` revision is delivered and later content
   advances the durable bound. cola restarts before the terminal fact arrives.
   The fresh Timeline carries no row, and the bound suppresses the terminal
   revision.

The reverse fix — relaxing the bound unconditionally — reposts the whole fact on
a later card and breaks §3's exactly-once.

## Decision

**1. The Chain Record remembers the revision a confirmed card write delivered.**
A new session-scoped section, `delivered_compactions`, holds one entry per part
position: the part's identity (`message_id`, `part_index`) and its **revision**
— the status plus a SHA-256 fingerprint of exactly the fields `same_row`
compares (reason, summary, error, presence-and-total of usage). `recent` is
excluded on both sides: the card never renders it. The digest is derived
metadata, never the summary, so the sidecar does not double the model's text.

**2. Only a confirmed write records.** The body's `BuiltCard` carries the
Compaction rows its own timeline slice rendered; the stage and every
confirmation path carry them beside the Task Endings, so they land in the same
one record write. A refused, discarded or still-owed write records nothing and
the revision stays owed. A superseded confirmation whose body nevertheless
delivered still records its revisions, exactly as it still flips its endings —
but recording is monotone in the row's lifecycle and ordered by the body: a
`running` delivery never replaces a recorded terminal revision at the same
position, and a **superseded** body (one the record's cursor stage has already
overtaken) never replaces a terminal revision already recorded. A parked split
prefix that drains after its successor recorded the terminal revision must not
regress the fact or overwrite it with an older terminal; either would re-owe the
revision a later card already showed.

**3. The walk decides in this order** (`compaction_owed`):

- the card's **live slice** carries an unsealed row at the position → the fact
  is owed iff its revision differs (an in-place update);
- a **queued delivery** at the position already carries this exact revision (a
  recoverably-failed body's owed mirror) → not owed: it is on its way to a
  card, and seating it here too would show it twice when the payload lands;
- a **confirmed revision** is recorded at the position → an identical revision
  is a replay; a different terminal revision is owed; a `running` fact after a
  delivered terminal one is a stale read and is not owed;
- otherwise the **positional bound** applies, as before.

A queued payload whose fate settles without delivering clears its owed mirror,
so the next read re-owes the fact. A finalized row and a sealed row are not
"carried": the current body does not render the former, and the latter's payload
was refused — presence in the Timeline is not delivery.

**4. A split places a new row; it never updates a finalized one.** The
synthetic admission finds only a live, unsealed row to update. For a position
whose running revision was confirmed on an earlier card, the terminal revision
is seated afresh on the successor at the live-slice boundary — the row the
earlier card shows says `running`, the successor shows the end, exactly once.

**5. The set is bounded.** One entry per position, newest confirmed revision
wins; the OLDEST-confirmed position is evicted past 32 positions. An evicted or
pre-#1049 position falls back to the positional bound, which suppresses —
bounded loss, the trade ADR-0080's run records already make. An unplaceable
bound still renders (duplicate-not-loss, ADR-0082 §3).

**6. The section rides the existing section's lifetime.** It is client-scoped
and session-scoped like `delivered`; `release` drops the chain's record and not
this fact, and `rename` moves it with the recreated Session id. The "already
delivered" state is therefore independent of the card that showed it.

**7. The Chain Record's format version is its own.** The added section bumps
this one file to version 2 (`CHAIN_RECORD_FORMAT_VERSION`); every other durable
file keeps `STATE_FORMAT_VERSION` 1. `sidecar::read_versioned_at` reports the
file's immediately preceding version as `Previous`, so a version-1 Chain Record
is read with the section defaulted empty and rewritten once at load. A build
whose shared version is still 1 sees 2 and refuses the Chain Record rather than
dropping the section; the rest of its state stays readable. This is the
per-file reading of ADR-0091 decision 1: the header is *the file's* format
version, and only the file whose shape changed moves.
**(superseded by ADR-0127 and its 2026-12-18 amendment: the Chain Record is
version 3; versions 1 and 2 both migrate directly to 3).**

## Considered options

- **Relax the positional bound.** Rejected: a fresh Turn would replay every
  compaction its Session ever delivered.
- **Store the full revision in the sidecar.** Rejected: the summary is model
  text and may be thousands of characters; a digest is the same identity
  without copying the content.
- **Keep every revision a position ever had.** Rejected: revisions only move
  running → terminal (a stale read must not regress), so the newest confirmed
  revision per position is the whole fact. A genuinely different terminal
  revision is still owed because the digest differs.
- **Bump the shared `STATE_FORMAT_VERSION`.** Rejected: it would force every
  durable file to version 2 and make an older build refuse state whose shape
  did not change.
- **A position-only delivered set on the cursor.** Rejected: the cursor already
  records a Compaction frontier by position; the gap is the revision, so the
  fact needs its own section.

## Consequences

- A split between `running` and terminal shows `running` on the finalized card
  and the terminal revision on the successor, once. A restart after a confirmed
  running revision still renders the terminal revision.
- A permanently refused terminal write leaves the revision owed: it was never
  recorded, so the next read re-owes it.
- A queued payload that delivers records its Compaction revisions through the
  same owed mirror as the Task Endings, so a stage the four-entry cap evicted
  before the payload landed does not lose them. While that payload is owed, the
  walk does not seat the same revision on another card (a split's successor);
  if the payload never lands, the mirror clears and the next read re-owes it. A
  crash between the payload's delivery and the reconcile loses the in-memory
  mirror — the same bounded seam the endings already carry — and that row may
  then render once more; the next confirmed write records the revision again.
- A version-1 Chain Record is rewritten as version 2 at load; **(superseded by
  ADR-0127 and its 2026-12-18 amendment: version 3 migrates both version 1 and
  version 2 directly to 3)**; no other durable file changes version.
- The section is derived metadata, so a corrupt digest can at worst replay or
  suppress one row once; it never rewrites the transcript.
