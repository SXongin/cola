# Codex configuration, capabilities, and thread policy have separate owners

> **Amends ADR-0090**: peer attachment remains the target surface, but on
> Codex it is a per-surface sync contract rather than a promise that two clients
> are symmetric. The attachment and ownership rules stand; the settings,
> capability, and lifecycle model is stated here.

> **Amended (2026-12-27, #1298)**: the pending-request lifecycle §4 names is
> recorded below: a reattach may replay an unanswered request, and any loss is
> made diagnosable instead of silent.

Issues #1253, #1295, #1466.

## Context

cola's original peer-attachment model was shaped by OpenCode: one runtime store
that several clients attach to, with each client seeing the same live Turn and
answering the same pending Permission. Codex's `app-server` shares a thread
store too, but its configuration model is not symmetric across clients:

- the daemon's home config (`$CODEX_HOME/config.toml`) belongs to Codex and the
  user;
- a loaded thread has an ephemeral per-thread override layer, typically injected
  by whichever client starts or resumes it (Desktop's `node_repl`, `cua_repl`,
  `artifact_session`, feature overrides, …);
- a `thread/resume` override replaces that layer instead of merging and is
  ignored for a loaded thread that already has a subscriber;
- a cold resume loses the loaded override layer, and pending server requests
  are not replayed to a new subscriber (#1295, #1298) **(amended by the
  2026-12-27 update below: pinned 0.166 replays them on `thread/resume` while
  the thread is loaded; not promised on every server or after an unload)**;
- `thread/start` and `thread/resume` responses carry the thread's current
  approval/sandbox facts, and newer servers expose an explicit settings
  mutation, while `thread/read` alone may not carry them (#1253).

Recent Codex work showed one mechanism serving four roles: `[clients.codex]`
options and `ThreadSettings` acted as new-thread defaults, adopt-time
overrides, capability provisioning, and explicit user changes. Adopt overrides
therefore disagree with shared threads, and Computer Use (#1466/#1467) and
permission editing (#1253) both touched the same code.

The primary experience is Feishu/cola; native clients inspect, continue, or
cover gaps. The practical requirement is continuity and non-interference —
leave the desk, continue on mobile, return to a native client without losing
the thread or corrupting its configuration — not simultaneous dual-face
mirroring.

## Decision

### 1. Four layers have separate owners

| Layer | Owner | cola's authority |
| --- | --- | --- |
| Server/home runtime (`$CODEX_HOME`, daemon) | Codex and the user | discover, read diagnostics, start under policy; never edit config or own/reap the daemon |
| Codex thread settings | the server's loaded thread | read as authoritative state with sequence/projection; change only through explicit server mutation |
| Connection / attachment | each client | subscription lifecycle, handoff, capabilities, card state; never writes thread settings on attach |
| Cola defaults and provisioning | cola product config | defaults for newly created threads, opt-in capabilities at `thread/start`, and explicit user actions |

There is no fifth "cola's copy of the thread's config". Cached values are read
projections with provenance, never a competing source of truth.

### 2. `thread/settings` authority, explicit mutation, no adopt override

- Thread approval policy, sandbox, model and other server-owned settings are
  read from the server (`thread/start` / `thread/resume` responses,
  `thread/settings/updated`, and any verified read source). Unknown stays
  unknown; cola never fabricates a daemon default.
- Explicit changes to these thread settings (starting with #1253's approval
  policy and sandbox) call the server's authoritative mutation. The primary
  mechanism is `thread/settings/update` when the server exposes it; it mutates
  the loaded thread without a resume/reload and its effect is confirmed from
  `thread/settings/updated` or a subsequent read. Older servers degrade
  honestly. This ownership rule does not by itself replace feature-specific
  designs such as `/model`'s per-turn pick.
- `thread/resume` settings/config overrides are not used as an implicit adopt
  path. If ever offered as an explicit fallback, it must be user-visible and
  state that it replaces the per-thread override layer.
- `[clients.codex]` sandbox, approval policy and reasoning-summary options are
  **new-thread defaults only**; all per-thread `config` overrides (including
  `model_reasoning_summary` and capability `mcp_servers`) follow that rule.
  `apply_on_adopt` is retired: it encodes a client-owned config override on an
  adopted thread, which Codex's shared-thread semantics cannot honor safely.
  Resolution rejects any table that still spells the key with a named error
  saying what replaced it; it is never silently ignored or migrated. cola
  records whether a thread it maps was cola-created or adopted; defaults never
  apply to the latter without an explicit user action.

### 3. Capability provisioning is separate from thread policy and client identity

- A capability (Computer Use, a future MCP/runtime-backed feature) is resolved
  from the environment into a **provisioning plan**. Providers include the
  installed CLI/runtime, a Desktop-bundled runtime, and future cola-managed
  runtimes; selection is deterministic and its provenance is reported in
  diagnostics.
- The plan is applied only on `thread/start` for a cola-created thread; never
  on an adopted thread or re-attach, and cold-resume loss is reported absent,
  not silently re-provisioned. Capability status is read from the server's own
  report (`mcpServerStatus/list` etc.), not assumed from the plan.
- Reusing a Desktop-installed runtime or plugin package does not allow copying
  Desktop's per-launch environment, pipes or per-thread override block; a plan
  is self-contained and its inputs are documented in diagnostics.
- Installation profile (Desktop-only, CLI-only, both, none) and supervision
  belong to Companion/diagnostics (ADR-0139). Normal Codex config adds no
  Desktop/CLI key: Companion detects the profile and names source, path and
  version with remedies, never guessing ambiguous installs. An override is
  deferred until real evidence shows detection cannot resolve an environment.
- Approval/sandbox policy is not part of capability provisioning. A missing
  runtime/provider and a full-access thread are different explanations and
  must be surfaced separately.

### 4. Peer attachment is a per-surface contract, not symmetric mirroring

Every client surface states its own guarantee. cola follows what the server
actually broadcasts and does not infer symmetry:

- **observe/read**: settings, status, model and transcript facts from the
  server's broadcasts and verified reads;
- **control**: prompts, steer, interrupt — cola submits to the same thread, not
  a private copy;
- **pending requests**: permission/question cards are answered by the
  connection that holds them; cola clears when the server broadcasts resolved
  and does not promise replay to a newly attached subscriber;
- **settings mutation**: explicit, server-authoritative, never on attach;
- **subscription and handoff**: release idle subscriptions and re-attach without
  overrides per ADR-0138; cold-unload loss is reported truthfully.

Sequential continuity, non-interference, explicit handoff and truthful state
are the contract. Live concurrent mirroring across clients is best effort where
the server supports it, not a requirement of the architecture.

### 5. Version support is a minimum baseline plus feature detection

- Runtime support requires the core app-server method set needed for attach,
  history, turns and approvals; it is not an exact-version equality check.
- Optional and experimental features (`thread/settings/update`,
  `capabilities.experimentalApi` fields, capability methods) are gated by
  method/capability detection and degrade honestly. A newer server gains the
  feature through that gate; an older server still serves core behavior.
- A pinned version and generated schema stay the tested baseline/reference
  fixture, not the only accepted runtime version.

## Consequences

- #1253 implements the thread-settings seam: read from server facts, display
  truthful current values, explicit mutation gated by capability/version, and
  a regression test that changing settings does not drop a loaded per-thread
  config override.
- #1466/#1467 are capability-provisioning work: provider discovery → plan →
  `thread/start` only, with server-reported status and no mutation of adopted
  threads.
- Codex configuration is split along these seams in implementation: connection,
  new-thread defaults, capability options, thread-settings projection/mutation,
  and thread origin/lifecycle. The neutral `Backend` seam, read model, and
  subscription-release mechanism stay.
- Simultaneous multi-client mirroring is not promised: missing server
  guarantees are named and surfaced, never worked around with silent overrides.

## Amendment (2026-12-27, #1298): pending-request replay and loss are named

Codex's app-server delivers server-initiated requests (approvals,
`item/tool/requestUserInput`, `mcpServer/elicitation/request`) only to the
connections subscribed to the thread; the generated 0.166 schema has no query
for pending requests. The tier-1 live probe pins the boundary: a fresh
connection sees none just by attaching, but `thread/resume` replays an
unanswered `item/tool/requestUserInput` to the new subscriber while the thread
stays loaded. A server/runtime that does not replay, or a thread that unloaded,
cannot be recovered by cola: the request must be answered in a native client or
re-triggered.

The Backend declares which contract applies through
`Backend::pending_request_recovery`: OpenCode answers `ServerListed` (its
pending lists are server-owned, so absence after a sweep means resolved) and
Codex answers `Reattach` (reattaching the Session may replay the request). For a
`Reattach` client the request flow calls `Backend::recover_pending_requests`
once per actionable persisted pending surface's Session (mapped directory,
known Session), keeps the card alive while a reattach is still unsettled
(`Ok(false)`) and until the next complete sweep after it settles, and warns
only if the request is still absent then; an unmapped directory cannot be
listed and is reported as unrecovered rather than dropped silently. A replay
arrives under a fresh connection-scoped neutral id; the flow matches it to the
persisted surface by wire id, Session and directory, and
`Backend::rekey_pending_request` rewrites the pending entry to the persisted id
so the old card and its buttons stay canonical instead of posting a duplicate.

- when the Codex connection closes, `Approvals` warns at `WARN`, naming up to
  its bounded first 12 abandoned requests by neutral id, method and thread
  (never its payload), and points to a native client or re-trigger if a reattach
  does not replay them;
- when a new process's reattach attempt still leaves a persisted pending surface
  unlisted, the request flow warns at `WARN` naming the request and pointing to
  the native client or re-trigger;
- replayed or server-listed requests stay silent, so the diagnostic does not
  fire on OpenCode or on Codex requests the server replayed or settled.
