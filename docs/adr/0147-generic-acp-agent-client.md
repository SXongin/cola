# An ACP agent is one generic Agent Client kind

> **Amends ADR-0090 decision 4**: the deferred ACP mode lands as the generic
> `kind = "acp"` Agent Client — one cola-spawned ACP v1 stdio agent process,
> full client-side file-system/terminal callbacks on the host, and no **Peer
> Attachment** promise (neither advertised nor forbidden).
>
> **Extends the neutral model**: `PermissionRequest` carries the agent's option
> list, `TokenUsage` carries optional cost, and ACP's session config options get
> a generic `/settings` + **Session Card** surface beside `/model` and `/agent`.

> **Amended (2026-12-29, #1602)**: client-capability advertisement is staged
> per ticket — #1602 advertises an empty `clientCapabilities` object, and later
> slices add each capability with its handler; decision 4's full list remains
> the final state.

> **Amended (2026-12-29, #1590)**: session restore across ACP process or cola
> restart is staged for #1591 — #1590 fails a lost generation visibly and never
> pretends a mapped Session survived; #1591 adds `session/resume` when
> advertised, else `session/load`, else the typed lost-session failure with the
> `/new` remedy.
>
> **Amended (2026-12-30, #1591)**: session surfaces and restore land here —
> `session/list` feeds `/switch`, `session/set_title` feeds `/name`,
> `session/delete` maps to `Backend::delete_session`, idle release calls
> `session/close`, and a mapped Session reattaches with `session/resume` when
> advertised, else `session/load`, else a typed lost-session failure naming the
> `/new` remedy. ACP's `sessionId` is the durable identity contract for restore
> and `session/list`; mutable listing metadata (`title`, `updatedAt`) is display
> data, never proof of identity. `release_session` and `/switch forget` never
> close or delete, and `fork` stays unwired.

> **Amended (2026-12-31, #1595)**: usage tokens and cost land — the neutral
> `TokenUsage` gains an optional `cost { amount, currency }` and reported
> `context_window`, ACP `usage_update` maps `used`/`size`/`cost` into the
> Session's own usage snapshot (never a foreign Session's or the model-keyed
> window read), and the Turn Footer renders the reported cost unit.
> **Amended (2026-12-31, #1596, URL card budget)**: URL consent card
> displayability is measured from the actual serialized card against
> `MAX_CARD_JSON_CHARS`, with a platform-bound fail-closed `-32602` past that
> fit; the old fixed conservative URL cap is removed.
>
> **Amended (2026-12-31, #1596, secret formats)**: ACP string fields with
> `format: "password"` or `"secret"` are collected through Feishu's masked
> password input with post-submit redaction (`QuestionInfo.masked`), not made
> decline-only; legacy MCP/Location Form/Codex secret forms keep the
> `SecretInput` refusal.
>
> **Amended (2026-12-31, #1596)**: ACP elicitation lands — initialize advertises
> `elicitation` with `form` and `url`; form requests map flat primitive/enum/
> required/default schemas onto the neutral Question/Form surface with answer
> validation before `accept` content, URL requests render a consent card with
> the full host and full URL (not clickable before explicit accept), and
> `elicitation/complete` clears the matching idempotent `elicitationId`.
> Request-scoped `requestId` elicitations route to the initiating Chat when the
> adapter knows its Session, else the Host's main conversation.

> **Amended (2026-12-31, #1597, per-Session gates and paging)**: ACP
> `AgentCapabilities` for `models`/`modes`/`settings` is the intersection over
> live, restored Sessions; per-Session `session_supports_*` checks after
> restore decide each Session's surface, and restore failures keep their typed
> lost-session error with the `/new` remedy. `/settings` pages under the card
> byte/component ceilings and carries its page index, updating the clicked page
> instead of reposting pages; card writes are bounded on the ack path without
> cancelling the in-flight ACP request.

> **Amended (2027-01-01, #1601)**: permission outcomes use ACP's nested
> `RequestPermissionOutcome` — `{"outcome":{"outcome":"selected","optionId":…}}`
> and `{"outcome":{"outcome":"cancelled"}}`; the flat reply recorded under
> #1594 is superseded. Real-agent smoke found `hermes-acp` 1.1.0 rejecting the
> flat shape while `claude-code-acp` 0.16.2 and `codex-acp` 2.18.0 use the
> nested schema; see the 2027-01-01 #1601 update below.

> **Amended (2027-01-01, #1601, live smoke session listing)**: ACP
> `session/list` streams pages and stops once the requested
> parent/directory/limit query is satisfied, reporting `truncated` when rows
> or pages remain; each fetched page is persisted to `acp_sessions.json` in at
> most one write (skipped when unchanged) instead of one synchronous rewrite
> per row.
>
> **Amended (2027-01-01, #1601, live smoke question companion)**: OpenCode
> question-tool forms that pair an optional option field `qN` with an optional
> plain-string `qN_custom` companion merge into one card question offering both
> options and custom text; an accepted option is sent under `qN` and custom
> text under `qN_custom`, never both. If either property is in the schema's
> `required` list the merge is not applied, so the response still satisfies the
> JSON Schema's required keys.
>
> **Amended (2027-01-01, #1601, live smoke status model)**: `/status`'s
> current-model ladder reads an ACP model-category Session Config Option's
> `currentValue` for the live Session, so it names the selected model instead
> of `未知` when the agent advertises model selection only as a config option.
>
> **Amended (2027-01-01, #1601, live smoke Hermes session metadata)**:
> `session_info_update` notifications update the Session's stored title and
> `updatedAt` (and persist the title in the ACP sidecar), so an agent that
> auto-titles a Session without advertising `session/set_title` still reaches
> card subtitles and `/switch`. Compact card id labels keep a meaningful
> `local-` namespace prefix and append seven Hex characters (`local-8f5f7d3`)
> while `ses_` keeps its existing seven-character display hash.

> **Amended (2027-01-01, #1601, ACP category mapping)**: Session Config
> Options map by ACP `category`, not by agent name: `model` owns `/model`,
> `mode` owns `/mode`, `thought_level` owns `/think`, and every remaining
> select/grouped-select/boolean option is owned by `/settings`. Legacy ACP
> `modes` feeds the same `/mode` surface when `configOptions` is absent. ACP
> carries no agent-selection surface, so `/agent` reports unavailable for ACP
> sessions instead of showing a session mode as an Agent; Codex keeps its
> Thread Settings `/mode` path. `/mode --reset` restores the Session's recorded
> default when one exists, and `/status` reports an ACP `thought_level` option
> beside the model. This supersedes decision 6's sentence that mapped ACP
> `mode`/legacy modes to `/agent`.

> **Amended (2027-01-02, #1601, live smoke status labels)**: `/status`
> renders an ACP model config option by the agent's own choice label (falling
> back to the raw opaque value when no choice matches) instead of splitting the
> value on `:` into a synthetic provider/model ref; the session summary shows
> the ACP session mode rather than an Agent when the client has no
> agent-selection surface.

> **Amended (2027-01-02, #1601, live smoke turn footer)**: a live ACP Turn
> captures the model config option's display label and thought-level variant
> into its card footer at submit time, so a Turn card renders
> `🤖 <choice label>@<variant>` even though ACP transcript messages carry no
> per-message model identity.

> **Amended (2027-01-02, #1601, Codex question note companion)**: ACP form
> elicitations whose optional plain-string `<base>_note` companion pairs with a
> required option field (Codex `request_user_input`) merge into one question
> with the option buttons and the custom-answer input. The synthetic other
> option is hidden; a custom answer submits that other value for the required
> base key alongside the note key.

> **Amended (2027-01-02, #1601, ACP session options restore)**: when an agent
> advertises `sessionCapabilities.options`, reattaching a mapped Session with
> `session/resume` or `session/load` sends the last known Session Config
> Option values as setup `configOptions` entries, so choices made through
> `/model`, `/mode`, `/think` or `/settings` survive cola's idle
> `session/close` and an agent that reconstructs config from the transcript.
> Agents without the capability receive the prior restore parameters.

> **Amended (2027-01-02, #1601, titled multiselect companion)**: ACP form
> schemas accept titled `items.anyOf`/`oneOf`/`enum` for multiselect fields,
> and an optional plain-string `<base>_custom` companion merges into a
> multiselect question; submitted list entries outside the option values are
> split into the companion key, with allowed picks staying in the base array.

## Context

ADR-0090 decision 4 put ACP aside as a later, cola-owned mode for breadth:
agents that only speak the Agent Client Protocol over stdio, with the agent as
cola's subprocess. ACP v1 is now stable and covers far more than the early
research recorded: session setup/list/resume/close/delete/title, plans,
compaction, usage and cost, subagents with exposed child sessions, elicitation
(form and URL), session config options, legacy session modes, notices, slash
commands, authentication status, and agent/terminal auth methods. ACP v2 is
still a preview and is out of scope.

cola's neutral vocabulary was already borrowed from ACP (ADR-0105's `ToolKind`,
ADR-0106's capability-first rendering and ADR-0107's copy). The local
environment can exercise four real agents: `opencode acp` 2.6.7 and
`hermes-acp` 1.1.0 on Linux, plus `codex-acp` (wrapping `codex`) and a Claude
ACP adapter on Windows. `codex-acp` is a smoke agent for the ACP client surface,
not a replacement for the native `codex` peer path; the same stays true for
OpenCode.

## Decision

**1. One generic `kind = "acp"` Agent Client, explicit launch configuration.**
`[clients.<id>] kind = "acp"` adds `command`, `args` and `env`; cola spawns any
ACP v1 agent that command starts and speaks ACP v1 over stdio. There are no
brand presets, no PATH discovery and no install management — the user installs
and authenticates the agent outside cola. Native `opencode` and `codex` kinds
are unchanged and remain the **Peer Attachment** paths. One Agent Client is
active per cola process; `/client` switches and restarts as ADR-0145 defines,
and per-chat multi-client routing stays deferred.

**2. An ACP Agent Client makes no peer promise.** cola connects only to the
agent process it spawned itself. Whether the underlying agent happens to expose
peer-like behavior to another face is neither advertised nor forbidden; cola
does not configure or describe an ACP Agent Client as peer sync, and does not
attempt to attach to an externally started ACP agent or a future HTTP transport
in this cut.

**3. One lazily spawned agent process per active ACP Agent Client.** All of the
client's Sessions share one long-lived subprocess, created on first use;
`session/new` carries each Session's directory as its absolute `cwd`. If the
process exits, the next operation spawns a fresh one. `/restart-runtime` owns
this process and restarts it. Restoring a mapped Session across a cola restart
or process respawn uses `session/resume` when the agent advertises
`sessionCapabilities.resume`, else `session/load` when it advertises
`loadSession` (replay rebuilds the adapter cache). An agent that advertises
neither is told plainly that the Session was lost and is guided to `/new`; cola
never pretends a mapped Session survived.

**4. The client-side ACP surface is real, not withheld.** Initialize advertises
`fs.readTextFile`, `fs.writeTextFile`, `terminal`, `plan`, `session.compaction`,
`subagents`, `session.configOptions.boolean`, `elicitation` (both `form` and
`url`), and agent-method authentication; `auth.terminal` is not advertised.
`session.notices` is not advertised in this cut (the agent falls back to an
ordinary `agent_message`, which the existing card renders); a follow-up issue
tracks a transient notice surface.

- **Host callbacks are confined by the Session's root set.** The root set is
  the Session's `cwd` (plus any `additionalDirectories` cola sends). `fs/*`
  paths and `terminal/*` `cwd`s resolved inside the root set execute directly.
  A path or `cwd` outside it is not hard-denied: cola raises its own
  **Permission** confirmation card (allow once / reject) and executes on
  approval. Writes to execution-controlling files (version-control hooks, agent
  or editor settings, MCP configuration) also ask through that card. The agent's
  own `session/request_permission` is a separate, agent-driven request and keeps
  using the existing Permission card; rejecting a host callback never triggers
  one on its own.
- **Authentication is protocol-internal, agent-method only.** An
  `auth_required` error (or an advertised unauthenticated status) raises an
  auth card listing the agent's agent-type `authMethods`; a click calls
  `authenticate(methodId)`. A terminal-type method is shown as instructions and
  never invoked. Any URL or instructions the agent sends while authenticating
  render on the card. Flows that need a loopback callback or a browser on the
  cola host are best-effort: a loopback URL or timeout produces a clear
  instruction to finish on the cola host or by running the agent's own login
  command, plus retry — no tunnel, proxy or faked success. Logout and an
  interactive auth-status screen are deferred with terminal auth.

**5. Prompt content and slash commands.** Feishu prompt attachments map to ACP
content blocks according to the agent's `promptCapabilities`: the baseline is
`text` + `resource_link`; images become `image` when advertised; text files use
`embeddedContext` when advertised, else `resource_link`; audio is never sent.
No block type the agent did not advertise is sent. `available_commands_update`
is not turned into a command catalog or picker: agent slash commands are
ordinary prompt text (`/cmd args`), and unknown `/cmd` continues to pass through
as prompt text. A follow-up issue covers cola command shadowing and the growing
scarcity of command sigils beyond ACP (the `#` token currently belongs to skills
alone).

**6. ACP maps onto the existing neutral model, extending it only where ACP
carries a fact the model lacked.**

- **Turns, tools and permissions.** Text/thought/user chunks, `tool_call` and
  `tool_call_update` (kind, title, locations, content including diff, terminal
  and session references), plans, cancellation and stop reasons map onto the
  existing Turn/Tool Panel/Todo/cancel paths. `session/request_permission` keeps
  the existing Permission card, but the neutral `PermissionRequest` is extended
  to carry the agent's option list (`optionId`, `name`, `kind`); the card styles
  each by `kind`, shows the agent's own label and replies with the chosen
  `optionId`. Existing clients project their fixed once/always/reject decisions
  onto the same option list. `/autoaccept` still applies only to ordinary
  requests and their allow-once option.
- **Usage, cost and compaction.** `usage_update` maps context tokens into
  `TokenUsage` and gains an optional `cost { amount, currency }` field rendered
  in the Turn card footer when present; compaction updates map onto the existing
  Compaction path.
- **Subagents.** The client advertises `subagents`; an exposed child session
  and its `subagent_update` state map to the existing **Agent Run** / live-run
  ledger facts.
- **Elicitation.** Form mode maps to an ordinary **Question** on the owning
  Session; URL mode renders a consent card naming the full host and URL, and
  accepting opens the exact URL in the same click while replying `accept` and
  updating the completion card with the link; `elicitation/complete` clears it.
  A session-scoped request routes to the Chat that owns the Session; a
  request-scoped one with no Session routes to the Chat that initiated the
  operation, else the Host's main conversation.
- **Model, agent mode and other config options.** ACP `configOptions` is the
  preferred surface (legacy `modes` remains a fallback for agents that only send
  it). Options in category `model` map to `/model`; category `mode` and legacy
  modes map to `/agent`; every other select/boolean option is carried by a new
  generic **Session Config Option** surface reachable from a new `/settings`
  command and a Session Card entry. It sends `session/set_config_option` and
  follows `config_option_update`. Model-category options never use a vendor
  provider tree.
- **Sessions.** `session/list` feeds the existing `/switch` list/adopt path;
  `session/set_title` feeds `/name`; `session/close` is called only by
  `release_idle_session` when close is advertised; `session/delete` maps to
  `Backend::delete_session` (no command calls it today); `fork` is not wired.
  `/switch forget` only unmaps the Chat — it never closes or deletes the agent
  Session — and `release_session` does not call `session/close` because ACP
  close cancels ongoing work, unlike a mirror release.
- **Absent surfaces stay absent.** ACP carries no background-run read, no
  session/turn diff read and no MCP status pull; those capability gates remain
  false rather than being faked.

**7. Acceptance runs against real agents.** The smoke matrix is `opencode acp`
and `hermes-acp` locally, `codex-acp` over the existing Codex install, and a
Claude ACP adapter on Windows. Binary paths and adapter package versions are
recorded when the smoke run is built; none of them becomes a cola preset.

## Considered options

- **Per-vendor ACP adapters or brand presets.** Rejected: one ACP v1 adapter
  plus explicit launch configuration covers every ACP agent, and presets would
  have to track each vendor's CLI.
- **One agent process per Session or per directory.** Rejected: ACP's session
  model already multiplexes sessions in one connection, and one process per
  client matches `/restart-runtime`, shared auth state and `session/list`.
- **Hard-deny out-of-root host callbacks.** Rejected: agents do not
  automatically raise a Permission card after a host callback error, so denial
  degrades compared with other ACP clients. Confirmation preserves parity while
  keeping the user in control.
- **Drop protocol authentication and only print login instructions.** Rejected
  after confirming that agent-method auth can work for remote flows; loopback
  cases still fall back to instructions instead of building a proxy.
- **Advertise `session.notices` immediately or add a command catalog now.**
  Rejected for the first cut: both need a new neutral surface/namespace design,
  so the adapter lets agents use their specified fallbacks and records the
  follow-ups instead.

## Consequences

- ACP joins the Agent Client set without becoming a peer promise or forcing
  per-chat multi-client routing.
- Permission cards, usage footers and the Session Card gain neutral fields or
  entries that all clients must tolerate; existing adapter tests keep the old
  three-button/default rendering.
- `/settings`, an auth confirmation card and the loopback warning are new
  user-facing surfaces that need card/render tests and docs.
- Two follow-ups are recorded as GitHub issues: an ACP session-notice surface,
  and agent command catalogs / cola command shadowing and notation.

## Update (2026-12-29, ticket #1602): client-capability advertisement is staged

Decision 4's final client-side capability declaration is staged per ticket rather
than withheld: a client advertises only the capabilities whose handlers this
build actually implements, so no agent is told a method is supported and then
answered `-32601`. #1602 establishes the process/transport and initialize
foundation, handles no agent-initiated request yet, and therefore advertises an
empty `clientCapabilities` object (`{}`). Later slices extend the declaration
together with their handlers: #1592 adds `fs.readTextFile`/`fs.writeTextFile`
and `terminal`; #1593 adds `plan` and `session.compaction`; #1596 adds
`elicitation` (`form` and `url`); #1597 adds `session.configOptions.boolean`;
#1598 adds agent-method authentication (`auth.terminal` stays unadvertised);
#1600 adds `subagents`. The final spec state remains the full list in decision 4.


## Update (2026-12-29, ticket #1590): session restore is staged

Decision 3's recovery path (`session/resume` when advertised, else
`session/load`, else the plain lost-session message) is staged per ticket rather
than withheld: a mapped Session must never be reported as survived by a false
success. #1590 adds `session/new` and text Turns on the shared agent process;
after an ACP process respawn a Session from the old generation fails visibly as
lost, and a Session unknown to a restarted cola process reads as
`SessionNotFound` rather than an empty idle transcript. #1591 owns the Session
surfaces and restore path: `session/list`, `session/set_title`,
`session/delete`, `session/close`, `session/resume`/`session/load` reattach, and
the typed lost-session failure with the `/new` remedy. The final state of
decision 3 remains the full restore list.


## Update (2026-12-30, ticket #1591): session surfaces and restore landed

The staged Session surfaces and restore path now run in the adapter:

- `AcpSessionStore` keeps a client-scoped durable metadata sidecar
  (`acp_sessions.json`) beside `sessions.json`; a Session known from a bridge
  mapping, `session/new`, or a `session/list` row can therefore reattach after
  a cola restart as well as after an ACP process respawn.
- **Identity contract.** ACP defines `sessionId` as the unique identifier of a
  conversation and requires `session/resume` / `session/load` to address that
  stored id (resuming a session the agent no longer has fails with `-32002`).
  cola therefore treats the stored `sessionId` as the durable identity and never
  uses mutable `session/list` metadata (`title`, `updatedAt`) as a replacement
  proof: metadata may be omitted, rounded or updated asynchronously by the
  agent. Runtime process generations isolate live transcripts, updates and
  cancellation when an agent reuses an id in the same cola process, but do not
  add a second durable identity check. This resolves the contradiction between
  requiring `session/resume` for resume-only agents after respawn and demanding
  an out-of-band proof only `session/list` could supply.
- `Backend::list_sessions` calls `session/list` (following cursors) only when
  `sessionCapabilities.list` is advertised, maps `sessionId`/`title`/`cwd`/
  `updatedAt` into `SessionListInfo`, and otherwise returns an empty
  not-applicable result with no `session/list` wire call. Rows match existing
  mappings by `sessionId`.
- `Backend::update_session_title` calls `session/set_title` only when
  `sessionCapabilities.title` is advertised and updates the local metadata so
  `/name` reflects the stored title; otherwise it reports unsupported with no
  wire call. `Backend::delete_session` calls `session/delete` only when
  `sessionCapabilities.delete` is advertised and errors without a wire call
  otherwise; no user command calls it. Both operations address the stored
  wire id directly, so a delete-only agent can still delete a mapped Session
  after restart/respawn without resume or load.
- `Backend::release_idle_session` sends `session/close` only when
  `sessionCapabilities.close` is advertised and the Session is idle, returning
  true; an adopted `session/list` Session with no active turn is closeable
  before its first prompt. `Backend::release_session` and `/switch forget` send
  neither `session/close` nor `session/delete` and only unmap locally, so the
  agent Session stays adoptable.
- Reattach prefers `session/resume` when `sessionCapabilities.resume` is
  advertised, else `session/load` when `loadSession` is advertised (replay
  rebuilds the transcript cache), else returns `BridgeError::SessionLost`
  carrying the `/new` remedy. A failed resume/load surfaces the same typed
  failure rather than a false success. Resume works without `session/list`
  after a respawn as long as the agent advertises it.
- `fork` remains unwired (no `session/fork` call), and the adapter's
  `AgentCapabilities` keeps diffs, MCP and background absent; the client-side
  capability declaration remains the staged empty object from #1602.


## Update (2026-12-30, ticket #1592): host fs and terminal callbacks landed

The staged client-capability declaration now advertises `fs.readTextFile`,
`fs.writeTextFile` and `terminal`, together with their handlers over the
existing stdio JSON-RPC transport:

- `fs/read_text_file` honors `line`/`limit` and `fs/write_text_file` creates a
  missing file (missing parent directories fail closed without creation); `terminal/create` spawns without a shell with `args`, `env`,
  `cwd` and `outputByteLimit`, and `terminal/output`, `terminal/wait_for_exit`,
  `terminal/kill` and `terminal/release` own the child lifecycle, reaping it on
  release and on process shutdown/death/detach. Returned terminal output has
  control sequences neutralized while preserving line breaks; byte-limit
  truncation drops from the beginning, retaining a tail that starts at a
  character boundary, and reports `truncated`.
- Host paths and terminal cwds resolve at time of use through symlinks and `..`
  from the longest existing ancestor, compared by path component against the
  Session Root Set, then open component-verified without following a swapped
  symlink or moved parent (Linux resolves the full relative path in one
  `openat2` call from an anchored root descriptor with `BENEATH|NO_SYMLINKS|
  NO_MAGICLINKS`; macOS resolves the full relative path from an anchored root
  descriptor with `O_NOFOLLOW_ANY`; unsupported Unix targets fail closed;
  Windows holds no-delete directory handles and rejects every reparse-point
  component, including the terminal cwd), failing closed on resolution or
  open errors. An out-of-root
  path/cwd raises a cola-initiated confirmation using the neutral
  `allow_once`/`reject` Permission Options and `PermissionDecision::Explicit`,
  so `/autoaccept` never answers it; rejection returns a JSON-RPC error to the
  agent. Writes to execution-controlling files (VCS hooks, agent/editor
  settings, MCP configuration) raise the same confirmation inside the root set,
  while ordinary in-root writes execute directly.
- These confirmations surface through `Backend::list_permissions` /
  `reply_permission` on the existing Permission card and stay independent of
  the agent-initiated `session/request_permission` surface (#1594).


## Update (2026-12-30, ticket #1593): tool calls, plans and compaction landed

The staged client-capability declaration now also advertises `plan` and
`session.compaction`, together with their handlers:

- `tool_call` decodes ACP's `kind`, `title`, `status`, `locations`, `rawInput`
  and `rawOutput` into the neutral `ToolCall`; `pending`/`in_progress`/
  `completed`/`failed` map to the neutral `ToolStatus`, and shared details
  (`Read`, `FileEdits`, `Search`, `Command`, `Fetch`, and `Opaque` for the
  rest) are declared by the adapter so the existing `(kind, detail)` Tool Panel
  renders every kind without a vendor-name arm. `tool_call_update` patches only
  its provided fields and replaces `content`/`locations` when present.
- Tool content maps `content` text to `ContentBlock::Text`, `diff`
  `path`/`oldText`/`newText` to a neutral `FileEdit` hunk (or a unified text
  diff when mixed with other content), `terminal` to a neutral
  `ContentBlock::Terminal` whose output is refreshed from the host terminal
  service (including the retained snapshot after release), and `session` to a
  neutral `ContentBlock::SessionReference`. A failed call carries its failure
  message and renders the failure.
- `plan` entries and identified `plan_update` (`items`, plus checklist/first-step
  Markdown) map to the neutral `TodoList`; `plan_removed` removes that id (an
  unknown id is ignored) and clears the surface when it was the visible plan.
- `compaction_update` and `compaction_summary_chunk` create and patch one neutral
  `Compaction` per `compactionId` (first-seen position, summary chunks,
  replacement/clear patch semantics, failure error, open-union unknown statuses
  preserved as `CompactionStatus::Other` with a generic card state), rendered by
  the existing Compaction card row. Malformed or statusless updates are ignored
  rather than creating a phantom row.
- `AgentCapabilities` declares `plan = TurnPlan` and `compaction = true` while
  keeping diffs, MCP, background runs, usage, questions and modes absent until
  their own slices; a surface still renders only when its facts arrive, so an
  agent that sends no plan or compaction produces no plan or compaction
  surface. Manual `/compact` availability is a separate client fact
  (`Backend::compact_supported`), false on ACP, so `/compact` keeps its
  unavailable reply while agents' compaction notifications render.


## Update (2026-12-30, ticket #1594): permission requests landed

Agent-driven `session/request_permission` now surfaces through the neutral
Permission card and Backend permission seams:

- `AcpHost` decodes the request's `toolCall` with the same neutral tool decoder
  the Tool Panel uses and attaches its `ToolKind`/`ToolDetail`/title/locations
  as the request's neutral context (`PermissionToolContext`); the card renders
  that context through the shared tool view while cola's Root Set and
  high-risk confirmations keep the action-name path and `Explicit` decision,
  remaining distinct from agent permission requests (`Ordinary`).
- The agent's ordered `options` map to `PermissionOption` (id, custom name and
  `allow_once`/`allow_always`/`reject_once`/`reject_always` kind); a card reply
  sends ACP's `{"outcome":"selected","optionId":…}` and cancel/close sends
  `{"outcome":"cancelled"}` **(superseded by the 2027-01-01 #1601 update below:
  the result is nested as `{"outcome":{"outcome":"selected","optionId":…}}` /
  `{"outcome":{"outcome":"cancelled"}}`)**. `session/cancel` (including `/stop`
  and timeout cancellation) and `session/close` answer every pending permission
  request of that Session with the cancelled outcome.
- Process death drops pending requests and any later reply fails clearly as
  unanswerable instead of succeeding; a respawn starts a fresh generation with
  no pending requests. Request ids carry a random per-connection nonce plus the
  generation, so a restarted cola process never re-adopts a persisted card as
  its own; a current-generation already-resolved id remains a benign
  `NotFound`. `PendingRequestRecovery::Reattach` is implemented by reattaching
  the Session on `recover_pending_requests`, so recovery follows the
  connection-scoped contract and never invents a replay ACP did not send.
- Fake-agent wire, Backend, bridge-card and autoaccept tests cover every option
  kind, custom labels, selected/cancelled replies, process death, stale clicks,
  `/autoaccept` staying limited to ordinary allow-once requests, and the
  neutral permission context.

## Update (2026-12-31, ticket #1595): Usage tokens and cost footer landed

ACP `usage_update` now feeds the neutral Token Usage and Turn Footer surfaces:

- The neutral `TokenUsage` gains an optional `cost { amount, currency }` and an
  optional reported `context_window` (`usage_update.size`), keeping existing
  OpenCode and Codex wire decoding and footers byte-identical when absent.
- The adapter decodes `usage_update.used` into context tokens, `size` into the
  Session's own reported context window, and `cost.amount`/`cost.currency` into
  the footer cost segment. `Backend::model_context_window` stays `None` because
  ACP has no model identity to bind a window to; the footer reads the per-Session
  snapshot instead. A malformed `usage_update` is ignored; a malformed or
  missing cost omits only the cost. `TokenUsage` carries an explicit `reported`
  flag so every valid `usage_update` replaces the Session's snapshot (including
  `used: 0`, `size: 0`, no cost) rather than summing it, while an in-flight
  synthetic all-zero placeholder still preserves the last completed figure. A
  child Session's usage never sums into an ancestor's, and an idle Session
  `usage_update` does not invent an assistant message.
- `AgentCapabilities.usage` is `UsageMode::Cumulative`. The Turn Footer renders
  cost as `💰 <amount> <currency>` with the agent's reported currency or unit
  only when present, and keeps the existing footer bytes when absent.
- Fake-agent wire, Backend conformance and card tests cover usage-only,
  usage+cost, malformed/missing cost, non-USD units and present/absent footer
  rendering.


## Update (2026-12-31, ticket #1596): ACP elicitation form and URL modes landed

The staged client-capability declaration now also advertises `elicitation`
with explicit `form` and `url` capability objects, together with their
handlers:

- `elicitation/create` requires a supported mode (`form` or `url`); any other
  mode is refused with JSON-RPC `-32602` before a pending surface is created.
  Form requests decode a flat object schema of string/number/integer/boolean/
  enum (including titled `oneOf` and string multiselect) fields with titles,
  descriptions, `required`, size/range constraints and `default` values. They
  become session-backed or request-scoped `QuestionRequest`s with typed
  `QuestionInfo` fields (defaults are shown and pre-seeded for typed inputs).
  Card answers are validated for required fields, primitive kinds, enum
  membership and ranges before any `accept` reply is sent; optional unanswered
  fields omit unless a declared default fills them. Accepted forms reply
  `{"action":"accept","content":{...}}`, rejects reply `decline`, and session
  cancellation/close/timeout or the explicit cancel seam reply `cancel`.
- URL requests require a valid absolute http(s) URL with a host and a non-empty
  `elicitationId`; a URL whose full host/URL cannot fit on the consent card
  within the card budget is refused with `-32602` before a surface exists.
  The consent card names the full target host (with any explicit port) and the
  full URL as non-clickable text before explicit consent, and offers accept,
  decline and cancel controls. The accept button's `open_url` behavior opens
  the exact consented URL on that same first click while its callback behavior
  replies `{"action":"accept"}`; the callback result card also carries the
  clickable link. Decline/cancel return their matching actions. cola never
  prefetches or opens the URL before the user clicks, and oversized URLs are
  never shown truncated with an accept control. Whether a URL is displayable is
  derived from the actual serialized consent card measured against
  `MAX_CARD_JSON_CHARS` — including the message/title, host line, chunked full
  URL display, the `open_url` URL copy, routing controls/directory, and the
  session identity subtitle — not a fixed conservative character reserve. A
  URL that fits that actual card is accepted and displayed in full (both for
  inspection and in `open_url`); a URL past the actual fit is refused with
  `-32602` before any pending surface exists, and the card builder's defensive
  branch still omits accept for oversized directly constructed cards. The
  agent's `elicitation/complete` notification clears the matching outstanding
  `elicitationId`; unknown and replayed ids are ignored.
- Session-scoped requests resolve through their ACP `sessionId` to the owning
  Chat. A request-scoped elicitation's `requestId` maps to the Session whose
  in-flight client request initiated the operation when known, routing to that
  Session's Chat; otherwise it routes once to the Host's main conversation and
  never broadcasts to unrelated Chats. Adapter `AgentCapabilities.questions`
  now declares the session/questions surface (`QuestionMode::Session`), while
  existing MCP elicitation and Location Form behavior stays unchanged.
- Secret-format ACP string fields (`format: "password"` or `"secret"`) remain
  answerable rather than decline-only: they render Feishu's masked password
  input, reply `accept` with the exact typed value, and are redacted from every
  post-submit display, card, receipt, cache and log view as `••••••（已隐藏）`.
  This is display masking, not end-to-end encryption — the callback still
  carries plaintext to cola and the agent. Legacy MCP/Location Form and Codex
  secret forms remain `SecretInput` decline-only (ADR-0103's 2026-12-31
  update).


## Update (2026-12-31, ticket #1597): Session Config Options landed

The staged client-capability declaration now also advertises
`session.configOptions.boolean`, and ACP Session Config Options have their
neutral read/write seam:

- `Backend::session_config_options` exposes each Session Config Option's `id`,
  `name`, `description`, `category`, type (`Select`, `GroupedSelect`,
  `Boolean`), current value and ordered choices/groups;
  `Backend::set_session_config_option` writes through
  `session/set_config_option` (the boolean form carries `type: "boolean"` and a
  boolean value, the select form carries the choice value). Adapters with no
  config-option surface, and an ACP Session that advertised none, answer `None`
  (not applicable). `session/new`, `session/load` and `session/resume`
  `configOptions` seed the state; `config_option_update` replaces the complete
  option list; a set response's `configOptions` replaces it too. A dependent
  option (for example a reasoning option whose choices change with the model)
  updates through that same complete replacement. Malformed entries are ignored
  without hiding the other options.
- `model`-category options feed the existing **Model Surface** behind `/model`
  as one flat scope whose pick kind is `ConfigOption`; the card's pick writes the
  option through `session/set_config_option`, never a vendor provider tree.
  `mode`-category options and legacy `modes` feed `/agent`: a pick writes
  `session/set_config_option` for the config option or `session/set_mode` for
  legacy modes, and `current_mode_update` updates the legacy current mode.
  `AgentCapabilities` gains `models` and `settings` axes beside the existing
  `modes`; a missing category leaves its surface absent (`/model`, `/agent`,
  `/settings` report 不可用) rather than rendering an empty card.
- The new `/settings` card renders every remaining select/grouped-select/boolean
  option in agent order with the agent's option/group/choice labels and
  descriptions, names the active Session, and sends a selection through
  `session/set_config_option`; its replacement card reflects the returned state
  and a later `/settings` reflects `config_option_update`. The Session Card
  gains a read-only config summary entry pointing to `/settings`, gated on the
  `settings` capability. `/help` lists `/settings`. Card-action capability gates
  cover `settings` and `models` (the existing `modes` gate is unchanged).


## Update (2026-12-31, #1597 re-review): per-Session gates, paged settings, non-cancelling callbacks

- **Per-Session capability refinement.** `AgentCapabilities.models`,
  `modes` and `settings` stay attachment-level reads and report the intersection
  across live, restored Sessions (abandoned Sessions and pre-resume persisted
  Sessions do not keep an axis alive). `Backend::session_supports_model`,
  `session_supports_agent` and `session_supports_settings` are the per-Session
  gates used by `/model`, `/agent`, `/settings` and their card verbs after
  `ensure_session_live` restores the Session; a missing category answers 不可用
  instead of an empty picker, and a restore error propagates its typed
  SessionLost error with the `/new` remedy. Card-action `Gate` is
  attachment-level only (`Always`, `Diffs`); config-option verbs resolve
  per-Session support in their async body. This amends ADR-0106 and the
  GLOSSARY **Agent Capabilities** entry.
- **Paged `/settings`.** Every `/settings` card page fits the project card
  byte/component ceilings and picker button budget; button payloads carry the
  page index (and page message ids when tracked), a click rebuilds and returns
  the clicked page as its ack card, and sibling pages are patched only when
  they exist rather than reposting fresh copies on every click.
- **Non-cancelling callback bounds.** Config-option card writes and ACP
  restores are spawned as owned tasks; the card callback waits only to its
  acknowledgement deadline. A slow write/restore returns a progress card and the
  background task completes and patches the clicked card (and sibling settings
  pages) without dropping the ACP request, so a slow `session/load` still
  restores and a slow `session/set_config_option` still applies/updates the
  surface. `session.configOptions.boolean` is advertised with the protocol's
  empty capability object (`{}`). Empty `configOptions: []` reads as
  not-applicable, while a successful set response with `configOptions: []` is a
  valid empty state rather than an unsupported adapter.


## Update (2026-12-31, #1597 final review): server-side settings page tracking

`/settings` card payloads carry only a short `page_token` and page index; the
Feishu message ids for each tracked page set live in process-local bridge state
keyed by that token, never in button payloads. Every sent card (initial, ack,
sibling patch, grown page) is built under the actual card byte/component
ceilings with its token included. Clicking a page rebuilds and returns that
clicked page updated; sibling pages are patched only when tracked, and a grown
page set extends the tracked ids with the ids returned by the new sends so later
clicks patch instead of reposting. Only the latest click action on a token
patches its pages. New pages reply to the clicked message so a topic stays in
its thread.


## Update (2026-12-31, #1597 R2): server-side settings choice registry

`/settings` button payloads carry only routing fields (action/op, Chat/Topic,
short `page_token`, page index, and a short stable `choice` key). Exact option
ids and exact choice values — including unbounded agent-supplied strings — live
in the token's server-side choice snapshot and resolve on click; option ids,
session ids, labels and choice values never enter callback payloads. A rebuild
replaces the snapshot, with keys derived from `(option_id, value)` so an
unchanged choice stays valid across pages/patches, while a removed choice or
unknown/wrong-owner token fails closed as stale. Every page is fitted against
its actual annotated payload; if even a single button cannot fit, it is
replaced by a bounded refusal notice rather than emitting an oversized card.


## Update (2026-12-31, #1597 R3): bounded picker callbacks and Session-wide settings ordering

`/model` and `/agent` picker cards now keep every agent-supplied identifier,
value, label and description inside the card ceilings: labels/headers/markdown
are clipped, and oversized callback levels/values move to a process-local
picker-choice registry keyed by a short per-build token and choice key bound to
the Chat/Topic. A click resolves the exact original target and still writes the
original model/mode config-option value; expired or over-budget cards fail
closed with a bounded error/refusal card. `/settings` selection freshness is
tracked per Session across page tokens, so when two `/settings` cards for the
same Session are clicked concurrently the older card's delayed write is
skipped and the newest selection always lands last.

## Update (2026-12-31, #1597 R4): ACP default mode, multi-model surfaces and fallible reads

ACP records the server default mode reported at `session/new` (mode config
option `currentValue`, else legacy `currentModeId`) per Session, persists it
with the ACP session metadata, and `/agent --reset` selects that recorded
default rather than the first option; an unknown/removed default fails closed.
All `model`-category options map into separate Model Surface scopes (each scope
id is its option id), and `/model <value>` searches every model option, refusing
ambiguous matches clearly. Model-surface and `/agent` read errors (including a
failed restore after the per-Session support check) propagate through fallible
bounds and render a clear error with the `/new` remedy instead of an empty
picker or cached choices.

## Update (2026-12-31, #1597 R5): early `/settings` send binding and tracked multi-page `/model`

`/settings` binds its owner and reserves all page slots as `InFlight` before the
initial send loop, completing each slot as sent; a click on an already-sent
page resolves and writes while later pages are still in flight, and a final
reconcile patches newly-sent pages with the latest rebuilt cards without
resending in-flight pages. Multi-card `/model` surfaces carry a server-tracked
page token/index in their buttons; slow and fast config-option picks rebuild
all model cards, rely on server-side message-id tracking, patch the clicked
page with the rebuilt page for that exact index plus tracked sibling pages, and
never repost pages. Unknown/expired/wrong-owner page tokens fail closed.

## Update (2026-12-31, #1597 R6): non-blocking fast model refresh

Fast config-option model picks rebuild cards and register the new page
token/slots synchronously before returning the clicked-page ack, then spawn
sibling `update_message` patches and growth-page sends in the background so no
sequential Feishu network work sits in the callback window. The new token is
valid immediately (clicking a sibling card with it works before sibling patches
land), and model page annotation now runs before the final card-budget check.

## Update (2026-12-31, #1597 R7): retryable model growth slots and shared refresh reservations

Model page sets now track explicit per-page slot states (`Missing`, `InFlight`,
`Ambiguous`, `Written(id)`). A refresh reuses the owner's active page token and
inherits its slots, deriving needed growth sends from slots that are actually
missing rather than from the previous page count. A definite growth-send
failure clears its reservation back to `Missing` so the next click retries that
exact page; an accepted-but-lost/ambiguous send becomes `Ambiguous` and is never
reposted. Each refresh takes a monotonic action sequence and a per-token apply
lock: only one action can reserve a missing page `InFlight`, overlapping clicks
never duplicate growth posts, and superseded refresh tasks still finish their
reserved sends using the newest rebuilt cards while the latest action patches
every tracked page so tokens and page content stay consistent.

## Update (2026-12-31, #1597 R8): deck identity per clicked token and failed initial page slots

A model refresh now treats the clicked card's own page token as the deck
identity instead of borrowing a global active token: older decks refresh only
their own tracked pages, a click without a page token starts a fresh deck, and
token-bearing clicks fail closed unless their message id already belongs to
that deck. This prevents an old `/model` deck or old single-page card from
displacing a newer deck's slots or patching its messages. Initial `/model` and
provider-drilldown multi-page sends now transition a failed page to `Missing`
(definite non-delivery, including rate limits) or `Ambiguous`
(accepted-but-lost) and mark every unsent later slot `Missing`, so no slot is
left permanently `InFlight`; later refreshes retry `Missing` pages and never
repost `Ambiguous` ones.

## Update (2026-12-31, #1597 R9): initial `/settings` page failure classification

Initial `/settings` page sends now classify failures like growth/model sends:
definite non-delivery or rate-limit refusals leave the failed slot `Missing`
(retryable), accepted-but-lost/ambiguous outcomes settle it as `Ambiguous`
(never reposted), and every later unsent slot becomes `Missing` rather than
`InFlight`. Later clicks retry only missing pages. `/help` now describes
`/settings` as spanning paginated cards.


## Update (2026-12-31, ticket #1598): agent authentication and loopback fallback landed

The staged client-capability declaration now also advertises `auth: {}`
(agent-method authentication); `auth.terminal` stays unadvertised, and no
logout or interactive auth-status screen is added:

- `initialize` parses the agent's `authMethods` into neutral agent-type and
  terminal-type methods. Only agent-type methods are ever passed to
  `authenticate(methodId)`; a terminal-type method is rendered as instructions
  only and is refused before any wire call.
- An `auth_required` error (`-32000` with the authentication-required message)
  from `session/new` or `session/prompt`, or an advertised `auth/status`
  reporting `unauthenticated`, registers a connection-scoped pending auth
  surface and waits for authentication. Each operation observes the connection
  auth epoch before its `auth/status` check or request, so an `authenticate`
  success from another operation that lands before registration resolves it
  immediately (without a ghost auth request) instead of leaving it waiting. A
  successful `authenticate` resolves
  the surface and retries/continues the pending operation: `session/new` creates
  the Session and the original bridge flow maps it; `session/prompt` resends
  the prompt and the active Turn continues. `authenticate` failure keeps the
  card with its reason and a retry; retry re-runs the selected agent method.
  Loopback/timeout fallback keeps the card live with guidance and retry, and an
  agent-method card with nothing selected yet stays requiring a selection; only
  a genuine successful `authenticate` reports success. A terminal-only surface
  never passes a terminal method to `authenticate`: its retry wakes/resumes the
  pending operation to re-check whether host login succeeded, replaces the old
  card with a neutral confirming state, and lets the operation's own result (or
  a fresh auth request/card when still unauthenticated) decide success without a
  false completion claim. Cancelling or aborting the waiting operation
  (including process death) removes its pending auth request, so a stale card
  click cannot authenticate or report success.
- The auth card is standalone and routes to the originating Chat: a prompt auth
  surface routes through its Session mapping, while a `session/new` surface
  carries its originating Chat/Topic when the bridge knows it and otherwise
  routes through the directory's newest in-flight fresh-creation, Pending or
  mapped Chat/Topic (a fresh creation wins over an unrelated Pending Session,
  and either wins over an unrelated mapped Session in the same directory; the
  Host main conversation is the fallback only when no mapping exists). A
  fresh-chat creation waiting on auth is claimed only in memory — never
  persisted as a Pending Session — so a second message is refused while it
  runs and a crash leaves no durable pending; its transient origin still routes
  directory-scoped auth/consent cards to that Chat. Its activation collects a
  displaced Session's waiting card and releases its mirror like any other
  switch. The card's button payload carries the actual directory (never empty for
  a directory-scoped request) and originating thread/chat when known. Only
  agent-type methods appear as buttons; terminal-type methods render as
  instructions only. Existing cards and commands are unchanged.
- URL elicitations raised while `authenticate` is in flight render on the
  existing URL consent card (request-scoped to the initiating Session, or
  directory-scoped for `session/new`); a loopback target (`localhost`,
  `127.0.0.1`, `::1`, including absolute-DNS trailing-dot spellings) is
  classified synchronously at frame arrival — before any later authenticate
  response can resolve — and intercepted before a consent card exists; the
  agent's elicitation is answered `cancel`, and the auth card shows
  host/external-login fallback guidance with retry and never reports success. An
  `authenticate` timeout (the per-client `auth` budget, default five minutes)
  shows the same fallback guidance with retry. Auth-scoped origin attribution
  for every timed-out `authenticate` attempt is retained on its pending auth
  surface for that request's lifetime — never evicting a still-live attempt
  under retries; growth is bounded by the pending auth request lifecycle and
  all retained origins are released when the auth request resolves, is removed,
  aborts, or the process dies. A late elicitation carrying any timed-out
  attempt's request id is still classified auth-scoped: loopback URLs are
  answered `cancel` and update host-login fallback guidance, while late
  non-loopback URL/form elicitations stay routed to the originating operation
  and record instructions when the auth surface is alive. cola introduces no proxy or tunnel for
  loopback URLs. Process death aborts pending auth waiters instead of leaving
  the pending operation hanging.


## Update (2027-01-01, ticket #1599): prompt attachments map per promptCapabilities

Feishu prompt attachments now map onto ACP `session/prompt` content blocks
according to the agent's negotiated `promptCapabilities`, read from the live
attachment's `initialize` response for each prompt:

- The text block is always first. The baseline `resource_link` block is the
  fallback for any attachment not sent as an advertised optional type; each
  link carries a `data:` URI, the display name (the image mime when it has no
  name), and `mimeType`. Missing or non-boolean `promptCapabilities` fields
  read as false, so an agent advertising nothing optional gets baseline blocks.
- Images become an ACP `image` block (`data` + `mimeType`) only when
  `promptCapabilities.image` is true, and degrade to `resource_link` when false.
  Text files become an embedded `resource` block (`uri`, `mimeType`, `text`)
  only when `promptCapabilities.embeddedContext` is true and the payload decodes
  as UTF-8, and degrade to `resource_link` otherwise. Other files (such as PDFs)
  use `resource_link`. Audio is never sent and never converted into another
  block, even when `promptCapabilities.audio` is advertised.
- `Backend::prompt` uses this mapping and ACP no longer overrides
  `Backend::steer`: the default steer fallback delegates to `prompt`, so a
  steer submission carries the same blocks. No block type the agent did not
  advertise is emitted on the wire. Existing OpenCode and Codex attachment
  mappings and tests are unchanged.
- Fake-agent wire, Backend conformance and bridge/card tests cover text-only
  prompts, image + `embeddedContext` agents, baseline-only agents, omitted
  capability objects, audio omission and the shared prompt/steer mapping.


## Update (2027-01-01, ticket #1600): ACP subagents landed

The staged client-capability declaration now also advertises `subagents: {}`,
and exposed ACP child sessions map onto the neutral Agent Run / live-run ledger
facts without adding a subagent card:

- `initialize` advertises the `subagents` capability object. The adapter parses
  `session/update` `subagent_update` on the immediate parent, registers a child
  session per wire `sessionId` (never reparenting or inventing cycles), and
  attributes later updates and requests carrying that child `sessionId` to the
  child rather than the parent. Nested children attach to their immediate
  child parent. `title`, `description`, `cwd`, `additionalDirectories`,
  `capabilities` and `state` are patch fields (`null` clears, omission keeps).
- Child updates (`agent_message_chunk`, `agent_thought_chunk`, tool calls,
  plans, compaction, usage/cost, config updates, and parent/child
  `session_message` / `session_message_chunk`) fold into the child's own
  transcript and never rewrite the parent transcript. The child's effective
  workspace is its reported `cwd` plus `additionalDirectories`, each inherited
  separately from the immediate parent while unset; child fs/terminal requests
  resolve against that child Root Set and their pending requests carry the
  child `sessionId`. Child usage and cost stay session-scoped and never sum
  into an ancestor.
- Child `subagent_update.state` maps to the neutral Agent Run:
  `running`/`requires_action` are live (`requires_action` keeps live activity),
  `idle` with `cancelled` / `error` or `refusal` / ordinary stop reasons maps
  to terminal Cancelled / Failed / Completed statuses, and `unknown`, a
  cleared/unreported state, or an unrecognized state stays Unconfirmed/Unknown
  with no fabricated idle and no live activity. Connection loss discards child
  effective capabilities and clears an unconfirmed running state instead of
  presenting stale running as confirmed; recorded terminal idle outcomes stay
  visible. `session/load` replay state/capabilities are historical and never
  confirm a child; `session/resume` and `session/load` start children with
  unconfirmed state and empty capabilities, and `session/load` only applies
  post-response state.
- Each child's neutral `AgentRun` uses the child id as `run_id`, `child_id` and
  `task_run_id`; title (else the description's first line, else the child id)
  is the label, state changes carry clocks, and live activity is derived from
  the child transcript with a waiting-phase fallback. `Backend::child_evidence`
  reports Terminal for idle children with a terminal stop reason and
  Unfinished for live/unknown/disconnected ones. The attachment declares
  `child_agents = ChildSessions` and `child_evidence = true` while keeping
  `background_runs = false`, so `reports_live_runs()` is true and a child-only
  run retires through the existing live-run ledger and completion entry.
- Restricted child methods follow ACP's allowlist: the adapter never sends
  `session/prompt`, `session/load`, `session/resume`, `session/close`,
  `session/delete`, `session/set_title`, `session/set_config_option` or mode
  changes for a child, and sends `session/cancel` for a child only while its
  advertised `capabilities.cancel` object exists. Child session reads
  (`transcript`, `session_status`, `session_info` with its `parent_id`) work
  without loading or resuming the child, and `release_idle_session` never
  closes one.

## Update (2027-01-01, ticket #1600 review): load replay isolation, child cleanup and persistence

- Parent `config_option_update` / `current_mode_update` during `session/load`
  replay still apply; the historical-state gate covers child `subagent_update`
  state and capabilities only.
- `session/load` resets retained child transcripts, config, usage, plans and
  todos before replaying associations, so replayed child messages/tools never
  duplicate previous-generation content. Failed load, parent delete/detach and
  parent loss remove descendant sessions, routes and persisted child records
  before persisting the sidecar; delete rollback restores both parent and
  descendant records/sessions/routes, and a removed child wire id is no longer
  poisoned for legitimate top-level list/adoption. Generation cleanup
  (connection loss) drops child routes but keeps the child record under its
  parent unconfirmed for display; no parent delete/failed load/detach/loss
  reopened store exposes an orphan child session.
- Child `idle` with an `error` payload maps to Failed (not Completed); a
  malformed or unrecognized present state maps to Unknown rather than keeping
  the previous live state.
- Persisted ACP children retain their `parent_id` relation; `session/list`
  never lists, persists or adopts a child wire id as a top-level Session, and a
  restored child stays child-restricted (no prompt/load/resume).
  `Backend::child_evidence` errors for an unknown or non-child session.

## Update (2027-01-01, ticket #1600 re-review): transactional child persistence

- Child cleanup is persistence-first: `fail_load`, `mark_detached`, `mark_lost`
  and delete rollback build the updated sidecar records, persist them, and only
  then apply the in-memory session/route changes; a persistence failure returns
  an error while persisted descendant records remain unchanged. On a failed
  load or detach cleanup persistence failure the parent itself is still rolled
  out of its transient live generation/session state, its route and descendant
  routes are removed, and loading is cleared so the next operation retries
  restore instead of treating the never-loaded generation as live; child
  updates are never permanently historical. A stale-generation failed load is
  ignored without touching a live generation's children, and callers surface
  failed-load/detach cleanup errors instead of silently succeeding.
- A child `subagent_update` is recorded as a child only after validation
  succeeds; a stray update colliding with an existing top-level wire id never
  poisons listing. If the child sidecar write fails, the in-memory child
  registration/update rolls back and that wire id stays fail-closed against
  `session/list` adoption for the process. Successful child cleanup clears the
  in-process known-child wire ids so same-process top-level reuse/list adoption
  of the freed wire id works again; delete rollback restores the restriction.
- `interrupt` on an idle/terminal child sends no `session/cancel`; after a
  successful cancel for a live child the local child state records the
  cancelled outcome so the run settles even if the agent emits no follow-up
  `subagent_update`.


## Update (2027-01-01, ticket #1600 gate R1): child cancel race revalidation

`interrupt` on a running/`requires_action` child revalidates the child's live
state and cancel capability after every await boundary — the attached-process
lock and pending permission/elicitation cancellation — and immediately before
sending `session/cancel`. If the child became idle/terminal/unknown/stopped or
disappeared meanwhile, no `session/cancel` is sent, `interrupt` succeeds without
error, the child keeps its own terminal outcome, and no local cancelled state
is recorded unless the cancel frame was actually sent.

## Update (2027-01-01, ticket #1600 gate R1 follow-up): transport-admission predicate

`session/cancel` for a child uses a conditional permission-ordered notification
whose final `should_send` predicate runs inside the transport immediately before
frame admission, after outgoing-queue reservation (including backpressure
waits) and after in-flight permission-response waits. The predicate is called
with no transport lock held and no await remains between its true result and
`permit.send`; a child that becomes idle/terminal/unknown/stopped during queue
admission or pending permission/elicitation cancellation is skipped without
sending a cancel frame, and `interrupt` succeeds preserving its terminal state.


## Update (2027-01-01, ticket #1600 gate R1 admission atomicity): lock-scoped admission

Conditional permission-ordered enqueue hands the reserved `OwnedPermit`-backed
admission slot to a synchronous closure after every await, queue reservation,
permission-response wait and closed check, with no transport lock held across
the closure. The child `session/cancel` closure acquires the session-store
mutex, verifies the same wire id/generation, cancel capability and live
`running`/`requires_action` state, and sends the frame while that store guard
is still held, so a concurrent `apply_update` cannot interleave between the
check and enqueue. The closure reports a sent frame only when the connection
and channel remain open at admission; a frame dropped or closed before send
returns false, records no local cancelled state, and preserves the child's own
terminal outcome.


## Update (2027-01-01, ticket #1600 gate R1 permission recheck): permission-ordered admission

Permission-ordered enqueue now holds the `inbound_permissions` mutex across the
final zero-count check, connection-closed check and the reserved frame's
admission/send. No await occurs under that mutex; the lock order is
`inbound_permissions` then, only inside the child admission closure, the
session-store mutex, and no path reverses it. If a permission request arrives
after the transport admission pause and its cancelled response is still in
flight, admission drops its reserved outgoing permit, waits on the permission
drain notification with the existing deadline and retries, so the cancelled
permission response frame is queued before `session/cancel`. Unconditional
callers share the same recheck loop while retaining their non-conditional
admission behavior.


## Update (2027-01-01, ticket #1600 gate R2): listed-child promotion and malformed stop reasons

- When `session/list` returns a child wire id before the parent's
  `subagent_update`, `session/list` initially stores that row as a listed
  top-level session at generation 0. When the parent announcement arrives, that
  listed/restored inactive top-level session is promoted in place into the
  announced child under its parent instead of being rejected: it keeps its
  neutral id, route, title and workspace, receives child metadata and the
  announcement state/capabilities, persists `parent_id`, and is filtered from
  top-level listing thereafter. Persist-failure rollback restores the top-level
  session and its pre-existing route/persisted record; a live
  current-generation top-level session with the same wire id remains a rejected
  collision, and a child under a different parent is never reparented.
- A child `idle` state with a present non-string `stopReason` (including
  `null`, a number, or an object) is malformed state and maps to Unknown with
  Unfinished (non-terminal) child evidence, never Completed. An absent
  `stopReason` keeps the ordinary-completion default: Completed when no error
  payload is present, Failed when one is. Valid `cancelled`, `error`, `refusal`
  and ordinary stop reasons retain their Cancelled/Failed/Completed mappings.

## Update (2027-01-01, ticket #1600 gate R2 follow-up): unambiguous child resolution

Child announcement resolution now inspects every session sharing the announced
wire id. Promotion requires exactly one matching session, with no duplicate or
stale record present; the candidate must be an inactive, non-lost, non-abandoned
generation-0 top-level session, and no current-generation route may point away
from it. Live current-generation collisions, stale lost records alongside a
live session, ambiguous duplicate candidates, and route collisions reject the
announcement before any session, route, persisted record, or known-child state
mutates. A rolled-back promotion removes the newly added known-child wire
marker so the restored top-level session remains listable in the same process.

## Update (2027-01-01, ticket #1600 gate R3): recipient-routed session messages

`session_message` and `session_message_chunk` updates carrying a
`recipientSessionId` are routed by recipient when the outer session is their
parent: a recipient matching a live generation-current direct child moves the
message into that child's transcript and never appends it to the parent. A
message whose recipient is the sender's parent stays on the child sender; a
recipient equal to the outer wire stays outer. Unknown, malformed, lost,
ambiguous, or non-child recipients are ignored fail-closed rather than leaking
into the parent transcript. A `session_message_chunk` without a recipient
routes to a unique direct child already holding its `messageId` when the outer
transcript does not, covering recipient-inherited chunks.

## Update (2027-01-01, ticket #1600 gate R3 follow-up): holder-inspected recipientless chunks

A recipient-less `session_message_chunk` first checks the outer transcript;
if the outer session already holds its `messageId` it stays outer. Otherwise
the route inspects every session holding that `messageId`: no holder starts a
new outer message, exactly one eligible live generation-current non-lost
non-abandoned direct child holder routes to that child, and every other case
(multiple holders of any kind, or a single stale/old-generation/lost/abandoned/
other-parent/non-child holder) is ignored fail-closed with no parent leak.

## Update (2027-01-01, ticket #1601): permission outcome shape and real-agent smoke

Real-agent smoke acceptance found one wire-shape divergence in #1594's
`session/request_permission` reply. ACP v1 defines the result as
`{"outcome":{"outcome":"selected","optionId":…}}` and
`{"outcome":{"outcome":"cancelled"}}` — `RequestPermissionOutcome` is the
nested user decision — not the flat `{"outcome":"selected","optionId":…}` /
`{"outcome":"cancelled"}` shape #1594 recorded. `hermes-acp` 1.1.0 parses the
nested schema and ignored the flat reply, timing an edit approval out to a
denial; `claude-code-acp` 0.16.2 and `codex-acp` 2.18.0 use the same nested
schema. The host now sends the nested result and the wire, permission and
subagent tests pin it. The smoke matrix versions, environments and evidence
are recorded in `docs/verification/acp-real-agent-smoke.md`.
