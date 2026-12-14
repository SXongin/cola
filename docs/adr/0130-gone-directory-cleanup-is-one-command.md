# Gone-directory cleanup is one command, not a card

> **Re-scopes #864.** Supersedes the card design (`/dir` marking plus a
> whole-store confirmation card, #1343, closed) and the per-path `/dir forget`
> model. The unmerged branch is kept only as the source of the store, collect
> and cover core. **Amends nothing**: ADR-0052's zero-I/O render rule stays as
> written.
>
> **Amended 2026-12-14 (#1341)**: the prompt path's test-only
> `check_missing_directories` gate is retired; fixtures that prompt now seed
> real directories, so production and tests exercise the same check.

## Context

`SessionStore` keeps a mapping per adopted Session and at most one Pending
Session per ThreadKey. A directory can disappear underneath those records — a
removed worktree, an old worktree root, an unmounted disk, a deleted temp
directory — and nothing removes the references. The measured store had 454
mappings, **5 directories no longer on disk (6 mappings)** and **1 Pending** at
a missing path. `git worktree prune --dry-run` was clean, so this is about
cola's references, not git metadata.

Three symptoms follow: a dead directory stays in `/dir`'s Recent Directories
union and picking it declares a Pending that can never materialise; `/switch`
still lists its server Sessions and the first prompt fails; the request poll
latches the dead directory and logs one WARN per restart (#421). There is no way
to remove a dead Pending at all, and `/switch forget` only works per Session in
the current conversation.

Two designs were attempted and rejected. The first (#1343) marked dead rows at
render and listed every affected record in a confirmation card; it reached 18
gate rounds. Its cost came from three places: the render-time sweep contradicts
ADR-0052's explicit "validating paths against the filesystem stays out", the
record list grows with the store (pagination, digest, and an exactness-vs-cap
tension), and a card click has a 3 s ack budget (deferred write, hard
pre-mutation deadline, force-flush, stop drain). The second (per-path
`/dir forget <path>`) removed the sweep but kept a card, and with it the click
budget, a live/gone copy split, and a command/card bound-topic inconsistency.

The actual requirement is narrower: **remove every reference to a vanished
directory in one action.** It is all-or-nothing at the store level, never a
selected set, and it touches no file and no server Session.

## Decision

1. **The entry is a text command, not a card.** `/dir clean` previews and
   `/dir clean --yes` applies. There is no `op`, no payload, no terminal card,
   no pagination, no digest, and no ack/PATCH question. A command has no 3 s
   click budget, so the deferred-write, force-flush and stop-drain machinery
   does not exist here.
2. **The preview is the confirmation.** `/dir clean` takes a snapshot of the
   store's distinct mapped directories plus its Pending directories, stats each
   once in a blocking pass bounded by a command budget, and answers the counts,
   a bounded list of paths (clipped with `等 N 个`), and the `--yes` usage. It
   writes nothing.
   `/dir clean --yes` re-stats and removes the set that is gone **at that
   moment**; a directory that came back is simply not in the set.
3. **Gone is the existing predicate.** `metadata` answering NotFound, or an
   existing path that is not a directory, is gone. Every other error —
   permission denied, a transient I/O failure, a symlink loop — is **unknown**
   and reads as live. There is one helper for this meaning, not a second
   definition beside `directory_missing`.
4. **Only the store's records are candidates.** A directory that only the
   server session list carries has nothing to clean: it is never stat'd, never
   listed in the preview, and never counted as cleaned.
5. **`/dir` itself does not change.** Its render stays I/O-free and a dead row
   is not marked (ADR-0052 untouched). The dead row remains listed and
   pickable; the pick's failure text and the #421 WARN name `/dir clean`.
6. **Removal is the `/switch forget` removal, generalized.** One candidate
   state and one write, not one `unmap` per record: the affected threads' Pendings
   are removed with their epoch bumped and pruned, a removed thread's creating
   claim is dropped, then each removed mapping's waiting card is collected —
   after the write, because a card collects when its Session stops being active
   (ADR-0059), so a refused write never touches a surviving mapping's card —
   its mirror is released, and each removed Pending's topic cover is PATCHed to
   the gone copy. `PendingEntry.cover_root` is persisted at topic open so a
   Pending written before a restart still has a cover to patch.
7. **No automatic mutation.** #450's prompt ending keeps the mapping and the
   Pending intact and adds `/dir clean` to its directions; no startup prune, no
   drop on first refusal. The command is the only path that removes references.
8. **A bound topic refuses it.** `/dir clean` joins the `/dir` family in
   `topic_rejection`: it is a global store operation, not a selection and not
   the conversation's own unbinding. The main conversation is the surface.
9. **Per-path `forget` is an optional follow-up.** A `/dir forget <path>` for
   "remove only this dead directory" can reuse the store, collect and cover
   core. It is not required to close #864 and its card is not part of this
   record.

## Consequences

- One local stat pass per preview/confirm over the store's distinct
  directories. The measured store has 5 dead paths among 454 mappings; a
  pathological store is bounded by the command budget, and a pass that cannot
  finish refuses with no store change. A blocked `stat` cannot be cancelled, so
  at most four passes hold a blocking worker at once; a further `/dir clean`
  refuses rather than parking another thread.
- Dead rows stay visible until the command runs. Discovery is the pick/#450
  failure text and the #421 WARN, not a marker. This is the accepted trade for
  keeping ADR-0052 intact.
- The command is all-or-nothing across every chat under the current client id:
  a user who wants to keep one dead mapping cannot. References only and
  re-adoptable with `/switch`, so the loss is small; the reply names the counts.
- A transient `ENOENT` (a mount that is momentarily absent) is indistinguishable
  from a removed directory and would be cleaned. The preview is the mitigation:
  the command never runs unattended, and the paths are shown before `--yes`.
- The removal's collect/release/cover are best-effort after the store write. A
  process killed between the write and the collect leaves that waiting card
  uncollected; a killed cover PATCH leaves that cover unpatched. The mapping is
  already gone from the store, so a restart never resurrects it.
- #1343's sweep slots, render marking, record listing, pagination, digest and
  stop drain are discarded. `remove_gone_deferred`, `finish_gone`
  (collect → release → cover), `cover_root` / `cover_pending_gone`, and the
  `is_gone` predicate and bounded stat pass are salvaged.
- #1341 is unaffected: the sweep gate never ships, and
  `check_missing_directories` stays for the prompt path's own scope.

## Rejected

- **Render-time marking** — contradicts ADR-0052 and needs the sweep cap and
  worker slots.
- **A card listing every record** — the payload grows with the store and buys
  pagination, digest and exactness-vs-cap for a decision the user has already
  made all-or-nothing.
- **A per-path card (`/dir forget <path>`)** — keeps the click budget, the
  live/gone copy split, path-spelling resolution, and the command/card
  bound-topic split; its only real gain is single-directory granularity, which
  is the optional follow-up.
- **The request poll's failed-list latch as the authority** — a 500 or a
  transient failure is not a gone directory; the predicate is a local stat.
- **An immediate `/dir clean` with no preview** — a single transient `ENOENT`
  would remove references with nothing for the user to eyeball.
- **Automatic prune on startup or first prompt** — no automatic mutation; a
  filesystem hiccup must not delete a mapping.

## Verification

- The predicate's unknown arms (permission denied, EIO, a loop) leave every
  record in place.
- Preview leaves `sessions.json` byte-for-byte unchanged; `--yes` performs one
  mutation and one write.
- The store-only exactness test seeds a server session in a gone directory with
  no mapping and asserts it is neither stat'd nor counted.
- A removed mapping's waiting card is collected and its mirror released; a
  removed Pending's cover is PATCHed; a live Pending is never removed.
- A missed stat budget refuses with no store change; a bound topic refuses the
  command; a worktree Pending's checkout target is never stat'd.
