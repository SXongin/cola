# cola

A bridge bot that brings the OpenCode AI coding experience into Feishu, with clean platform and backend boundaries.

## Language

**Bridge**:
The core orchestrator that routes messages between platform adapters and AI backends.
_Avoid_: Proxy, middleware, gateway

**Platform**:
A messaging platform integration (e.g. Feishu). Handles message receive, card rendering, and platform-specific UX.
_Avoid_: Client, frontend, channel

**Platform Context** (`COLA_CONTEXT`):
The short, fixed block of facts a Session's model needs about the platform its replies render in: it runs inside cola, the user reads a live Feishu card (often on mobile), and how host paths, tool panels, tool-returned files and Markdown images behave there. It is platform-level, identical across **Backends**, and distinct from **Prompt Skills**, user text, and server-side instructions.
_Avoid_: channel context, system prompt

**Backend**:
An AI code agent provider (e.g. OpenCode, Codex). Handles session management, prompt execution, and event streaming.
_Avoid_: Engine, model, provider

**Agent Client**:
A configured **Backend** instance — one `[clients.<id>]` table plus the adapter `kind` behind it. One is active per cola process; switching the active one rewrites `bridge.default_client` and restarts cola (ADR-0090, ADR-0145).
_Avoid_: client (bare — the Platform's users and the Codex/VS Code clients both use the word; `/client` is the slash command name), adapter (the adapter is what an Agent Client's `kind` selects)

**ACP Agent**:
A third-party program speaking the Agent Client Protocol over stdio to an **ACP Agent Client**; cola spawns and owns it as that client's **Runtime**. Distinct from an **agent** (what `/agent` selects inside a Session).
_Avoid_: ACP server (the agent is a stdio subprocess, not a server), ACP adapter (the adapter is what `kind = "acp"` selects)

**ACP Agent Client**:
The **Agent Client** whose `kind = "acp"` spawns one configured **ACP Agent** process and serves all of its **Sessions** through it. It makes no **Peer Attachment** promise — cola connects only to the agent it spawned, neither advertising nor forbidding any peer capability of the underlying agent (ADR-0147).
_Avoid_: ACP adapter, peer sync (that is **Peer Attachment**, which this kind does not claim)

