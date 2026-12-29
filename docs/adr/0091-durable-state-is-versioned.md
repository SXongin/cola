# Durable state is versioned, and a Session record names its client

> **Amended by ADR-0148**: format-version fixtures replace per-release
> snapshots; compatibility is enforced by normal CI when a format changes, not
> by a target fixture before each release.

> **Amended by ADR-0122**: the Chain Record's format version is its own (2); a
> version-1 file is read with the added section defaulted and rewritten once.
> See the amendment at the end.
>
> **Amended (2026-12-27, issue #1439)**: shipped format versions are listed in
> `src/state_format.rs`, and release snapshots gate every cut.

cola's durable state was written for exactly one agent client and had no format
version. Spec #860's second client turns that from a detail into a data-loss
risk: a Codex process and an OpenCode process would key their records by the
same bare Session id, and the first writer would silently replace the other's
facts. ADR-0090 decision 6 therefore reserves the client identity in the state
**before** the second backend exists. This ADR records the concrete formats,
the key shapes, the migration, and the one operational rule that follows:
renaming a client id is a state migration, not a config edit.

## Context

- **Three facts share a Session id.** The session mapping (`sessions.json`), the
  Chain Record's four session-keyed sections (`records`, `announcements`,
  `endings`, `delivered`), and the interactive surfaces all name a Session by
  the backend's bare id. So do the Terminal Run Records, by way of the Chat/
  Topic that owns the run.
- **One bare id is not unique across clients.** Nothing in the design forbids
  OpenCode and Codex from both creating a `ses_...`-shaped id, and after a
  client switch the same Chat/Topic legitimately has a Session on each. A
  shared file must be able to hold both.
- **The files fail open today.** A missing, unreadable or corrupt sidecar reads
  as the empty record; only the session mapping's write is checked. A migration
  must preserve that, or the bot stops booting on a broken sidecar.
- **A version-less file is the only thing an upgrade can see.** The release
  before this one wrote `sessions.json`, `chain_records.json`,
  `interactive_surfaces.json` and `terminal-runs/*.json` without a version and
  without a client. Those are version 0, and every one of them belonged to the
  implicit `[opencode]` client.
- **ADR-0069's fold is keyed on file presence.** `chain_records.json` is the
  marker that stops the pre-0069 `live_cards.json` / `wake_watermarks.json`
  sidecars from being folded in again. The migration marker must not be
  confused with the format version: a version-0 file is present, and therefore
  still the marker.
- **The Chat/Topic key is not client-scoped.** A Chat/Topic is a Feishu
  conversation; it does not move when the agent client changes. `access.json`
  names the Host and `pinned_chats.json` names Chat/Topics, so neither gains a
  client id — but, like every durable file, both gain a format version.
- **"Every durable file" means the state sidecars, not every file under
  `~/.cola`.** `restart-notify.json` is a one-shot announcement the successor
  consumes and deletes; the lock and pid files are coordination, not state.
  Neither is read as history, so neither carries a version.

## Decision

**1. Every durable state file carries `"version": 1`.** The version is the
file's format version, written by this build, and read before the body is
interpreted. A file with no `version` field is version 0. A file whose version
is **newer** than this build's is refused loudly (see §5), never read as
version 0: rewriting an unknown shape as our own would destroy a newer
process's state.

**2. A Session-keyed section is keyed by client first, then Session.** The
on-disk shape is a nested map, `{ "<client id>": { "<session id>": value } }`,
so all of a client's records stay readable and the other client's are preserved
verbatim on every rewrite. The concrete files:

`sessions.json` (version 0 was `{entries, pending}` or, older still, a bare
array):

```json
{
  "version": 1,
  "entries": [
    { "client_id": "default", "thread_key": {"chat_id": "…", "thread_id": "…"},
      "session_id": "ses_…", "directory": "…" }
  ],
  "pending": [ { "thread_key": { … }, "directory": "…" } ]
}
```

`SessionEntry` gains `client_id` (default `default`). `PendingEntry` does not:
it is a declared intent to create a Session, not a Session yet, so there is no
backend id for a client to own; the store stamps the active client on the entry
when the pending materialises.

`chain_records.json` (version 0 had flat maps and the migration-only `rendered`
section):

```json
{
  "version": 1,
  "records":       { "<client id>": { "<session id>": ChainRecord } },
  "announcements": { "<client id>": { "<session id>": WakeMark } },
  "endings":       { "<client id>": { "<session id>": [TaskRunRecord] } },
  "delivered":     { "<client id>": { "<session id>": "<message id>" } }
}
```

