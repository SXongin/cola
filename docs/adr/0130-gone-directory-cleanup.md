# 0130 — Gone Directory cleanup: a bounded sweep, and a references-only removal

> **Amends ADR-0052**: the Recent Directories build now performs ONE bounded,
> deadline-bounded filesystem sweep to mark Gone Directory rows. It still does
> no per-row I/O, never filters a row out, and never validates a click.

## Context

A Session Mapping and a Pending Session are keyed by directory. When a
directory disappears — a removed worktree, an unmounted disk, a deleted temp
directory — cola keeps the reference: `/dir` still offers a row that can never
materialise, `/switch` still lists Sessions there, and the request poll latches
one WARN per dead directory (#421). There was no way to remove a dead Pending at
all (`/switch forget` is per mapped Session).

ADR-0052 rejected "validating paths against the filesystem" on the ground that
"the card build does no I/O". That decision still holds for **validation**: the
card never hides or rejects a row because of a stat. It is narrowed here for
**marking**: the card may do exactly one bounded pass to tell the user a row is
dead.

## Decision

- **The predicate is one helper** (`bridge/gone.rs::is_gone`): `metadata` says
  the path exists but is not a directory, or answers NotFound/NotADirectory, is
  gone; every other error is unknown and reads as live, so a permission or
  transient I/O failure can never delete a mapping. Symlinks follow their
  target (a dangling link is gone).
- **One pass per render.** `send_dir_card` and the card-ack rebuild sweep the
  distinct directories in a single `spawn_blocking` pass, abandoned at the
  click's deadline (the text send has its own 2 s budget). **Every stored
  directory is checked** — the cleanup's exactness rests on them — while at
  most 256 server-only rows are checked on top; a server-only row past that, or
  any path past the deadline, is simply not marked. The pass stops between
  stats at the deadline, and at most 32 sweeps or single-directory click
  checks may occupy blocking workers at once (a timed-out pass cannot be
  cancelled, so this bounds the accumulation; past it a render marks nothing
  and a click's check reads as unknown). The render still performs no stat per
  rendered row, and there is no "unchecked" state.
- **The mark is advisory.** A marked row keeps both buttons and stays
  clickable; `pick`/`topic` re-stat at the click and answer #450's
  gone-directory ending instead of declaring a Pending Session. A stat that
  cannot answer (deadline, no free worker slot) refuses the click — unknown is
  never acted on as live. A card can be
  stale; the click's own check is the authority.
- **The cleanup is references-only and explicit.** `/dir clean` (the text form)
  and the card's 「清理失效目录」 open a confirmation listing exactly the store's
  mappings and Pendings under gone directories. The confirmation is paginated
  and its payload carries only a **count and a digest** of the affected
  directory set, never a path or a session id (the digest catches a same-size
  swap that the count cannot): the confirm recomputes the set under the store lock
  (bounded by the click's deadline), re-stats it, reports a changed list
  neutrally (it never claims a directory "recovered": a record may have been
  removed elsewhere instead), and removes the rest in ONE mutation and ONE
  deferred write (ADR-0089). Cancel writes nothing. A deadline missed before the
  mutation refuses the click with no store change; once the snapshot is with
  the writer a late write still lands.
- **Removal reuses the unmap semantics.** Every affected mapping's waiting card
  is collected (`Turn::collect_waiting`) **before the store mutation**, so a stop
  after the write can never strand one. A collect PATCH the click budget cuts
  does not refuse the confirmed removal — the card state is already collected —
  and the post-write pass flushes it so the visible card matches the removed
  mapping; a read that never answered changed nothing and still refuses with no
  mutation. The confirmed removal then gets its own hard ADR-0089 budget, so a
  collect that spent the click's budget cannot veto it (the terminal card may be
  dropped by the ack race, but the store write and the forced card flush still
  land). The pass repeats the collect idempotently, then runs the releases
  together (the slowest, not their sum); each removed
  Pending's pending topic cover is patched, with a few retries, so it stops
  promising 「下一条消息创建」; a replacement pending that lands while that PATCH
  is in flight gets its own pending cover restored — or, if it already
  materialised, the session's full brief is re-rendered — and the cover-title record is
  kept (removing it would race that replacement; a stale record renders nothing
  without a live pending). The sent cover's message id is persisted on the
  Pending (`cover_root`), so a restart — which loses the in-memory record — can
  still patch the right card; a Pending written before that field keeps relying
  on the record, so its root is only patched in the same process. Removing a Pending also
  drops its materialisation claim, so a creation
  that finishes later cannot promote a Session under the gone directory. A
  removed mapping's server Session is never deleted and stays re-adoptable with
  `/switch`.
- **Nothing runs automatically except one case.** A prompt refused because its
  directory is gone drops the conversation's dead Pending, epoch-guarded, after
  the ending is sent. No startup prune, no directory or branch deletion, no
  `git worktree prune`.

## Consequences

- The card performs one bounded pass of host filesystem I/O it did not before.
  The budget is the platform's callback window; past it, the card is simply
  less informative, never wrong.
- The confirmation payload stays O(1) as the store grows; the set is always the
  store's current truth, not the card's snapshot. A directory that becomes gone
  after the card opened is included; one that came back is skipped. The
  terminal card says the list changed rather than counting "recovered"
  directories, because a record removed elsewhere and a directory that came
  back are indistinguishable without carrying the set.
- The test-only gate that keeps abstract-path fixtures working is temporary:
  #1341 retires it with the fixtures.

Origins: issue #864 (the grilling design comment of 2026-12-10). Related:
#421 (the poll latch), #450 (the prompt ending), #1341 (the test-fixture
follow-up).
