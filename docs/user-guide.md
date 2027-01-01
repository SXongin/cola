# cola User Guide

A **Chinese translation** lives at [user-guide.zh-CN.md](user-guide.zh-CN.md) —
English is the source of truth, and `cargo xtask check-doc-drift` keeps the
translation's structure in sync with this file.

The full operation manual for running cola day to day. For installation and the
first chat, see the [README](../README.md).

## Where things live

All runtime state defaults to `~/.cola/`:

| File | Purpose | Overridable |
| --- | --- | --- |
| `cola.toml` | configuration | `./cola.toml` (cwd) or `cola --config <path>` |
| `cola.log` | logs (append, daily rotation) | `cola --log-file <path>` |
| `sessions.json` | Feishu thread ↔ Session mapping | `[bridge] session_file` |
| `chain_records.json` | durable Chain Record: live cards, wake watermarks, Task Endings, delivered positions | beside `session_file` |
| `interactive_surfaces.json` | Permission/Question cards and directory-owned Location Form surfaces re-adopted after a restart (ADR-0038, ADR-0103) | beside `session_file` |
| `authored_turns.json` | turns cola started, so a client that assigns its own ids still tells its own messages from external ones (ADR-0092) | beside `session_file` |
| `pinned_chats.json` | persisted Instant Reminder pins | beside `session_file` |
| `platform_context.json` | injected Platform Context message ids, so the Session Card hides the old prefix after a restart | beside `session_file` |
| `acp_sessions.json` | ACP adapter session metadata per client for restart/resume (ADR-0147) | beside `session_file` |
| `terminal-runs/` | Terminal Run Records for live/settled `/run` cards | beside `session_file` |
| `access.json` | Access List (the Host; ADR-0035) | `[bridge] access_file` |
| `cola.lock` | singleton lock (one cola per machine) | — |
| `restart-notify.json` | restart announcement bookkeeping | — |
| `companion.log` | companion supervisor log (daily rotation) | — |
| `companion-bridge.log` | companion bridge log (daily rotation, separate from the supervisor) | — |
| `companion-launcher.log` | hidden launcher failure log (Windows `cola-companion.exe`) | — |
| `companion.json` | companion transport mode (`shared` / `standalone`) | — |
| `companion.lock` | companion supervisor singleton lock | — |
| `companion-bridge.pid` | loopback bridge PID for stop/repair | — |
| `companion-cola.pid` | cola PID while the companion waits for its singleton lock | — |

Every durable state sidecar carries a format `version` (the lock, log and
one-shot restart bookkeeping do not). Records keyed by a Session also
name the **agent client** that owns them, so two clients' sessions can coexist
in one file. A file written by an older release reads as version 0 under the
`default` client and is rewritten once; a file from a **newer** release is
refused rather than misread. Renaming a `[clients.<id>]` id is therefore a
**state migration**, not a config edit: the old id's records must be re-keyed,
or they stay invisible to the renamed client (ADR-0091).

The lock and config are why the autostart launcher needs no per-session flags:
it resolves everything from `~/.cola` regardless of the working directory.

## Install