The `renamed` forwarding map is in-memory only, but it is client-scoped the same
way: a rename under one client must not redirect another client's writes.

`interactive_surfaces.json` (version 0 had flat maps):

```json
{
  "version": 1,
  "inline":     { "<client id>": { "<request id>": InlineSurface } },
  "cards":      { "<client id>": { "<message id>": CachedSurface } },
  "standalone": { "<client id>": { "<request id>": StandaloneSurface } }
}
```

Request and message ids are minted per client, so the maps are scoped too — two
clients could otherwise mint the same `per_…`/`om_…` key. `InlineSurface` and
`StandaloneSurface` additionally carry `client_id` beside their existing
`session_id`, so a record read out of its map still says whose it is. A current
file whose embedded id is empty is repaired from its scope once and written
back, not repaired in memory on every load.

`terminal-runs/<chat-or-topic>.json` is one record per file and therefore one
version per file; the version and the client are siblings of the record's own
fields:

```json
{ "version": 1, "client_id": "default", "run_id": "…", "chat_id": "…", … }
```

A run record is read only by the client it names; a version-0 record — or a
current one with an empty id — belongs to the default client. Another client's
run is therefore not adopted as this process's current run. The owed-settlement
journal beside it (`terminal-runs-owed/`) uses the same envelope and the same
ownership rule, so an obligation written before this ADR reads as version 0 and
migrates with the run records.

`access.json` and `pinned_chats.json` carry `"version": 1` and no client id:
the Host is not a Session, and a pin is a Chat/Topic fact. The Chat/Topic key
itself is unchanged everywhere.

**3. A version-0 file reads as the default client's.** The release before this
one had one client, the implicit `[opencode]` client, whose durable id is
`default` (ADR-0090 decision 5). Every legacy key and every legacy `SessionEntry`
is therefore read under `default`, even when the process that upgrades runs a
different client; the file's facts are the default client's, and inventing an
active-client owner for them would be wrong.

**4. A legacy file is rewritten once, at load.** For the stores the daemon
loads at startup, the version-0 file is rewritten in the version-1 form during
the load that read it — the same moment ADR-0069's fold materialises its marker,
and for the same reason: the migration is settled at the first load, not left
for a mutation that may never come. A second process reads `"version": 1` and
writes nothing. The stale legacy sections (`rendered`, the pre-0041 bare array)
are dropped by that rewrite. `TerminalRunRecords::open` performs the same
one-time rewrite for old run files **and** the owed-settlement journal beside
them; `access.json` is rewritten when the Access List is loaded by the daemon,
while the read-only `cola status` uses the non-migrating read
(`load_read_only`); `pinned_chats.json` is rewritten when the reminder state is
constructed at startup. Every rewrite goes through the
atomic temp-file-plus-rename writer, so a crash cannot truncate the old file
before the new bytes are durable.

**5. The failure modes are split deliberately.**

- A **missing**, **unreadable** or **corrupt** file still fails open exactly as
  today: an empty record and a warning. The bytes are left untouched, so a human
  can inspect them.
- **Any declared version that is not exactly the integer `0` or the current
  integer is refused** — a future number, a float (`2.0`), a string (`"2"`), a
  suffixed string (`"2-beta"`), a negative, `null`. The startup stores return
  an error naming the path, the raw declared value and the version this build
  writes; the bot does not start rather than rewrite state it cannot understand.
  A store loaded outside startup (the Access List) logs the refusal and behaves
  unclaimed/fails closed.
- **A duplicate top-level `version` key is refused too.** `serde_json` keeps only
  the last duplicate, so `{"version":2,"version":1}` would otherwise read as
  current. The raw header is scanned depth-aware, ignoring strings, before the
  body is interpreted; a nested record body's `version` field is not a header
  and never trips it.
- **A refusal is sticky for the process.** An unsupported Access List offers no
  claim code and refuses a claim, so nothing writes over the Host entry; an
  unsupported pin file is never persisted over by a reminder sync or orphan
  sweep. `cola status` reports the unsupported Access List version instead of
  silently "unclaimed" (it still does not write).
- A version-0 file whose body still will not parse fails open and is **not**
  rewritten; only a body that parsed as version 0 is migrated.