**Agent Capabilities** (`AgentCapabilities`):
The one declaration an **Agent Client** makes about what its attachment can produce — the axes ADR-0106 records (background runs, child-agent mode, **child evidence**, plan, compaction, usage, questions, modes, `models`, `settings`, session/turn diffs, MCP), plus the derived `reports_live_runs()` the live-run ledger reads. The permission always-scope is **not** here: it is per request (`PermissionRequest::always_supported`, ADR-0018). Read per attachment, not per **Session**, because a reattach can change it: for ACP Session Config Options the attachment axis reports the intersection across live, restored Sessions, while the Session-scoped `session_supports_*` checks re-resolve after the Session is live/restored and decide whether the clicked Session's category exists. Every capability-gated card surface gates on it and is omitted — never rendered empty and never guessed — when its gate is false (ADR-0106, amended #1597); an absent per-Session category answers unavailable instead of an empty picker. Distinct from the **Model Surface**, which describes *choices* rather than the presence of a surface.
_Avoid_: feature flags (they describe cola's build, not the attached client), client profile

**Agent Run**:
One child agent/thread a **Turn** set running — OpenCode's `task`/`subagent` child session, Codex's collaboration agent, or an ACP agent's exposed subagent child session — as one neutral fact: a live identity (`run_id`: the child id, the id first minted for it; later ids are aliases), the durable **Task Run Id** it maps to (`task_run_id`: its child id; a report naming no child starts a call-keyed run, ADR-0080, amended; ADR-0105), a label, the child's activity, a status, and the calls that **launched**, **addressed** or **reported** on it. A report (Codex's `subAgentActivity`) updates the run rather than rendering as a **Tool Panel**; a call that addresses an existing run (`sendInput`/`wait`/`closeAgent`) is a receipt on it. It is a read-model fact, so the panel's liveness line, the **Background Task Ledger** row, the completion entry and `/sub` read the same run (ADR-0105). Distinct from a **Background Task**: a run is live work whether or not it outlived its Turn.
_Avoid_: subagent call (that is the launching **Tool Call**), task (the OpenCode tool id), child session (the Backend's identity, not the run)

**Peer Attachment**:
The sync mode cola sells: one runtime-owned **Session**, two client faces, both seeing the same live **Turn** and able to answer the same pending **Permission**. It is a property of who owns the session, not of rendering (ADR-0090).
_Avoid_: live sync, mirroring (a mirror is one-way, and the claim is two faces on one session)

**Owned Runtime**:
The mode where cola starts the agent and is its only client, so the user picks the **Session** up later from history. Never described or configured as peer sync (ADR-0090).
_Avoid_: gateway (cola is not one), standalone mode

**Codex CLI**:
The command-line Codex client (`codex`), including its TUI. It is a client of the **app-server** rather than the process that owns the Codex Session store: a TUI on its own embedded server shares nothing, while one pointed at the local app-server daemon with `--remote` shares the Codex Session store.
_Avoid_: Codex when you mean the CLI (the product family also spans the desktop app and the app-server), the Codex runtime

**app-server**:
Codex's protocol surface and the process that owns the Codex Session store (`codex app-server`, the thread store under `$CODEX_HOME`) — the shared runtime every peer client attaches to. `kind = "codex"` selects the adapter for this surface, never the CLI, the desktop app or ChatGPT.
_Avoid_: app-server server, Codex server (say **app-server**), backend (a **Backend** is cola's adapter-neutral term), TUI server (the TUI is a client)

**app-server daemon**:
The managed **app-server** that Codex starts and keeps alive (`codex app-server daemon start`), owning the Codex Session store under `$CODEX_HOME`. cola discovers it and may start it under `start_server`, but never owns, stops or reaps it (ADR-0090 decision 3).
_Avoid_: daemon (bare — say **app-server daemon**; cola has other background processes), service (bare — **Shared Service** is OpenCode's)

**Codex desktop / ChatGPT**:
The Codex desktop app and the ChatGPT cloud product: other clients, or a different product, not the **app-server** surface. The desktop app shares the Codex Session store only when it attaches to the same app-server daemon; an embedded server, and ChatGPT's cloud threads, share nothing with cola.
_Avoid_: Codex when you mean the desktop app, app-server (the desktop app is a client of it), ChatGPT desktop (a different product)

**Thread Settings**:
The server-owned settings cola reads from a loaded Codex thread (approval policy, sandbox, model and similar facts) and changes only through an explicit server mutation; unknown stays unknown. cola's sandbox, approval and reasoning options are new-thread defaults only and never override an adopted thread on attach (ADR-0142).
_Avoid_: thread config (when the loaded server state is meant), client policy

**Capability Provisioning**:
An environment-derived plan that supplies an optional Codex capability (such as Computer Use) to a thread cola creates, applied only on `thread/start`; capability status comes from the server, and an adopted or re-attached thread is never injected. Distinct from **Thread Settings** and from the detected **Installation Profile** (ADR-0142).
_Avoid_: client profile, Desktop config

**Installation Profile**:
The machine's detected Codex installation shape — `desktop-only`, `cli-only`, `both` or `none` — used by Companion for supervision and diagnostics. It is not a user-declared client type in `[clients.codex]` (ADR-0139, ADR-0142).
_Avoid_: selected client, provider (that is a model **Provider Id**)

**Generation**:
An OpenCode protocol era cola can speak: **V1** is the 1.18.x unprefixed compatibility surface; **V2** is the 2.0.x `/api`-only surface. The numbers name OpenCode releases, not protocol versions (ADR-0055).
_Avoid_: version, API version, protocol v1/v2 (the numbers are OpenCode releases, not protocol versions)

**Attached Generation**:
The **Generation** of the OpenCode server cola is currently attached to. A property of the attachment, not of a **Session**: switching generations is a reattach (which server is up), never a per-session route (ADR-0055).
_Avoid_: server version, active generation

**Generation Strategy**:
The adapter-internal module behind the one `OpenCodeBackend` adapter that owns one **Generation**'s paths, payloads, decoders and semantics; deleting it is the retirement act (ADR-0055).
_Avoid_: adapter (the adapter is the one `OpenCodeBackend` around it), driver

**Generation Override**:
The `[opencode] generation` setting forcing the **Attached Generation** when the probe is absent or contradicted; a contradicting probe still logs its evidence (ADR-0055).
_Avoid_: force mode, protocol pin

**Host** (机主):
The person who runs cola on their own machine and owns what it operates on — the OpenCode server, the Shared Store, and the filesystem. In the personal-machine model the Host is the single admitted Principal and the only one permitted to act at all.
_Avoid_: Operator (ambiguous — code and docs use it for whoever drives a session), owner (in code that word means the Chat/Topic a Session is mapped to, ADR-0007)

**Principal**:
The identity cola resolves for an inbound action — a message or a card click — so authorization can be decided. A Feishu user, keyed by app-scoped `open_id` (the same field on message events and card callbacks). Distinct from ownership: a Principal acts, a Chat/Topic maps Sessions.
_Avoid_: Actor, account, role (a role is a capability set assigned to a Principal, not the identity)

**Access List** (访问名单):
cola's persisted, machine-local record of admitted Principals, consulted for every inbound message and card action before cola acts. In the personal-machine model it holds exactly one entry, the Host. Distinct from a Feishu chat's member list, which says who can read messages, not who may operate the machine.
_Avoid_: Allowlist, whitelist (both imply names without roles), ACL (implementation jargon)

**App Binding** (应用绑定):
The act of supplying cola with the Feishu app credentials it runs as — creating a new app, or updating an existing one as its app Owner or Admin. It names the bot, not the machine's Host — the same person may do both, but neither capability implies the other, and it is distinct from a **Claim**, which names the Host by machine-local authority (ADR-0132).
_Avoid_: login, pairing, setup (the flow is not the fact)

**Claim** (认领):
The act that names the Host from machine-local authority: either a one-time code minted on the machine and redeemed by the p2p sender of `/claim <code>`, or an explicit local-TTY confirmation of an **App Binding** scanner's Feishu identity on an unclaimed cola; until claimed every other action is refused, and a successful Claim survives upgrades. A later Claim may replace the Host from the machine and needs no ownership of the Feishu app, because machine access — not **App Binding** — is the authority.
_Avoid_: Setup, login, pairing

**Startup-viability Preflight** (启动可用性预检):
The read-only local **Agent Client** check `cola setup` runs after **App Binding** (and `cola doctor` shares for its client rows): it answers whether the active client would be usable when cola starts, not whether every service is currently running. A startable-but-absent service is a hint and capability warnings do not block; an unusable client is not ready — the full judgement is in ADR-0133.
_Avoid_: Doctor check (doctor has more rows and its turn probe), health check, readiness probe (ambiguous with Feishu readiness)

**Local Onboarding Skill** (本地引导技能):
A coding-agent skill installed on the person's machine (via `cola skill install`, at project `.agents/skills/cola-setup/SKILL.md` or `~/.agents/skills/cola-setup/SKILL.md` with `--global`) that orchestrates **Agent Client** choice, config generation or intent-preserving repair with preview and confirmation, invokes **`cola setup`**, and explains readiness. It runs before cola exists and is not a cola `/skill` entry point; the CLI keeps binding, preflight and safe writes deterministic (ADR-0133).
_Avoid_: Setup command, wizard, cola skill (that is the in-Feishu skill and cannot run first-run setup)

**Shared Store**:
The default OpenCode data directory (`~/.local/share/opencode`; `$XDG_DATA_HOME` when set) that every client — cola, OpenChamber, the CLI — reads and writes. The single source of truth for sessions; cola's "one server" invariant is about who serves this store.
_Avoid_: Database, data dir, state directory

**Shared Service**:
The V2 `opencode serve --service` daemon. It registers `{id, version, url, pid, password}` in `$XDG_STATE_HOME/opencode/service.json` (`$XDG_STATE_HOME` as the daemon's own environment defines it) and is the rendezvous the default clients — TUI, desktop, Web UI — connect to with no configuration. cola may start and attach it but never owns or reaps it; it is never written to `self-opencode.pid` (ADR-0085).
_Avoid_: Daemon, background server, managed server

**Canonical Server**:
The single server one reconcile pass picks to attach to, a pure function of the scan: Shared Service > Coexistent Server > Owned Server (ADR-0085). Other eligible default-store servers are reported but never aggregated; cola syncs one server, and a mapped Session is what makes the sync bidirectional.
_Avoid_: Preferred server, chosen server

**Owned Server**:
An `opencode serve` process that cola itself spawned (pid recorded in `~/.cola/self-opencode.pid`). Only an Owned Server may be killed, restarted, or reaped by cola; everything else is someone else's process. Its protocol generation is probed like any other attachment's — the `opencode` binary on PATH may be either lineage (spec #364 §2).
_Avoid_: Managed server, our server, private server

**Coexistent Server**:
A default-store `opencode serve` started by someone else — OpenChamber's managed server or a manual launch. cola attaches to it and serves through it, but never kills or restarts it.
_Avoid_: Foreign server, external server, shared server

**Yield**:
The act of terminating an Owned Server and re-attaching to the canonical server (a Shared Service or a Coexistent Server that outranks it), so the Shared Store returns to exactly one server. Deferred while a session is in flight (a mid-stream generation must not be truncated).
_Avoid_: Give way, step down, hand over

**Lazy Start**:
Spawning a server only at the moment one is actually needed (a prompt is about to be sent and no server exists), never proactively at boot: the V2 **Shared Service** first, falling back to an **Owned Server**. Boot-time behavior is attach-only unless `start_server = "eager"`.
_Avoid_: On-demand start, deferred start

**Lazy Session Creation**:
Creating a Session only when a prompt is actually sent — never when the conversation's intent is declared. `/new`, `/dir` and `/topic` write a **Pending Session**; the first prompt materialises it. The session-side counterpart of **Lazy Start**.
_Avoid_: Cold start (means the opposite), deferred creation, eager creation

**Pending Session**:
A conversation's recorded intent for its next Session — directory, optional title, and per-session overrides — with no Backend identity yet. NOT a Session: it has no server id, and while it exists the conversation has no **Active Session**. The first prompt materialises it into a Session and the Pending Session ceases to exist; a later selection command replaces it. Written by `/new`, `/dir`, `/topic` and their card forms. For Codex, its model pick is a **creation parameter**, carried by `thread/start` as `model` and nothing else — distinct from a **Pending Model**, which is one turn's intent on a live thread; the creation pick lives with the session record, so it survives a restart until materialisation, while the one-shot model does not. Neither changes the provider, which is a config fact (see **Provider Id**).
_Avoid_: Draft session, session intent, tentative session

**Pending Model**:
The recorded intent for a conversation's **next new Turn** — a `model` (with its `/think` level), held by Codex's adapter for a **live** thread until that turn carries it. NOT the thread's current model, and NOT a **Pending Session**'s creation model: it changes nothing until the turn is accepted, and that acceptance consumes it. A steer, a turn folded into the running one and a command never consume it; a definite refusal keeps it, while an ambiguous submit (a timeout, a lost response) and a restart drop it, because the server may already have accepted it and a re-send would overwrite a peer. It is in-memory cola state, so a restart means re-picking — `/model` for the model, `/think` for a level-only intent — and the thread's own model remains the fact. A **Pending Session**'s model and `/think` are not this: they are stored with the session and survive a restart until creation. A pick never names another provider: the channel is a config fact (see **Provider Id**).
_Avoid_: Queued model, model override (that is OpenCode's per-prompt mirror), pending switch (nothing switches until a turn runs)

**Session**:
A single conversation thread with an AI backend, identified by the server's session id and `title` (the server is the single source of truth for identity, ADR-0007). A session has a directory (project) and an optional agent selection. One session maps to at most one Feishu thread at a time. A session created by a `task`/`subagent` tool call is a child session: parented to the session the call ran in, it stays absent from the Session Mapping (and has no Active Session) until it is explicitly taken over with `/sub attach`, after which it is mapped to its Chat/Topic like any other Session — the parent stays mapped alongside it. Until then its Permissions/Questions re-home to the parent's card, `/sub` is its read-only discovery surface, and no message is ever injected into it. The `task`/`subagent` call is a Tool Panel, not the session — one child session can be driven by several such calls over time (a resume passes the prior child session id).
_Avoid_: Chat, conversation, room
_UI label_: 会话 — the ONLY meaning of 「会话」 in cola's UI; the Feishu side is never called 会话 (see Chat/Topic UI labels). Resolves the old "why are so many sessions 本会话" ambiguity: cola marks only the Active Session and uses 聊天/话题 for the Feishu side.

**Chat**:
The Feishu top-level conversation (a group or p2p), identified by `chat_id` — the lobby of ADR-0007. A chat contains many Topics and may hold several Sessions directly (the lobby). Distinct from a Topic: a chat has no `thread_id`.
_Avoid_: Conversation, room, group
_UI label_: 聊天 (the Feishu-side container; a Feishu user's own term). Feishu's own UI calls the top-level thing a 会话, which is exactly the collision cola avoids — cola never uses 会话 for this.

**Topic**:
A Feishu thread inside a Chat, identified by `thread_id` (`omt_...`; called "话题" in the Feishu UI). A message is a topic message IFF it carries `thread_id`. A topic holds exactly one Session (or one Pending Session before that Session exists); the boundary that isolates one session from another. A topic is created around a message (its Topic Root) and is usually opened by cola with a seed card (Topic Anchor).
_UI label_: 话题.

**Topic Root**:
The message a Feishu topic is created around. For a cola-created topic (`/topic`, `/topic --adopt`) this is the bot's Topic Cover Card, sent to the main Chat at creation and then replied-in-thread; for a manually-created topic it is the user's message the topic was made on. Persisted as `topic_root`. Distinct from Topic Anchor: the Root is the thread's first message (outside/at the boundary of the topic), the Anchor is the first reply inside it (bot-typed). Never injected as prompt context (ADR-0023).
_Avoid_: Seed, anchor, topic message

**Topic Cover Card**:
The bot's card that is the Topic Root of a cola-created topic. Sent to the main Chat at creation so the chat-list topic entry shows the session brief (title, session id, project, branch, directory, agent, model) permanently, then replied-in-thread to open the topic. Being an interactive card, cola patches it in place when the session title changes — auto-generated after the first exchange (mid-turn, with a post-turn retry ladder) or set by `/name` (ADR-0023). When the card cannot be sent, the topic falls back to anchoring on the user's `/topic` command message instead.
_Avoid_: Cover message, topic stub, seed card

**Topic Anchor**:
The bot's confirmation message inside a topic, placed by `/topic` / `/topic --adopt` (the topic's first message) or by `/switch` / `/attach` inside an existing topic. Doubles as the reply target that keeps permission/question/external cards inside the topic (the create API rejects a `thread_id` as target). Persisted as `topic_anchor`. Distinct from Topic Root: the Anchor is inside the topic, the Root is the message the thread is built around. Never injected as prompt context (ADR-0023).
_Avoid_: Root, seed message, confirmation card

**Turn**:
A single user→assistant exchange inside a Session (one prompt plus its streamed card response) — spanning every **Execution** that belongs to it, including ones a **Wake** opened after the Backend went idle. cola's internal vocabulary is the English word "turn" (Turn Footer, ADR-0019); there is deliberately NO user-facing Chinese noun for it — the UI never labels individual turns. If one is ever needed, use 轮次/本轮. A submitted prompt is rendered to its true end on one unbounded path owned by the Turn's own task — there is no post-prompt hand-off, no inline/follow seam and no total budget (ADR-0074). A Turn is not complete while the **live runs** it left — Background Tasks or child agents — are still live: its card yields 等待后台任务 and the next shell/subagent completion **Wake** resumes it in place (ADR-0109) — a job-sourced task has no such Wake: its notice renders in place and the card settles when a later job list stops reporting it running (ADR-0118) — a restart/interrupt Wake (a genuine resumption) still continues the chain on a new card, while a Wake-less late tail resumes an open yielded card in place or lands on the neutral **Residual Card** (ADR-0074). The Session's live runs stay visible as the **Background Task Ledger** (ADR-0060).
_Avoid_: 对话 as a user-facing term for this (overloads "conversation"); 消息 (a single message, not a full exchange).

**Turn Record**:
The Session's durable fact about its current **Turn**: the user message it answers and the **Absorbed Supplement**s it took. It outlives the **Card** that showed the Turn, so a **Continue** click after a split, a new owner or a restart decides from the Turn, never from a card; a different anchor replaces it, and the same anchor (a split, a continuation, a Wake) keeps it.
_Avoid_: turn state, turn cache, card facts

**Execution** (执行):
The Backend's own unit of running work: one busy period of a Session, opened by an admitted input after idle and closed by the Backend's next idle boundary (ADR-0059). cola reads Executions; it never owns them — a **Turn** may span several, and a **Wake** opens one with no user message.
_Avoid_: run (cola's render/follow loops are also "runs"), turn (the card-level unit)

**Continue** (继续):
The one recovery action a **Card** whose **Turn** stopped without a result offers — an **Error**, an **Interrupted** step or **Lost contact**: cola submits a fixed synthetic prompt asking the model to resume from where it stopped, never the original question re-asked, so the Session's own history supplies the request (images included). It takes one bounded read pair first: a run that is still alive is **re-attached** instead of prompted, and a click whose anchor no longer names the Session's current **Turn** — or whose read cannot prove that it does — is refused with a toast. An **Absorbed Supplement** does not make the click stale; a user message that begins another Turn does (ADR-0120, ADR-0127). The continued card is marked 「↩️ 已继续」 and the new attempt renders on a card below it (ADR-0120). An **External Turn** rendered from another client has no cola prompt, so it offers no **Continue** — its promptless **Error** is excluded too (#568): the action resumes cola's own request, not someone else's run.
_Avoid_: Retry, re-run, re-ask (all imply asking the question again)

**Interrupted** (已中断):
A **Turn** stopped by an `aborted` step — an interrupt from another client, a declined permission, a dismissed question, or a run the server finalized as interrupted after a restart (ADR-0129) — as distinct from a failure: terminal, grey, no completion notice, and it offers **Continue**. A deliberate `/stop` is **Stopped**, never Interrupted (ADR-0120).
_Avoid_: aborted (the wire word), stopped, error

**Lost contact** (已失去联系):
cola's own failure to observe a **Session** — its status and transcript reads did not answer for the grace — as distinct from a **Turn** failing: terminal, grey, no completion notice, and it offers **Continue**, which re-attaches the card when the run turns out to still be alive (ADR-0120).
_Avoid_: error, failed run, offline

**Tool state unknown** (状态未知):
What a **Tool Panel** shows when its call never settled by the time its **Turn** ended: the call's fate cannot be known, so the panel says so and the card ends by the Turn's own facts — a ✅ **Card** may carry a 「⚠️ 状态未知」 panel. Distinct from 「⚠️ 状态待确认」, a **Background Task** row the reconciliation could not confirm (ADR-0120).
_Avoid_: stuck, orphaned (implementation words)

**Supplement** (补充消息):
A user message sent while cola itself owns its **Session**'s live **Execution** — the routing key is a **held in-flight guard**, the lease every in-process renderer takes for its window (a Turn, the follow, the external render loop, the Wake settle loop), never the run status, which can report live with no runner left to pick the message up (ADR-0109). cola does not start a competing Turn: it submits the message to the Backend, which merges it into the live Execution when one is still running, or starts a new Execution when it has already ended. On a client that assigns its own item ids (Codex), the item is attributed to cola through the submission pairing the read reports, so the message is never announced as an **External Message** while the turn it joined stays whoever started it (ADR-0092). A Supplement the Backend accepts is an **Absorbed Supplement** of that Turn. Either way the message lands below the live card, so it splits the **Card Chain** — the continuation card is its reply and carries a receipt line; there is no separate text acknowledgement. A message not covered by a held guard is not a Supplement: a card with no live renderer, including one whose Backend read still reports live, starts a new Turn, so the message always has a card that owns and settles it (the Backend still merges it when the run is genuinely live) — a failed Supplement's leftover card is exactly that shape (#1056). A Supplement whose steer fails never claims a merge — with a held guard the continuation carries the failure line, and with no writer the chain does not move and the failure is a plain notice. A message arriving while the session is idle — including a **Turn** waiting on **Background Tasks** — is not a Supplement: it starts a new Turn (ADR-0059). A command reply is NOT a Supplement either: cola deliberately leaves it as the newest message — unless the user runs `/card`, which explicitly pulls the live card back down.
_Avoid_: Follow-up, addition, queued message

**Absorbed Supplement**:
A **Supplement** the Backend accepted into a live **Turn**, recorded on that Turn's **Turn Record** by the id cola submitted. It is inside the Turn for every later freshness decision, even when the transcript places the ending assistant before it (that message started earlier but completed after the Supplement).
_Avoid_: merged message, queued message (both name the routing attempt, not the Turn's membership)

**Unreceived Message** (未被接收的消息):
A user message a **Turn** submitted but the Session never promoted into the Session Transcript — the Backend accepted it durably, yet no runner merged it, so nobody will answer it. The Turn's card ends 「⚠️ 这条消息未被接收」 and offers 「重新发起」 (interrupt, then resume, so the queued message is promoted when the new run starts); it never settles ✅ (ADR-0109). A card a cola restart reaped into this ending (ADR-0063) shows the same copy without the action — the click's fixture died with the process — so the user re-sends instead.
_Avoid_: Failed message, lost message (the submit succeeded — no run ever received it)

**Background Task** (后台任务):
Work the agent left running in the background — a backgrounded shell command, a subagent, or a **Background Job** (a Code Mode script, an image or a video) — that will **Wake** the Session when it finishes. One neutral row has two sources: a V2 tool part that records a completed call whose run is still running, or a running entry in V2's `experimental/job` list, read on the transcript read and merged when no tool part already names the run (ADR-0118). A job-sourced task is identified by its job id and its Wake retires it like any other; a later read whose list no longer reports it running retires it too (ADR-0118). The launch record never flips, so on the reads that already drive the ledger the shared **Runtime Reconciliation** corroborates each task against the server's runtime registries — for shell- and child-identified tasks only; a job-sourced task is discovered and retired by the transcript read itself (ADR-0118): a shell ends on a retained terminal record or a 404; a subagent absent from the active map is concluded by its own child transcript — a terminal finish ends it, a gone session loses it, anything else keeps its row `⚠️ 状态待确认`; and where no read can conclude, the waiting card's **Live-run Cleanup** lets the user end it by hand — because a completion record the dying process never wrote would otherwise leave the task live forever (#454, ADR-0065, ADR-0073). A failed job-list read is not that case: the last successfully read job rows stand unchanged (no marker), and the next successful read corroborates them (ADR-0118). It belongs to the Session, not to the Turn that started it: while one is live its Turn is not complete. A shell or subagent completion resumes the yielded card in place — the fixed entry and the resumed work both stay on the card the task lived on (the **Background Task Ledger**, ADR-0109) — unless the user moved on or the card already ended, when the newest chain continues with a continuation card (ADR-0059). A job-sourced task has no such resumption: its notice is ordinary late content rendered in place, and its wait ends when a later list stops reporting it running (ADR-0118). Its completion entry names the job's own work — an image/video's saved path from the notice itself, a Code Mode script's first line from its launch — not only its id.
_Avoid_: Job (that is the Backend's **Background Job**), task (the task tool call is the call, not the work), pending work

**Background Job** (后台作业):
One entry in OpenCode V2's `experimental/job` list — a backgrounded shell, subagent, Code Mode script (`codemode`), image or video generation — with a job id, owner session, status, start time, and the kind's own fields (a shell id and command, a child session and description, a path and model). It is the Backend's durable handle, not cola's row: a **Background Task** is the neutral work a job (or a tool part) names, and a **Child Job** is one whose owner session is a descendant. The list is read running-only with `descendants=true`; a completed job stops being reported running before its completion notice is consumed, so a successful read that no longer reports it running retires its task — the verdict is the read's, not the notice's consumption (ADR-0118).
_Avoid_: Background task (that is cola's neutral row), task (the OpenCode tool call), job queue

**Child Job** (子会话作业):
A **Background Job** whose owner session is a descendant of the session whose card reads it: a Code Mode script, image or video started inside a subagent's child session. It renders as its own **Background Task Ledger** row on the parent card, marked `↳ <subagent label>` (or `↳ 子会话` when no row names the child), so it is never mistaken for the parent's own work; it stays flat, never nested under the subagent's row (ADR-0118).
_Avoid_: Nested job, subagent job (a `subagent`-kind job is the subagent's own run, not a child job)

**Background Task Ledger** (后台任务账本):
The card-tail section that lists a **Session**'s **live runs** — a **Background Task** that outlived its **Turn** and a **Turn**-scoped **Agent Run** whose child is still working — with each row's type, bolded label (the command, the description, a Code Mode script's first line, a file path), start clock, and liveness: a shell or job row's elapsed, a subagent run's child activity (a child-only run with no Background Task uses the same activity line and retires on its child transcript's terminal evidence or a Live-run Cleanup, ADR-0105) — riding the newest card of its **Card Chain** like the **Todo Panel** and live **Tool Panel**s (ADR-0045/0060, widened by ADR-0106: the section gates on `reports_live_runs()`, so a child-only client such as Codex shows runs without a background concept). It renders as one folded-by-default collapsible panel whose title is the pinned count (`⏳ 后台任务（N）`, so the folded panel still says how many are running; a **Background Task** the **Runtime Reconciliation** could not confirm adds its own count, `⏳ 后台任务（2 · 1 待确认）`) and whose body is one row per run (`· shell：**npm run build** · 14:02 · 3m12s` / `· subagent：**review the diff** · 14:04 · shell 26s`): the type word (the run's tool token, `shell`/`subagent`, or the job's kind, `codemode`/`image`/`video`) plain, the label bolded — its own `&`/`*`/`_` neutered (`&` first) so they cannot break the bold span — the run's server `started_at` as local `HH:MM`, then — for a `shell` or job row — the bare elapsed (a shell's only liveness; a job's total runtime); a background `subagent` row renders its child's live activity in the live **Tool Panel**'s own vocabulary and format instead (`· shell 26s`, `· waiting 30s · 等待你的授权`; ADR-0054) and never a total elapsed, which the fragment's age would only restate — a fragment a row the reconciliation could not confirm does not show — then `· ⚠️ 状态待确认` when a reconciliation read could not confirm the row as running; no label or no start omits its part whole (`· shell · 14:02 · 0m05s`, `· shell：**npm run build**`, `· shell`, `· subagent：**review the diff** · 14:04`). A **Child Job** row appends `· ↳ <subagent label>` (or `· ↳ 子会话` when no row names the child) after its elapsed, so a descendant's work is never mistaken for the parent's; the transcript-derived rows keep their order and job rows follow them in start order (ADR-0118). A running `shell` row also carries its captured output window beneath it — the last lines of the record's last 4 KiB, labelled `截至于 HH:MM`, plus `仅最后 N 行 · 已截断` when the record held more, read on the shared **Runtime Reconciliation** cadence — omitted whole when the read fails, vanishes or answers nothing, never an empty panel posing as output (spec #588). The subagent's activity is gathered on the reads that already drive the ledger — one transcript light read per distinct child plus its pending-wait query, the same batch the live panel uses — and a child read that fails keeps the last successful fragment, its age still counting from the stored start rather than freezing or inventing one. Identity stays out of the live row (the completion entry's fold body keeps it), and a stable panel id keeps the reader's fold state across re-renders. A waiting card whose body carries any `· ⚠️ 状态待确认` row grows one 「清理待确认任务」 button below the panel — the wait's manual exit (**Live-run Cleanup**) — gone with the last unconfirmed row. The live list exists on exactly one card: a shell/subagent completion **Wake** resumes the yielded card in place, so the list and the entries stay on the card the runs lived on (ADR-0109); a child-only run that ends without a Wake is retired by its child transcript's evidence or a Live-run Cleanup; a job-sourced row has no resuming Wake — its completion notice renders in place as ordinary late content, and the row leaves the list on the first read whose job list no longer reports it running (ADR-0118); the handover to a newer card runs only when the chain actually moves — a new **Turn** taking over, a size overflow, a **Supplement**, or the continuation a restart/interrupt Wake or a late tail opens. A completed run leaves the list and becomes a fixed collapsible entry on the card it lived on — the mechanical completion line is its collapsed title, naming what the task's ending actually was: `🔔 shell 完成` / `🔔 subagent 完成` / `🔔 codemode 完成` / `🔔 image 完成` / `🔔 video 完成` for a Wake that reported completion, `已取消` / `失败` for the states the Wake itself reported, `结束` for a runtime-confirmed end whose Wake never came — a shell's registry verdict or a subagent's own terminal transcript — `已失联` for a record the runtime no longer knows (#454, ADR-0065/0073), and `🧹 shell 已清理：<命令>（人工）` / `🧹 subagent 已清理：<描述>（人工）` for the user's own **Live-run Cleanup**, all with `：<命令>` / `：<描述>` when named and bare otherwise — and identity and timing are the fold's body (no clock for a lost record), with a shell's 完成/取消/失败/结束 entry carrying the same bounded tail under it — `仅最后 N 行 · 已截断` when the capture held more, never the live row's `截至于 HH:MM` (the identity line already carries the run's own start and duration) — `输出已不可用` when the record cannot be read — while a 已失联 entry, a 🧹 cleanup and a subagent stay identity-only — so the ledger reads as history rather than noise, and a Wake continuation card carries only its 承接 line and the remaining live list. Made possible by the one carve-out of a yielded card's freeze: the ledger (and a quiet true end, see **Waiting on Background Work**) is the only content a card that stopped updating may still receive (ADR-0060) — its rows' rendered numbers (a shell row's elapsed, a subagent fragment's age) advancing at second granularity on the same existing reads, while a live card's ledger refreshes on whole minutes. Distinct from the **Todo Panel**, which is the plan's checklist, and from a **Tool Panel**, which records the call.
_Avoid_: Task list, job queue, progress panel

**Run Lifecycle** (运行生命周期):
The one owner of a **Session**'s runs — a **Background Task** or a child-only **Agent Run** — as one fact: which runs are live, and what ended each one. Its invariant is at most one **Task Ending** of each class (evidence, Live-run Cleanup, Wake) per run generation: a run is live when no durable ending resolves its **Task Run Id** and generation; a **Live-run Cleanup** says nothing about how the run ended, so a cleaned run's late **Wake** still records and shows its own ending (ADR-0080); and the client's own status is evidence toward a transition, never the definition of live (a run the client declared terminal stays in the read until its child transcript's evidence records the ending). Its durable tier is the **Chain Record**'s endings behind a narrow store interface; its volatile tier is this life's `retired` cache plus the `⚠️ 状态待确认` marker, committed only after the card write that carried the read was accepted (ADR-0072). The owner is capability-agnostic: the caller hands it the surface it may observe, and the `reports_live_runs` / `child_evidence` axes stay card and read-admission gates (ADR-0106). It owns the **ending**, not the entry: whether a completion entry has been shown stays with the **Task Ending**'s own shown bit and the **Rendered Cursor** (ADR-0080). ADR-0111 records the interface (`observe` / `evidence_waits` / `retire` / `live`) and its split from the `ServerLifecycle` attachment seam.
_Avoid_: Task manager, scheduler, attachment lifecycle (that is the server's, not a run's)

**Task Ending** (任务结局):
One run's endings as durable facts on the **Chain Record**, keyed by **Task Run Id** — a **Background Task** or a child-only **Agent Run**, whose child transcript's terminal item is an evidence ending (ADR-0105) — at most one ending per class: an evidence ending (a **Runtime Reconciliation** verdict, a shell the runtime no longer knows, a subagent's own terminal transcript), the user's **Live-run Cleanup**, or a **Wake** completion — each carrying its clock, the identity a run is re-synthesized from, and its entry's state. An ending is **owed** until a confirmed card write shows it (**shown**) or a saturation cap surrenders its entry (**surrendered** — the family's one ratified loss, under a prolonged carrier failure that would otherwise grow the sidecar without bound); only an owed ending is rendered, and only a record with no owed ending is evicted. Recorded when the ending is derived, never when a card write lands as the fact — a **Wake** completion's ending when its completion entry is committed to a card's render (as **owed**), its shown bit on the confirmation — so a restart does not re-derive it and an owed entry renders on the next card that can place it. Session-scoped: it outlives the record it was first written beside. Distinct from the **Rendered Cursor**, whose transcript frontier names no endings.
_Avoid_: Task status (that is liveness, not an ending), completion record (that is the **Wake**), rendered mark (the pre-ADR-0080 parallel key set)

**Task Run Id** (运行身份):
The stable identity of one run, and the key its **Task Ending**s are recorded under. An **Agent Run**'s key (`task_run_id`) is its **child id**; a report that names no child creates a call-keyed run keyed by its own call, and a later sighting fills `child_id` without moving `run_id`. A call id could not identify the runs one multi-child fact names, while a window that began at a `wait` would mint a different key from one including the launch (ADR-0080, amended; ADR-0105). A **Background Task**'s selection is unchanged: the id minted by the **first id-bearing fact that names the run** — the launch's call id, else a non-launch call's id (a report before its launch), else the shell/job/child id a **Wake** reports (ADR-0080, amended). A run cannot exist without one; an empty id is no id. Never re-minted: a later id is an alias of the same record. It identifies a **Background Task** when the run has one and an **Agent Run** when it does not (ADR-0080, ADR-0105). The record carries every id the run is known by, and every writer resolves before it mints — by an exact run id, else an exact **Wake** id already on a record, else the **newest** record naming any other id it holds (a resumed child's later launch supersedes the earlier one) — so the order the two sides arrive in cannot matter: one run keeps one record, however the run is named. Its type is `RunKey` (ADR-0111), the one identity the read model and the owner share.
_Avoid_: Call id (the launch's own id, one spelling), shell id / child id (the run's other names)

**Runtime**:
The one process an **Agent Client** attaches to or owns, and what `/restart-runtime` acts on: OpenCode's server (an **Owned Server**, a **Coexistent Server**, or the **Shared Service**), Codex's **app-server daemon**, and an **ACP Agent Client**'s spawned **ACP Agent** process. It is the neutral noun that lets one command answer for every client without naming a provider. Distinct from the **Backend** (the provider — OpenCode, Codex), the **Agent Client** (the configured instance), and an **agent** (what `/agent` selects inside a session).
_Avoid_: server (that is OpenCode's concrete form — Codex's daemon is shared and not cola's), backend (that is the provider), agent (that is the in-session selection)

**Runtime Reconciliation**:
The step that corroborates a **Session**'s live **Background Tasks** against the server's runtime registries with positive evidence only: a shell ends on a retained terminal record or a 404, a subagent absent from the active map is concluded by its own child transcript — a terminal finish with its completion stamp ends it, a gone session loses it, anything else keeps its row `⚠️ 状态待确认`. One shared step serves Session Sync, the Turn's drain and the follow/settle loop on the transcript read each already made: one verdict per Session per 30 s across every caller, zero requests when the read lists no live task, and a failed or timed-out read changes nothing — no verdict, no retirement, no settle. It covers shell- and child-identified tasks only: a job-sourced **Background Task** is discovered and retired by the transcript read's job list instead (ADR-0118). A retirement leaves one completion entry, exactly once per **Task Run Id** — since ADR-0080 the durable **Task Ending** is the record and its own shown fact is the gate, with the process-local overlay kept only as this life's cache — on the card that observed it, or on a later card the ending is still owed to (a refused carrier leaves it owed rather than unshown), the mid-turn live card included; the residue no evidence can conclude is the **Live-run Cleanup**'s to end (ADR-0065, ADR-0073, ADR-0080).
_Avoid_: Poller, health check (it corroborates the ledger, it never intervenes)

**Wake** (唤醒):
A Backend-generated message (V2 `synthetic`) that resumes a Session with no user message: a **Background Task** finishing, a subagent completing, the server continuing after an interruption or restart. cola renders a shell/subagent completion Wake by resuming the yielded card in place (ADR-0109) — the completion entry, the resumed work and the eventual ✅ on the same card, no new card and no 承接 line — while a Wake with no yielded card to resume keeps the **Card Chain** continuation — a new card below the user's message, which is also the notification — but only when it is a genuine resumption (a restart/interrupt Wake, or a shell/subagent completion on a card past its wait). A Wake-less content diff is not a resumption: it never opens an 「🔔 已恢复执行」 continuation, resuming an open yielded card in place or rendering on the neutral **Residual Card** when the chain's card is past its wait (ADR-0074). Either way it renders only while the Session is the thread's **Active Session** and cola holds its card chain: its newest user message is a **Cola-Authored Message**, or the chain is an **External Message** follow's yielded card, served by the same Wake pass (ADR-0059's 2026-10-08 amendment). A Wake that lands while the Session is not active renders nothing during the absence; when the Session becomes active again, Session Sync's Wake pass renders it on the newest chain as a continuation card, exactly once (later passes must not re-post it). A shell or subagent completion leaves one mechanical **Background Task Ledger** entry at the Wake's own time (`🔔 shell 完成：<命令>` / `🔔 subagent 完成：<描述>` / `🔔 codemode 完成：<label>` / `🔔 image 完成：<label>` / `🔔 video 完成：<label>` as its collapsed title, clipped to a short line and bare when neither the notice, the launch nor the run's durable identity names one — a job's notice names an image/video's saved path, and a Code Mode script's first line comes from its launch), so the completion never depends on the model narrating it; a job's notice is not a genuine resumption (its source is the kind's own marker, `codemode` / `generate_image` / `generate_video`), so an open yielded card renders it in place as late content with no 承接 line; a Wake that opened a continuation card is announced by its 承接 line instead, each Wake is marked once, and a Wake completing a run whose evidence termination a card already recorded adds no second entry — the run renders one record, however late its Wake lands, because the Wake completion and the evidence ending are one run's **Task Ending**s rather than two key spaces (issue #659, ADR-0080).
_Avoid_: Notification, callback (both mean other things here), resume

**Residual Card** (残留更新卡):
The one neutral continuation **Card** cola posts when content lands on a chain past its wait with no **Wake** behind it — the Backend wrote a part after the run already reported idle. It opens with the neutral receipt 「📄 还有更新」, never 「🔔 已恢复执行」, because nothing resumed; it is bounded to one per request by the chain's own marker and logs a warning. A defensive floor, not a normal path — the same-snapshot ending rule (ADR-0074) makes it near-unreachable — and it exists so a late-but-real part is never dropped and never mislabelled.
_Avoid_: Late tail (the event, not the Card), orphan card, residual message

**Thread** (legacy name for Topic):
A Feishu topic, identified by `thread_id` (`omt_...`). Retained in code as `ThreadKey { chat_id, thread_id }`; the glossary now calls the Feishu side Chat/Topic, and 话题 for topics in the UI. See Topic.

**Active Session**:
The single session of a chat/topic that messages route to and that Session Sync follows. At most one per ThreadKey at a time (the SessionStore's first entry); `/switch` promotes a session to active, and so does a **Pending Session**'s materialisation. A conversation with a Pending Session has NO Active Session until that first prompt materialises it.
_Avoid_: Current session, latest session, selected session

**Session Mapping**:
Cola's record of which Sessions a Chat or Topic has activated, and which one is its Active Session. Established when a Session is opened or adopted for a conversation and remembered across restarts; distinct from the Session itself, whose identity lives on the Backend (ADR-0007), and from the server's session list, which is Backend state rather than cola's. A Pending Session is stored beside the mapping, not in it — it is not a Session.
_Avoid_: Session list, session store, mapping table

**Session Transcript**:
The normalized read of one Session's messages and parts, produced by the Backend and consumed by the Bridge and the Platform: message identity, role, server time, model identity, token usage and a message's recorded failure are typed, while tool payloads stay opaque content. One Transcript serves rendering, Session Sync and the Session Snapshot, and a message's identity and its server time travel together, so a Turn's anchor is one fact rather than two independently derived ones. An Execution's idle boundary and a Wake are typed facts here too, so the Bridge never re-derives them from timestamps (ADR-0059). A Turn's failure is read from its assistant messages here (the Backend records it on the message), so completion observation is one read.
_Avoid_: Message list, history, message log

**Compaction** (压缩):
The act of summarizing a **Session**'s older conversation to free its context window, and one occurrence of it: a generation-neutral fact on the **Session Transcript** carrying how it ended (in flight / completed / failed), why it ran (automatic, when the window fills, or manual, when the user asks), the summary it produced, and the usage of its own request. It is not a **Turn**: it answers no prompt, is never a Turn anchor, and it may happen between Turns while the Session is idle. cola reads it and never owns it — a compaction is the Backend's decision. It is a **Session**-scoped fact rather than a Turn's, so one that precedes a Turn's anchor still belongs to that Turn's card. It is renderable content — a newly delivered compaction holds a card's settlement exactly as a new text part does — and its delivery is tracked by the **Rendered Cursor** like any other frontier fact, so a card shows each compaction once under ADR-0082's exactly-once rules — the chain's **Rendered Cursor** plus the Session's durable `delivered` bound, whose amendments name bounded replay cases such as a busy-follow static lead, a takeover-lost landing, a successful stage-evicted landing, an unplaceable bound and the one-time migration — and the split/restart case where a terminal revision arrives after a confirmed `running` one is tracked in #1049. It renders as an entry on the live card body's **Timeline**: an in-flight one a live row that updates in place when it ends (a partial summary is never readable — the Backend publishes the text only at the end), a completed one a folded panel naming its reason, summary and usage, a failed one a visible failure row with the Backend's error — never a silent vanish. The recent conversation it keeps verbatim beside the summary is never rendered: it is history the reader already has. On the older **Generation** the summary is stated on a separate assistant message instead; that message is the compaction's summary and not an answer of its Turn — it never carries the Turn's context figure, and a compaction alone never answers a Turn.
_UI label_: 已压缩上下文
_Avoid_: Checkpoint (V2's implementation mechanism for the same act, not the domain term), summarization, pruning (removed in V2), context reset/clear (it is a lossy rewrite, not a discard)

**Cola-Authored Message**:
A user message cola itself submitted to the Backend on behalf of a Feishu Chat/Topic, as opposed to an External Message. Its authorship is answered by the attached **Agent Client** through one seam (`Backend::is_cola_authored`, ADR-0092): on OpenCode the message carries the `msg_cola_…` id cola chose at send time, while a client that assigns its own ids — Codex — reports the turns cola started from a durable, client-scoped record that survives a cola restart. The bridge never decides authorship from the id's shape.
_Avoid_: Outbound message, own prompt (a prompt is the send action, not the stored message)

**External Message**:
A user message in a Session that cola did NOT author — someone posted it from another Shared Store client (OpenChamber, the CLI). Surfaced to Feishu by **Session Sync**, which follows only the Active Session (ADR-0017). The opposite of a Cola-Authored Message.
_Avoid_: Foreign message, out-of-band message

**Sync Watermark**:
Session Sync's per-session record of the newest user message it has already accounted for: anything newer that is not a Cola-Authored Message is an External Message and triggers a notification. Advances past both cola-authored and external messages; cleared when a session stops being the Active Session so a later `/switch` back re-baselines silently. Owned by Session Sync alone — the prompt path no longer records it (formerly called the "baseline"). A **Wake** never moves it: it accounts user messages only.
_Avoid_: Baseline (the old name; it implied the prompt path owned it)

**Wake Watermark**:
The durable per-session record of the newest **Wake** whose completion a card
has already announced — its identity and server time — advanced only after the
card write that carried the announcement succeeds. **Session Sync**'s
post-restart continuation reads it: a Wake at or below the watermark is never
re-announced, only a strictly newer one continues (with the content probe still
required). It serves a chain with no durable **Chain Record** alone: a recorded
chain's Wake belongs to the **Rendered Cursor**'s projection (or, cursorless,
to the reap's fallback), and the projection's confirmed create drains the same
watermark, so a Wake a successor rendered is never re-posted either (ADR-0071).
Synthetic retirement entries — a runtime/child-evidence ending, the user's
**Live-run Cleanup** — are not Wakes: since ADR-0080 they keep exactly-once through their
own **Task Ending**'s shown fact and never advance this mark (ADR-0073,
ADR-0080). Distinct from
the **Sync Watermark**, which accounts user messages, lives in memory, and is
never moved by a Wake (ADR-0061). One section of the **Chain Record** since
ADR-0069.
_Avoid_: Sync Watermark (the user-message-scoped one), announced set (the
in-memory per-chain predecessor)

**Chain Record**:
The one durable record a **Session** has about its **Card Chain**, owned by the
Chain Record module and persisted as one sidecar (`chain_records.json`) with
sections of distinct lifetimes: the **live card record** (the live card's
identity, its **Turn**'s anchor, the Session's directory, the chain's durable
reply target — the Feishu message its cards reply under, never an OpenCode
message id — the chain's **Rendered Cursor**, plus the per-process
reconciliation marks) — written, or re-pointed to a successor, when a card
becomes the Session's live card, and released only when its card reaches a
terminal ending whose write is confirmed (delivered or permanently refused;
ADR-0063, ADR-0067) or when a successor collect cannot carry the
record (the successor settled, or has no armed anchor) — the **Turn Record**
(session-scoped: the current **Turn**'s anchor and its **Absorbed Supplement**s,
outliving the live-card record; ADR-0127) — the **Wake
Watermark** (monotonic, never removed; ADR-0061), and the **Task Ending**s
(session-scoped, one record per **Task Run Id** with its shown facts, outliving
the record it was written beside; ADR-0080). A missing or corrupt
file reads as empty; the file itself is kept even when every section is empty,
because its presence is the one-time migration marker from the pre-ADR-0069
`live_cards.json` / `wake_watermarks.json` sidecars. **Session Sync**'s reap
reconciles its records against the Session's own reads: a card a cola restart
orphaned stops looking live — settled in place, or projected onto a successor
from its **Rendered Cursor** (ADR-0071).
_Avoid_: Live Card record (the pre-module name for the records section alone),
store, mapping (the Session Mapping is the Chat/Topic side)

**Chain Generation**:
The in-memory monotonic version of a **Session**'s tracked card identity,
bumped whenever its **Chain Record** is re-pointed onto a different card (a
track onto a new card, a **Turn**'s takeover, a projection's re-point) and
carried across a re-track of the same card. A reconcile decision captures it
together with the record read it decided from, and a **Keyed Submission**
carries it as the first half of its ordering key; a fresh process life (and so
a record loaded from disk) starts at zero. Never persisted — a process-local
ordering fact needs no durable format (ADR-0072).
_Avoid_: cursor (that is the **Rendered Cursor**, the render frontier),
chain id (the card session's process-local id), **Generation** (the
OpenCode protocol era, ADR-0055)

**Rendered Cursor**:
The durable frontier of what a **Card Chain** has confirmed rendered: the
newest delivered text/reasoning part (its message identity, part position,
kind, server start and delivered character extent) plus the set of tool call
ids whose newest delivered state was `running`. Position and identity only —
never content. A field of the **Chain Record**'s records section, advanced
only by a confirmed card write (a PATCH `Ok`, a create `Ok`, or a **Pending
Card Update** the drain delivers later) and released with the record; a split's
re-point carries it and a new **Turn** never clears it. `None` means
cursorless — an older release's record, or a chain whose first confirmed write
has not landed — and keeps the existing fallback behavior. **Session Sync**'s
reap projects the delta after the cursor onto a successor: a still-live run is
adopted and followed, a chain waiting on **Background Tasks** is projected even
with nothing missed — the wait keeps a live card, and the completion **Wake**
resumes that successor in place (ADR-0071) — a run that ended
while cola was down shows its missed tail together with its true ending, and
the message takeover seeds the same delta onto the fresh Turn's card (ADR-0071).
_Avoid_: Render watermark (the name of the option ADR-0071 reopened), **Sync
Watermark** (user messages), **Wake Watermark** (Wakes)

**Timeline**:
The ordered entries one card body is built from, and the one owner of where an entry lands: the live text/reasoning/tool entries in the read's placement order (part order before a message's first tool call, the render-order fallback after it for untimed parts, and the read floor across messages), the **Interaction Receipt** cuts and their staircase, the per-message and per-read floors (which count earlier messages' pinned tails), the live-slice boundary, the sealed-entry set, and the identity (`seq`) an entry keeps when a live **Tool Panel** settles into it. A walk places transcript parts into it through a message scope, so the floor protocol has no caller-side half to forget; a synthetic entry (a receipt, a compaction row, a ledger entry, the External Message's lead, a bot-authored notice) enters through its own admission, keyed at its server time, at a key the caller already holds (a resolved click's reserved receipt key), at a derived key just before the work it introduces (a Wake line uses `created_ms - 1`), or at the minted order — the compaction row takes the **Interaction Receipt** cut for its message time, none takes the read floor, its key never doubles as a display clock (a ledger entry shows its own finish time, a compaction shows none), and a row carrying a merge identity updates in place (the split/restart case is #1049). It is handed a read order and part facts, never a `SessionTranscript`. Not a **Card Chain** and not a card: a card body may be one continuation slice of the chain, and the chain's durable frontier is the **Rendered Cursor**.
_Avoid_: entry list (it is ordered, and the ordering rule is the point), element list (that is the Feishu card JSON).

**Placement**:
The value a **Timeline** walk produces for one transcript part: the entry key it sorts at, the merge identity that keeps a later chunk in the same entry, the server clock it carries (rendered only by the kinds that show a clock), the floor it was placed under and the entry kind its part expects. It is an owned, non-cloneable token a push consumes, so a caller no longer passes a bare `i64` order key beside a bare `i64` display time. Distinct from a **Tail Placement** and from a **Rendered Cursor** position: a Placement says where transcript content goes on the body being built; the Cursor says how far a delivered body has got.
_Avoid_: key (one field of it), order (a field, and the name of the rule), slot (a physical position, not the identity-bearing value).

**Tail Placement**:
The non-pushable counterpart a live **Tool Panel** keeps while it rides the card tail: the key, display clock, merge identity, pin-time floor, the message's identity and created time, the call id and the pinned `seq`. A later real start time replaces its key (ADR-0045), clamped by the pin-time floor; at settle it is re-floored by the current **Interaction Receipt** cut, the current read floor for its message and the keys of the pinned tails that precede it in its own message, then seated into the **Timeline** with the `seq` it was pinned with — at that floor, but capped at the minimum key among the entries that follow it in read order at or above the floor, while a following entry at a lower key stays put and the panel lands after it (the exact rule is in #1040). Distinct from a **Placement**, which is the linear push token and dies with its message scope.
_Avoid_: live tool (that is the panel, not its position), reservation (that is a click's receipt key).

**Session Sync** (会话同步):
The Bridge flow that keeps a thread's **Active Session**'s card chain current without a user message: it notifies **External Messages**, refreshes a waiting card's ledger and renders **Wakes** — resuming a yielded card in place for a shell/subagent completion, a continuation card for a genuine restart/interrupt resumption, and the neutral **Residual Card** for a Wake-less late tail (ADR-0074) — and catches content its card missed (ADR-0059, ADR-0109). The successor of the external-message sync; still scoped to the thread's active Session (ADR-0017).
_Avoid_: External poller (the old name), background watcher

**Project**:
A working directory on the filesystem where OpenCode operates. A property of a session, not of the bot. A conversation's current project is the directory of its Pending Session when it has one, otherwise of its active session (derived, never stored separately); `/new` and the bare `/topic` form inherit it and fall back to the default directory only when the conversation has neither. Sessions created outside a conversation still carry their own directory.
_Avoid_: Workspace, repo

**Gone Directory**:
A **Project** path that is definitively absent: `metadata` answers NotFound, or the path exists but is no longer a directory. Any other error — permission denied, a transient I/O failure, a loop — is **unknown**, never gone, and is treated as live so a filesystem hiccup can never delete a user's mapping. A **Session Mapping** or **Pending Session** can point at one after a worktree is removed, a mount disappears or a temp directory is deleted; cola keeps the record until the user removes it, which `/dir clean` does for every such reference in one command.
_Avoid_: Vanished directory (`vanished` already names an **Interaction Block** that left the server's pending list), dead directory (fine in code, not a term)

**Worktree**:
A second checkout of the same git repository, created from Feishu by the `/topic --worktree` / `/new --worktree` flags under `[worktree] root` (default `.worktrees`, relative to the **Project**'s primary checkout) on the branch named by `--branch` (a repository-style `<type>/<slug>` such as `feat/fix-login` is fine; no fixed `wt/` prefix; the directory is the branch's last segment). Not a Session concept: a worktree Session is an ordinary Session whose directory is the checkout. Creation is **lazy** (ADR-0095): the command records a **Pending Session** plus a checkout intent whose base is resolved to a SHA, the pending's directory stays the **source** for `/cat`/`/diff`/`/dir`, and the first message creates the checkout and then the Session inside it — an abandoned pending creates nothing, and nothing is ever moved (ADR-0095). The **title** (`--name`, any language) and the **branch** (`--branch`, ASCII; derived from an ASCII title or a date token) are separate; choose the delivery branch shape up front or rename it at push time, and the directory keeps the last segment. cola detects a linked worktree by `--git-dir` differing from `--git-common-dir` and marks it 🌲 on the **Turn Footer** (ADR-0019, #433); it creates worktrees but never removes them, and a removed one is simply a missing directory.
_Avoid_: Workspace (OpenCode's own word for the same thing), sandbox, checkout (true of a worktree, but it also names `git checkout`)

**Recent Directories** (「最近目录」):
Directories of the most recently active root sessions in the **Shared Store**'s bounded recent window (the newest 200 roots, ADR-0137), deduplicated by directory and sorted by last activity, unioned with the directories cola has mapped (most recently mapped first) and the conversation's current directory. The union keeps a mapped directory on the card after the server drops its last session — deletion or archival — and after a Pending Session declares one no server session exists for yet; an old unmapped directory with no session in the recent window is absent, with the **Directory Browser** and `/dir <path>` as escape hatches (ADR-0052, ADR-0137). A bare `/dir` (no argument) presents them as a picker card whose rows offer one-tap re-rooting into the current conversation or opening a new Topic for that directory (ADR-0025); when there are more directories than one page holds, a keyword search over the paths narrows the union locally, and the rows paginate six per page with the active keyword and page surviving every rebuild (ADR-0052). Hitting the recent-200 window boundary uses neutral wording and a last-page hint, not the warning-style truncation notice (which stays for an incomplete read). Its 「📁 浏览目录」 button opens the **Directory Browser** card for a directory the union does not carry (ADR-0078). The card does not stat its rows: a row whose directory is a **Gone Directory** still appears, unmarked, and picking it answers with the gone-directory notice instead of declaring a Pending Session. `/dir clean` (text; `/dir clean --yes` applies) removes cola's mappings and Pendings whose directory is a Gone Directory, reference-only: it collects each removed Session's waiting card, patches a removed Pending's topic cover, and deletes nothing on disk and no server Session.
_Avoid_: Recently opened folders, folder history, recent projects

**Directory Browser** (「浏览目录」):
The `/dir` filesystem drill-down card (ADR-0078, ADR-0083), opened in place from the Recent Directories card's 「📁 浏览目录」 button: a clickable breadcrumb (🏠 / ⬆ 上一级 / the path's tail segments), the current-directory action row (切换到这里 / 建话题), a path-and-filter form, one page of children — **directories first**, each a full-width drill-down button, repos (children holding a `.git` entry) floated first and 📦-marked, dot-entries behind the 显示隐藏 toggle, then **files** (📄, each labelled with its size) — and a 「← 最近目录」 button back to the Recent Directories card. Rows descend; selection acts on the directory you are standing in, while a file row opens the **File Viewer** in place. Entirely stateless: the browsed directory, the hidden toggle, the child filter and the page round-trip through every button payload. It reaches only paths that exist — a target that is missing clamps to its nearest existing ancestor with a notice. It has **no path boundary** (#670); one is deferred to #673, so it may reach any path the cola process can read — the same **Path Scope** a **File Viewer** reads on.
_UI label_: 📁 浏览目录 — the entry button; the card header reads 📁 浏览目录.
_Avoid_: File picker, folder explorer, /browse (it is not a command)

**File Viewer** (文件查看):
The card a file's content is read into, opened in place from a **Directory Browser** file row or freshly by the `/cat <path>` **Command** (ADR-0083). A member of the **Command** card family — a standalone message that joins no **Card Chain**, never enters the **Chain Record** and is never reaped — so a conversation accumulates viewers instead of losing them. It **names the file it shows** (path, size, type). Its content is a fenced code block with a language hint where the file reads as text (paged by lines), a markdown table where the file is delimited text, an embedded image where Feishu can embed it (ADR-0076's path and its content-hash upload cache), a **Rich Text Message** where the card structurally cannot hold the preview, and a **File Message** for any other binary and for the whole bytes. It carries 「🔄 重新读取」 (re-read and update in place, the overflow message included), 「← 返回目录」 when it replaced a browse card — round-tripping that card's state — and 「📂 所在目录」 otherwise; a `write`/`edit` **Tool Panel** reaches it through 「📂 打开」 built from the call's structured path. Distinct from the platform's own 在线预览, which cola does not control and must not promise.
_Avoid_: File preview, viewer card, /cat card (the command is `/cat`; the thing is a File Viewer)

**Path Scope** (路径作用域):
How a user-supplied path resolves on the Host machine: relative to the **Session**'s directory (the conversation's current **Project** while the **Session** is still **Pending**), `~` expanded, absolute paths passed through (ADR-0083). It is a **privacy hint, not a security control** — the **Directory Browser** has always had the same reach, and a sound boundary needs fd-relative traversal (#673). The **Access List** gates who may act; the readers of a card are gated not at all.
_Avoid_: Browse root, sandbox, jail, allowed paths (each claims a boundary this is not)

**Terminal Command** (终端命令):
One shell command the **Host** runs on the Host machine from Feishu without the model in the loop: a single child process, one `sh -c`, its cwd on the **Path Scope**'s base, its output going straight into a **Terminal Log** (ADR-0086). Entered as the `/run <cmd>` **Command**, or by a message whose first character is `!` followed by non-empty text — `!` is a message prefix, not a **Command**. One-shot by design: no `cd`/`export` state carries between commands, and its output never enters the Session Transcript. It is live while its **process group** has members, not while `sh` is alive, so a command that backgrounds a child keeps the chat claimed. Line-oriented, never screen-oriented: there is no pseudo-terminal, so a full-screen program either fails fast or — when cola itself owns a controlling terminal — is stopped by that terminal's job control, never half-rendered.
_Avoid_: Shell command (that is the Backend's `shell`/`bash` **Built-in Tool**), execution (the Backend's own unit), bash (one shell, not the concept), terminal session (there is no session)

**Terminal Card** (终端命令卡):
The **Command** card rendering one **Terminal Command** (ADR-0086), posted as a reply to the command message: a header naming the resolved cwd and the command, a live tail of the newest output lines while it runs, and on settle the exit code and elapsed time. A member of the *command card* family like the **File Viewer** — standalone, joins no **Card Chain**, never written to the **Chain Record**, never deleted by the reaper. It carries 「⏹ 终止」 while the run is live, 「继续」 joins it at the cap, and 「↻ 重跑」, 「📄 完整输出」 and 「问 AI」 enable once it settles — staying usable on a run the sweep marked lost, which is what keeps a restart from being collateral damage to the buttons. Its identity is durable through a **Terminal Run Record**, which is how a restart can still find it to mark it 已失去跟踪; that wording is load-bearing (a supervised cola's restart takes the child with it, a hand-launched one's does not), and a persisted process id is never signalled. Every button carries the run id it was rendered for, so a redelivered click is refused as stale instead of re-running a command the claim has already released. Its message id is the one thing that moves while it runs: bare `/run` reposts the card at the newest position, re-points the run at it, and freezes the superseded card as 已下移 with no controls (ADR-0086's 2026-10-21 amendment) — the Terminal family's `/card`.
_Avoid_: Terminal panel, console card, output card

**Terminal Run Record** (终端运行记录):
The one small durable file behind a **Terminal Command** (ADR-0086), one per **Chat**/**Topic**: the run id, the **Terminal Card**'s message id and chat, the **Terminal Log** path, the command, the cwd, the timeout, the process ids and the run's state (`running` / `settled` / `lost`). The launch order is `card → record → spawn → record completed`: the card is sent first in 「启动中」, the record carries its id, and only then does the child run — so no child can run nameless, and the one crash window that remains leaves nothing running. A bare `/run` pull rewrites the card id while the run is live, so a restart repairs the card the run actually ended on; the superseded one is frozen instead. Marked settled when it settles, and kept until the next run in that chat replaces it — the retention is what lets a stale button be refused and lets 「↻ 重跑」/「📄 完整输出」 still know their data after a restart. It is not a ledger: no liveness model, no takeover, no re-adoption of a lost run; its whole job is to let the next cola start find a card it can no longer track and settle it honestly.
_Avoid_: Run state, task record (that is the backend-owned **Background Task**), history

**Terminal Log** (终端日志):
The file a **Terminal Command**'s merged stdout and stderr are written to directly — `~/.cola/terminal/<id>.log` — which the **Terminal Card** tails and 「📄 完整输出」 delivers (ADR-0086). Distinct from cola's **application log** (`cola-YYYY-MM-DD.log`, swept by `[bridge] log_days`): it is command output, which is where credentials leak, so the run is stopped at a 29 MB **observed** threshold (a fast producer can overshoot it before the probe sees the size), delivery truncates at the platform's 30 MB cap, and the file is swept by age rather than kept.
_Avoid_: Log (unqualified — it collides with the application log), output buffer, console log

**Rich Text Message** (富文本消息):
The Feishu `post` message carrying an `md` tag that cola posts when a card structurally cannot hold a preview — past the element budget, the five-table cap or the 49-row table cap (ADR-0083). CommonMark 0.31 + GFM: headings, lists, footnotes, fenced code blocks and tables, and it is **reported** to carry none of the card's element and table caps — a claim the research marks unverified, so a failure degrades to a **File Message** (ADR-0083, decisions 5 and 6). The same 30 KB body cap as a card, and editable in place under the platform's own edit limit. It is not a **Card** — no buttons, no interactivity — and not a general overflow lane for size alone: the one size-triggered exception is a **Permission** whose target passes the **Permission Display Budget** or whose rendered body passes the single-element ceiling, which rides it as a **Companion Message** (ADR-0102). Contrast a **File Message**, which carries the whole bytes.
_UI label_: none — it renders as an ordinary chat message.
_Avoid_: post message (that is the platform's `msg_type`), markdown message, format message

**Provider Id**:
The key an **Agent Client**'s configuration gives an endpoint **channel**, and nothing about what models exist behind it. For Codex it is `[model_providers.<id>]`'s `<id>`, whose entry carries `name`, `base_url`, `wire_api` and credentials (`experimental_bearer_token`, `env_key`, `http_headers`, `query_params`, `requires_openai_auth`) — there is no `models` field, and `GET <base_url>/models` is an optional endpoint, not a declaration (the measured `opencode-go` answers 403). OpenCode's `GET /provider` does return a provider → model tree, but that is the server's **Catalog** organised by provider, not a list the provider supplied. On Codex a provider is a **config fact**: the daemon runs exactly one per process — `config.toml`'s top-level `model_provider` (`openai` when it names none) — and changing it is an edit to `$CODEX_HOME/config.toml` plus a daemon restart, never a pick, a request field or a creation parameter (#930). `thread/start` and `thread/fork` therefore carry no `modelProvider`, `/new` and `/fork` never change the channel, and a live thread's provider never changes. cola only *reads* the fact: it spells a **Model Surface** ref as `<provider>/<model>` (the neutral `codex/<id>` only when the channel cannot be determined) and refuses a typed ref naming another provider once the channel is determinable. OpenCode's is a per-prompt fact, which is why the two **Agent Client**s reach it by different means.
_Avoid_: Provider (bare, when the model is meant), provider's model list, channel tree

**Model Id**:
The string a request carries as `"model"`, sent to the provider **verbatim**; its meaning is the provider's. Only a **Catalog** entry carries metadata the **Agent Client** knows (Codex holds display name, supported reasoning efforts and context window for its eight ids); an id outside the catalog — `deepseek-v4-pro` through a `[model_providers.deepseek]` channel — is sent unvalidated, so a typo surfaces as the provider's own error on the next turn rather than as a picker rejection. `provider/model` is the spelling a pick records and a card shows, with the provider the **current channel**; the neutral `codex` bucket is only the fallback when that channel is unknown (it names no channel), never a selectable provider of its own (#930).
_Avoid_: Model (the run's identity is provider + id + **Variant**), model name

**Catalog**:
An **Agent Client**'s built-in list of model ids: Codex's `model/list` (eight entries compiled into the CLI, no provider field on any entry) and OpenCode's models.dev snapshot. A catalog is **global and belongs to no provider** — an id from it may run through whichever provider a thread or prompt names — so cola renders it as its own group, never under the current provider. It is also not everything selectable: the config default, a provider's probed `/models` ids and a hand-typed id sit beside it on Codex, as `provider.<id>.models` sits beside OpenCode's snapshot.
_Avoid_: Model list, the provider's catalog (the catalog is the Agent Client's)

**Model Surface** (`ModelSurface`):
What an **Agent Client** declares for `/model`, and where each axis may change: the running selection (`current`) plus a list of `ModelScope`s, each with a title, a `ChangeScope` (`ThisTurn` / `NewThread`), a `PickKind` (`Model` / `DrillDown` — a pick's behaviour, independent of the scope's name), its options, an optional note and an optional hand-write hint. The bridge renders scopes and assumes no shape: OpenCode maps its provider → model tree onto two levels (visually unchanged), while Codex declares a **single** `ThisTurn` `model` scope (titled 「模型」 — the pick is a one-shot **Pending Model**, never a switch of the running pair) whose options are the built-in catalog, the config default and the current channel's `/models` ids, and whose values and hand-write hint are `<provider>/<model>` (the neutral `codex/<id>` only when the channel is unknown). There is no provider scope, pair row or drill on Codex: its note states once that a provider is a **config fact** — edit `model_provider` in the daemon's `config.toml` and restart it (#930). `[profiles.*]` is not a source: Codex 0.134+ does not read it. A further client only has to answer this description, and a scope with no options renders its note and hint, never an empty button group.
_Avoid_: Model card (that is the rendering), model picker (the card component), provider tree (OpenCode's projection of its catalog, not a domain fact)

**Session Config Option**:
One agent-declared select or boolean setting for an ACP **Session** (ACP's `configOptions`, such as a model parameter, speed or reasoning level), changed by `session/set_config_option` and updated by `config_option_update`. Model-category options map to `/model`, mode-category options and legacy modes map to `/agent`, and the rest ride the generic `/settings` + **Session Card** surface (ADR-0147).
_Avoid_: Thread Settings (that is Codex's server-owned thread state), Model Surface (that is the model picker)

**Variant**:
A model-declared reasoning-effort setting (e.g. "low"/"high"/"minimal"), selectable per session via the `/think` command. Each model declares its own variant set — there is no universal scale across models — and "unset" means the server's default for that model. Selecting a model that doesn't declare the current session's variant clears it. How it reaches the backend is generation-specific: V1 sends `PromptInput.variant` per prompt, while V2 carries it inside the session's durable model ref (a session switch, not a prompt field). The user-facing label on cards is "思考等级"/thinking; "variant" is the backend protocol term, never a command name.
_Avoid_: Thinking level as the domain term (it's the presentation label); calling the command `/variant`

**Skill Token**:
The `#<id>` (or `/skill <id>`) token a Feishu message carries, before any resolution. A `#` opens a token only at a **left boundary** — absent, or a character outside `[A-Za-z0-9-#]` — and only when the `[A-Za-z0-9-]` run right after it starts with an ASCII letter, so `#644`, `# 标题`, `C#caveman` and `##foreman` are prose and cost no skill-list read. The right side is free-ending: the run stops at the first non-id character, so `#implement-spec,` and `用#caveman试试` still name their skill. The token stays in the prompt text verbatim.
_UI label_: `#<id>` — the Feishu spelling of a **Skill** invocation.
_Avoid_: Skill mention (that is the composer's client-side `@skill-id`, which does not exist in Feishu); skill reference

**Skill Invocation**:
Resolving one or more **Skill Tokens** against the Backend's skill list (read once, scoped to the **Chat**/**Topic**'s current **Project** directory) and attaching the resolved **Skills** to one prompt. Resolution is case-insensitive against the canonical id — the list entry's id is what rides the attachment, never the typed token — and dedupes by id in first-occurrence order. A token that resolves nothing is dropped; an invocation that resolves nothing submits a plain prompt for a `#<id>` message and answers the skill picker for `/skill`. A per-prompt fact, never session state.
_Avoid_: Skill load (that names the result, the **Loaded Skill**); skill command

**Skill**:
A named instruction set the OpenCode Backend registers (a `SKILL.md` under a skills root) that a user attaches to one prompt so its instructions are injected for that turn. cola reaches them from Feishu with `#<id>` **Skill Tokens** (`#implement-spec #code-review 644`) — or the `/skill` picker **Command**: a **Skill Invocation** reads the Backend's skill list once, scoped to the **Chat**/**Topic**'s current **Project** directory, resolves each token case-insensitively to its canonical `{ id, name }`, and submits the turn with the whole original message text — the tokens included, exactly as typed — as the prompt; an id that does not resolve is dropped, and a `/skill` dispatch that resolves none (or a bare `/skill`) answers with the skill picker instead — one card listing every registered skill a row each, paged 20 rows at a time with a keyword search over the id, name and description, and the active keyword and page surviving every rebuild (#664) — while a `#<id>` that resolves nothing is ordinary prose and just submits. The `#<id>` grammar covers the conventional `[a-z][a-z0-9-]*` id only: an id it cannot express (a leading digit, `_`, `.`) is typed as `/skill <id>`, and an id with whitespace (a V1 name, a V2 spaced directory) is reachable only through a picker row. The attachment is a per-prompt fact, not session state, and how it reaches the model is generation-specific: V2 sends the prompt body's structured `skills` array, while V1 — which has no such field — folds a "load the skill by name with your `skill` tool" instruction into the text (ADR-0077). The Backend's list read is generation-neutral (`{ id, name, description?, content? }`); a read failure yields an empty list and the picker degrades to its no-skills state.
_Avoid_: Prompt (the send action, not the instructions), template, plugin (a plugin is an injected tool, not instructions), agent (an agent is a selection, not an instruction set)

**Loaded Skill** (已加载技能):
A **Skill** a **Skill Invocation** resolved and loaded into the prompt, surfaced in Feishu as a folded collapsible panel titled `🧩 已加载技能：<name>` at the head of the **Turn**'s reply card (or the Supplement continuation card when the message merged into a live run), one panel per **distinct** skill in first-occurrence order on both the typed and picker-row-tap path. The fold body is the skill's own markdown from the skill-list read's `content` (any server `<skill_content>` envelope unwrapped harmlessly), capped at the `skill` tool panel's 3,000 characters under the dispatch's shared 24 KB sanitized-byte budget; past `SKILL_FOLD_MAX` folds the overflow collapses into one `🧩 已加载技能（等 N 个）` summary fold, and a fold past the aggregate keeps its title with an omission body. The card splitter charges each fold's serialized size and continues onto another card when needed. No separate loaded-skill card is sent. A dispatch that resolves SOME ids but not others still submits the resolved ones and prepends a `⚠️ 未找到技能：…` line naming the unknown ids, so nothing is dropped silently; a `#<id>` dispatch that resolves nothing stays a plain prompt, and `/skill` answers the picker. The **Session Card**'s 最近对话 tail and the **External Message** preview stay text-only, and a skill attached by another client is not surfaced there (#660, #1272, ADR-0077).
_UI label_: 🧩 已加载技能 — the fold title prefix.
_Avoid_: Skill panel, instruction fold

**Permission**:
A request from the AI backend to perform an action on a resource. Presented to the user as an interactive card with Allow/Deny/Always options. When the card cannot show the target in full, the full content rides beside it as a **Companion Message**, so the request is still approved from the chat rather than declined; only a request with no usable card target at all stays declined. A request carries a neutral `decision` (`Ordinary` or `Explicit`) that says whether **Auto-Accept** may answer it (ADR-0121).
_Avoid_: Approval, authorization, consent

**Privileged Permission** (特权审批):
A **Permission** whose decision belongs to the user, not to a blanket flag: a Codex MCP tool call, a browser sign-in (`browser_auth`), or a device verification. The first is `Ordinary` by the operator's 2026-11-30 decision (so `/autoaccept` covers it); the browser authorization is `Explicit`, so it is never auto-answered. A privileged request cola cannot express — a device verification, an unknown kind, an empty/absent schema — is shown as an action-required card and left pending, never declined on another client's behalf (ADR-0090, ADR-0121).
_Avoid_: Sensitive action (that is one wire `_meta` flag), MCP approval (one member of the family)

**Permission Display Budget** (权限展示预算):
The summed character size of a permission's targets that one card element can show in full — the only *display* budget (derived in ADR-0102). It is charged across all of a request's targets together, not one at a time, and a target past it is unshowable rather than automatically declined. Distinct from the measured single-element render ceiling, which bounds the whole rendered body and is a render invariant, not a tuning knob.
_Avoid_: Card limit, character limit (the card's 30 KB JSON cap and the element ceiling are different bounds)

**Companion Message** (companion 消息):
The Rich Text Message or File Message that carries a permission target the card cannot show in full. It is sent into the Chat before any control that approves the request becomes interactive, and its confirmed delivery is what lets the card approve a target it only summarises; a File Message takes over when the text is past the Rich Text lane's cap.
_Avoid_: Attachment, overflow message (that names a delivery lane, not this role)

**Completeness Proof** (完整性证明):
The fact that a permission's full content reached the Chat before any surface offered to approve it: a confirmed **Companion Message**, or the fallback card's explicit two-step risk confirmation when delivery cannot be proved. A budget constant alone is not a proof, and an ambiguous send leaves only a marker.
_Avoid_: Delivery proof (reads as the transport report), budget check

**Unshowable Permission** (无法完整展示的权限):
A **Permission** whose summed targets pass the **Permission Display Budget**, or whose rendered body passes the single-element ceiling. It is not automatically declined on an interactive surface: the card shows a summary and the full content travels in a **Companion Message**; if that delivery fails, the fallback card names the risk and asks for a second confirmation. Only a request with no usable card target keeps the old refusal path.
_Avoid_: Over-budget request (the budget is one of two bounds), long command

**Auto-Accept**:
cola's per-session blanket flag (`auto_accept` in the SessionStore, `/autoaccept`). When on, cola answers every pending permission for that session whose decision is `Ordinary` with "once" automatically — no permission card is surfaced at all. An `Explicit` **Privileged Permission** is never answered by the flag (ADR-0121). Lives in cola's store and persists. Sessions cola creates can start with it on via `[bridge] default_auto_accept` (never an adopted session — that keeps its own state). Distinct from the backend's per-type "Always" rule: Auto-Accept is session-wide (all ordinary permission types) and cola-side, while "Always" is scoped to one permission type, lives on the backend instance, and makes the backend skip the ask entirely.
_Avoid_: Auto-approve mode, always-allow (that is the backend's per-type rule, not this)

**Permission Toggle**:
The "开启自动授权" control on a permission card (inline or standalone). One click turns on the session's Auto-Accept and simultaneously approves the current pending permission, without producing a new message. Turning it off is still done via `/autoaccept off`.
_Avoid_: Auto-authorize button, approve-all switch

**Question**:
A structured multi-choice prompt from the AI backend, distinct from
permissions. User selects options to reply.
_Avoid_: Poll, survey, prompt

**Custom Answer** (自定义答案):
A user-typed entry in a multi-select **Question**'s selection, standing
alongside the backend's options: kept verbatim (never split or trimmed) and
individually removable. Distinct from an option, which the backend supplied.
_Avoid_: Free-text answer, custom option, note

**Elicitation** (MCP 输入请求):
A structured input request raised by an MCP server while it serves a tool, a resource, or its own connection — distinct from a **Question**, which the model asks. It names the server asking, and its answer supplies data to that server connection: a Session-owned elicitation takes the ordinary Question path, while one owned only by a directory belongs to a **Location Form**. The exception is a secret-format field (`password`, and defensively `secret`): an MCP/Location Form (or Codex) form carrying one is decline-only whichever owner it has, because the Feishu card is a shared surface either way (ADR-0103's 2026-11-09 update). An **ACP Elicitation** is the explicit exception: its secret-format string fields are collectable through Feishu's masked password input with post-submit redaction (`••••••（已隐藏）`), while legacy MCP/Location Form/Codex secret forms stay decline-only (ADR-0103's 2026-12-31 update); this is display masking, not end-to-end encryption — the callback still carries plaintext to cola and the agent, the exact value goes into `accept` content, and no rendered/cached/log view echoes it after submit. Distinct from a **Permission**, which decides whether a tool may act rather than asking for data (ADR-0103).
_Avoid_: Question (that is the model's prompt), permission (that is a tool's access decision), ACP Elicitation (that is the agent's request)

**ACP Elicitation**:
A structured input request an **ACP Agent** raises over the connection (`elicitation/create`): a form takes the ordinary **Question** path (including secret-format string fields collected via Feishu's masked password input with post-submit redaction, never decline-only), a URL request renders a consent card naming the full host and URL and exposes the link on accept, and a request-scoped one with no **Session** routes to the Chat that initiated the operation, else the Host's main conversation. Distinct from an **Elicitation**, which is an MCP server's request (ADR-0147).
_Avoid_: Elicitation (bare — that is the MCP server's request)

**ACP Authentication**:
An agent-method login request an **ACP Agent** raises through an `auth_required` error or an unauthenticated `auth/status`: cola posts an auth card in the originating Chat (carrying the real directory and originating thread/chat when known) listing only agent-type `authMethods` as clickable methods, calls `authenticate(methodId)` on a click, and retries the pending operation on success. Terminal-type methods render as instructions only and are never invoked; loopback URLs and auth timeouts show host/external-login guidance with retry and never report success until a real `authenticate` succeeds, while terminal-only retry resumes the pending operation to re-check host login without invoking `authenticate` or claiming success until the operation confirms, with no proxy or tunnel. Cancelling or aborting the waiting operation removes its pending auth request, so a stale card click cannot authenticate or report success. No logout or interactive auth-status screen is part of the surface (ADR-0147).
_Avoid_: login screen, auth-status screen, logout, auth terminal

**Location Form** (目录级输入请求):
An **Elicitation** whose MCP connection belongs to a directory rather than to a Session, so no Session — and no **Turn** — owns it. It carries no requester: its answer speaks for every Session using that directory — or, for a caller-less form on a shared connection, for every directory holding it (ADR-0103).
_Avoid_: Session-less question, global form (the wire sentinel, not the concept)

**Root Set**:
The workspace scope of an ACP **Session** — its effective `cwd` plus any `additionalDirectories` (for an ACP child session, the directories reported or inherited through `subagent_update`) — that bounds the host file and terminal work cola performs for that Session. Operations inside it run directly; an out-of-root request or a write to an execution-controlling file asks the user through a **Permission** confirmation card (ADR-0147).
_Avoid_: sandbox (the agent process itself is not confined), workspace roots (that is the ACP spelling)

**Permission Option**:
One agent-offered answer to a **Permission** request (ACP's `optionId`, `name`, `kind`): the card styles it by `kind`, labels it with the agent's own `name` and replies with the chosen `optionId`. Existing clients project their fixed once/always/reject decisions onto the same list (ADR-0147).
_Avoid_: Permission button (that is the card element), decision (that is the user's answer, `PermissionDecision`)

**Session Card** (会话卡):
The one **Card** a **Session** renders into, whatever drives it. A renderer (a **Turn**, an external follow, a Wake continuation) owns it while the Session runs — then it streams, and `/card` pulls it down to the newest position (ADR-0043). When nothing owns it, `/card` posts it from a **Session Snapshot** read in its idle state: read-only, one-shot, joining no **Card Chain** and no Chain Record. It carries the status line, a count-only pointer to the requests waiting on the user, and the 最近对话 tail. An **Interaction Block** never rides an idle card — an unanswered **Permission**/**Question** *is* a session state, so it lives on a live card (inline on the **Turn** it blocks) or on its own standalone card (ADR-0074).
_Avoid_: snapshot card, status card, readout, session dashboard

**Session Snapshot** (会话快照):
The one read of a **Session**'s current state — whether its last **Turn** ended (等待你的确认 / 等待后台任务 / 运行中 / 需要重试 / 空闲), what is blocked on the user, and what was recently said (最近对话 tail: the last four text-bearing messages, with a **Compaction**'s marker at its server position among them — a marker, never consuming one of the four slots). Produced on demand and never a card of its own: `/card` renders it as the **Session Card**'s idle state, and a first adoption summarizes its status line in one text message. Purely a read — it never prompts the Backend, writes to the Session, or disturbs a running Turn. A Session reading busy, or waiting on live runs (a **Waiting on Background Work** turn, ADR-0059), is followed instead of frozen: the card is handed to the existing external renderer and the run streams into it. The exception is a newest message that is a **Cola-Authored Message** — that run is cola's own, so the card stays static and the hand-off stays with the Chain Record and Session Sync.
_Avoid_: Briefing, takeover summary, handoff card, snapshot card

**Card**:
A Feishu interactive message card. It evolves through live states (loading → reasoning → streaming, including a running-tool phase) and ends in one of seven terminals — 「✅ 完成」, 「❌ 出错」 for a genuine agent failure, 「⏸ 已中断」 when its step was interrupted (an interrupt, a declined permission, a dismissed question, or a run the server finalized as interrupted after a restart, ADR-0129), 「📡 已失去联系」 when cola could not observe the run, 「⏹ 已停止」 for a deliberate stop, 「↩️ 已继续」 once its **Continue** was submitted, or 「⚠️ 这条消息未被接收」 when its Turn's message never reached the Session Transcript (ADR-0109) — or, while its Turn's live runs (Background Tasks or child agents) are still live, yields with 「⏳ 等待后台任务」 (not a terminal: the next shell/subagent completion **Wake** resumes it in place as 「🔄 后台任务完成，继续处理中…」, ADR-0109; a job-sourced row instead renders its notice in place and settles when a later job list stops reporting it running, ADR-0118); such a waiting card is later **collected** as a terminal of its own — 「⏳ 部分完成 · 已由新消息接管」 when a new Turn supersedes it, 「⏳ 已切换会话 · 后台任务仍在运行」 when its Session stops being the thread's Active Session — and a card a cola restart orphaned is **reaped** by Session Sync into its true ending (✅ / ❌ / ⏸ 已中断 / 📡 已失去联系 / 等待后台任务 / 未被接收) or patched to 「⏳ 已由新卡片接管 · 已停止更新」 when a continuation takes the chain over, or when a fresh `/card` replaces the previous idle **Session Card** — while its Session still reads live, that orphan is stamped once per cola life with 「⏳ 已重启，等待运行结束」 until the same settle decides it (ADR-0063; a chain carrying a **Rendered Cursor** is projected onto a successor instead — a waiting chain even with nothing missed, so the wait keeps a live card, ADR-0071); a filled card hands over to its chain's continuation with a 「⏳ 部分完成，继续中…」 pause. A yielded card still accepts exactly two state updates while it waits: its **Background Task Ledger**, and a quiet true-end settlement (ADR-0060); late content it has not shown — a completion Wake's resumed work, a job notice, a Wake-less tail — still renders in place, with no 承接 line (ADR-0109, ADR-0118). It uses collapsible panels for secondary content and shows progress in its header (phase timer, silence, reasoning length) so a slow turn is distinguishable from a dead one — including a "等待你的授权"/"等待你的回答" state that names whichever pending request blocks the turn (both at once reads "等待你的授权/回答"). A card no renderer owns is the **Session Card**'s idle state, posted by `/card` from a **Session Snapshot** read: terminal, neutral (no ✅, no timer, no footer model), read-only, and never hosting an **Interaction Block** (ADR-0100).
_Avoid_: Widget, component, bubble

**Token** (词汇):
A **card-authored** string that is domain vocabulary and is never translated — a tool noun (`shell`, `read`, `edit`), a live phase word (`waiting`, `reasoning`, `responding`), or a protocol constant (`mcp`, `subagent`). A token stays English when a locale arrives and never enters a translation catalog; the three live phase tokens replace the Chinese phrases 思考中/推理中/回复中. A data id is **Verbatim**, never a token. Distinct from **Copy**, the interface text a translator would touch, and from **Verbatim**, the data the card renders as-is (ADR-0107).
_Avoid_: keyword, label (a label is a **Copy** section heading)

**Copy** (界面文案):
A **card-authored** string a translator would touch — a card title (`会话`, `子会话`), a sentence (`等待你的授权`, `部分完成，已由新消息接管`), a button, an empty state, a unit (`个文件`, `行`) or a section label (`输入`, `输出`). Authored in Chinese today, and the unit a later i18n catalog translates; tokens never become copy (ADR-0107).
_Avoid_: text (model output and user input are **Verbatim**), string

**Verbatim** (原样数据):
A string the card renders **as-is**: a session/model/agent id, a path, a command line, model output, user input, or an adapter-supplied `title` / **Agent Run** `label`. It is neither a **Token** nor **Copy** — never classified, translated or re-worded — so an id stays an id and a title stays the client's words (ADR-0107).
_Avoid_: raw text (the fenced raw-output path is a **Tool Panel** concern), user content (one source of Verbatim, not all of it)

**Card Chain**:
The one or more **Card**s a single **Turn** renders into when its content exceeds what one Feishu card may hold, when a **Supplement** lands below the live card and the chain must continue there to stay the newest message (a Supplement the Backend refused continues only while a held guard proves a live writer; otherwise the failure is a plain notice, ADR-0109), when a genuine resumption **Wake** cannot resume the Turn in place (a restart/interrupt Wake, or a shell/subagent completion on a card past its wait — an open yielded card resumes in place instead, ADR-0109), when a Wake-less late tail past the wait renders on the neutral **Residual Card** (ADR-0074), or when the user explicitly pulls the live card down with `/card`: the filled card is finalized with a 部分完成，继续中 header and a continuation card takes over, replied to the user message it continues from. Only the newest card of the chain keeps receiving updates; an **Interaction Block** rides that newest card; a command reply does not split the chain by itself — `/card` is the user-invoked exception. A **Session Card** posted by `/card` when no renderer owns the session joins no chain at all (ADR-0100).
_Avoid_: Split card, multi-card turn, card pagination

**Card Ownership**:
The verdict on who owns a **Session**'s **Card Chain** right now, computed by one read in the Turn layer's ownership module: the in-process claim (none / a message being routed / the in-flight guard) × the current card's class (absent / render-owned / yielded with its write-readiness / restart-stamped / ended), carrying the card's message id, the **Turn** anchor and the chain identity. It is deliberately a product, not a mutually exclusive state — a guard can sit beside a yielded card and a pending message beside a render-owned one — because each call site reads a different named rule of it: the Supplement routing key (a held guard only, ADR-0109), the yielded-card write admission (ADR-0060/0066), the durable reap's claim (which DOES count a pending message, ADR-0063), the settle ticket and the `/stop` disposition (ADR-0070). Distinct from ADR-0007's owner — the Chat/Topic a **Session** is mapped to — and from the Backend's **Execution**, which cola reads but never owns: this is about cola's own live renderer holding a card chain.
_Avoid_: owner (ADR-0007's Chat/Topic sense), busy session (the Backend's **Execution** is a different fact), card state (one input to the class, not the verdict)

**Pending Card Update**:
A **Card** state cola has produced but not yet delivered to the platform. At most one per card — the newest; an older pending update is always superseded, never replayed ("newest wins"). cola retries it until it lands, is replaced by a newer state, or is refused permanently: a recoverable failure never abandons it. A pending update does not survive a cola restart — a card orphaned that way is reconciled by **Session Sync**'s reap instead.
_Avoid_: Dirty (this glossary's Dirty is a git working tree), outbox (implies replaying queued states in order), retry queue

**Keyed Submission**:
An already-composed **Card** payload a writer hands to the card-delivery
decorator with an explicit ordering key — `(Chain Generation, intent)` —
instead of writing it directly (ADR-0072). The decorator's per-card queue
drops a submission below the card's floor (a newer generation owns the card,
or a terminal `Settle` closed the generation), lands same-generation
submissions in submission order (one in flight, one waiting, the newer
replacing the waiting one), collapses a `(generation, intent)` pair to its
newest payload — and to nothing once the key settled — and retries a
recoverable failure under its key. A submission may carry a **fallback**
payload (spec #571 review): a typed card-content rejection of the primary
tries it under the same held card lock and the same key, so a preserved
ending's degradation to its bare shape stays one ordered write. The intent
vocabulary is `Stamp` (the #443
restart stamp), the three collect variants — `Collect` (the ordinary collect,
whole body kept), `TakeoverCollect` (the fresh-Turn takeover's strip collect)
and `LateProjectionCollect` (the late projection's bare-marker collect); they
are distinct intents because their payload rules differ (spec #571 review) —
`Settle` (the
terminal ending) and `Yield` (the waiting ending, which shadows a later
`Stamp` without closing the generation). Distinct from a keyless
`update_message`, which serializes on the same per-card delivery lock but is
never dropped for staleness (ADR-0067).
_Avoid_: Pending Card Update (the keyless newest-payload rule), outbox entry,
message queue

**Live-run Cleanup** (清理待确认任务):
The waiting card's manual exit for the residue no **Runtime Reconciliation** can confirm: the 「清理待确认任务」 button a waiting card grows below its **Background Task Ledger** while any row carries `· ⚠️ 状态待确认` — one click clears every unconfirmed row at once (never a positively running task) and leaves one entry per cleared row naming the user as the ender, `🧹 shell 已清理：<命令>（人工）` / `🧹 subagent 已清理：<描述>（人工）`. The card settles by the ordinary rules — the last task gone is ✅ in place (ADR-0060) — a late **Wake** afterwards behaves exactly as before, and the click records its **Task Ending** like any other derivation, so the dismissal is durable: a restart does not bring the cleared rows back (spec #588, ADR-0073, ADR-0080 — superseding that ADR's deferred process-local dismissal). The unconfirmed marker set still rides the card's refresh, and the ending is recorded whether or not the refresh lands: a refresh the card refuses (a new **Turn** superseded it between the click's read and its write) leaves the 🧹 entry **owed** to the successor card rather than keeping the tasks live (review, PR #595; ADR-0080's reopened trade).
_Avoid_: Cleanup (bare — the word itself is generic and stays available in UI copy; this entry is only the manual exit for live runs no evidence can confirm), Dismissal, ignore (a cleanup records an ending; it never hides live work)

**Waiting on Background Work** (等待后台任务):
The state a **Card** takes when its **Execution** ended but the **Turn**'s **Background Tasks** — or, without one, a child-only **Agent Run** — are still live: the card stops updating while it waits (its **Background Task Ledger** and a quiet true end are the only updates it accepts, ADR-0060), is neither a terminal nor ✅, and the next shell/subagent completion **Wake** resumes it in place as 「🔄 后台任务完成，继续处理中…」 — back to waiting while tasks remain live, or to the true end — while a genuine restart/interrupt Wake still continues the chain on a new card, a job-sourced task has no resuming Wake — its notice renders in place and the wait ends when a later read's job list no longer reports it running (ADR-0118) — and a Wake-less late tail on an open yielded card resumes it in place or lands on the neutral **Residual Card** (ADR-0074). A task that ends while the Turn is still live is retired on the live card instead (ADR-0073), so the turn settles ✅ directly, never yielding on a task that is already gone. A waiting card of a cola-held chain is served by Session Sync whether or not the Session's newest user message is cola-authored — a followed **External Message** Session's included (ADR-0059's 2026-10-08 amendment). Distinct from the live 「等待你的授权/回答」 state: the turn is not blocked on the user, and it resumes without one. A waiting card that is superseded collects as 「⏳ 部分完成 · 已由新消息接管」; one whose Session stops being the Active Session collects as 「⏳ 已切换会话 · 后台任务仍在运行」. A waiting card a cola restart orphaned is projected onto a successor — ledger included, nothing replayed — so the wait keeps a live card even when nothing was missed (a cursor-carrying record; ADR-0071), and the completion Wake resumes that successor in place; a cursorless record keeps the in-place settle. A waiting card whose last run retires — by its **Wake**, by the **Runtime Reconciliation** that finds the task ended or gone while no Wake will ever come (#454, ADR-0065/0073), by a job list that no longer reports it running (ADR-0118), or by the user's **Live-run Cleanup** ending the unconfirmed residue by hand (spec #588) — with no continuation to render settles in place as ✅, the true end, with the **Completion Notice** per its existing rules — a chain cola did not start owes none, its 有新消息 send was the notification (ADR-0059's 2026-10-08 amendment) — instead of staying frozen (ADR-0060).
_Avoid_: Paused, suspended, 等待中

**Disposition**:
The **Turn** layer's one ending vocabulary (spec #538): how a card ended. A disposition is decided once — by the shared settle decision, or by a caller that knows a loop-only ending (the sticky `/stop` marker, the post-prompt path's grace) — and every ending path with a live card applies it through one shared application: the card's state, failure line and phase timer, then the work-context refresh and flush. The durable reap has no live accumulator to apply to — it reads the same table for its ending card's state and failure line and keeps its own PATCH mechanics: body preservation, the waiting mark, and the record removal on a terminal ending (a reaped yield keeps its record; ADR-0063). Its variants are exactly the endings the Turn layer can reach: `Observe` (the ending is not decided — nothing is stamped), `Waiting` (the **Waiting on Background Work** yield), `Unreceived` (the submitted message never landed, ADR-0109), `Done` (the true end), `Failed` (the Turn's settled failure, with the server's message), `Interrupted` (an aborted step — an interrupt, a declined permission, a dismissed question, or a run the server finalized as interrupted after a restart, ADR-0129), `Stopped` (the deliberate `/stop` terminal, #394), and the post-prompt path's fixed-copy grace `LostContact`. Each carries its card state, its failure copy, and its **Completion Notice** classification — whether the ending is a true end the notice may announce, and with which copy; `Waiting`, `Unreceived`, `Interrupted` and `LostContact` stay silent. Distinct from the chain layer's `ChainDisposition`/`FreshDisposition` (the reap's and the fresh-wake gate's recovery decisions, not endings).
_Avoid_: Ending enum, settle outcome (the settle outcomes map onto it, but `/stop` and lost contact are loop-only endings)

**Instant Reminder** (即时提醒):
Feishu's `time_sensitive` capability (opt-in via `[bridge] instant_reminder`): temporarily pinning a conversation at the top of a **Principal**'s message list. cola enables it while a **Permission** or **Question** is pending, and it clears when the wait resolves. It is a **state**, not an event: it stays until the user acts, so it cannot be missed the way a message can; a long task's end is announced by a **Completion Notice** instead. A Chat/Topic has one reminder with one deterministic owner: the newest pending wins, and when the owning wait resolves the next pending takes the pin immediately. Every pin carries its **Turn**'s generation, so a stale clear can never unpin a newer turn's pin. Because the Feishu client offers the user no way to cancel an app's reminder, cola persists its live pins and clears the orphaned ones at startup, retrying any clear that failed; a pin lost to a permanently dead cola stays until the user marks the conversation 完成. The pin carries no reason text; the card title in the conversation preview does, and a pending wait's card also carries a **Message Pin** so opening the chat leads to it. Feishu addresses only a Chat (or the bot conversation), never a Topic: a Topic has no feed-card id, so the reminder lands on the Chat's row in the message list and only the **Message Pin** reaches into the Topic. Distinct from an app feed card, which is a separate list entry cola does not create (neither feed-card mode can address a specific message).
_UI label_: 即时提醒 — the ONLY Chinese term for the list-level pin; never 「会话置顶」 (会话 means **Session** in cola's UI), and not 「置顶聊天」 (that is the user's own Feishu client feature) or 「聊天置顶」 (ambiguous).
_Avoid_: App message stream, feed card, message-list notification

**Message Pin** (消息置顶):
Feishu's `im/v1/pins` capability, enabled or disabled with the same `[bridge] instant_reminder` opt-in as the **Instant Reminder**: putting the exact card a pending **Permission**/**Question**/**Location Form** lives on into its Chat/Topic's pinned-message list, so the reminder's list-level nudge actually leads to the waiting message once the user opens the chat — the conversation preview alone only ever shows the newest message, which in a multi-topic chat may be anything. A card rendering any of these kinds is pinned once and unpinned when the last wait leaves it or the card is withdrawn; a re-hosted card moves its pin. A **Location Form** takes a pin without an **Instant Reminder**: it has no reminder to complement, and the pin keeps the waiting card findable. Cola pins each waiting card once per wait, so an unpin the user makes by hand is never re-asserted; failures are best-effort and retried. Distinct from **Instant Reminder**, which pins the conversation, not a message.
_UI label_: 消息置顶 — one message, one pin; several pinned messages simply coexist in the chat's 置顶消息列表. There is no separate 「多条置顶」 concept: pinning is per message and the list is the set.
_Avoid_: Pin module, 置顶 conversation, feed card, 「pin 多条」

**Completion Notice** (完成通知):
The reply cola sends to a **Turn**'s prompt message when the turn ends — its true end, after any 等待后台任务 yields (ADR-0059) — so Feishu pushes a notification: the streaming card is patched in place, which neither notifies nor bumps the conversation. It is sent only once the terminal write's carrier is accepted by the delivery layer — delivered now, or owed by a **Pending Card Update** whose drain fires it; a permanently refused write suppresses it — and then only after a repaint **delay** (3 s), so the client has a chance to repaint the card before the notice's push lands: the gate promises *send* order, never that the user saw the answer first, and a card replaced while the notice waited suppresses it (ADR-0074 §3). Groups notify on every turn (opt-in `[bridge] group_completion_notice`) and @-mention the requester; p2p notifies only when the turn ran past the long-task threshold (5 minutes, opt-in `[bridge] long_task_notice`) and sends a plain reply — the new message itself is the notification. It is an **event** (one message), not a state: a wait's persistence is the **Instant Reminder**'s job. A chain cola did not start — an **External Message** follow's card — owes no notice: its 有新消息 send was the notification, and the card carries no Turn clock (ADR-0059's 2026-10-08 amendment). Since ADR-0086 a **Terminal Command** that ran past the same long-task threshold sends one too, under the same chat-type opt-in the **Turn** rule uses (`[bridge] long_task_notice` in p2p, `[bridge] group_completion_notice` in a group), capturing the requester, reply target and card id itself because it has no **Turn**; a quick command owes nobody a push. Distinct from the **Interaction Receipt**, which records a resolution inside the card, and from the **Topic Cover Card**, which is a topic's root.
_Avoid_: Done ping, completion message, notification card

**Todo Panel** (待办面板):
A **Turn**'s live task checklist, rendered as a card-TAIL status section instead of a timeline row. OpenCode supplies it through each `todowrite` call; the Codex adapter supplies the same neutral whole list from the `update_plan` tool's `turn/plan/updated` notification. Each update replaces it in place, so it rides the newest card of the **Card Chain** and a split never strands the reader on a stale list. Folded by default; its header carries the plan size and the non-empty status counts (`共 N 项 · 🔄 1 · ⬜ 2`) plus the last write's clock when the source reports one, so progress is readable without unfolding. An update arrives as a whole new list, never as an edit of the previous panel; an empty list removes it.
_Avoid_: Todo card, task list card, progress panel

**Tool Kind** (工具类别):
The coarse semantic category a **Tool Call** carries, declared by the **Agent Client** and never inferred from a third-party payload: ACP's ten — `Read`, `Edit`, `Delete`, `Move`, `Search`, `Execute`, `Think`, `Fetch`, `SwitchMode`, `Other`. It is what lets the card ask "is this an edit?" instead of listing tool ids; a vendor tool the adapter does not recognise is `Other` and keeps ADR-0042's opaque rendering (ADR-0105).
_Avoid_: tool type (the **Built-in Tool**'s id is its type), category

**Tool Detail** (`ToolDetail`):
The typed payload half of a **Tool Call**'s semantics, filled only where two adapters report the same shape: `Command` (one command line), `Program` (Code Mode: source, language and the nested calls it made), `FileEdits` (path, add/update/delete/rename action, rename target, diff), `Search` (query, count, `FileName`/`Content`/`Web` scope), `Read` (path, preview, directory), `Delegation` (the runs it launches/addresses/reports on, and that effect), or `Opaque`/`None`. It preserves the distinction a coarse **Tool Kind** cannot (a create versus a modify; three files versus one), so a renderer is chosen by shape and refined by detail, never by the vendor's id (ADR-0105). The criterion for a variant is a second adapter needing it, with `Program` the one argued exception (the pattern is general and its existing renderer would otherwise stay name-keyed).
_Avoid_: payload (the raw `input`/`metadata`/`output` stay verbatim), tool schema

**Tool Panel** (工具面板):
The card element recording one tool call in a **Turn** — a folded collapsible panel carrying the tool's name, status icon and server start time, plus its rendered input and output. A live call that launched an **Agent Run** (OpenCode's `task`/`subagent`, Codex's collaboration launch) also carries that run's liveness in the title — the child's current activity and how long it has run (its newest tool and that call's elapsed time, or its phase and the time since its newest activity), plus its wait state, read-only (ADR-0054, widened by ADR-0106: the line gates on `child_agents != None` and a run with activity, so a collaboration launch has it too). An adapter's own item kinds keep their namespaced id as **identity**, but since ADR-0105 the panel is chosen by the call's **Tool Kind** and **Tool Detail**, not by that id: a Codex collaboration call that launches a run names its target agent in the folded title and lists each target's state in the body, while a `subAgentActivity` **updates its Agent Run** rather than rendering as a panel (ADR-0105/0106). One call, one panel — except an **addressing** call, which renders as a receipt on its run (ADR-0106), and a report, which updates the run — and it is not interactive: dealing with a tool's **Permission** or **Question** lives in an **Interaction Block**. An unfinished call (`running`/`pending`) is live content: its panel rides the newest card of the **Card Chain** as a card-TAIL section, like the **Todo Panel**, so a split can never strand it; once the tool settles, the panel takes its ordered place in the card body's **Timeline**. A `shell`/`subagent` call that moved its run to the background keeps that place as the record of the request, rendered 🌙 in its status slot rather than ✅ — the **Background Task Ledger** owns the run's liveness (ADR-0060). A settled call whose own metadata reports a failed run (a shell's non-zero exit or timeout, a Code Mode program's error) renders the failure icon; a Code Mode `execute` call lists the nested calls it made. The `todowrite` status section is a **Todo Panel**, not a Tool Panel. When a card a cola restart orphaned still showed a running call, the successor **Turn**'s card takes the panel over as a **Carried Tool Panel** (ADR-0068). A call that only **addresses** an existing **Agent Run** renders as a receipt on that run rather than as a panel; one that names no target addresses the Turn's live runs as a set (ADR-0106).
_Avoid_: tool card, call card, tool bubble

**Carried Tool Panel**:
The **Tool Panel** of a call that was still `running`/`pending` when the card showing it was orphaned by a cola restart, handed to the successor **Turn**'s card when the takeover happens, so a running tool's live signal is never split across two cards: only calls belonging to the orphaned **Turn** are carried, and they ride the successor's live tail by call identity — the collected old card's body is left without its stale running marker, and each settles once on the successor (ADR-0068). Like every live panel it is display-only — never an adoption of the old run. Only the fresh-Turn message takeover carries; a **Wake** continuation keeps its no-replay scope (ADR-0061). Since ADR-0071 the carry is one case of the **Rendered Cursor**'s live set: a takeover seeds the successor with the calls whose newest delivered state was `running` (or, for a cursorless record, the orphaned Turn's still-live calls), resolved by identity on every read, and the message-first race seeds the orphaned Turn's undelivered text tail through the same seed.
_Avoid_: Transferred panel, migrated panel, adopted panel

**Built-in Tool**:
A tool OpenCode ships itself, identified by a stable tool id (`read`, `edit`, `shell`/`bash`, `subagent`/`task`, …). Cola may tailor a Built-in Tool's **Tool Panel** rendering because that id and its payload shapes are a contract cola can follow. Contrast MCP servers and injected plugins (OpenChamber), whose input/output shapes cola treats as opaque text and never models. Since ADR-0105 the *rendering* keys on the call's **Tool Kind** and **Tool Detail**; the id survives as the opaque fallback and for diagnostics, and a vendor that merely shares an id can no longer pick a renderer with it.
_Avoid_: native tool, core tool, internal tool

**Interaction Block** (交互块):
A pending **Permission** or **Question** rendered inline inside another card — a **Turn**'s card tail — carrying its prompt, controls and answer state, as opposed to a standalone request card. It never rides an idle **Session Card**. It follows the newest card of its **Turn**'s **Card Chain** (including when a new **Turn** replaces the accumulator) and is updated in place on whichever card currently shows it.
_Avoid_: Pending section, inline card, request block

**Interaction Receipt** (回执):
The one-line record left in place of an **Interaction Block** once its **Permission**/**Question** is resolved — by this Chat/Topic, by another client, by Auto-Accept, or by the run ending before anyone answered — stating what was decided (allowed/denied/answered/handled elsewhere) or that the request died with its session's run (interrupted), and about what (its target: the command, file, or question). It renders as a transcript entry keyed at the moment of resolution — the card's transcript is ordered by each part's server-side start time, so a command or reasoning the server wrote before the click stays above the receipt even if cola rendered it afterwards. Contrast a block that simply vanishes, which leaves history unreadable and a stale click ambiguous. Distinct from a **Cargo Receipt** (cargo's install bookkeeping).
_Avoid_: Result line, status card, stale marker

**Inbound View** (入站视图):
One inbound Feishu message's path-independent prompt contribution: its body blocks (prose, fenced code, markers, rules), its attachment refs, and its origin (typed text, rich text, an inline card wrapper, a rendered card view, a merged forward, media, a placeholder). It is read once from the payload and hydrated with bounded reads — a card's rendered view, a forward's tree — while the three prompt paths (direct receive, **Quoted Context**, a forwarded row) only shape it: which refs download, the labels, the caps. One message kind is therefore defined once, and a **Quoted Context** or a forward row is a rendering of the same view, never a second parser (ADR-0131).
_Avoid_: Rendered message (rendering is the path), message text (one block, not the whole), prompt card

**Quoted Context**:
The parent message's content (text + attached images and files) that a reply answers, fetched from the platform and prepended to the prompt. Makes the reply relationship explicit and covers parents missing from session history (lobby-switch, compaction). Its text is injected as soon as it arrives; the attachments download best-effort in their own budget, so a slow one never costs the quoted text. A **Merged Forward** parent contributes its rendered transcript instead of a placeholder. The parent's **full** body is always prepended: cola keeps no per-session ledger of inbound Feishu message ids, so "the parent is still in history" cannot be decided without guessing (ADR-0131 §8); a non-forward parent's text is capped at 2000 characters, while a forward keeps its transcript's 4000. Distinct from the user's own message text, which is the prompt's primary content. Never applied to the topic's own Topic Root or Topic Anchor — they are creation boilerplate, not genuine quotes (ADR-0023).
_Avoid_: Quote, reference, reply context

**Merged Forward** (合并转发):
A Feishu message of `msg_type: merge_forward` — forwarded messages bundled into one, whose own content is empty: the readable transcript is in the `data.items` array of `GET /im/v1/messages/{id}` (the root plus every sub-message, linked by `upper_message_id`), not in the event body. cola renders it for the prompt as `[MM-DD HH:MM] 名字: 首行` per message with continuation lines indented two spaces, both when the message is received directly and when it is a **Quoted Context** parent; before #1350 both paths read `[合并转发]`. Since ADR-0131 a message-level transcript opens with `[合并转发]` and closes with `（共 N 条）` (or `（已截断，共 N 条）`), and a child that replies to another child carries one `↪ 回复 [MM-DD HH:MM] 名字: 首行` line (#1360). The transcript is shallow and bounded: depth 2 (a deeper forward reads `[合并转发（更深，已省略）]`), 30 messages and 4000 characters, sender names from the contact API or a stable `成员 N`, app senders as `机器人`, attachments as text markers only (nothing inside is downloaded). A failed fetch keeps the placeholder.
_Avoid_: Forwarded chat, chat history dump, sub-message list

**Prompt Attachment** (提示附件):
An inbound platform file or image — a standalone `image` or `file` message, an `img` element or a top-level `files[]` entry inside a rich-text message, or the same in a **Quoted Context** parent — downloaded by the platform and attached to a prompt as a file part. Only what the server reads as model content is attached: a `png`/`jpeg`/`gif`/`webp` image, a PDF, or a text file **normalized to `text/plain`**; an unsupported type, a file past the 20MB attachment cap, or a failed download is left out and announced by a note in the prompt plus a short reply. An attached file reaches the model through the same neutral file part on both Generations, so no per-generation branch exists. On an **ACP Agent**, the prompt maps attachments to capability-gated content blocks: text is always included, an image becomes an `image` block only when the agent advertises `promptCapabilities.image` (else a baseline `resource_link`), a text file becomes an embedded `resource` only when `promptCapabilities.embeddedContext` is advertised (else `resource_link`), and audio is never sent or converted (ADR-0147). Its **Inbound View** always marks the ref's position in the body (`[图片]`, `[文件: name]`); whether the bytes also ride as an attachment is the path's decision — direct receive and Quoted Context attach, a forwarded row does not (ADR-0131).
_Avoid_: Image Attachment (the inbound-image-only term this generalizes), picture, media, attachment file

**File Content**:
A file payload a transcript part carries instead of text — the Backend's `file` block (a `data:` URI with its mime and name) that a Built-in Tool such as `read` returns for an image or PDF, or that a user message's `files` list carries — decoded neutrally on both Generations. A File Content is what cola may render back to the user; a user message's own File Content is record-only, shown in the message's body but never re-delivered (ADR-0076). Contrast a **Prompt Attachment**, an inbound platform file or image attached to a prompt.
_Avoid_: Attachment, media, file part, Tool File Content (too narrow — a user message carries File Content too)

**File Message**:
The separate Feishu file message cola posts for a **File Content** it cannot embed in the card — a non-image file (a PDF) or an image past the embedding caps — uploaded once (Feishu `im:resource`) and sent once per File Content. It is also the second lane of a permission **Companion Message** when the full target outgrows the Rich Text cap (ADR-0102). It is not a **Card**: it rides the topic beside the **Card Chain** (replied in-thread under the live card) and is tracked by its placeholder line in the **Tool Panel**. A File Content past Feishu's 30MB message cap, or one whose send fails, has no File Message (placeholder only); an image within the caps is embedded in the card instead, never sent as a File Message.
_Avoid_: Attachment message, media message, upload

**Turn Footer**:
The Card footer line summarizing what a turn ran on: working directory (project basename, followed by 🌲 when the directory is a linked **Worktree**), git branch and dirty state, the answering model, and context-window usage. The model line renders the full identity `provider/model@variant` (provider is part of model identity, not decoration). The directory/branch half is captured when the turn starts (so a wrong-branch run is visible from the first card) and refreshed when the turn ends (so the completed card shows where the turn landed); the model line and the context-window segment appear on every card — including a split "部分完成" one — as soon as their data exists. Context usage advances with the turn (each completed step), rendered as `used/window (percent)`, or as the used tokens alone when the window size is unknown. When the client reports a cost, it appends as `💰 amount currency` using the reported unit (e.g. `USD`, `credits`) and is omitted when absent (ADR-0147). Only a streaming-card chain carries the Turn Footer; standalone Permission/Question cards and idle Session Cards never do (ADR-0019, ADR-0044).
_Avoid_: Tail, footer bar, status line

**Turn Diff**:
A Turn's net file changes as the server's recorded snapshot for that Turn reports them — scoped to a **user** message: the Turn's own anchor, or, for a Wake continuation (whose card is anchored at the Wake's synthetic message), the user message that Wake continues. The card's index line and the complete-diff HTML artifact read the same Turn Diff; it is V2-only, and a Turn the server cannot answer has no index at all (ADR-0087).
_Avoid_: tool diff, per-call diff, estimated diff, 本次改动统计 (when it means the estimate)

**Dirty**:
A git working tree that differs from HEAD — including untracked files — as measured by `git status --porcelain`. Shown as ⚠ on the Turn Footer. Captured at turn start (the state the AI operated on) and refreshed at turn end (whether the AI left uncommitted work behind).
_Avoid_: Uncommitted, modified

**Release Version**:
The semver in `Cargo.toml` that the running cola binary was built from — the ONLY value an update check ever compares: against the GitHub release tag (ADR-0015) or, on the cargo channel, the crates.io version (ADR-0030). It must equal the tag a release is cut on; dev/provenance detail never enters the comparison, or a dev build ahead of the last release would report "update available" forever.
_Avoid_: Version, build number (unqualified — they blur the comparison source with the display string)

**Build Provenance**:
The identity baked into a cola binary at build time describing where it came from. An exact, clean release-tag checkout shows the bare **Release Version**; a crates.io package build (no `.git`, but `.cargo_vcs_info.json`) is also a release identity, marked `(crates.io)` (ADR-0030); every other build — a branch, a dirty tree, or a source tree with no git — is a dev build and shows `-dev` plus the branch/short-sha it was built from, with ⚠ when that tree was Dirty. Determines whether a binary is a release or a dev build (ADR-0027).
_Avoid_: Version, build info, source marker

**Distribution Channel** (分发渠道):
A publishing-side channel through which cola builds are made available: GitHub Releases (release archives with `SHA256SUMS` and build-provenance attestations) and crates.io (source packages for `cargo install` / `cargo binstall`). Distinct from the **Install Channel**, which records where a given machine's binary actually came from; only the Install Channel decides the **Update Channel** (ADR-0030).
_Avoid_: Publishing channel, release channel

**Install Channel**:
How a cola binary got onto the machine: a GitHub Release archive, crates.io (`cargo install`/`cargo binstall`), or a source build. Decides the **Update Channel** (ADR-0030).
_Avoid_: Install method, distribution channel (that is the named **Distribution Channel**, the publishing side)

**Update Channel**:
Where a running binary takes its updates from: GitHub Releases self-update for binaries cargo does not track; crates.io (via the cargo commands) for a binary with a **Cargo Receipt**. Set by the **Install Channel**, never mixed (ADR-0030).
_Avoid_: Channel (unqualified), update source

**Cargo Receipt**:
cargo's install bookkeeping in the install root — `.crates2.json`, mapping each installed package to the binary names it placed in `<root>/bin`. Its presence for the running binary is what makes cola route updates through cargo instead of self-update; a `--no-track` install leaves none and is treated as a GitHub-channel install (ADR-0030).
_Avoid_: Lock file, metadata file (both ambiguous)

**Singleton Lock**:
The guarantee that at most one cola instance processes platform events at a time. A `/restart` hands it to its replacement before the old instance exits; a replacement may take it over from an owner that is no longer **Functionally Alive** — dead, a zombie, or mid-`exit()`.
_Avoid_: pid file, lock file

**Functionally Alive**:
A cola instance that can still process events: running with its identity still readable. A process whose memory map the kernel has already torn down (mid-`exit()`) is NOT Functionally Alive even though the OS reports a live status — a `/restart` replacement reclaims its lock instead of waiting for it.
_Avoid_: alive, running, process alive (all ambiguous — they include the mid-`exit()` state)

**Autostart** (自动启动):
cola's boot/login registration — the OS artifact that starts the cola binary at boot (a systemd user unit, a LaunchAgent, or an `HKCU\...\Run` value), managed by `cola autostart enable|disable|status`. `disable` unregisters and stops the instance, including a supervised one that never took the **Singleton Lock** (still starting up, or crash-looping); `cola stop` stops the lock holder without unregistering.
_Avoid_: service, launcher (both ambiguous between the registration and the facility)

**Supervisor**:
The OS facility that honours cola's **Autostart** registration and can also stop or restart the instance — a systemd user unit or a launchd agent. cola stops a supervised instance through it (a LaunchAgent with `KeepAlive` would respawn a directly-killed process); Windows' `Run` key only launches, so stop falls back to terminating the lock-holding PID.
_Avoid_: launcher, systemd/launchd (platform names for one platform's Supervisor)

**Command**:
A slash-prefixed instruction (e.g. `/new`, `/dir`, `/switch`, `/compact`, `/cat`). Every command supports a text-direct form (an argument that completes the action in one step) and a no-argument form: an **Interactive Card** for strong-interaction commands like `/switch`, `/dir`, `/model`, `/agent`, `/autoaccept`, a **Reference Card** for `/help`, or — for a command whose bare form is usage rather than a card, such as `/cat` — that usage. cola parses its own commands locally and forwards unrecognized ones to the Backend as prompt text.
_Avoid_: Slash command, action, operation

**Reference Card**:
A read-only **Card** whose only job is to present information: no buttons, no state change. `/help` is the only one — a grouped command manual; detail for a single command stays text via `/help <command>`. Distinct from an **Interactive Card**, which drives state changes through buttons (Permission, Question, `/switch`, `/model`, `/agent`, `/autoaccept`).
_Avoid_: Manual card, static card

**Event**:
A typed protocol message on the Backend's server-sent event stream. Not a domain input: cola subscribes to no stream and renders **Cards** by polling the **Session Transcript** instead (ADR-0011).
_Avoid_: Notification, message, signal

## Relationships

- A **Bot** contains one **Platform** and one or more **Backend** adapters
- A cola process has one active **Agent Client**: a supported client attaches to a runtime as a **Peer Attachment** (one **Session**, two faces, both able to answer the same pending **Permission**), while an **Owned Runtime** client is the only face on the agent it started (ADR-0090)
- An **ACP Agent Client** owns one lazily spawned **ACP Agent** process as its **Runtime**, shared by all of its **Sessions**; no **Peer Attachment** is promised or forbidden (ADR-0147)
- `/settings` renders ACP **Session Config Option**s not owned by `/model` or `/agent` (ADR-0147)
- `/client` switches the one active **Agent Client** by rewriting `bridge.default_client` and restarting cola; **Session Mapping**s, **Chain Record**s, surfaces and terminal records stay scoped to their client id, while a successful switch clears every **Pending Session** (ADR-0091, ADR-0145)
- A **Backend** attachment speaks exactly one **Generation**; its **Generation Strategy** is the adapter-internal module that owns it, and the **Attached Generation** is a property of the attachment, never of a **Session** (ADR-0055)
- Every inbound message or card action carries exactly one **Principal** (its sender or clicking user), which the **Access List** authorizes
- A **Claim** writes the **Host** into the **Access List**: the first admits the machine, and a later machine-local Claim replaces the Host; **App Binding** is a separate fact and never names the Host
- A **Chat** contains many **Topics**; a **Chat** may hold several **Sessions** directly (lobby), while a **Topic** holds exactly one **Session** (or one **Pending Session**)
- A **Chat** or **Topic** has one **Session Mapping**: the **Session**s it has activated, at most one **Active Session**, and at most one **Pending Session** stored beside it (ADR-0041)
- A **Topic** is created around its **Topic Root**, and a cola-opened one is anchored on its **Topic Anchor**; a cola-created **Topic Root** is a **Topic Cover Card** (ADR-0023)
- A **Session** contains many **Turns** and has one **Project** and one optional **Agent**; a **Turn** spans one or more **Executions**, and a **Wake** may follow with another **Execution** (ADR-0059)
- A **Session** is read through one **Session Transcript**, whose projections serve rendering, **Session Sync** and the **Session Snapshot**
- A **Compaction** is a generation-neutral, **Session**-scoped fact on the **Session Transcript**, never a **Turn** (ADR-0082)
- A **Wake Watermark** records which **Wake**s a card chain has announced; the **Sync Watermark** is user-message-scoped (ADR-0061)
- A **Background Task** run's endings are **Task Ending**s under one **Task Run Id**, at most one per class (ADR-0080)
- A **Card Chain**'s **Rendered Cursor** records how far its card has confirmed rendered (ADR-0071)
- A **Keyed Submission** carries the **Chain Generation** its writer decided under (ADR-0072)
- A **Turn** renders into a **Card Chain**; a pending **Permission**/**Question** rides its newest card as an **Interaction Block**, and resolving one leaves an **Interaction Receipt**
- A **Session**'s card chain has one **Card Ownership** verdict at a time — the in-process claim × the current card's class — read by the **Supplement** routing, the yielded card's write admission, the durable reap, the settle ticket and the `/stop` disposition (ADR-0060, ADR-0063, ADR-0070, ADR-0109)
- A **Supplement** splits its **Turn**'s **Card Chain** (ADR-0043, ADR-0109)
- A **Turn**'s live runs (Background Tasks or child agents) are listed by one **Background Task Ledger** (ADR-0060)
- One **Runtime Reconciliation** step corroborates every **Session**'s live **Background Tasks** and serves Session Sync, the Turn's drain and the follow/settle loop (ADR-0065, ADR-0073)
- An **Instant Reminder** and a **Completion Notice** are the two Feishu notifications: the reminder for a pending **Permission**/**Question**, the notice for a **Turn**'s end (ADR-0059, ADR-0060, ADR-0109)
- A **Turn** renders one **Tool Panel** per tool call, chosen by the call's **Tool Kind** and **Tool Detail** (ADR-0042, ADR-0105)
- A **File Content** is a file payload a transcript part carries; a **File Message** is the separate message that carries one, and a **Prompt Attachment** is its inbound counterpart (ADR-0076)
- A **Directory Browser** lists children and a file row opens a **File Viewer** on the **Path Scope** (ADR-0083)
- A **Session** receives many **Permissions** and **Questions**
- A **Session Card** is the one card a **Session** renders into (ADR-0043, ADR-0100)
- The **Bridge** reads the **Session Transcript** from a **Backend** and renders **Card** updates on the **Platform**
- A prompt's **Quoted Context** and **Prompt Attachment**s enrich the **Session** the reply belongs to
- A **Command** is parsed by the **Bridge** from message text before routing to the **Backend**
- `/model` renders the **Model Surface** its **Agent Client** declares: a **Provider Id** names the channel, a **Model Id** is the string a request carries, and a **Catalog** is the Agent Client's built-in id list — global, owned by no provider
- A **Cola-Authored Message** is a user message cola sent on a conversation's behalf, its authorship answered by the attached **Agent Client**; **Session Sync** surfaces the other user messages as **External Message**s (ADR-0017, ADR-0092)
- A **Distribution Channel** publishes builds; a machine's **Install Channel** records which one it got them from
- A **Cargo Receipt** for the running binary flips its **Update Channel** from GitHub Releases to crates.io; the **Install Channel** decides (ADR-0030)

## Example dialogue

> **Dev:** "If a user sends a message in a new topic, does the Bridge create a new Session?"
> **Domain expert:** "Yes — the first message in a topic triggers session creation. If there's an existing topic, the message routes to that topic's session."
>
> **Dev:** "I ran `/new` — which session did that create?"
> **Domain expert:** "None. `/new` records a Pending Session; the Session itself appears when the conversation's first prompt arrives."
>
> **Dev:** "What happens when a Permission request arrives mid-run?"
> **Domain expert:** "The Bridge's next poll sees it and renders a Permission card with action buttons. The click is answered at once; the click's own reply carries the resolved state when the handler fits the ack budget, and otherwise the next render pass repaints the session's current card. cola polls, so there is no stream to pause or resume."
>
> **Dev:** "Does the Bridge forward `/compact` to the Backend?"
> **Domain expert:** "No — the Bridge recognizes `/compact` as a Command and calls the Backend's REST endpoint directly. Only unrecognized slash commands are forwarded as prompt text."

## Flagged ambiguities

- None. Resolved: the 「会话」 overload (Feishu conversation vs OpenCode
  session) and the "why are so many sessions 本会话" confusion were settled in
  ADR-0022 — 会话 is the OpenCode Session only, the Feishu side is 聊天/话题,
  a single exchange is a Turn (internal), and only the Active Session is marked.