Download the archive for your platform from the [latest GitHub
release](https://github.com/SXongin/cola/releases/latest) and put the binary on
your `PATH`, in a user-writable directory:

| Platform | Release asset | Install to |
| --- | --- | --- |
| Linux x86_64 | `cola-<version>-x86_64-unknown-linux-gnu.tar.gz` | `~/.local/bin` |
| macOS (Apple Silicon) | `cola-<version>-aarch64-apple-darwin.tar.gz` | `~/.local/bin` |
| Windows x86_64 | `cola-<version>-x86_64-pc-windows-msvc.zip` | `%LOCALAPPDATA%\Programs\cola` |

**Verifying a download (optional).** Each release archive carries a GitHub
build-provenance attestation, so you can confirm it was built by cola's release
workflow from this repository:

    gh attestation verify cola-<version>-<target>.tar.gz --repo SXongin/cola

(`gh` is the [GitHub CLI](https://cli.github.com).) Integrity is additionally
covered by the release's `SHA256SUMS`.

**Why a user-writable directory?** cola's self-update replaces its own binary
in place (`/update`, `cola update`), which requires write permission on the
binary's directory. In a root-owned location like `/usr/local/bin` (or
`C:\Program Files`) cola runs fine but **cannot update itself** — you would
have to replace it manually each release. (cargo installs are unaffected: they
are updated through cargo.)

**macOS.** The release build is Apple Silicon (`aarch64`) only: every Mac sold
since late 2020 is ARM, and macOS 26 Tahoe is the last macOS release supporting
Intel Macs. An `aarch64` binary cannot run on an Intel Mac (Rosetta translates
x86→ARM, not the reverse) — Intel users can build from source. The downloaded
binary is unsigned, so clear Gatekeeper's quarantine flag after extracting:

    xattr -d com.apple.quarantine ~/.local/bin/cola

**Windows.** Prefer `%LOCALAPPDATA%\Programs\cola` over `%USERPROFILE%\bin`:
`AppData\Local` is user-writable and **not roamed**, unlike `AppData\Roaming`
(which would sync a binary through a domain roaming profile), and `Programs\`
is the convention per-user apps use. Extract `cola.exe` and `cola-companion.exe`
into the same directory, add the directory to your user `PATH` (Settings →
System → About → Advanced system settings → Environment Variables), and reopen
the terminal. The companion entry is a no-console launcher used by autostart;
keep it next to `cola.exe`.

**crates.io.** With Rust tooling you can install from
[crates.io](https://crates.io/crates/colark): `cargo binstall colark` (needs
[cargo-binstall](https://github.com/cargo-bins/cargo-binstall)) downloads the
prebuilt release binary for your platform — no compile — while
`cargo install colark` builds from source. The binary is named `cola` either
way. Source builds need a C compiler and linker — the TLS stack builds AWS-LC —
and on Windows also NASM (or set `AWS_LC_SYS_PREBUILT_NASM=1`); no system
OpenSSL is required. On a minimal Linux image, install `ca-certificates` so the
Feishu WebSocket handshake can verify the server. On a platform with no
prebuilt asset (Linux aarch64, Intel macOS) binstall falls back to compiling
from source; `cargo install colark` gets there directly. A cargo-tracked binary
(a binstall install writes cargo's receipt too) is updated with cargo, not by
cola's self-update — see [Self-update](#self-update).

**Other platforms.** There is no prebuilt asset for Linux aarch64 or Intel
macOS; a GitHub-channel self-update reports "no asset for this platform"
instead of failing (cargo installs are unaffected — they update through
crates.io). Build from source (same prerequisites as the crates.io install
above): `cargo build --release`; `cargo install --path .` also places the
binary in a user-writable directory.

Also make sure an `opencode` binary is on `PATH` — cola discovers and spawns it.
OpenCode **1.18.x (V1) and 2.0.x (V2) are both supported**: cola probes the
attached server's protocol at every attach/reconnect and logs the result (the
`generation` setting below is the rare override). The autostart launcher
snapshots your `PATH` at `cola autostart enable` time, so install both **before**
enabling autostart.

## Feishu app setup

cola talks to Feishu as a custom app (企业自建应用). The primary path is
`cola setup` (App Binding); manual console setup and `/claim` remain the
**advanced / headless fallback**.

### Configure with a coding agent

If you already use a local coding agent (OpenCode, Codex, Claude Code, and
similar), give it the [AI setup guide](ai-setup.md) and ask it to configure
cola on this machine. The guide covers inspecting the environment, choosing an
Agent Client, writing or repairing `cola.toml` with your confirmation, running
`cola setup` for the Feishu binding, and verifying readiness. You still
complete the Feishu scan and Host Claim yourself; the agent never discloses
your app secret or calls Feishu APIs directly.

### Automatic setup with `cola setup`

```bash
cola setup
```

On an interactive terminal with no valid config, bare `cola` also enters setup
and continues into normal startup after success. `cola setup` runs Feishu's
Device Flow: open the verification link (or scan the QR code on a TTY that can
display it) and confirm the app in Feishu. With no valid `[feishu]` config, an interactive
terminal opens a landing page that offers both creating a new app and selecting
an existing app you own or administer; a non-interactive/scripted run creates a
new app (`createOnly=true`) so scripts stay deterministic. An existing
`[feishu]` app is updated with only the manifest items it is missing
(`clientID=<app_id>`), and an app with all required items reports ready. Optional
scopes are never added implicitly by create or update requests. When only
optional scopes are missing, setup still reports ready by default; pass
`cola setup --include-optional` to include the missing optional scopes in the
create or update request (or add them in the developer console). Update mode
warns before showing the link that only an app Owner or Admin can scan;
Developer/Operator identities are insufficient. The launcher page prefills
cola's required scopes, the `im.message.receive_v1` event and the
`card.action.trigger` callback.

On an interactive terminal with an existing config, setup first asks whether
to re-select or create an app and overwrite the current config; declining keeps
the existing app and checks/updates it. To skip that question (or force the
landing-page choice in a non-interactive run), pass
`cola setup --choose-app`. That link omits `createOnly` and `clientID`, so with
no local credentials you can bind an existing app directly; with an existing
config you can also switch to another app. Choosing an existing app still
requires an Owner or Admin scan and only adds the manifest items it lacks, and
setup warns about that before showing the link. If the chosen app is the one
already configured and Feishu returns a different `app_secret`, setup refuses
the rotated secret as in update mode. Switching to a different app replaces the
local binding; because Feishu `open_id` values are app-scoped, an already
claimed Host must be re-claimed with `cola claim reset` (setup warns when that
applies). Without the flag, an existing config keeps the automatic update route
unless the interactive overwrite prompt is confirmed.

Credentials are written only after the scan succeeds, to `~/.cola/cola.toml`
(or the `--config <path>` you passed) with mode 0600. The write updates only the
`[feishu]` `app_id` / `app_secret` keys, preserving other tables, comments and
formatting; a malformed config is refused untouched with a pointer to
`cola config validate`. An interactive terminal draws the QR only when the
complete link-plus-QR block fits its detected size; otherwise it prints the link
and a size hint so the code is never wrapped or scrolled out of view. Non-TTY
runs print the link without a QR and poll within the device-code expiry (Ctrl-C
cancels); non-TTY bare `cola` fails fast with a `cola setup` hint and never
waits.

After binding, or when the app is already ready, `cola setup` also runs a
read-only local Agent Client preflight alongside the Feishu result. It lists
every configured client with its kind and endpoint and marks the active one,
reports **Feishu app ready**
and **local Agent ready** as separate verdicts, and never starts a
server/daemon or spends model tokens. A startable-but-absent service is only a
hint when the client's `start_server` policy and binary allow starting it; an
attach-only (`start_server = "never"`) missing service, a missing required
binary or a failed attachment is not ready. A local failure never rolls back
the written Feishu credentials: `cola setup` exits non-zero, and a bare `cola`
first run stops before startup after printing the report. If the config
declares neither `[opencode]` nor `[clients.*]`, setup writes the minimal
scaffold — `[opencode]` when both/neither `opencode` and `codex` are on `PATH`,
or `[clients.codex]` (`kind = "codex"`) plus `[bridge] default_client =
"codex"` when only `codex` is found — preserving the rest of the file and
requiring no confirmation; a broken client config is reported with a pointer to
`cola config validate` and the [AI setup guide](ai-setup.md), never silently
repaired. Pass `--json` to emit the binding and local preflight verdicts as
structured JSON (progress goes to stderr).

On an interactive terminal an unclaimed instance shows the scanning Feishu user
and asks whether to make that user the Host. Confirming writes the Host; saying
no leaves it unclaimed and prints the `/claim` guidance. Non-TTY setup never
claims, and an already claimed instance keeps its Host unchanged. After binding,
pending enterprise approval is reported as 待审批 rather than failure, and
`cola doctor` reads back the app's scopes, grants, events, callbacks and publish
state, pointing any missing required item at `cola setup`, a missing optional
scope at `cola setup --include-optional` or the developer console, and a pending
optional grant at the console.

### Manual console setup (advanced / headless fallback)

Use the [developer console](https://open.feishu.cn/app) when you cannot run the
Device Flow (for example a headless host, or an existing app you cannot update as
Owner or Admin), or prefer to configure the app by hand. The
[README](../README.md#try-it) shows the short path — this section is the full
map. Then write the `[feishu]` credentials from [Configuration](#configuration)
and claim the bot with `/claim <code>` from [Claim](#claim-private-by-default).

#### 1. Enable the bot capability

The app must have the **机器人** capability (应用能力 → 机器人). Without it the app
cannot be added to chats, receive messages, or send as a bot — and it is a hard
precondition for the message and resource APIs.

#### 2. Grant scopes

| Scope | Feishu permission | What cola uses it for | If missing |
| --- | --- | --- | --- |
| `im:message` | 获取与发送单聊、群组消息 | send/reply to and update cards; read a message by id (quote context); download message images | cola cannot reply or update cards — unusable |
| `im:message:send_as_bot` | 以应用的身份发消息 | send and reply to messages as the bot | card sending fails |
| `im:message.p2p_msg:readonly` | 读取用户发给机器人的单聊消息 | receive DMs | DMs never reach cola |
| `im:message.group_at_msg:readonly` | 接收群聊中@机器人消息事件 | receive group messages that @ the bot | group messages never reach cola |
| `im:chat:readonly` | 获取群组信息 | chat display names (`/attach` rejection card, `/switch` cards) | raw chat ids instead of names |
| `contact:contact.base:readonly` | 获取通讯录基本信息 | authorizes the contact API call | user names unavailable |
| `contact:user.base:readonly` | 获取用户基本信息 | returns the user's `name` field | completion notices lose the @name |
| `application:application:self_manage` | 管理应用自身资源 | lets `cola doctor` read back the app's scopes, events, callbacks and publish state | doctor cannot self-check the app state and points to `cola setup` |
| `im:datasync.feed_card.time_sensitive:write` | 设置即时提醒 (`time_sensitive`) — optional | Instant Reminder: pin the Chat or Topic while a permission/question waits (`[bridge] instant_reminder`, off by default) | pinning is skipped (one log line); everything else keeps working |

Notes:

- `im:datasync.feed_card.time_sensitive:write` is the only **optional** scope:
  it powers the conversation-level Instant Reminder, an opt-in feature
  (`[bridge] instant_reminder = true`, off by default). The waiting-card
  message pins under the same opt-in need no extra scope — `im:message`
  covers them. Grant this one only if you want the conversation pin;
  without it cola logs the failed call and continues. Device Flow never
  requests it unless you pass `cola setup --include-optional`; you can also
  add and authorize it in the developer console.
- `im:chat` (获取与更新群组信息) is a superset of `im:chat:readonly` — cola only
  reads chat info, so the read-only scope is the minimum.
- The contact API needs two scopes: one to authorize the call
  (`contact:contact.base:readonly`) and one to reveal the `name` field
  (`contact:user.base:readonly`).
- Reading a message by id and downloading its images both work with `im:message`
  alone — no extra scope is needed for media.

#### 3. Event subscription

- **事件与回调 → 回调配置**: choose **使用长连接接收事件** (long-connection mode).
  cola connects as a WebSocket client when it starts, so **run cola before saving
  this setting** — Feishu only accepts the mode while a long-connection client is
  connected.
- Subscribe to the `im.message.receive_v1` event (接收消息). Card-button callbacks
  (`card.action.trigger`) arrive over the same connection automatically — there is
  no webhook URL to configure.
- Long-connection mode only works for 企业自建应用 (not store apps), and each app
  allows up to 50 connections — cola holds one.

#### 4. Publish

Scope grants and event subscriptions only take effect after you **publish a new
version** (版本管理与发布). Self-built apps can publish for themselves without a
store review. You do not need to re-publish on every cola update — only when you
change the app's scopes or events.

## Configuration

Lookup order: `cola --config <path>` (used verbatim) → `./cola.toml` → `~/.cola/cola.toml`.
Only `[feishu]` is required. To have a local coding agent write or repair this
file, give it the [AI setup guide](ai-setup.md).

### `[feishu]` — required

```toml
[feishu]
app_id = "cli_xxxxxxxxxxxx"
app_secret = "your-app-secret"
```

### `[opencode]` — all optional

```toml
[opencode]
url = "http://localhost:4096"    # preferred/fallback port (default 4096)
start_server = "auto"            # auto (default) | never | eager
# generation = "auto"            # auto (default) | v1 | v2
# model = "opencode/deepseek-v4-flash"
```

- **`url`** — only a *preferred* port. cola attaches to whatever `opencode
  serve` is already running on the **shared store** automatically (username and
  password are read from the running server itself — its environment, or a V2
  Shared Service's registration file — so nothing to configure), so `url` is a
  tiebreaker among several servers of the same kind — and the fallback
  port when cola starts its own server. Among the servers cola can attach to,
  the priority is **Shared Service > Coexistent Server > Owned Server**: the V2
  `serve --service` wins, then a server another tool started, and only then
  cola's own.
- **`start_server`** — when cola may start its own `opencode serve`:
  - `auto` (default) — attaches at boot and spawns an own server only at the
    moment a message needs one and none is running.
  - `never` — attach-only; cola replies that OpenCode is unavailable when no
    server exists.
  - `eager` — the old behavior: spawn an own server at boot when none is running.
- **`generation`** — which OpenCode protocol cola speaks: `auto` (the default) or
  the forced `v1` / `v2`. On `auto`, cola probes the attached server at every
  attach/reconnect and logs the evidence (see
  [FAQ](#faq--troubleshooting) for the line to look for). Both OpenCode 1.18.x
  (V1) and 2.0.x (V2) are supported; forcing a generation exists only for a
  proxy or an unusual build the probe cannot classify, and a contradicting probe
  still logs a warning with its evidence. On `auto`, a server that cannot be
  classified leaves cola serverless rather than guessing.
- **`model`** — the default model for new sessions (`provider/model`). Unset
  (recommended on most setups) → cola pins no model and the OpenCode server
  uses **its own** default. If set, the model must exist on the server cola
  attaches to (usually `opencode/...`). Per-session overrides are set with
  `/model`.

### `[clients.<id>]` — optional, for a second Agent Client

```toml
# `[opencode]` is already the implicit Agent Client `default` — leave its name alone.
[clients.ada]
kind = "codex"                   # required: opencode | codex | acp
# sandbox = "danger-full-access" # optional new-thread default: read-only | workspace-write | danger-full-access
# approval_policy = "on-request" # optional new-thread default: untrusted | on-request | never
# reasoning_summary = "auto"     # optional new-thread default: auto | concise | detailed | none
# computer_use = false           # optional Windows-only capability opt-in (default off)

[bridge]
default_client = "ada"           # which Agent Client is active (default: "default")
```

- **`kind`** — required, and it selects the adapter. `opencode` is the
  OpenCode adapter; `codex` (the `app-server` adapter, ADR-0090) resolves,
  discovers the daemon under `$CODEX_HOME` and probes its surface. `acp`
  (ADR-0147) launches one explicit ACP v1 agent command over stdio. All three
  kinds boot: the active Agent Client is the one cola serves, and a Codex
  client needs its app-server daemon reachable (or startable, per
  `start_server`).
  Agent-initiated questions reach Feishu only when the daemon-side
  `[features] default_mode_request_user_input = true` is on in
  `~/.codex/config.toml`; restart the daemon and TUI after changing it.
  Without the feature the model asks in plain text. MCP elicitation requests
  (`mcpServer/elicitation/request`) work regardless of that feature.
- **Options live in the same table as `kind`.** An `opencode` Agent Client
  accepts `url`, `start_server`, `generation` and `model`, exactly as
  `[opencode]` does. A `codex` Agent Client accepts `start_server`
  (`auto`/`never`/`eager`): `never` is attach-only, while the others may start
  the shared daemon through `codex app-server daemon start` — cola never owns
  or reaps it. It also accepts `sandbox`, `approval_policy` and
  `reasoning_summary` as new-thread defaults (each described below). A
  named Agent Client does not inherit `[opencode]`'s values.
- **`sandbox` / `approval_policy` (codex only, new-thread defaults)** — what a
  Codex thread cola creates runs under. cola sends the pair on `thread/start`
  only, so a thread it creates can develop in this repo:
  `sandbox = "danger-full-access"` removes the sandbox and its network
  restriction, which is what makes `git commit`, `gh` and edits to `.codex/`
  work (the desktop app's “full access” is exactly this mode). The other modes
  are `workspace-write` and `read-only`; `workspace-write` keeps Codex's
  protected paths (`.git`, `.agents`, `.codex`, `.aws`) read-only and its
  command network restricted, so it does not unblock a commit or `gh`.
  `approval_policy` takes `untrusted`, `on-request` or `never`. The trade-off is
  real: `danger-full-access` raises no sandbox approval — there is no sandbox to
  escape — so even with `on-request` **permission cards stop arriving for that
  session**, and everything it runs has the daemon user's access (running cola as
  root means the thread can write wherever root can). `approval_policy = "never"`
  suppresses the cards as well, whatever the sandbox; a sandboxed client keeps
  its write and network restrictions. Unset keys send nothing and the daemon's
  own default applies; `cola config show` prints what the file spelled. These
  are **new-thread defaults** only: adopting or re-attaching an existing thread
  never sends them or any per-thread `config` override, so a thread your
  TUI/Desktop created keeps the settings it was created with.
- **`apply_on_adopt` is retired.** cola rejects any `[clients.<id>]` table that
  still spells `apply_on_adopt` (even `false`) with a named configuration error
  explaining that `sandbox`, `approval_policy` and `reasoning_summary` are
  new-thread defaults sent only on `thread/start` for cola-created threads,
  never per-thread overrides on `thread/resume` for an adopted or re-attached
  thread. Change an active Codex thread's approval policy and sandbox
  explicitly with `/mode` (below).
- **A provider is a config fact.** Codex runs one provider per daemon process:
  the top-level `model_provider` of that daemon's `$CODEX_HOME/config.toml`
  (default `~/.codex/config.toml`; `openai` when it names none). Changing it is
  an edit to that file plus a daemon restart — never a card pick, never
  `/model`, and never a creation parameter. `/new` sends only `model` to
  `thread/start`; `/fork` is an independent capability planned for a later
  version (`threadId` + the selected `model`, no provider), and it is not a
  command today. Neither ever changes the channel, and a live thread's provider
  never changes. `/model`'s refs name the current channel as
  `<provider>/<model>`, with the neutral `codex/<id>` only when the channel is
  unknown. cola never writes that file: it carries your provider credentials
  and is shared with the daemon.
- **`reasoning_summary` (codex only, default `auto`)** — how much of the model's
  reasoning is summarised into a Codex thread. cola sends it as
  `thread/start`'s `config.model_reasoning_summary`, and the card renders the
  result as a folded 💭 推理过程 panel; the values are `auto`, `concise`,
  `detailed` and `none`. Codex's own default on the pinned build is `none`, which
  leaves every reasoning item empty, so the card shows no thinking at all —
  `auto` is why cola's default differs. `none` restores the silent behaviour (and
  saves the summary's tokens). Like the sandbox pair it is a **new-thread
  default**: sent only on `thread/start` for threads cola creates, while an
  adopted or re-attached thread keeps its own setting. `cola config show` prints
  it only when the file spells it.
- **`computer_use` (codex only, default `false`)** — opt-in Windows Computer
  Use capability. When enabled, cola resolves an installed ChatGPT Desktop
  runtime deterministically (the WindowsApps package layout
  `app/resources/cua_node` + `app/resources/codex.exe` + bundled
  `unified-computer-use` plugin metadata first, then a matching
  Desktop-launched cache `runtime + .mcp.json`) and plans a sanitized
  `mcp_servers.cua_repl` override for newly created cola threads only: command
  `<runtime>/bin/node_repl.exe`. When the runtime also ships the probed Desktop
  helper (`<runtime>/bin/node_modules/@oai/sky/bin/windows/codex-computer-use.exe`
  with `@oai/sky` `0.8.8`), args are `["--require-browser-access"]` and cola
  hosts that helper over `\\.\pipe\cola-cua-helper-<hash>`
  (`SKY_CUA_NATIVE_PIPE=1`, `SKY_CUA_NATIVE_PIPE_DIRECTORY=<pipe>`), keeping
  node_repl's default sandbox while relaying requests and approval callbacks.
  If the helper layout is absent or its package version differs, the plan
  falls back to `["--require-browser-access", "--disable-sandbox"]`, scoped
  only to `cua_repl`. The plan also carries the
  active `CODEX_HOME` and the resolved bundle as `CODEX_CLI_PATH`, plus the
  validated minimal env (`NODE_REPL_NODE_PATH`,
  `NODE_REPL_NODE_MODULE_DIRS`, `NODE_REPL_TRUSTED_CODE_PATHS`,
  `NODE_REPL_TRUSTED_SERVICES`, `NODE_REPL_JS_BANNER`,
  `CUA_REPL_ENABLED_SURFACES=computer`, `NODE_REPL_UNTRUSTED_ENV_ALLOWLIST`,
  `NODE_REPL_LAZY_TRUSTED_WORKER=0`). cola never copies Desktop's per-launch
  environment, pipes or per-thread overrides (`BROWSER_USE_ACCESS_*`,
  `artifact_session`, `features.*`, `node_repl`, `codex_app`); model-facing
  instruction fields from a matching cache are used when available, otherwise
  the package-only minimal fallback is marked. `cola doctor` reports the
  `helper-host` or `legacy-disable-sandbox` transport mode. The current scope
  is Windows only and excludes the in-app browser and `artifact_session`; on
  other platforms or with a missing/stale runtime the option never blocks chat
  and diagnostics name the checked path. `cola config show` prints it only
  when the file spells it. On a fresh `CODEX_HOME` the helper may write the
  standard `notify = [<runtime>, "turn-ended"]` entry into
  `$CODEX_HOME/config.toml`.
- **A full-access default for your other clients is Codex's config, not cola's.**
  If your own TUI/VSCode threads should also default to full access, set
  `default_permissions = ":danger-full-access"` in the `~/.codex/config.toml` of
  the daemon's `$CODEX_HOME` (or pass `-s danger-full-access` per run), restart
  the daemon, and create a new thread — existing threads re-apply the settings
  they were created with. cola never writes that file: it carries your provider
  tokens and is shared with the daemon. Two consequences matter. The key only
  affects clients sharing that `$CODEX_HOME`, and under a Codex profile
  (`:workspace`) a `[sandbox_workspace_write] network_access = true` is ignored —
  the profile's restricted network wins, which is why `gh` cannot reach
  `api.github.com` there. Prefer per-run `-s` if only occasional full access is
  needed.
- **Only a kind's own keys are accepted.** Any other key — a typo such as
  `model_typo`, or a nested `[clients.ada.opencode]` table — is a config error
  naming `clients.<id>.<key>`, and so is an option on a kind that ignores it
  (for example `kind = "codex"` plus `model`), which the running client would
  never read. Never a silently ignored setting.
- **`default_client`** — the id of the active Agent Client. Unset means
  `default` (`[opencode]`). Exactly one Agent Client is active per cola process
  (ADR-0090); switching Agent Clients is this key plus a restart.
- **`[opencode]` stays valid forever.** cola reads it as the implicit
  `clients.default` / `kind = "opencode"` and never rewrites your file — no
  `[clients.*]` table is generated and no key is renamed. An explicit
  `[clients.default]` is rejected as a duplicate of that implicit Agent Client:
  give the table another id, or move its options into `[opencode]`.
- **An Agent Client id is durable state.** cola records the active id beside
  each Session, so renaming an id is a state migration, not a config edit.

### Connect an ACP Agent

Any ACP v1 ACP Agent binary can be configured as an Agent Client with an
explicit launch configuration (ADR-0147). There is no built-in preset, PATH
discovery, install management or credential storage: install and authenticate
the ACP Agent yourself, then point cola at its command.

```toml
[clients.acp]
kind = "acp"
command = "/path/to/acp-agent"     # required, non-empty
args = ["--stdio"]                 # optional string array
env = { OPENCODE_API_KEY = "..." } # optional string-to-string map

[bridge]
default_client = "acp"
```

- **`command`, `args`, `env` (acp only)** — `command` is required and must name
  an executable; `args` and `env` default to empty. `env` is layered over cola's
  environment. No other key is accepted on an `acp` Agent Client, and an `acp`
  Agent Client never inherits `[opencode]`. Native `opencode` and `codex` kinds
  remain the peer-attachment paths (ADR-0090); the ACP Agent is a separate
  spawnable process with no peer promise.
- **One shared ACP Agent process.** cola lazily spawns the configured command
  on first use and shares that single ACP Agent process across the Agent
  Client's Sessions; each `session/new` carries the Session's absolute project
  directory as `cwd`. If the process exits, the next operation respawns it.
  `/restart-runtime` stops and respawns it.
- **Sessions and restore.** `/switch` lists ACP sessions when the ACP Agent
  advertises `session/list`; `/name` calls `session/set_title` when advertised;
  idle release calls `session/close` when advertised. A mapped Session restores
  after a cola restart or ACP Agent respawn with `session/resume` when
  advertised, else `session/load` when advertised, else cola reports the Session
  as lost and tells you to start a new one with `/new`. `fork`, background-run
  reads, session/turn diffs and MCP status pull stay absent.
- **Turns and host callbacks.** Text, thoughts, tool calls (including diffs,
  terminal and session references), plans, compaction, usage and cost,
  subagents, permission requests from the ACP Agent with its own option
  labels/kinds, session config options (`/model`, `/agent`, `/settings`),
  form/URL elicitation and agent-method authentication render on the existing
  cards and commands. Host `fs/*` and `terminal/*` callbacks execute inside the
  Session's root set; paths or terminal `cwd`s outside it, and writes to
  execution-controlling files, raise a Permission confirmation card. Prompt
  attachments follow the ACP Agent's `promptCapabilities` (text and resource
  links always; images or embedded context only when advertised; audio is never
  sent). ACP Agent slash commands are sent as ordinary prompt text, and
  `session.notices` is not advertised.

### Connect a Codex client

A Codex Agent Client needs a pinned Codex CLI, a signed-in `$CODEX_HOME`, and
the client table below. There is no endpoint, port or socket key to configure:
cola resolves the binary itself and reaches the app-server daemon through
`codex app-server proxy`.

```toml
[clients.ada]
kind = "codex"
# start_server = "auto"           # auto (default) | never | eager

[bridge]
default_client = "ada"
```

1. **Install the Codex CLI or use ChatGPT Desktop.** cola is written against `codex-cli 0.166.0`; an
   older binary is refused with the pinned version in the error, and a newer one
   is probed against its own generated schema. The detected installation profile
   is `desktop-only` (ChatGPT Desktop only, using its bundled runtime),
   `cli-only` (a standalone `codex` on `PATH`), `both`, `none`, or `unknown`
   when the Desktop detection query fails; `cola companion status` and `doctor`
   report it with the selected CLI. Selection is
   deterministic: the app-server daemon's reported `managedCodexPath`, then the
   managed package at
   `$CODEX_HOME/packages/app-server-daemon/current/bin/codex`, then the
   configured CLI / `codex` on `PATH`, then ChatGPT Desktop's bundled runtime
   (`app/resources/codex.exe` in the Windows Appx package; on macOS the current
   `Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex`,
   `Contents/Resources/codex-cli/bin/codex`, or the legacy
   `Contents/Resources/codex`, in that order). Management commands (`daemon
   start`/`version`) use the configured/`PATH` CLI first, then the Desktop
   bundle, then the managed package. On a dual install the managed or
   standalone CLI stays selected, and status/doctor name the Desktop bundle
   version and any drift instead of silently switching binaries. When none is
   executable, the error names every step and the Desktop bundle's exact
   missing/unrunnable status. With no app-server daemon running,
   `start_server = "auto"` starts it through the selected CLI (including the
   bundled runtime on Desktop-only Windows machines).
2. **Sign in with Codex itself.** Run `codex login` once; the credentials live
   in `$CODEX_HOME` and are shared with the app-server daemon. cola never writes
   that file. `CODEX_HOME` defaults to `~/.codex`; point it at an absolute path
   to share a different store.
3. **Choose who may start the app-server daemon.** `start_server = "auto"` (the
   default) lets cola run `codex app-server daemon start` when no app-server
   daemon answers; `never` is attach-only. cola never owns, signals or reaps the
   app-server daemon. If your TUI is already running, cola shares its sessions
   only when that TUI attaches to the same app-server daemon — the same
   `$CODEX_HOME`, with neither `--no-daemon` nor a fallback to an embedded
   server. A TUI on an embedded server or another `$CODEX_HOME` shares nothing.
4. **Verify it.** `cola config show` prints the file's serialized Agent Client
   settings, including a setting resolution will reject; it does not validate
   them. `cola doctor` is the check: it reports whether the app-server daemon
   answers and whether it can prove your own TUI is attached. On Windows that
   proof is limited to process identity and `--remote` argv, so the Agent Client
   can be `unverified` while the transport itself works — see the platform notes
   below.

The control socket is `$CODEX_HOME/app-server-control/app-server-control.sock`
on every platform. On Windows it must fit the 108-byte `sun_path` limit; the
three preconditions are listed below.

### Computer Use on Windows

`computer_use = true` opts a cola Codex Agent Client into native Windows Computer
Use for **cola-created threads only**. cola records each mapped thread's durable
Thread Origin; only a `ColaCreated` thread receives the sanitized
`mcp_servers.cua_repl` override, merged with `model_reasoning_summary` into one
`config` object on `thread/start`. Adopted or re-attached threads never receive
capability config or per-thread overrides on `thread/resume`; a Desktop-owned
thread keeps its loaded configuration. A cold resume in a fresh process loses
the loaded per-thread config because rollout does not persist it, so cola
reports `cua_repl` absent on `/card` instead of silently re-provisioning (a new
cola thread is the supported way to provision it again). `thread/resume` with
no `config` preserves the loaded config; a resume carrying `config` replaces
the previous override layer rather than merging.

- **Approval persistence.** App-use approvals use the existing `mcp_tool_call`
  permission card (ADR-0121). cola echoes the offered `_meta.persist` value and
  prefers `"session"` when both modes are offered: the server stores the
  per-thread computer-use state under
  `$CODEX_HOME/computer-use/sessions/<threadId>.toml`, so a repeated app access
  in the same thread does not re-prompt. When only `"always"` is offered, the
  accept writes the global allowlist `$CODEX_HOME/computer-use/config.toml`.
  Persistence requires the real turn's `x-codex-turn-metadata` on the MCP call;
  direct `mcpServer/tool/call` probes do not prove it. `/autoaccept` keeps its
  ADR-0121 `Ordinary` scope: it answers ordinary permissions, including
  `mcp_tool_call`, but never an `Explicit` request such as a browser
  authorization. Disabling `computer_use` or adopting a thread does not edit
  these server-owned state files.
- **Helper-host transport, fallback, and `notify` side effect.** With the
  probed Desktop helper present, cola serves a per-user named pipe
  (`\\.\pipe\cola-cua-helper-<hash>`), spawns the helper with `--parent-pid`,
  `CODEX_CLI_PATH` and `SKY_ENABLE_AUDIO=1`, and relays requests and approval
  callbacks (`requestComputerUseApproval`) so `cua_repl` runs without
  `--disable-sandbox`. `cola doctor` names the active `helper-host` mode or
  the `legacy-disable-sandbox` fallback. If the helper executable is absent or
  its `@oai/sky` package version is not the probed `0.8.8`, cola falls back to
  `--disable-sandbox` scoped only to `cua_repl`; it does not disable the
  thread's `sandbox` or `approval_policy`. The protocol was verified against
  ChatGPT Desktop `26.1218.5643.0` (`@oai/sky` `0.8.8`); a future Desktop
  helper version falls back until re-probed. Desktop's per-turn interrupt
  marker for the physical Escape key is not mirrored by the host in this first
  iteration (helper exit 130 still fails the pending request). On a fresh
  `CODEX_HOME` the helper may
  add the standard `notify = [<runtime>, "turn-ended"]` entry to
  `$CODEX_HOME/config.toml`; cola documents and allows that side effect and
  never vendors or downloads the runtime. The in-app browser and
  `artifact_session` remain out of scope and their rows are never inferred
  from the provisioning plan.
- **Real-Windows acceptance checklist (#1466).** On a Windows host with
  ChatGPT Desktop installed: enable `computer_use = true`, start a new cola
  thread, and confirm `cola doctor` names the resolved runtime/bundle paths and
  `desktop-cache-rich` or `package-only-minimal`; approve Notepad once on the
  `mcp_tool_call` card; verify a native app action works with ChatGPT Desktop
  not running; repeat the same app access in the same thread and verify it does
  not re-prompt (the session state file exists); restart cola / reattach
  without config changes and verify the loaded config still applies; then open
  an adopted or cold-resumed thread and verify `/card` reports the capability
  truthfully as absent without claiming browser/artifacts or a pending
  approval.

### Codex on Linux, macOS and Windows

A `kind = "codex"` client attaches to Codex's app-server daemon. The app-server
daemon's control socket is an AF_UNIX socket on every platform; cola reaches it
through `codex app-server proxy`, so nothing in cola's path needs a WebSocket
or TCP listener, and `ws://` is not a user-facing endpoint for the app-server
daemon. What differs is the evidence `cola doctor` can demand before it calls
your own Agent Client's attachment proven.

| Platform | cola attaches | `cola doctor` proves *your* client attached | Verification |
| --- | --- | --- | --- |
| Linux | ✅ covered by the advisory live suite | `/proc/<pid>/fd` plus `ss -x -e` peer pairing | advisory live suite, managed daemon |
| macOS | ✅ covered by the advisory live suite | `lsof` peer-address pairing | advisory live suite, managed daemon |
| Windows | ✅ transport and standalone app-server covered by the advisory live suite | process identity and `--remote` argv only, so **not hard-proven** | advisory live suite, standalone app-server |

Those are the support states the live suites cover, not an observed required
check: the Codex live suites are advisory and a docs-only change skips their
steps, so a green advisory check can be a skipped job rather than a green run.
Promotion to a required check is tracked by #953 under spec #948.

**Linux.** There is no supported ChatGPT Desktop on Linux and no Desktop
transport. The shared topology is one managed app-server daemon per
`$CODEX_HOME`, reached directly through its AF_UNIX control socket — no
loopback TCP bridge and no Desktop environment variable. On Codex CLI `0.179.0`
(and spot-checked `0.166.0`) a bare `codex` TUI attaches to an already running
daemon, and when none is running it auto-starts the managed daemon and attaches;
`codex --remote unix://` and `codex --remote unix://PATH` both attach explicitly
to the control socket. `--no-daemon` (or `--disable daemon_auto_start` with no
daemon) keeps an in-process embedded server and shares nothing; `cola doctor`
reports it as a failure with the attach remedy using `/proc/<pid>/fd` plus
`ss -x -e` peer evidence. No Linux CLI/TUI client injects per-thread capability
config overrides; their threads use the shared global config and plugins only.
An unofficial Desktop-like or IDE wrapper that only speaks WebSocket would need
a loopback relay workaround tracked with #986; none is required by the supported
Linux CLI/TUI topology and no bridge is started by default.

The Windows "not hard-proven" row is about **proof**, not about the transport.
The advisory live suite starts a real pinned Codex binary with a standalone
`app-server --listen unix://<short path>` (not the managed daemon), attaches
cola through the proxy, and completes a turn, an approval round-trip and an
interrupt. What cola cannot observe on Windows is a socket descriptor or peer
address for *your own* TUI, so `cola doctor` reports that client as unverified
with the reason instead of promoting its `--remote` argv to attached. The
managed app-server daemon's Windows attachment is unmeasured: the app-server
daemon cannot start on a hosted Windows runner, whose token is elevated.

On Windows, an app-server daemon start has three doctor checks; a fourth
constraint applies when Codex runs inside WSL. Most failures are silent at the
TUI level (it falls back to an embedded server); in `cola doctor` an elevated
token is a ❌ and an unreadable elevation a ⚠️:

- **A non-elevated process token.** An administrator token would hand every
  shared client administrator privileges; start cola from a non-elevated
  terminal.
- **A breakaway-capable launcher.** Codex starts the app-server daemon with
  `CREATE_BREAKAWAY_FROM_JOB`; `cargo run` or an outer job object refuses that
  child, so run `codex.exe` directly.
- **A short `CODEX_HOME`.** Windows binds the AF_UNIX control socket at the
  published path, which must fit 108 bytes including the terminating NUL;
  shorten `CODEX_HOME` when it does not.
- **A WSL-side home that is not Windows-mounted.** A `CODEX_HOME` on a
  Windows-mounted (DrvFS, `/mnt/c/...`) filesystem is refused when Codex runs
  inside WSL — this affects Windows users who run Codex under WSL. It is not a
  Windows-host precondition.

`cola doctor` reports the first three as rows with one actionable instruction
each; the fourth is Codex's own refusal.

### Sharing a Codex thread with the desktop app

Codex's thread store is single-writer **across processes**: a thread loaded by
one app-server process holds `$CODEX_HOME/thread-writer-locks/<thread-id>.lock`,
and a second process's `thread/resume` fails with `-32600 thread-store conflict:
... already has an active writer`. The desktop app then reports "This
conversation is open in another app" and offers a fork. Reads (`thread/list`,
`thread/read`, `thread/turns/list`) take no lock, so the desktop still renders
the thread — it just cannot type into it.

Sharing therefore needs **one app-server process with two connections**, not two
runtimes over one store: cola is one connection and the desktop must be the
other. This is the Codex shape of [Multi-client sync](#multi-client-sync).
Within that one process the connections are peers: a pending Permission is
broadcast to subscribers and either may answer it, and a `turn/start` or
`turn/steer` from the second client joins the active turn (ADR-0090).

- **Windows (experimental).** Start the app-server daemon (`codex app-server
  daemon start`) and keep cola attach-only (`start_server = "never"`), so
  neither raises a second one. The desktop starts its own embedded
  `codex app-server` over stdio; run a loopback relay (TCP to AF_UNIX) to
  `$CODEX_HOME\app-server-control\app-server-control.sock` (the reference
  relay, or `socat`) and launch the app with
  `CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:<port>`. The variable must be in the
  app's environment before it starts: a normal Start-menu launch does not
  inherit it, so use a controlled launcher. The desktop then has no
  `codex ... app-server` child process and holds one connection to that port.
  #986 carries the reference relay, the launcher and the unsupported status.
- **macOS (experimental).** Current ChatGPT Desktop's direct local-daemon
  branch is unreachable: local sessions always carry config overrides and the
  bundle requires the override array to be empty before connecting to the
  control socket (#1580). Shared mode therefore uses the same loopback
  WebSocket bridge as Windows: `CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:<port>`.
  The companion owns this lifecycle: its LaunchAgent starts the shared daemon
  and bridge before cola, sets `CODEX_APP_SERVER_WS_URL` through `launchctl
  setenv` in shared mode, clears the legacy
  `CODEX_APP_SERVER_USE_LOCAL_DAEMON` variable, and `cola companion desktop`
  relaunches ChatGPT.app after quitting every helper completely. This
  transport does not carry Desktop's per-launch `-c` overrides or
  browser/app-tool environment, so Desktop-only Computer Use/Browser tooling
  may degrade; the shared daemon and cola remain alive when Desktop exits. The
  bridge still needs acceptance on a signed or App Store build on a real Mac.
- **Verify.** Companion status/doctor report the app-server daemon, whether the
  desktop has an embedded `codex ... app-server` child, whether it holds a live
  `lsof`-proven connection to the shared bridge port, and whether the
  `launchctl` environment matches the saved mode. `cola doctor` reports the
  app-server daemon and cola's own attachment; these checks are the current
  evidence.

**Limits.** Bind the relay to loopback only: it has no authentication of its
own, so never expose the port on a network interface. `already has an active
writer` is still possible inside the shared setup: resuming a thread while the
other client owns its active turn answers that (#986). Start with `/new` rather
than contending for a thread already being driven. Across processes the
conflict is lasting: a second app-server process cannot load the thread until
the process holding it exits, or unloads it after its idle grace
(`thread_unload_delay_secs`, set by the daemon's config). Closing a
conversation only starts that grace, and the lock does not clear when a turn
ends. `/switch forget` on cola's side likewise only
starts the window: a release is best-effort, and a thread another client still
holds is never unloaded (ADR-0096).

Both environment variables are undocumented and may change, and neither
survives an app update unverified: revalidate the relay and the switch after
upgrading the desktop app or Codex. #986 tracks the evidence and the current
status.

### Shared Codex companion (Windows / Linux / macOS)

`cola companion` owns the shared Desktop/daemon setup without a shortcut or a
user-maintained script:

```bash
cola companion status
cola companion doctor
cola companion mode shared      # default: Desktop attaches through the bridge
cola companion mode standalone  # debug: Desktop keeps its embedded server
cola companion repair           # run one supervision pass now
cola companion desktop          # launch Desktop with the active mode
cola companion logs -f
```

`cola autostart enable` registers `cola-companion.exe` in `HKCU\...\Run`,
starts the hidden supervisor immediately, and keeps it at later sign-ins. The
supervisor starts the official `codex app-server daemon`, the loopback-only
bridge on `127.0.0.1:4500`, and cola; it restarts failed components with
bounded backoff, and maintains `CODEX_APP_SERVER_WS_URL` in the user
environment for shared mode (removing it for standalone mode). The supervisor
starts the daemon only when the active Codex client's `start_server` policy
allows it (`auto`/`eager`, the default); `never` keeps the daemon attach-only.
`cola companion status` prints the installation profile, selected Codex CLI,
mode, and topology; `cola companion doctor` exits non-zero on
a drifted mode environment, a missing daemon/bridge/cola, an embedded Desktop
app-server, or a listener exposed beyond loopback, naming the remedy. It also
reports Desktop installed-but-not-running separately from Desktop not installed,
and names the Desktop bundle version/mismatch on dual installs. In the CLI-only
profile the supervisor does not start or require the Desktop bridge, Desktop
environment, or Desktop topology, and `cola companion desktop` reports that
ChatGPT Desktop is not installed. In the Desktop-only profile the supervisor
and daemon startup use the bundled runtime; when that runtime is missing or
cannot run, status/doctor report its exact path and remedy instead of a generic
`codex` missing error.
`cola companion uninstall --yes` stops the companion and cola, removes the
autostart registration, and clears the shared environment. The supervisor
observes Desktop but does not auto-launch it at sign-in: open ChatGPT Desktop
normally or run `cola companion desktop`, which applies the active mode and
hands off idle subscriptions first. `cola companion repair` holds the
supervisor lock and skips while a supervisor is already running; its bridge
helper logs separately to `companion-bridge.log`, and launcher failures go to
`companion-launcher.log`.

**macOS.** Shared mode uses the loopback WebSocket bridge on `127.0.0.1:4500`,
like Windows; the legacy direct local-daemon switch is cleared because current
Desktop builds gate that branch on empty config overrides (#1580).
`cola autostart enable` writes a LaunchAgent
(`~/Library/LaunchAgents/com.cola.bot.plist`) whose `ProgramArguments` run
`<cola> companion run` and whose `EnvironmentVariables` snapshot `PATH` and a
set `CODEX_HOME`. The supervisor starts the shared `codex app-server daemon`
and bridge when the active Codex client and `start_server` allow it, then
supervises cola. Shared mode applies `CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:4500`
with `launchctl setenv`; standalone removes it with `launchctl unsetenv`.
`cola companion status` and `doctor` read the value back with `launchctl
getenv`, report drift and legacy cola-only plists with `cola autostart enable`
migration advice, and distinguish an embedded `codex app-server` child, a
Desktop connected to the shared bridge, a running Desktop that is not
connected, and an unobservable attachment (never claiming healthy without
evidence). `cola companion desktop` applies the active mode's environment,
quits a running ChatGPT.app completely through `osascript`, and relaunches it
with `open`; `cola companion mode` does the same for a running Desktop after
applying the new mode. In standalone mode cola's shared daemon is left running.
`cola stop` / `autostart disable` boot out the LaunchAgent while leaving the
shared Codex daemon running, and uninstall also removes the plist and clears
the variable. This bridge mode does not forward Desktop's per-launch `-c`
overrides or browser/app-tool environment, so Desktop-only Computer
Use/Browser tooling may be reduced until Desktop supports shared attachment
with them; a real-Mac check of signed/App Store GUI environment inheritance
remains manual.

**Linux.** Linux has no supported ChatGPT Desktop; companion runs headless from
the systemd user unit. `cola autostart enable` writes
`ExecStart=<cola> companion run` with `KillMode=process`, so at login — when the
active client is Codex and `start_server` allows a start — the supervisor starts
the shared `codex app-server daemon` first and then supervises cola (a
non-Codex active client only supervises cola); it creates no Desktop bridge,
Desktop environment, or Desktop topology. `cola companion status`/`doctor`
report the direct AF_UNIX topology and mark Desktop mode, bridge, and Desktop
checks as not applicable instead of claiming a Desktop shared setup; an existing
cola-only systemd unit is flagged with the `cola autostart enable` migration
remedy. `cola companion mode` and `cola companion desktop` refuse on Linux and
point at `codex` or `codex --remote unix://...`. There is no separate
`cola companion stop` command: `cola stop` (or `systemctl --user stop
cola.service`) stops the supervised cola/helpers and leaves the shared daemon,
while `cola companion uninstall --yes` also removes the autostart registration.
On SIGTERM/SIGINT the supervisor stops the companion-owned cola/bridge/helpers
and exits cleanly, leaving the shared Codex daemon running; `cola stop`,
`systemctl --user restart cola.service`, and updates do not stop the user's
daemon (`codex app-server daemon stop` stops it).

The companion never copies or fabricates Desktop's per-thread capability config
or environment. cola now holds Codex `thread/resume` subscriptions only while
they are needed (its own active turn, a pending permission/question, or a live
card renderer); an idle mapped session releases its subscription after a short
grace and is observed read-only through `thread/status/changed`, `thread/read`
and `thread/turns/list`. The next Feishu message re-subscribes without carrying
config overrides, preserving any per-thread config Desktop applied while the
thread had no subscriber. Before launching Desktop in shared mode the companion
first ensures the app-server daemon and bridge are ready, then asks a running cola
through
an internal handoff channel to release its idle mapped subscriptions (mappings
and cards stay), so Desktop's first resume reaches the thread at zero
subscribers and applies fresh config immediately without waiting for the 60 s
unload grace. Active turns and pending requests are never released. A pending
permission/question raised before cola re-subscribes is recovered on reattach
when the server replays it — the pinned Codex app-server replays the request on
`thread/resume` while the thread is loaded, and cola attempts that reattach for
persisted pending surfaces and re-adopts the existing card under its old id
(#1298). A server that does not replay, or a thread
that unloaded, leaves the request answerable only in Desktop/CLI or by
re-triggering; a closed Codex connection logs a warning naming the requests cola
can no longer answer on that connection, and a restarted cola warns if a
reattach still did not recover a persisted request. A thread that did unload
cold loses Desktop's per-thread config (for
example `artifact_session` or in-app browser environment); capability
diagnostics report that absence honestly (#1440/#1295). The bridge is a
temporary compatibility shim for the undocumented `CODEX_APP_SERVER_WS_URL`
override (#986): it binds loopback
only, rejects connections from other local users on Windows, and caps concurrent
connections.

### `[bridge]` — all optional

```toml
[bridge]
# session_file = "~/.cola/sessions.json"
# access_file = "~/.cola/access.json"
# work_dir = "/path/to/a/project"
# default_auto_accept = true
# group_completion_notice = true
# long_task_notice = true
# instant_reminder = true
# log_days = 14
# default_client = "default"
```

- **`session_file`** — where the thread↔session mapping is persisted.
- **`access_file`** — where the Access List (the Host, ADR-0035) is persisted.
  A missing file means the bot is unclaimed and refuses every message until
  `/claim`.
- **`work_dir`** — default directory for new sessions when a conversation has no
  active session (fresh chat, or after `/switch forget`). Defaults to the process
  cwd. `/new` inherits the active session's directory (or the pending's);
  `/dir` names an explicit one. Both only declare the session: it is created by
  the conversation's next message.
- **`default_auto_accept`** — **off by default**: sessions cola creates (a fresh
  chat's first message, `/new`, `/dir`, `/topic`, and a 404 recreate) start with
  Auto-Accept on, so their tool-permission requests are answered automatically
  instead of surfacing a card. Adopting an existing session never enables it —
  the session keeps its own state — and `/autoaccept off` still turns it off per
  session.
- **`group_completion_notice`** — in group chats, reply to the requester with a
  short completion notice (the streaming card is patched in place, so it does not
  push a new notification). `false` disables it. p2p chats don't need it.
- **`instant_reminder`** — opt-in, **off by default**: use
  Feishu's Instant Reminder to pin the Chat or Topic at the top of the
  requester's message list while a permission or question is pending. The pin
  clears the moment the wait is resolved; it is a **state** that stays until
  you act, so it cannot be missed the way a message can. A Chat or Topic has
  one pin: the newest wait owns it, and when that wait resolves the next
  pending wait takes it immediately. The pin means "this Chat or Topic still
  needs you" — the card title in the preview says why (等待你的授权 ·
  等待你的回答 · both merged into 等待你的授权/回答). Requires the
  `im:datasync.feed_card.time_sensitive:write` scope; without it pinning is
  skipped (a log line only) and everything else keeps working. Live pins are
  persisted beside the session mapping and cleared at startup if a crash
  orphaned them (retrying a failed clear on the next start). If cola is
  permanently gone the pin stays — that is app-controlled platform state, and
  the Feishu client offers no cancel; marking the conversation 完成 dismisses
  it, but new activity pins it again. The waiting card
  is also message-pinned under the same opt-in, so opening the chat leads to
  it. A directory-owned **Location Form** takes that message pin too, without
  an Instant Reminder: it has no Turn to own one, but the pin keeps the
  waiting card findable, and it is released when the card is answered,
  cancelled, deferred or goes stale.
- **`long_task_notice`** — **off by default**: in p2p, reply to the requester's
  message when a turn ran at least 5 minutes, so a long task's end is announced
  by a new message. The streaming card is patched in place, which neither
  pushes a notification nor bumps the conversation, so without this a long
  task's end is easy to miss; a short turn stays silent. Group chats already
  notify on every turn via `group_completion_notice`.
- **`log_days`** — how many days of rotated daily logs to keep (default 14).
- **`default_client`** — the id of the active Agent Client; see
  `[clients.<id>]` above. Unset means `default` (`[opencode]`).

### `[review]` — all optional

```toml
[review]
# base = "origin/main"
```

- **`base`** — the base ref `/diff` compares the working tree against when the
  command names none. Unset resolves `origin/main`, then `main`, and errors if
  neither exists. `/diff --base <ref>` overrides it for that call.

### `[worktree]` — all optional

```toml
[worktree]
# root = ".worktrees"
# base = "origin/main"
```

- **`root`** — the parent directory `/topic --worktree` / `/new --worktree`
  creates checkouts in. A relative value resolves against the project's
  **primary checkout** (the main worktree, not the session's own directory —
  that session may itself be in a linked worktree); an absolute path is used
  as given. Defaults to `.worktrees`. OpenCode's own `worktree.directory` in a
  project's `opencode.json` is a separate setting read by the desktop/TUI;
  cola reads only this one, so set both to the same value when the two clients
  should agree.
- **`base`** — the integration ref a new checkout starts from. Unset runs
  `origin/HEAD`, then `origin/main`, `origin/master`, `main`, `master`; an
  explicit `--base` on the command wins. The chosen ref is resolved to a SHA
  when the command runs, so a later move cannot change what was promised. A
  configured ref that does not resolve refuses the command instead of silently
  falling through to another branch.

## Run

```bash
nohup cola >/dev/null 2>&1 &
```

cola attaches to an already-running OpenCode server automatically; with the
default `auto` policy it starts its own server on demand, so no manual
`opencode serve` is needed. If no config file exists yet, cola prints a hint
telling you where to put one and exits.

## Permission requests

A permission request renders on a card with Allow once, Always allow, Deny and
the Auto-Accept toggle. When its target is too long for the card — the summed
targets past cola's **Permission Display Budget**, or the rendered body past the
single-element ceiling — cola does not decline it: the full command is delivered
in a **companion message** in the chat — a Rich Text Message; text past that
lane's cap, or a `post` send that definitely fails, falls to a File Message —
and the card shows a summary of the target. Read the full command in the chat,
then approve the request from the card as usual.

When the request has a card target and the companion cannot be delivered, cola
neither approves unseen text nor drops the request: the card explains the risk
and asks for a second confirmation before approving. While it is still pending,
the original client — the TUI or desktop app attached to the same session —
remains the place to inspect it. A request with no card target at all cannot
offer that fallback: cola declines it on the server, and no card can be
delivered — the reason card itself needs a target — so it is settled without
one rather than left pending.

An **Auto-Accept** session keeps its own rule: it answers every permission
unseen and logs each approval, including an over-budget target. See
`/autoaccept` below for the command form.

## Directory-owned MCP requests

An MCP server attached to a directory can ask for input while it serves a tool.
OpenCode raises that request without a Session — the server belongs to the
directory, not to any one conversation — so cola calls it a **Location Form**.
It is delivered once as its own card into the **newest mapped Session** of the
directory that raised it: a Chat gets a message at the chat's top level, and a
Topic gets a reply inside the topic (if the topic's anchor cannot be found, the
push waits for the next sweep rather than posting in the Chat lobby). With no
mapped Chat/Topic, nothing is sent.

The card names the asking MCP server, its message and the directory. Any
Principal on the Access List may answer in that Chat/Topic. The answer commits
the **whole directory** — every Session using it — and, because a pooled MCP
connection may be shared, it may also commit other directories using the same
connection. The card always carries that warning; the wire gives cola no way to
tell a caller-attributed request from a shared one.

Use **稍后** to withdraw the card without declining: the form stays pending and
the tool call is not failed, and the card's message pin is released. The
withdrawn card says you can reopen it later with `/mcp`. Only an explicit
**取消** declines. cola never declines a Location Form on a timer. A
URL-mode elicitation shows its link plus an acknowledgement; a secret field
(password or token) is never collected on a shared card — the refusal applies
to **every** elicitation form, session-backed or directory-owned — so the card
shows the secret-input reason and offers only a decline. A session-backed form
without such a field keeps its ordinary Question card.

Push and dismissal decisions survive a cola restart. A restart re-adopts a card
that is still live instead of posting a second one; a form you deferred with
**稍后** stays withdrawn — it is not pushed again — while cola lists the form
pending. A single complete listing that transiently misses it does not end the
dismissal; a short run of complete listings without it drops the decision, and a
later re-listing is treated as a new request that may be delivered again. A
partway selection of clicked options and multi-select toggles — including a
custom entry you added to a multi-select — is remembered across a restart, so
the live card and what its confirm/submit sends stay in agreement; you do not
have to reselect those. A free-text single-select answer or numeric box is not a
toggle and is never written to disk, so it may need re-entering after a restart.
That memory is best-effort like the rest of the card mirror: a failed mirror
write can require a reselect. The
「稍后」 decision is written before the card is withdrawn, so a failed record
write leaves the card live and answerable rather than leaving a terminal card
that no longer says it is waiting; a failed or timed-out withdrawal after that
point is still reopenable through `/mcp`. If the card PATCH failed or its
response was lost after the dismissal was saved, the defer still stands and its
pin is released; the old card may remain live while `/mcp` reopens a fresh card
— two live cards, a duplicate rather than a stranded form; answering either
settles the form. Recovery is best-effort: a failed push
record or a timed-out send can still duplicate a card after a restart, exactly
as any standalone card can, and cola does not claim otherwise. Once a form has
left the pending list and cola can still speak for its directory, its record is
dropped; a directory whose listing failed, or that is no longer mapped, is never
treated as gone, so a directory that recovers does not re-push a form you
already deferred.

A reply that fails because the form is gone (404) is **retryable**: the card
and its record stay, and cola tells you the answer did not land. Only a later
sweep that no longer lists the form withdraws the card. A form already settled
by another client (409) is the ordinary "handled" path. A failed push is
retried on the next complete sweep.

`/mcp` is the read-only pull surface for the current project directory: it
lists that directory's MCP server statuses — including `needs_auth`, which means
the server has no usable credential and must be signed in before its form can
be answered — and **only** its pending Location Forms. Session-backed questions
keep their own cards and never appear there. A form you deferred with 「稍后」
gets a 「重新打开」 control: it sends a fresh card first and clears the dismissal
only after the send lands, so a failed send leaves the form withdrawn and
retryable. The reopen sends inside the click; if it outlives cola's callback
budget, only the `/mcp` card's repaint may be lost — the fresh form card and the
cleared dismissal are already committed. `/mcp` never connects, disconnects,
adds, removes or signs in to an MCP server, and never browses resources. On an Agent Client without the full
status + Location Form surface it answers 不可用 rather than pretending.

Session-backed elicitations keep their normal Question card and reminder. A
session-less form that is not marked as an MCP elicitation, and a permission
with no Session, keep the old one-warning-and-skip behaviour.

## Multi-client sync

cola adds no per-client adapter: sync happens at the **server + shared store +
session** layer. If every client talks to one default-store server and opens the
same session, a prompt from any of them reaches the others automatically.

**V2 canonical server.** OpenCode V2's `opencode serve --service` is the
machine-wide rendezvous the TUI, the desktop app and the Web UI resolve from
zero arguments — a bare `opencode` *is* that process. cola starts it when no
server is running (`start_server = "auto"` or `"eager"`) and otherwise attaches
to the running one. V1 has no service and keeps using `serve --port`.

**Restarting under autostart.** When cola runs from its systemd **user** unit
(autostart), the unit's default `KillMode=control-group` stops the Shared
Service cola started along with cola — on `systemctl --user restart cola` and on
a `/restart` the unit's process handles. That is the unit's cgroup boundary, not
a cola leak: cola detaches the daemon into its own process group, but the unit
still owns every process it started. To keep the service independent of cola,
start it yourself with `opencode service start` before cola (or run cola outside
the unit), or set `KillMode=process` on the unit so a restart stops only cola.
Started any other way, the service outlives cola.

**OpenChamber** raises its own managed server on a random port instead of
reading the registration file, so it does not sync until you point it at the
service:

```bash
OPENCODE_HOST=$(jq -r .url "${XDG_STATE_HOME:-$HOME/.local/state}/opencode/service.json") \
OPENCODE_SERVER_PASSWORD=$(jq -r .password "${XDG_STATE_HOME:-$HOME/.local/state}/opencode/service.json") \
OPENCODE_SKIP_START=true openchamber
```

The registration lives under `$XDG_STATE_HOME` (default `~/.local/state`) —
the state home the daemon resolved when it registered itself, which is the same
one cola reads. `OPENCODE_HOST` must carry an explicit port and no path.
`OPENCODE_SERVER_PASSWORD` is the name OpenChamber reads for the server's
password (OpenCode's server also accepts `OPENCODE_PASSWORD`, but OpenChamber
does not). `OPENCODE_SKIP_START=true` makes OpenChamber attach instead of
raising its own server; without it, it launches that random-port managed server
again.

**The same session is the only lever.** One server is not enough — both sides
must open the same session:

| Client | Join the shared session with |
| --- | --- |
| TUI | `opencode -s <session id>` |
| Feishu | `/switch <id\|short hash\|title>` |

`/new` switches the Active Session; open that new session in the TUI with `-s`
and the two keep syncing. Non-active sessions are not followed: an external
message or reply there is not pushed to Feishu (ADR-0017), while
permission/question cards are still raised, because those are polled per
directory rather than per session.

**Two servers.** With more than one default-store server running, cola picks
exactly one, deterministically — a Shared Service beats a Coexistent Server
beats cola's Owned Server. It never aggregates them, and two servers do not
share sessions, so do not expect both to sync. The log warns which server was
chosen and which were ignored, and
[`cola status`](#inspect-status--doctor--config) lists the ignored ones.

**Config semantics.** `[opencode] url` is a tiebreaker among servers of the same
class — never a pin, and it cannot outrank the service class. `start_server`
keeps its three states: `auto` starts a server only when a message needs one,
`eager` starts it at boot, and `never` attaches only. `opencode service set
disabled true` (OpenCode's own setting) makes cola skip starting the service; it
then attaches a running server, or falls back to its Owned `serve --port`.

## Claim (private by default)

This is the **advanced / headless fallback** for naming the Host when
`cola setup` cannot confirm it (non-TTY, declined confirmation, or an existing
configured-but-unclaimed instance). A fresh or upgraded cola starts
**unclaimed**: it refuses every message. The
startup log prints a one-time **claim code** (8 characters, no ambiguous
glyphs); name the Host（机主）by sending it from a **private chat** with the bot:

    /claim <code>

- Look for `认领码` in the log (`~/.cola/cola.log`, or the terminal when it is
  attached). The code rotates on every restart and is never written to disk.
- A group `/claim` is refused — claiming is a private act.
- After a successful claim only the Host may use the bot; everyone else gets a
  short refusal. The Host's `open_id` is stored in the Access List
  (`[bridge] access_file`), so restarts and upgrades never re-claim.
- To replace the Host from the machine, run `cola claim reset`. It returns the
  Access List to unclaimed and, when a daemon is running, restarts it through
  `cola restart` so the replacement prints a fresh claim code; with no daemon
  the next start prints it. The old Host is denied and any Feishu user who
  redeems the new code in a private chat becomes Host — no app ownership needed.
- Rebuilding the Feishu app changes every user's `open_id`: delete the Access
  List file and claim again with the new code.

## Autostart

Register cola to start at boot/login. The companion supervisor is the started
process on every platform, so it can launch the shared Codex daemon before
cola and restart crashed components:

- **Linux**: `cola autostart enable` writes a systemd **user** unit
  (`~/.config/systemd/user/cola.service`) whose `ExecStart` runs
  `cola companion run` with `KillMode=process` and enables it, so login starts
  the shared Codex daemon before cola without putting the daemon in cola's
  kill group. Run `loginctl enable-linger $USER` (printed as a hint) so the
  service runs without a logged-in desktop session. A pre-existing unit that
  launches `cola` directly keeps working until upgraded; re-run
  `cola autostart enable` (and restart the unit or sign in again) to migrate.
- **macOS**: writes and reloads a LaunchAgent
  (`~/Library/LaunchAgents/com.cola.bot.plist`) whose `ProgramArguments` run
  `cola companion run` with a `PATH`/`CODEX_HOME` environment snapshot, so
  login starts the shared Codex daemon before cola. A pre-existing plist that
  launches `cola` directly is reported by companion status/doctor; re-run
  `cola autostart enable` to migrate.
- **Windows**: writes an `HKCU\...\Run` registry value for the sibling
  `cola-companion.exe` (falling back to `cola.exe` when absent), starts the
  hidden companion supervisor immediately, and supervises cola plus the Codex
  daemon/bridge lifecycle (#1048, #1257). `cola autostart status` names both the
  registration and whether the supervisor is running.

`cola autostart disable` stops the running instance and removes the registration
(see [Stop](#stop)); `cola autostart status` shows whether it is installed.

> **Important**: `enable` snapshots the **current binary path** into the
> Autostart registration, your **current PATH**, and (on Linux and macOS) your
> **current CODEX_HOME** when set. Run it after installing (and before moving
> the binary), and re-run it if you ever relocate cola, `opencode`, or
> `CODEX_HOME`.

## Stop

`cola stop` stops the running cola instance; when a companion supervisor is running it stops the supervised cola and its bridge/helpers first so cola is not revived (on Linux and macOS the shared Codex daemon is left running):

- It goes through the platform **supervisor** first (systemd `stop` / launchd
  `bootout`) when an autostart registration is installed — a LaunchAgent with
  `KeepAlive` would otherwise respawn a directly-killed process — then falls
  back to terminating the singleton lock's holder by PID.
- On an interactive terminal it asks first (a running turn's card is
  truncated); `--yes` skips the prompt, and a non-interactive run never
  prompts, so scripts are unaffected.
- Nothing running prints `cola 未运行` and exits 0. The OpenCode server cola
  started is left running: it is a shared-store endpoint other clients may
  still use.

`cola autostart disable` does both — it stops the instance, then removes the
registration (a failed stop still unregisters, with a non-zero exit). It also
stops a supervised instance that is still starting up (or crash-looping) and
has not taken the singleton lock yet: the registration, not the lock, tells
`disable` what to stop. `cola stop` leaves the registration alone, so the next
boot starts cola again.

## Logs

cola always appends to a log file — by default `~/.cola/cola.log` (no ANSI
codes), overridable with `--log-file`. A restart never wipes history (append, not
overwrite). Logs rotate **daily**: yesterday's content moves to
`cola-YYYY-MM-DD.log` and older files are swept after `[bridge] log_days`
(default 14). Cross-day sessions are queried with
`grep session_id=... cola-*.log`. When stdout is a real terminal, logs also
mirror there; a redirected stdout gets no cola logs, keeping the redirect target
clean.

`cola logs` prints the tail of the log file (`-n N` lines, default 50);
`--date YYYY-MM-DD` reads a rotated day's file, and `-f` follows new lines,
reopening the fresh file across a midnight rotation.

## Inspect (status / doctor / config)

`cola status` prints a one-shot snapshot: run state, autostart, claim, the
resolved config and log paths, the active agent client (its id, kind, endpoint,
attachment and advertised capabilities), and the attached OpenCode server with
its generation. `--json` emits the same facts for scripts; the new `client`
object carries the client-scoped rows and the existing keys are unchanged.

`cola doctor` runs the checks a support request needs — config parse, Feishu
credentials, the client binary and runtime, the singleton lock, the log path,
and the autostart binary path — each with a ✅/⚠️/❌ mark and a summary, and exits
non-zero when a check fails. For Feishu it also reads back the app's scopes,
tenant grants, event subscription, callbacks and publish/approval state, naming
each missing item and pointing to `cola setup`; a pending admin approval is a
warning (待审批), not a failure. For an OpenCode client it probes the shared server
as before; for a Codex client it reports the app-server daemon, whether your own
client is attached to it, and whether the runtime advertises the expected
surface. Attachment is proven from the client process's socket evidence where
the platform exposes it — open descriptors on Linux (`/proc`, `ss`) and `lsof`
peer-address pairing on macOS — never from its argv alone. On Windows only
process identity and `--remote` argv are visible, so a local client there is
reported as unverified rather than attached; the Codex platform section above
explains what that means and names the app-server daemon's preconditions. An
argv match that cannot be proven is a warning, while a `--no-daemon` client or
one pointed at another endpoint is a named failure. The same startup-viability
rules as `cola setup`'s preflight apply: a startable-but-absent service is a
hint when the client's `start_server` policy allows a start and the required
binary is present, while an attach-only (`start_server = "never"`) missing
service, a missing required binary or a failed connection fails. With
no local client at all (a Feishu-only deployment) the check passes, because
there is nothing to attach. For a Codex client doctor also checks the runtime
paths referenced by `mcp_servers.node_repl.command` in `config.toml` and by
plugin `.mcp.json` commands; a missing path is a warning naming the stale path
and the remedy (open and restart ChatGPT Desktop once so it refreshes
runtime/config/plugins). For an active Codex client, `cola doctor` also reports a
`Codex Computer Use` row with the resolved runtime/bundle path and version,
enabled/disabled/unsupported state, whether model-facing instructions come
from a matching Desktop cache (`desktop-cache-rich`) or the package-only minimal
fallback (`package-only-minimal`), and the Computer Use transport mode
(`helper-host` or `legacy-disable-sandbox`). Disabled with a runtime present is
informational; enabled with a missing/stale path is a named failure that
includes the checked path and a repair/reinstall/restart-Desktop remedy. On a
fresh `CODEX_HOME` the helper may add `notify = [<runtime>, "turn-ended"]` to
`config.toml`; cola neither vendors nor downloads the runtime or plugin, and
non-Windows hosts are reported unsupported rather than failing default chats.
`cola doctor --json` emits its checks and local
Agent Client verdict as JSON. If the token's elevation cannot be read at all, doctor
warns rather than passing, runs only the read-only diagnosis, and skips the
real-turn probe so no provider spend can occur.

`cola doctor` proves the configured provider can complete a real turn: it starts
a minimal turn on a scratch thread on the **shared** daemon (which cola does not
own) and observes `turn/completed`, failing on a retryable or terminal error or
when the turn does not finish within its 60-second budget. That call writes to
the shared daemon and **may incur provider spend**: doctor starts the named
scratch thread, then interrupts the turn while it is live and deletes the thread
(a cleanup failure is reported as a warning). `--no-turn-check` skips the probe;
`--check-turn` is accepted as a no-op alias for scripts written against the
previous release. No check reads a ChatGPT account state: a provider-keyed
`[model_providers.*]` setup is fully green.

`cola config path|show|validate` prints the resolved config path, the effective
config with the app secret masked, or a parse check. `cola version` mirrors
`--version`. `cola completions <shell>` prints a completion script; with
`--install` it writes that script into the shell's user completion directory
(honoring `XDG_DATA_HOME`/`XDG_CONFIG_HOME`, `--dry-run` to preview, the shell
inferred from `$SHELL` when omitted), never overwriting a file cola did not
generate. Automatic install is Unix-only, and a symlinked completion, a
hard-linked one, or a symlinked directory component is refused rather than
followed. PowerShell has
no automatic install — redirect the script and source it from `$PROFILE` — and
zsh prints the directory to add to `fpath`.

## Singleton lock & restart

Only one cola may run at a time (two would double-handle Feishu events). The
lock lives at `~/.cola/cola.lock`.

- Starting cola while another runs, **non-interactively**: cola refuses and
  prints a clear message. Take over with `cola --replace`, or from Feishu send
  the old instance `/restart`.
- Starting interactively (a terminal): cola asks
  `⚠️ 另一个 cola 实例（PID x）正在运行。是否替换它并接管？[y/N]`.
- `/restart` re-execs cola itself with `--replace` (keeping its startup args and
  log redirect), so the new process always takes over the lock. The takeover is
  robust to the old instance mid-`exit()`: an owner that is no longer
  functionally alive (dead, a zombie, or tearing down) is reclaimed instead of
  blocking the restart.
- Under a systemd unit, `/restart` (like `/update`) does NOT spawn a child — it
  exits with a restart code and lets the unit's `Restart=on-failure` bring cola
  back up from the same ExecStart.

`cola restart [-y]` restarts the running instance without a manual
stop-then-start: through the platform supervisor when it owns the running
instance, otherwise by re-execing the lock holder's own command line and
working directory detached (plus `--replace`). Both paths verify a new instance
took the lock before reporting success.

## Self-update

`/update` (Feishu) or `cola update [--check]` updates whichever channel cola
was installed through.

- **GitHub Releases installs**: checks GitHub Releases, downloads the binaries for
  your platform, verifies them against the release's `SHA256SUMS`, replaces the
  running `cola` binary and its sibling `cola-companion` launcher as one
  same-version unit, and restarts. If replacing the main binary fails, the
  companion replacement is rolled back so the old pair stays usable; the
  launcher is version-agnostic, so a transition overlap still launches the old
  binary. The binary's directory must be **user-writable** (see
  [Install](#install)). Under a systemd unit the restart hands back to
  `Restart=on-failure`; elsewhere cola re-execs itself.
- **cargo installs** (`cargo install colark` / `cargo binstall colark`): cola
  detects cargo's install receipt and replaces nothing. It checks the crates.io
  version and replies with the command to run: `cargo install colark` — which
  compiles from source — or `cargo binstall colark`, which downloads the
  prebuilt release asset; add `--force` if cargo answers "already installed".
  Updating through cargo keeps its install bookkeeping (`cargo install --list`,
  cargo-update) truthful.
- Platforms without a prebuilt binary (e.g. Linux aarch64) report that instead
  of failing.

## Feishu commands

Unrecognized `/...` commands are forwarded to OpenCode. `/help <command>` shows
detailed help for any of these.

| Command | What it does |
| --- | --- |
| `/dir <path> [name]` | Declare a new session rooted at `<path>` — created by the next message |
| `/claim <code>` | Claim this cola as Host (private chat only; code from the startup log) |
| `/cat <path>` | Open a Host file in a File Viewer card: text uses a fenced code block with an extension language hint (a markdown file keeps its source and offers a 「📖 渲染预览」 toggle), `.csv`/`.tsv` uses a markdown table, and images are embedded when Feishu's limits allow. Other binary files, images beyond those limits and text beyond the 8 MB preview cap use the File Message lane only up to Feishu's 30 MB upload cap; above it, nothing is sent and the card says 未发送. The card names the resolved path, size and type. `/cat <directory>` opens the Directory Browser there; bare `/cat` answers with usage (`/help cat` gives details). `~` expands, relative paths resolve against the session directory (the current project while a session is pending), and absolute paths resolve as absolute paths, including outside the session directory |
| `/diff [--base <ref>]` | Send this branch's **repository review** as one self-contained HTML File Message: committed changes since the fork point, uncommitted tracked changes, and untracked files. The base is `--base`, else `[review] base`, else `origin/main`, else `main`; cola never fetches, never stages entries (no `git add -N`) and never changes tracked content; git may refresh index stat data. Runs in the conversation's current project directory and replies to the command message (its chat or topic). An empty review answers `分支 <branch> 相对 <base> 没有改动`, while an empty repository with no commit answers `仓库还没有提交，没有可对比的改动。`; non-git directories and missing bases answer their own readable error. One `/diff` per chat per 10 seconds (`稍后再试`) |
| `/dir` | Recent Directories card: pick a folder and declare a session there, or open it as a fresh topic (每行「建话题」= `/topic <dir>` 的免打字版); its 📁 浏览目录 button opens a filesystem browser — drill into subdirectories, type a path (前往 browses it, 选择 declares it), toggle dot-directories, filter child names |
| `/dir clean` | Preview cola's mappings and Pendings whose directory no longer exists — the count, the paths, and the `--yes` form that removes them in one store write. References only: no file, no git metadata and no server Session is deleted; a removed Session is still on the server and can be re-adopted with `/switch`. A stat error other than "not found / not a directory" reads as live. Refused in a bound topic |
| `/topic --worktree [--name <title>] [--branch <branch>] [--base <ref>]` | Open a topic whose first message creates a linked checkout in the current project and starts the session there. Nothing is created at command time, so closing the topic leaves no checkout. The cover names the target, the branch and `base @ sha` before the first message. `--name` is the session title (any language); `--branch` is the full branch name — a repository-style `<type>/<slug>` such as `feat/fix-login` is fine, and the checkout directory takes its last segment (`fix-login`); omitted: derived from an ASCII title, else a `YYYYMMDD-1` token; no `wt/` prefix is added. `--base` overrides the integration ladder and is resolved to a SHA. The checkout is a sibling under `<root>` (default `.worktrees`), never nested in a linked source. A directory collision suffixes only the directory; the branch keeps the name you typed |
| `/new --worktree [--name <title>] [--branch <branch>] [--base <ref>]` | The same checkout intent in the current conversation — the first message creates the checkout and the session in it |
| `/worktree` | Show the pending checkout intent: target, branch, `base @ sha`, source. `/worktree --branch <branch>` / `--base <ref>` adjust it before the first message; after the checkout exists they refuse (the directory is fixed). The old read-only inventory card is retired — list checkouts with `/run git worktree list` and enter one with `/dir <path>` |
| `/switch` | Session card: browse / search / adopt / new |
| `/switch <kw>` | Switch to a session by name/dir/id (adopts foreign ones; no match opens the card pre-filtered) |
| `/switch <id> [--force]` | Take over a session by id/title |
| `/switch forget` | Un-map this chat's session (the server session stays) |
| `/sub` | Child-session card: the current session's direct child sessions, read-only (运行中/空闲 per row) |
| `/sub list [kw]` | Same card, filtered by keyword (title/dir/id); the filter and page round-trip like `/switch` |
| `/sub attach <id\|标题> [--force]` | Take over one of the current session's direct child sessions into this chat (one-line confirmation carrying the session's status; `--force` steals a mapping owned by another chat) |
| `/new [name]` | Declare a new session in the current project — created by the next message (no session → default dir) |
| `/topic [dir] [name]` | Open a new Feishu topic in `<dir>`; its first message creates the session (bare `/topic` uses the current project) |
| `/topic --adopt <kw> [--force]` | Open a topic around an existing session |
| `/name <name>` | Rename current session (server-side, visible to all clients; on a pending, set the creation title) |
| `/stop` | Interrupt execution |
| `/background` | Move the session's blocking foreground shell/subagent work into the background: it keeps running while the agent continues this turn, and the existing background notice resumes the card when it finishes. Opposite of `/stop` (which interrupts and ends the work). An idle session answers 「当前没有正在执行的工作。」 and skips the write; with no blocking foreground tool the write is an idle no-op. Only OpenCode V2 provides the endpoint (V1/Codex answer 不可用); `/bg` is a hidden alias |
| `/compact` | Compact context |
| `/card` | Pull the live card down to the newest position after mid-turn command replies bury it; with nothing rendering the Session, read it once and post a read-only Session card (status, how many requests wait for you, the last four messages), or — when the read is busy/waiting on a run cola did not start — follow that run to its end on the same card. On Codex the card also carries, when the server reports them, a read-only current-mode line (the thread's approval policy and sandbox; omitted when unknown or unsupported), and the session's capability summary from `mcpServerStatus/list` (each MCP server's state, a failed server's `runtimeStatus`/`toolsError` reason, and an honest explanation when Desktop-only capabilities such as `artifact_session` or the in-app browser are absent or unavailable; it never claims a pending Desktop approval). A run cola itself started stays a static read, and a static read never promises refreshes |
| `/agent <name>` | Switch agent (takes effect next message; persisted; `--reset` clears to the server default) |
| `/model <p/m>` | Switch model (OpenCode: takes effect next message, persisted; Codex: records a one-shot pick for a live thread's next new message, dropped on restart; a Pending Session keeps its creation pick) |
| `/mode` / `/mode <approval> [sandbox]` | Show or change the current Codex **Active Session**'s approval policy (`untrusted`/`on-request`/`never`) and sandbox (`read-only`/`workspace-write`/`danger-full-access`). Bare `/mode` opens a dedicated control card (one button per value, no form or overflow) showing current values; the text form applies the same validation. Only changed fields are sent to `thread/settings/update` (never `config`); a loaded per-thread config override survives, and `thread/resume` overrides are never used as a fallback. Widening to `danger-full-access` or `never` posts an explicit confirmation card naming the change and consequence; closing, cancelling or declining it sends no mutation, while tightening applies directly. A Pending Session gets an Active-session-only refusal without a server call and keeps `[clients.codex]` new-thread defaults; a client without Thread Settings answers 不可用, and a server without `thread/settings/update` stays read-only where readable and refuses mutation with a named unsupported message |
| `/think [level]` | Set/clear thinking level, per model (OpenCode: next message, persisted; Codex: one-shot for a live thread's next new message, dropped on restart; a Pending Session keeps its creation level) |
| `#<id> [#<id> …] [text]` | Load OpenCode skills into this message's prompt (e.g. `#implement-spec 644`); the whole message is submitted verbatim, and a `#<id>` that matches no skill stays plain text (`#644`, `C#caveman` and `##foreman` are never skill tokens). A bare `/skill` opens the skill picker — searchable by id/name/description and paged 20 rows at a time — and `/skill <id>` is an alias for ids the `#` form cannot type (`2fa-helper`, `web_scrape`) |
| `/autoaccept [on\|off]` | Show/switch auto-allowing tool-permission requests for this session. Every request is approved unseen, including a target the card cannot show in full (an over-long command); each such approval is logged with its request id and target length |
| `/restart` | Restart cola (keeps startup args + log redirect) |
| `/restart-runtime` | Restart this Agent Client's runtime where cola may touch it (an OpenCode server cola started, or the V2 Shared Service through its own `opencode service restart`; `/restart-opencode` is an alias). A runtime cola does not own — another tool's server, Codex's app-server daemon — is never restarted. While cola is busy it asks once on a confirmation card |
| `/update` | Update cola via its install channel (GitHub Releases self-update, or the cargo command for `cargo install`/`cargo binstall` installs) |
| `/version` | Show cola version and build provenance (release / crates.io / dev build) |
| `/status` | Show the current model/level, next-turn pending pick, and a short session summary |
| `/mcp` | Read-only: the current project directory's MCP server statuses (including a clear `needs_auth` sign-in indication) and **only** that directory's pending Location Forms. A form deferred with 「稍后」 has a 「重新打开」 control that sends it as a fresh card first and clears the dismissal only after the send lands, so a failed send leaves it withdrawn and retryable. It never connects, disconnects, adds, removes, signs in to or browses MCP servers/resources. Unavailable on an Agent Client without the status + Location Form surface |
| `/help [command]` | List commands, or show detailed help for one |

Notes:

- `/cat` reads bytes on the Host where cola runs — no model is involved, and the
  behavior is the same across OpenCode generations. The viewer names the resolved
  path, size and type; text appears in a language-hinted fenced block (an
  unsupported language hint falls back to plain text; large text previews page
  by lines), `.csv`/`.tsv` as a markdown table, and images are embedded when
  Feishu's limits allow. Other binary files, images beyond those limits and text
  beyond the 8 MB preview cap use the File Message lane only up to Feishu's 30 MB
  upload cap; past it, nothing is sent and the card says 未发送. A preview that
  cannot fit in the card may use the Rich Text Message lane, subject to Feishu's
  rendering; content beyond that lane's 30 KB budget uses the File Message lane
  (subject to the same upload cap). The card reports the delivery outcome.
  「发为文件」 sends the original bytes as one File Message. It remains available
  for text, embedded-image and Rich Text previews; it is suppressed after a File
  Message has already carried the bytes. If a File Message send times out, the
  card says the result is unknown and does not retry to avoid a duplicate.
  For a markdown file (`.md`/`.markdown`/`.mark`) the card keeps its source
  preview and offers the document's **rendered** text behind its first button
  「📖 渲染预览」 (「查看源码」 switches back). A render too large for the card is
  not offered at all; the File Message stays the complete, uncapped render.
  For a **text** `.html`/`.htm` file the transfer **leads** the row as
  「🌐 预览网页」: Feishu renders an uploaded `.html` as a page when the file
  message is opened (inline scripts included), so the File Message is that
  file's real viewer — no card component renders HTML.
  「🔄 重新读取」 re-reads and updates the viewer in
  place. 「📂 所在目录」 opens the file's parent in the Directory Browser;
  「← 返回目录」 returns from a browse-row viewer to its listing. A write/edit
  Tool Panel's folded header names the file it touched, and its 「📂 打开」 button
  rides inside the fold — expand the panel, then open the file in the viewer. A
  `write` panel also previews the content it wrote (fenced with the file's
  language, clipped to the same 3000-character preview a `read` shows, with the
  same truncation note). For
  an HTML page (`.html`/`.htm`) that button instead reads 「🌐 预览网页」 and sends
  the file as one File Message directly, without opening the viewer first: the
  panel already showed the markup, so the page its client renders is the only
  thing left to reach. A File Message
  is a file for the reader to download or hand to the client; cola does **not**
  promise the client will inline-preview it. Feishu's own preview renders
  `.md` and `.html` (measured), but that is the client's behaviour, not
  something cola controls.
- The **Path Scope** (`~` expanded, relative paths resolved from the session
  directory, absolute paths resolved as absolute paths) is a **privacy hint, not a security
  control or boundary**: any path the Host can read is reachable. Missing,
  unreadable and empty paths are reported distinctly with the resolved path.
  Examples: `/cat src/main.rs`, `/cat ~/notes.md`, `/cat /etc/hosts`. A card's
  content is readable by everyone in its chat, so a group chat can read whatever
  a Host opens. The Access List (`/claim`) gates who may **act** in cola (send
  commands or drive a session), not who may **read**: card content is visible to
  everyone in the chat.
- `/diff` answers with a single self-contained `.html` **File Message** (no
  card): open it to read the branch review, with per-file folds and red/green
  hunk shading. The artifact is generated fresh on every call and sent into the
  command's own chat or topic; an empty review sends no file, and a send whose
  outcome is unknown is not retried (a retry could duplicate the message). The
  10-second per-chat cooldown exists to stop a double click from uploading the
  same review twice, so a deliberate re-run after an edit needs a short wait.
- `/new`, `/dir`, `/topic`, `/topic --worktree` and `/new --worktree` only
  **declare** the session — the conversation's next non-command message creates
  it and maps it here, so a mistaken `/new`, `/dir`, `/topic` or worktree flag
  can be corrected with another `/new`, `/dir`, `/switch` or `/topic` before
  then without leaving a session in the shared store. Inside a topic that is
  still waiting for its first message, `/switch <id>` re-points the topic at an
  existing session instead. The `/dir` card's pick and 建话题 follow the same
  timing (建话题's cover card shows 「下一条消息创建」 until then).
- A worktree pending keeps the **source** directory for the whole pending
  window: `/cat`, `/diff` and `/dir` read where the conversation currently
  stands, and `/worktree` names the target it will create. The first message
  creates the checkout from the stored base SHA and then the session inside it,
  so an abandoned pending creates no checkout. This is why a worktree flag is
  safe while a turn is running: it writes an intent and moves nothing, so the
  in-flight step is never interrupted (the reason #428's mid-turn move was a
  dead end). A failed create keeps the pending and the message, and the retry
  reuses the checkout the first attempt made. The first message pays for the
  whole-tree checkout (and the directory instance boot), so cola acknowledges
  it before the Git call; later messages do not pay it again.
- `/sub` is the read-only view of the current session's **child sessions** —
  the ones its `task` tool calls created. Each row carries the child's title,
  id, agent, last activity and live state (运行中 when Busy/Retry, 空闲 when
  Idle), read one status call per rendered row; children of other sessions
  never appear, and only **direct** children are listed (no nested descendants,
  no transcripts). `list <kw>` narrows by title/dir/id, six rows per page, and
  the keyword/page survive every rebuild like the `/switch` card. A
  conversation with no Active Session (or a Pending Session) opens the plain
  empty state. The `/sub list` view is observation only: it never messages a
  child. `/sub attach <id|id-prefix|title> [--force]` takes one of the current
  session's **direct** children over into this chat — the same adoption as
  `/switch` (one text line carrying the session's status — 等待你的确认 / 等待后台任务 /
  运行中 / 需要重试 / 空闲 — never a card, with pending permissions/questions
  surfacing as their own cards; an owner refusal naming the other chat unless
  `--force`, which steals that mapping). The query accepts the same forms as
  `/switch` (exact id, unique id-prefix, title substring), scoped to those
  children: unknown and ambiguous queries are reported, and a session that is
  not a direct child is refused.
  Taking over a running child is allowed and the confirmation line shows its
  live state.
  The parent stays mapped, so `/switch` switches back, and re-running `/sub
  attach` for the already-active child changes nothing. This is cola's only
  sanctioned way to take over a child; no message is ever injected into a
  running one (ADR-0054).
- The `/dir` card's rows are a **union** (ADR-0052): the shared store's session
  directories, the directories cola has mapped — they survive another client
  deleting their sessions — and the conversation's current directory, so 当前
  is always markable and a pending-only directory is never missing. "Recent"
  therefore means what cola knows, not what still exists on the server: a
  directory whose sessions were cleaned up can reappear. `/switch forget` and
  removing the thread are what drop a mapped directory.
- A row whose path no longer exists stays listed and unmarked — the card does
  no filesystem I/O. `/dir clean` previews cola's own references to gone
  directories (this client's mappings and Pendings, never a directory only the
  server list carries) and `/dir clean --yes` removes that set in one store
  write: it collects each removed Session's waiting card, releases its
  client-held stream, and patches a removed Pending's topic cover. It is
  references-only — no file, git metadata or server Session is deleted, and a
  removed Session can be re-adopted with `/switch`. A stat that fails for any
  reason other than "not found / not a directory" reads as live and removes
  nothing.
- The union only holds directories cola already knows; its 「📁 浏览目录」 button
  opens the **Directory Browser** (ADR-0078), which reaches anything on the
  machine: a clickable breadcrumb, drill-down directory rows (repos first,
  📦-marked), then file rows showing each file's name and size under 「子目录与
  文件」. Clicking a file row replaces the browse card with its File Viewer in
  place; 「← 返回目录」 restores that listing, including its page, filter and
  hidden-item setting. The card also has a 「显示隐藏项」 toggle, child-name
  filter, and path form (前往 browses a typed path, 选择 declares a session
  there — like `/dir <path>` without leaving the card). 「没有子目录或文件」
  is shown when the listing is empty; a path that no longer exists falls back to
  its nearest existing ancestor, and only existing directories can be selected.
  **Path Scope is not a security boundary**: the browser can reach any directory
  the Host process can read. In a group chat everyone can read the card, while
  the Access List gates who may act in cola, not who may read.
- `/agent`, `/model`, `/think`, `/autoaccept` are **per-session** and apply from
  the next message; on OpenCode they persist across restarts. On OpenCode 2 the first three are
  durable session state — the pick is written to the session itself (`POST
  /api/session/{id}/model|agent`, the thinking level inside the model ref), so it
  persists with nothing re-sent and other clients on the shared store see it. On
  a session that is still pending (`/new`, `/dir` or `/topic` before its first
  message — including its card forms), the override is recorded on the pending
  and applies to the session the first message creates. A Codex client is the
  exception: on a live thread its `/model` and `/think` are a one-shot
  next-new-message pending, dropped by a restart; a Pending Session's picks are
  stored with the session and survive until it is created — see 「`/model` on a
  Codex client」 below.
  On OpenCode, `/model`'s value must exist on the server cola attaches to; Codex
  validates neither a catalog nor a typed id, so a typo surfaces as the
  provider's own error on the next turn. Bare `/model` opens the picker —
  OpenCode's provider → model levels, Codex's one model page — whose intro shows
  the model the next message will
  actually run (the session's own selection, else `[opencode] model`, else what
  the server recorded). `/compact` and `/stop` need a real session and keep their
  "还没有会话" replies on a pending.
- `/restart-runtime` restarts the active Agent Client's runtime where cola may
  touch it: an OpenCode Owned Server, or the V2 Shared Service through its own
  CLI (`opencode service restart`; cola does not own that service, but its CLI
  is the supported restart path). A server launched by another tool is left alone
  (`NotOwned`), and Codex's app-server daemon is never restarted — run
  `codex app-server daemon restart` yourself. With no runtime running the
  command reports it and starts nothing; the next message starts one under
  `start_server`. If cola is busy, it posts a confirmation card first: a restart
  ends in-flight turns, drops pending questions and permissions, and kills live
  background tasks (`/restart-opencode` is an old alias for the same command).
- Topic rule: inside a topic already bound to a session, `/switch`, `/switch
  <keyword>`, `/switch <id> --force`, `/new`, `/dir` and `/sub attach` are
  rejected — go back to the main conversation. The one exception is `/switch
  forget`: it unbinds instead of selecting, so a bound topic is exactly where it
  is needed — and the only place that can drop that topic's own mapping — the
  server session stays. Afterwards the topic is unbound, so the commands above
  bind it again. Unbinding also removes the topic's anchor records, so from then
  on the topic behaves like a manually-created one: a plain reply quotes the
  thread root/cover card into the prompt (ADR-0023, amendment 2026-11-05). A
  topic that has never bound a session (including a `/topic`-opened topic still
  waiting for its first message) can use them to bind its single session.

### `/model` on a Codex client

Codex's model axis is not a provider → model tree: a provider is a **config
fact**, a model is **per turn**, and the built-in catalog is **global**. Bare
`/model` therefore shows one current line and **one model page** — no provider
page, no provider or pair row, and no 「选择 provider（共 1 个）」 pseudo-level:

- **A pick is recorded, not switched.** `/model` records the choice as a
  one-shot pending **Pending Model** (model plus its `/think` level, in memory)
  and answers 「已记录：将在下一条新消息生效」. The card shows two
  facts: **当前** — the thread's own `provider / model`, refreshed by the newest
  `thread/read` or `thread/settings/updated`, plus the thinking level cola last
  recorded for the session with `/think` (a peer's effort change is **not**
  adopted, so the current line can refresh while the level stays cola's) — and
  **待应用** — the recorded model ref on the current channel (with `@level` when
  `/think` is pending) labelled 「下一条新消息生效」.
  A pick never rewrites the current line before the server has run it, so a
  picker opened after another client changed the thread shows that change, and
  the footer and the picker cannot disagree.
- **The provider is a config fact, stated once on the page.** Codex runs one
  provider per daemon process: the top-level `model_provider` of the daemon's
  own `$CODEX_HOME/config.toml` (default `~/.codex/config.toml`, `openai` when
  it names none). Changing it is an edit to that file plus a daemon restart —
  never a click and never `/model` — and cola never writes it. The page states
  this once and lists only the current provider's models, as
  `<provider>/<model>` refs.
- **A ref naming another provider is refused while the channel is known.** A
  typed `/model <provider>/<model>` whose provider differs from the live
  thread's (or, on a Pending Session, the config's) sends **no request** and
  says the provider is a config fact, naming both channels and pointing at
  `model_provider` plus a restart. The neutral `codex/<id>` is exempt: it names
  no channel, so it is accepted whether or not the channel is known and the
  server resolves the real provider. When the channel cannot be determined — a
  failed `config/read`, no connection — a click and a typed ref are alike
  recorded model-only, and Codex's own error on the next message is the
  fallback.
- **The next new message applies it — once.** That turn's `turn/start` carries
  `model` + `effort`; when the turn is accepted the pick is **consumed**, and
  every later message carries no model and no effort: the thread's own default
  is the fact, so a peer client's later change is respected and the read-back
  only refreshes 当前. Only the next new turn cola observes starting counts — a
  steer, a turn cola observes folded into the running one, and a command such as
  `/compact` do not consume it. A definite refusal (a JSON-RPC error) keeps it for
  a retry; an
  ambiguous submit (a timeout, a lost response) drops it, because the server may
  already have accepted it; a cola restart drops a **live thread's** pending too,
  because it is in-memory state — re-issue `/model` for a model pick, and
  `/think` again when only the level was pending (`/model` alone does not restore
  a `/think` level).
- **`/think` is the same one-shot window.** On a live Codex thread a level is
  recorded as the next new message's `effort` (keeping any pending model), not
  a per-prompt override; once it applies, later messages carry no effort.
  `/think --reset` clears the pending level, and a fresh pick on a model that
  does not declare it clears it as usual.
- **`/status` is the text view of both facts.** It prints 当前 (the same
  effective-selection ladder as the model card), 待应用 for a live Codex thread
  when a pick is pending (`清除思考等级` for an explicit reset), then a short
  session summary (session, directory, agent, auto-accept). A Pending Session
  shows its creation model with 「将在会话创建时生效」 and no 待应用; OpenCode
  has a current line and no pending line.
- **A Pending Session's pick is a creation parameter.** Before the first message
  there is no thread, so the choice is `thread/start`'s `model` — no
  `modelProvider` — and the reply says 「将在会话创建时生效」 — never 待应用.
  `/think` there is the same creation intent: it rides the first new turn once
  the thread exists. Both are stored with the session rather than in the
  adapter's one-shot window, so a restart keeps them until the first message
  creates the thread.
- **「模型」** lists the model-only sources: `model/list`'s built-in
  catalog (grouped as 「内置目录（全局，未校验）」 — those ids name no provider and
  may run through any of them), the config's top-level `model` (配置默认), and
  **the current provider's** `/models` ids. Every option's value — and the
  hand-write hint — spells `<provider>/<model>`, with the current channel: the
  thread's own provider on a live thread, the config's `model_provider` on a
  Pending Session, and the neutral `codex/<id>` only when the channel cannot be
  determined. A pick is recorded, not sent on every prompt: it reaches the next
  new message's `turn/start.model` once.
- **An id outside every list is typed.** `/model <provider>/<model>` — e.g.
  `/model opencode-go/deepseek-v4-pro` — records that model on the current
  channel, and `/model codex/<id>` is the neutral spelling: it names no channel,
  so it is accepted whether or not the channel is known, and the server resolves
  the real provider. Codex validates neither one: only the catalog's entries
  carry a display name, a context window and reasoning levels, so a typo shows
  up as the provider's own error on the next message.
- **`[profiles.*]` is not read.** Codex 0.134+ no longer reads it (a
  `--profile` layers `$CODEX_HOME/<name>.config.toml`), so cola ignores the
  table: a profile neither adds a model row nor supplies a provider.

**The `/models` probe is best effort, and its refusal is not an error.**
`GET <base_url>/models` is not part of the Responses API — `wire_api =
"responses"` does not promise it. cola asks each `[model_providers.<id>]` with
that provider's own `experimental_bearer_token`, with 2 s per probe, and caches
the answer: a definitive one (an auth refusal, no `/models` endpoint, `env_key`,
or the decoded models) for three minutes, a **transient** one (a timeout, a
network error) for about 20 seconds so the next open retries. Only the current
provider's ids reach the model page — a failed probe contributes none — and the
catalog and the config default are always
there. A card callback answers from the cache, so a first cold click may omit
the probed ids until the next open fills them. The token is sent only in the
request's `Authorization` header: it never appears on a card, in a log line or in
an error message.

**Codex runs one provider per process.** The daemon's top-level
`model_provider` (`openai` when it names none) is the only channel a thread it
creates can run: a thread whose provider differs is refused on every input with
`ModelProviderMismatch` ("This chat uses X, but your current provider is Y").
That is why the card has no provider pick — it could only ever offer the channel
the process already runs. The config is the daemon's own file —
`$CODEX_HOME/config.toml`, which defaults to `~/.codex/config.toml`. Changing the
channel is an edit to `model_provider` in that file plus a daemon restart, never
a `/model`, and cola never writes it.

**A provider is never selected.** `thread/start` and `thread/fork` carry no
`modelProvider`, `turn/start` has no provider field, and no card row names one.
`/new` sends only `model` to `thread/start`; `/fork` is an independent capability
planned for a later version (it will use `thread/fork`, with `threadId` + the
selected `model` and no provider), and cola has no `/fork` command today, so
typing it is submitted as an ordinary prompt. So:

- **A pick is a model change only.** A catalog/default ref, or one of the
  current provider's `/models` rows, is recorded and rides the next new message —
  no resume, no reload, no thread change.
- **A live thread's provider cannot change.** `/model` with a different provider
  is refused without any request — no `turn/start`, no `thread/resume` — and
  says the provider is a config fact, naming the config edit and the restart. It
  never points at `/new`: a new session runs the same channel as this one.
- **The neutral `codex` ref is not a channel.** `codex/<id>` is the fallback
  spelling cola records when the channel is unknown — a shared neutral
  namespace, never a real provider. A `[model_providers.codex]` entry therefore
  contributes no selectable channel and no probed group. The neutral ref is
  accepted as input on a known channel too (it names no channel, so the pick is
  recorded and the server resolves the provider), and the thread read then shows
  the real channel on the current line. The classification is lexical, so
  a catalog pick never reads your config.

A typed `/model <provider>/<model>` follows the same rule: the provider must
name the current channel while the channel is determinable (it is refused
otherwise, never silently re-pointed), except for the neutral `codex/<id>`,
which is always accepted — it names no channel, so it is the spelling to use
when the channel is unknown and stays valid when it is known.

### `/mode` on a Codex client

`/mode` shows and changes the two server-owned **Thread Settings** fields on an
**Active Session**: `approvalPolicy` (`untrusted`, `on-request`, `never`) and
`sandbox` (`read-only`, `workspace-write`, `danger-full-access`). Bare `/mode`
opens a dedicated control card with the current values and one button per
choice; `/mode <approval> [sandbox]` uses the same validator and confirmation
gate. Both send only changed fields through `thread/settings/update`; a loaded
per-thread `config` override is never sent or dropped, and `thread/resume`
overrides are never used as a fallback. A server without
`thread/settings/update` remains read-only where readable and refuses mutation
with a named unsupported message.

Widening to `danger-full-access` or `approval_policy = never` first posts an
explicit confirmation card naming the change and consequence; closing,
cancelling or declining it sends no mutation. Tightening or restoring a safer
value (for example `untrusted`, `on-request`, `read-only` or `workspace-write`)
applies directly. A Pending Session is never modified: `/mode` answers that it
is Active-session-only without a server call, and the pending's first message
continues to use the `[clients.codex]` new-thread defaults. OpenCode (without
the Thread Settings capability) answers unavailable and shows no mode surface.

## FAQ / troubleshooting

**After upgrading, the bot refuses everything.** A fresh or upgraded cola
starts unclaimed (ADR-0035). Find the claim code in the startup log (`认领码`)
and send `/claim <code>` from your private chat — once. See
[Claim](#claim-private-by-default).

**The bot never sees my group messages.** Two things gate this. First, Feishu only
pushes group messages that @-mention the bot — a server-side app setting, not
fixable in cola. Second, the app needs the `im:message.group_at_msg:readonly`
scope, a subscription to `im.message.receive_v1`, a **published** version, and the
bot must be a member of the group (see [Feishu app setup](#feishu-app-setup)). The
bot can always be DM'd (`im:message.p2p_msg:readonly`).

**DMs reach the bot but group messages never do.** The app is missing
`im:message.group_at_msg:readonly`, or the group message did not @ the bot. Add the
scope and re-publish.

**Images show as `[图片]` in the prompt.** cola downloads images with `im:message`
(already in the scope set). Downloading fails when the bot is not a member of the
chat holding the image, or the message is marked confidential — cola degrades to a
placeholder rather than erroring.

**`另一个 cola 实例（PID x）正在运行`** — another instance holds the lock. Take
over with `cola --replace`, or send the old instance `/restart` from Feishu.

**`/update` fails with a permission error.** The binary is in a root-owned
directory (e.g. `/usr/local/bin`). Reinstall into `~/.local/bin` (see
[Install](#install)) or replace the binary manually.

**`/model` reports the model doesn't exist.** The model must be available on the
OpenCode server cola attaches to (usually the `opencode/...` provider on the
shared server). When in doubt, remove `[opencode] model` from the config and let
the server use its own default.

**Does cola work with OpenCode 2?** Yes — OpenCode 1.18.x (V1) and 2.0.x (V2) are
both supported, and cola picks the generation automatically: nothing needs
configuring, and upgrading OpenCode in place needs no cola change. Every
attach/reconnect logs the choice and its probe evidence:

    Attached to OpenCode server at http://localhost:4096 — generation=v2 (probe: GET http://localhost:4096/api/info -> 200 application/json (V2 info envelope, version 2.0.18))

If the probe cannot classify a server (a proxy or an unusual build), force the
generation with `[opencode] generation = "v1"` or `"v2"`. The store is shared,
and V2 migrates it in place on first boot, so the upgrade affects every client
using that store; session ids are preserved, so the chat↔session mappings
survive.

**I moved the cola binary and now autostart is broken.** Re-run
`cola autostart enable` — the launcher snapshots the binary path at enable time.
<!-- ruleset verification commit -->
