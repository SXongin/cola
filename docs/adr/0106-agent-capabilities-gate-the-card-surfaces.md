# An Agent Client declares its capabilities; surfaces degrade, never guess

> **Amended (2026-12-27, #1304)**: decision 1's "one capability read" governs
> card-renderable surfaces. A one-shot command write that renders no card surface
> is not an `AgentCapabilities` axis; `/background` follows the existing
> `resume_supported` / `resume` precedent with its own `background_supported` /
> `background` pair on the Backend and GenerationStrategy. V2 answers true, V1
> and Codex keep the default false, and the command gates before any read.

> **Amended by ADR-0108 (2026-11-16)**: decision 5's `background_tasks_supported`
> is **removed, not delegated** (the ticket allowed removal), and its
> per-client overrides went with it; `reports_live_runs` remains the derived
> delegation. The `mcp` axis is the statuses plus the directory-owned Location
> Form (ADR-0103 forbids a status-only card).

> **Amended (2026-12-31, #1597, per-Session refinement)**: the attachment
> `AgentCapabilities` read remains one declaration per attachment, but ACP
> Session Config Options can differ per **Session**. ACP's `models`/`modes`/
> `settings` axes report the intersection across live, restored Sessions; the
> deciding gate for `/model`, `/agent`, `/settings` and their card actions is
> the per-Session `session_supports_*` check after the Session is made live or
> restored. A missing per-Session category answers 不可用 rather than an empty
> picker. Card-action `Gate` stays attachment-level (`Always`/`Diffs`); the
> per-Session config-option verbs resolve support in their async body.

## Context

Every surface cola can show is optional, and the **Agent Client** is the only one
who knows which are available. Today that knowledge is spread across
per-subsystem methods and implicit defaults:

- `background_tasks_supported()` answers `false` for both Codex adapters and for
  OpenCode V1 (`src/codex/backend.rs:3191`, `src/opencode/strategy.rs:260`) and
  `true` for V2 (`src/opencode/v2/mod.rs:766`). The ledger simply never appears
  on the false branch — correct, but expressed nowhere the card can read.
- `session_diff` returns `Option`; compaction, questions, models, agents and
  MCP each have their own shape of "may be absent".
- The capability differs *within* one Agent Client: Codex reports child-agent
  **activity** but has no background launches, so today its runs cannot appear
  in a ledger and its activity items become standalone panels.

The absence is usually treated correctly and always accidentally. The card's
"when does which surface show" rules exist, but spread over ADR-0038 (inline vs
standalone request blocks), ADR-0043 (splits and supplements), ADR-0059/0066
(yield and in-place resume), ADR-0063 (restart stamps), ADR-0074 (one card per
request), ADR-0086 (Host terminal), ADR-0100 (the one-shot Session Card) and
the child-session permission re-home. No one document says what a new Agent
Client must answer, so a surface's absence is discovered when someone notices it.

ACP's shape is the opposite and worth copying: capabilities are negotiated once
at `initialize`, and each side degrades for what the other did not advertise.
The Agent Client states what it supports; nobody probes.

## Decision

**1. One capability read per attachment.** The **set of axes** is this ADR's;
the struct's layout is spec #1057's. The axes are: background runs, child-agent
mode, **child evidence** (can a child's terminal item be read?), plan, compaction,
usage, questions, modes, session/turn diffs, and MCP server statuses. `reports_live_runs()` is derived — the ledger lists **runs**,
not only background work, so a turn-scoped child counts:

```text
reports_live_runs = background_runs || child_evidence
```

`Backend::capabilities()` returns the struct. It is a property of the **attachment**, not
of a Session: a reattach (a Codex daemon restart, an OpenCode generation switch)
may change it, and a value read from a stale connection is not used to render a
new one.

**The permission always-scope is not a capability.** Whether 「始终允许」 exists
is a property of the **request**: Codex advertises `acceptForSession` per
request method (`src/codex/approvals.rs:776`) and the neutral
`PermissionRequest::always_supported` carries it per request
(`src/backend/types.rs:827`), exactly ADR-0018's per-type rule. An
attachment-wide flag would show the button where the backend declines it or hide
it where it is valid, so the card reads the request's own field.

**2. Every capability-gated surface is omitted when absent, never rendered
empty and never guessed.** The gate matrix — which surface needs which axis, and
what its absence looks like — is spec #1057's. The permission always-scope is
outside it, per the rule above. Absence is recorded once at attach, and each
Agent Client has a test that asserts each absent surface stays absent.

**3. The event→surface selection is the same model.** Which card an event opens
— the Turn card, a continuation, a Supplement, an inline block, a standalone
request card, the Session Card, the Terminal/Viewer cards, a compaction row, a
restart stamp — is spec #1057's surface table. The ADR fixes the principle: one
surface per event, chosen by capability, never duplicated.

**4. A call that only addresses an existing run is a receipt, not a panel.** A
launch keeps its Tool Panel as the record of the request; an addressing call
belongs to the run it addresses (ADR-0105). The verb list, the turn-level case
and the exact row are spec #1057's.

**5. Existing per-subsystem methods fold into the read.**
`background_tasks_supported` and its siblings are not a second source of truth.
`background_tasks_supported` delegates to `background_runs`; the live-run ledger
and the **runtime reconciliation's early return** gate on `reports_live_runs()`,
so a child-only Agent Client still gets its verdict. The rest are thin
delegations, removed when no caller remains. Landing this ADR changes no rendering by itself.

## Why

- **One question instead of nine.** A new surface asks `capabilities()`; a new
  Agent Client answers one struct.
- **Degradation becomes testable.** "This Agent Client has no ledger" is now an
  assertion, not a consequence observed in production.
- **It keeps the card free of Agent Client identity.** The card never asks "is
  this Codex?"; it asks whether a surface exists.
- **It matches what an Agent Client already is.** The adapter derives the
  struct from the surface it pinned (ADR-0090's probe) and the protocol it was
  written against — Codex's `initialize` carries identity only, so its
  capabilities come from the pinned app-server schema, not a capability field.

## Considered options

- **Keep per-subsystem methods and document the gaps.** Rejected: that is the
  current drift, and every new surface re-invents "does this Agent Client
  support X?".
- **Probe at runtime (call it and see if it fails).** Rejected: expensive,
  timing-dependent, and it turns a design fact into a failed request.
- **Put capabilities on the Session.** Rejected: they are the attachment's, and
  a Session can outlive a reattach.
- **Always render the section and let it say "unsupported".** Rejected: it
  reports an empty surface as a fact about the Session rather than about the
  Agent Client, and it costs a card element for every absence.
- **Fold the permission always-scope into the capability read.** Rejected: it is
  per request (ADR-0018), and an attachment-wide flag cannot represent a
  protocol that advertises the scope per method.

## Consequences

- **A capability lie is visible.** An Agent Client that claims
  `background_runs` but never reports a launch renders no ledger rows; that is a
  clean, diagnosable failure, not a card that silently invents one.
- **The ledger's concept widens, and its gate says so.** Once runs are one fact
  (ADR-0105), the ledger lists **live runs**, not only "background tasks", so it
  gates on `reports_live_runs()`. Codex can gain the section in P4 (its
  child-thread read supplies the evidence); OpenCode V1 gains it only once its own
  child-evidence read lands, so a row can never outlive its exit.
  Its card title and copy are UI copy, so their wording is ADR-0107's, not this
  one's.
- **A reattach can remove a surface mid-chain.** The card already on screen is a
  snapshot and is not rewritten; the next render under the new attachment simply
  omits the section.
- **New surfaces follow one shape:** add the axis, gate the render, add the
  absent-surface test.
- **Multi-client routing still needs its own decision.** Per-chat capabilities
  belong to a later ADR (ADR-0090 defers multi-client routing).

## Open

- Whether a capability read should include a `reason` string for `/status`
  ("Codex V2: no background runs") rather than only a boolean. Deferred until
  `/status` grows a per-Agent-Client row; the boolean is what the card needs
  today.

## Amendment (2026-12-27, #1304): write-only commands stay per-subsystem

`POST /api/session/{id}/background` moves blocking foreground work into the
background; it renders no card surface of its own (the card settles the tool
parts on its existing render read). The issue therefore keeps `AgentCapabilities`
unchanged and gates `/background` on `Backend::background_supported()` /
`GenerationStrategy::background_supported()`, matching `resume_supported`
(#437): V2 serves the write, V1 and Codex answer false, and the bridge refuses
before any status read or wire write. The capability axes remain the card
surfaces decision 1 enumerates.

## Amendment (2026-11-15): `background_tasks_supported` is removed, not delegating

Decision 5 said the per-subsystem methods delegate to the read.
`background_tasks_supported` and its per-client overrides are instead **removed**
(ticket #1062's "one source or is removed"): after the surface gates moved to
`capabilities()`, no caller remained, and a delegating alias would have kept a
second name for one fact. `reports_live_runs` stays as the derived
`background_runs || child_evidence` delegation. The permission always-scope is
unchanged. The implementation **widens** #1062's `mcp` axis from its status
card alone to the full pair — the statuses **plus** the directory-owned
Location Form (ADR-0103 forbids a status-only `/mcp` card) — so Codex and V1
publish statuses yet declare `false`. Source: ticket #1062.

## Amendment (2026-12-31, #1597): `models` and `settings` axes

ADR-0147's ACP Session Config Options add two capability axes beside the
existing `modes` agent picker: `models` gates the **Model Surface** (`/model`)
and the model card-action click, and `settings` gates the generic Session
Config Option surface (`/settings`, its click and the Session Card config
summary entry). OpenCode and Codex declare `models = true` and
`settings = false`; ACP declares each from the Session options it has observed,
so a missing `model`/`mode`/remaining category leaves that surface absent rather
than rendering an empty card. Existing OpenCode/Codex `/model` and `/agent`
behavior is unchanged.


## Update (2026-12-31, #1597 re-review): per-Session Session Config Option gates

Sessions served by one attachment can advertise different config-option
categories (one Session has `model`, another has none). The attachment's
`AgentCapabilities` stays read per attachment, with ACP's `models`, `modes` and
`settings` axes reporting the intersection across live, restored Sessions; a
restored Session that has not resumed yet and an abandoned Session do not keep
an axis alive. The per-Session `Backend::session_supports_model` /
`session_supports_agent` / `session_supports_settings` checks are the deciding
gates after the Session is made live (which can trigger `session/resume` or
`session/load`): a Session missing the category answers 不可用 rather than
rendering an empty picker, and a restore failure propagates its typed error and
`/new` remedy instead of masquerading as 不可用. The card-action `Gate` enum
remains the attachment-level gate (`Always`, `Diffs`); the config-option card
verbs (`model`, `agent`, `settings`) resolve their per-Session support in the
async body after ack budgeting, so a persisted card clicked after a restart can
restore its Session before judging the surface.