**6. The presence marker stays presence, not version.** `ChainRecords::load`
folds `live_cards.json` / `wake_watermarks.json` only when
`chain_records.json` is **absent**. A version-0 file is present, so it is the
marker and the legacy files are not read; the migration then rewrites that same
file as version 1 (since ADR-0122, the Chain Record's own version 2), which
remains the marker. There is no window in which the
fold can fire twice.

**7. Renaming an `[clients.<id>]` id is a state migration.** The config edit
alone is not enough: every Session-keyed record under the old id becomes
invisible to the renamed client, and the two ids now coexist as separate
records. A rename must re-key the old client's sections — `sessions.json`'s
`client_id` values, the two map levels of `chain_records.json` and
`interactive_surfaces.json`, and the `client_id` of every Terminal Run Record —
in the same migration that changes the config. cola does not perform this
automatically: the id is durable state, and a silent rewrite of the user's
history is worse than a documented rule. The user guide says so beside the
state-file table.

## Considered options

- **A flat composite key (`"<client>/<session>"`) in the existing maps.** It
  reads well until a client id or Session id contains the separator, and then
  the key cannot be parsed back. Nested maps are unambiguous and keep each
  client's section contiguous; the code pays one map level.
- **One state directory per client.** It would avoid key changes, but a
  Chat/Topic switches clients and must keep its chain, watermark and endings
  (spec #860, "out of scope"), so the records must coexist in one place.
- **No eager rewrite; upgrade on the next mutation.** Rejected: a user who only
  reads state would keep a version-0 file indefinitely, and the acceptance
  contract is "loaded once, rewritten once".
- **Read a future version as version 0 and fail open.** Rejected: it is the only
  failure mode that can silently destroy newer state, and a write after the
  read would do exactly that.
- **A separate version file beside each state file.** Rejected: two writes, two
  failure modes, and a torn pair is worse than a header in the same object.

## Consequences

- One bare Session id can now hold two clients' facts, and switching clients no
  longer makes the other side's records indistinguishable.
- A non-default client that upgrades an existing install sees the legacy
  records under `default`, not under itself. That is the truthful reading of the
  file; the records are not lost, and switching back or migrating the id
  reaches them.
- Every state file is one object larger (`version`), and the nested sections are
  one map level deeper. The load writes once per file on the first start after
  the upgrade; a second start writes nothing.
- A binary that predates this ADR cannot read the new files. That is the point
  of a version, and the reason an unknown future version is refused rather than
  guessed.
- The rule that a client-id rename re-keys state is now written down in the ADR
  and the user guide; it is a manual migration until a command earns its place.

## Amendment (2026-12-03): a file's format version is its own

Decision 1 wrote "the version this build writes" over every file. Issue #1049
added a section to the Chain Record whose older readers would drop it on their
next rewrite, so the file must declare a newer version — but only that file
changed, and bumping the shared `STATE_FORMAT_VERSION` would force every
sidecar to version 2 and make an older build refuse state whose shape did not
change.

The Chain Record now writes `CHAIN_RECORD_FORMAT_VERSION` (2) while the other
durable files keep `STATE_FORMAT_VERSION` (1). `sidecar::read_versioned_at`
classifies the file's immediately preceding version as `Previous`, so a
version-1 Chain Record is read with `delivered_compactions` defaulted empty and
rewritten once as version 2. A build whose Chain Record reader knows only
version 1 sees 2 and refuses the file (decision 5) rather than dropping the
section, while continuing to read its other state. Decision 1's rule is
therefore read per file: the header is *the file's* format version, and a
section addition bumps only the file whose shape changed.

## Amendment (2026-12-27, issue #1439): shipped formats are listed and release-gated

`0.17.0` refused the version-1 Chain Record that `0.16.3` had shipped, because
the one-step rule assumed a version-2 build that never existed. `src/state_format.rs`
is now the shared contract: each durable format family names its current writer
version and every non-zero version a shipped release has written, and a reader
accepts version 0, current, and every version from the oldest shipped floor
through current (gaps included). `0.16.3` wrote `chain_records.json` 1 and
`sessions.json` 1; `0.17.1` wrote `chain_records.json` 3 and `sessions.json` 1;
`0.17.2` wrote `chain_records.json` 3 and `sessions.json` 2; no release has
shipped Chain Record version 2.

`tests/fixtures/releases/<tag>/` holds sanitized durable-state snapshots from
shipped releases, loaded by the test suite with every section preserved and an
older file rewritten once. Before any release action, `cargo xtask release`
fetches tags and checks both the previous shipped tag's fixture (readable by
the current contract) and the target release's fixture (present, written at
the current writer formats, with those versions listed as shipped). A cut
therefore cannot ship a new format without its fixture and shipped-list entry.

**(Superseded by ADR-0148: fixtures now live under `tests/fixtures/state/` keyed
by format version, and no per-release target fixture is required.)**
