# ACP real-agent smoke acceptance

Ticket: #1601 (spec #1587) · Run date: 2027-01-01 · Branch:
`test/acp-real-agent-smoke` based on `ec8b726e`, with the permission-outcome
fix recorded below.

This report records the real-agent smoke matrix for the generic
`kind = "acp"` Agent Client (ADR-0147). The four agents were driven through the
production `AcpClient` adapter and the production Bridge/card renderer
(`App` + `RecordingPlatform`); no mock agent or mock backend was used. The
Feishu card proof is the production card JSON and its rendered text/header. A live Feishu tenant
run was also completed for OpenCode through the dedicated `cola-dev-cli` test
app (see **Live Feishu check**).

## Environment

| Machine | Environment |
| --- | --- |
| Local Linux host | Fedora Linux 45 (`45.20261222.0`, COSMIC Atomic), Linux `7.3.10-300.fc45.x86_64`, x86_64; Node `v26.15.1`, npm `11.21.3` |
| Remote Windows host (`lhp-win`) | Windows 11 Pro `10.0.26300`; Node `v24.14.1`, npm `11.11.0` |
| Live Feishu check | dedicated test app `cola-dev-cli` (`cli_abaea9a5f7b8dbb4`) through `browse_lhp` (Windows Edge, logged into the Feishu tenant); isolated `--config` under `/tmp/opencode/cola-1601-live` with isolated `HOME`/XDG; `cola setup --choose-app --json` bound the app (`feishu_app.ready = true`, `local_agent.ready = true`; only the optional Instant Reminder scope was absent) |

All tests used isolated configuration/state/work directories outside the
repository (`/home/fdr/.cache/cola/verify/1601-smoke`) and never read or wrote
the user's real `~/.cola` config, session file, access list or credentials.
Agent credentials came from isolated copies or existing agent auth profiles as
noted per agent.

| Agent | Exact binary / adapter version | Launch and isolation |
| --- | --- | --- |
| `opencode acp` | `/home/fdr/.opencode/bin/opencode` `opencode v2.6.7`; `initialize` reports OpenCode `2.6.7` | `args = ["acp"]`; isolated `HOME`/`XDG_CONFIG_HOME`/`XDG_DATA_HOME`/`XDG_STATE_HOME`, copied `~/.config/opencode` and a copy of the OpenCode store DB |
| `hermes-acp` | `/home/fdr/.local/bin/hermes-acp` (wraps `/var/home/fdr/.hermes/hermes-agent/.hermes/bin/hermes-acp`) `1.1.0`; `initialize` reports `hermes-agent 1.1.0` | isolated `HERMES_HOME` with copied auth/config/.env, read-only dependency-store links and `HERMES_DISABLE_LAZY_INSTALLS=1` |
| `codex-acp` | npm `@agentclientprotocol/codex-acp@2.18.0` (`dist/index.js`, Node `v24.14.1`) over existing `codex-cli 0.167.1` at `D:\apps\codex-cli\codex-x86_64-pc-windows-msvc.exe` via `CODEX_PATH`; `initialize` reports `@agentclientprotocol/codex-acp 2.18.0`, title Codex | isolated `CODEX_HOME` (explicit DeepSeek provider, `approval_policy = "on-request"`, `sandbox_mode = "read-only"`, no `model_catalog_json`); workspace mirrored at `C:\var\home\fdr\.cache\cola\verify\1601-smoke\codex-work` |
| Claude ACP adapter on Windows | npm `@zed-industries/claude-code-acp@0.16.2` (`dist/index.js`, Node `v24.14.1`); bundled `@anthropic-ai/claude-agent-sdk@0.2.44` CLI `2.1.44`; `initialize` reports `@zed-industries/claude-code-acp 0.16.2`, title Claude Code. Installed `claude.exe` on the host: `2.1.310` (`~/.local/bin`) and `2.1.302` (`D:\Softwares`) | existing Windows Claude profile auth (`C:\Users\SXong\.claude.json` + `.claude/`); workspace mirrored at `C:\var\home\fdr\.cache\cola\verify\1601-smoke\claude-work` |

Windows workspace paths are given as POSIX-looking absolute paths
(`/var/home/fdr/.cache/...`) because the Linux-hosted cola adapter passed them
over SSH; Windows accepts the root-relative spelling as
`C:\var\home\fdr\.cache\...`. `codex-acp` additionally rejected the
root-relative spelling for `AbsolutePathBuf` in `session/new`/`session/resume`,
so the smoke harness used a small stdio proxy that translates only the test
workspace prefix between the two spellings; the production adapter's JSON-RPC
and card behavior were otherwise unchanged.

## Advertised capabilities (`initialize`)

| Agent | `loadSession` / session capabilities | Prompt capabilities | Auth methods |
| --- | --- | --- | --- |
| OpenCode 2.6.7 | `loadSession: true`; `sessionCapabilities`: `additionalDirectories`, `close`, `delete`, `fork`, `list`, `resume` (no `title`) | `image`, `embeddedContext` | agent-type `opencode-login` (`opencode auth login`) |
| Hermes 1.1.0 | `loadSession: true`; `sessionCapabilities`: `close`, `fork`, `list`, `resume` (no `delete`/`title`) | `image` | agent-type `custom`; terminal-type `hermes-setup` (never invoked) |
| Codex 2.18.0 | `loadSession: true`; `sessionCapabilities`: `additionalDirectories`, `close`, `delete`, `fork`, `list`, `options`, `resume`, `systemPrompt`, `title` | `image`, `embeddedContext` | agent-type `api-key`; `chat-gpt`; `chat-gpt-device-code` |
| Claude Code adapter 0.16.2 | `loadSession: true`; `sessionCapabilities`: `fork`, `list`, `resume` (no `close`/`delete`/`title`) | `image`, `embeddedContext` | agent-type `claude-login` |

Raw `initialize` evidence:
`/home/fdr/.cache/cola/verify/1601-smoke/evidence/{opencode,hermes,claude,codex}/initialize-raw.json`.

## Smoke results

Each agent passed every applicable surface:

| Surface | OpenCode 2.6.7 | Hermes 1.1.0 | Codex 2.18.0 | Claude adapter 0.16.2 |
| --- | --- | --- | --- | --- |
| Real Turn streams on Feishu card | ✅ `✅ 完成`, answer `ready` (`turn-card.json`, `turn-result.json`) | ✅ `✅ 完成`, answer `ready` (`turn-card.json`, `turn-result.json`) | ✅ `✅ 完成`, answer `ready` (`turn-card.json`, `turn-result.json`) | ✅ `✅ 完成`, answer `ready` (`turn-card.json`, `turn-result.json`) |
| Tool call / Permission | ✅ `write` tool completed, file created (`tool-result.json`); no agent permission request in build mode (`permissions: []`) | ✅ edit permission card exchanged (`allow_once`, `deny`), `write_file` completed, file written (`tool-result.json`, `tool-transcript.json`) | ✅ `exec_command` tool completed; three `session/request_permission` rounds answered with `allow_once` / `accept_execpolicy_amendment` (`tool-result.json`) | ✅ `Write` permission card exchanged (`allow`, `allow_always`, `reject`), tool completed and file written (`tool-result.json`, `tool-transcript.json`) |
| `/stop` cancels | ✅ card `⏹ 已停止` while turn was busy (`stop-card.json`, `stop-result.json`) | ✅ card `⏹ 已停止` while turn was busy (`stop-card.json`, `stop-result.json`) | ✅ card `⏹ 已停止` while turn was busy (`stop-card.json`, `stop-result.json`) | ✅ card `⏹ 已停止` while turn was busy (`stop-card.json`, `stop-result.json`) |
| Restart recovery | ✅ restored with second prompt answering `after` (`restart-result.json`) | ✅ restored with second prompt answering `after` (`restart-result.json`) | ✅ restored with second prompt answering `after` (`restart-result.json`) | ✅ restored with second prompt answering `after`; prior context echoed (`restart-result.json`) |
| Client callback / config / auth path | ✅ session config options `model` (`10` choices) and `mode` (`build`/`plan`); model write and mode switch succeeded (`surface-result.json`) | ✅ config options `edit_approval_policy`, `model`, `reasoning_effort`; write + mode switch succeeded (`surface-result.json`) | ✅ config options `model`, `mode`, `collaboration_mode`; model write and mode switch succeeded (`surface-result.json`) | ✅ legacy modes `default`/`acceptEdits`/`plan`/`dontAsk`/`bypassPermissions`; mode switch succeeded; `Write` used the client `fs/write_text_file` callback (`surface-result.json`, `tool-result.json`) |

### Per-agent notes

- **OpenCode 2.6.7.** `write` and `shell` tool calls completed in the
  default build mode without raising a `session/request_permission`; the tool
  call and its file side effect are the permission/tool proof for this agent's
  default policy. Config options are `model` and `mode` (build/plan). Restore
  used the advertised `session/resume` path and answered a fresh prompt.
- **Hermes 1.1.0.** Editing a workspace file raised
  `session/request_permission` with options `allow_once`/`deny`; answering
  `allow_once` let `write_file` complete and write the file (this failed before
  the permission-outcome fix below). Config options are
  `edit_approval_policy` (`ask`/`workspace_session`/`session`), `model`, and
  `reasoning_effort`; the mode switch and model write succeeded.
- **Codex 2.18.0 over existing `codex-cli 0.167.1`.** With the isolated
  `CODEX_HOME` approval policy `on-request`, the file-write prompt produced
  three permission requests (the agent's own labels/kinds preserved), all
  answered; the tool call completed and created `acp-smoke-tool.txt` in the
  mirrored Windows workspace. Config options are `model`, `mode`, and
  `collaboration_mode`; model write and mode switch succeeded. Restore via
  `session/resume` answered a fresh prompt.
- **Claude Code ACP adapter 0.16.2.** The `Write` tool raised a permission
  request with `always`/`allow`/`reject` options; after answering `allow`, the
  agent called the client `fs/write_text_file` callback and wrote the expected
  content (the smoke harness ran cola on Linux against the Windows agent, so
  the callback path named in the transcript is the Windows `C:\var\...`
  spelling; a native Windows cola would write the matching local path). Legacy
  `modes` fed `/agent` and a mode switch succeeded. Restore via
  `session/resume` answered a fresh prompt and retained previous context.

## Compatibility divergence found and fixed

**Real-agent finding:** ACP v1's `session/request_permission` result nests the
outcome object:

```json
{"outcome": {"outcome": "selected", "optionId": "allow_once"}}
```

and cancellation is `{"outcome": {"outcome": "cancelled"}}`. The #1594
implementation sent the flat shape `{"outcome": "selected", "optionId": ...}`
/ `{"outcome": "cancelled"}`. `hermes-acp` 1.1.0 parses the nested
`RequestPermissionResponse` schema, ignored the flat reply, and timed the edit
approval out to a denial (`Tool write_file returned error (300.02s): Edit
approval denied by ACP client`; the agent then fell back to a terminal write).
`claude-code-acp` 0.16.2, `codex-acp` 2.18.0 and the ACP v1 schema use the
same nested shape.

**Fix:** `src/acp/host.rs` now sends the nested outcome for selected and
cancelled results; the ACP wire/permission/subagent tests pin the nested shape.
After the fix, Hermes' permission request completed in ~4 seconds and wrote the
file; Claude and Codex permission rounds completed with the same shape. This
is recorded as an append-only update to ADR-0147.

## Capability absences (not failures)

Per ADR-0147, the ACP Agent Client declares absent surfaces honestly rather
than inventing them: background-run read, session/turn diff read, MCP status
pull, `session/fork` wiring, `session.notices`, and agent slash-command catalog
UI. Agents whose `initialize` omits `sessionCapabilities` entries above do not
offer those session calls; cola does not send them. OpenCode's default build
mode did not emit an agent-permission request in this smoke; tool call and side
effect succeeded. Terminal-type auth methods (Hermes `hermes-setup`) are shown
as instructions only and are never invoked; agent-type auth methods were
reported but not needed because the smoke agents were already authenticated.

## Evidence and reproduction

Evidence directory (outside the repository):
`/home/fdr/.cache/cola/verify/1601-smoke/evidence/`.

Per agent: `initialize-raw.json`, `turn-card.json`, `turn-result.json`,
`turn-transcript.json`, `tool-result.json`, `tool-transcript.json`,
`stop-card.json`, `stop-result.json`, `restart-result.json`,
`surface-result.json`. Live Feishu evidence is under `evidence/live-feishu/`.

The smoke driver was a temporary ignored test module over the production
`AcpClient` + Bridge `App`/`RecordingPlatform` (not committed with the ticket);
each step ran with the repo's locked test harness:

```bash
cargo test --bin cola --locked live_smoke_<step> -- --ignored --nocapture
```

with `COLA_ACP_SMOKE_COMMAND`, `COLA_ACP_SMOKE_ARGS` (JSON array),
`COLA_ACP_SMOKE_ENV` (JSON map), `COLA_ACP_SMOKE_PROJECT` and
`COLA_ACP_SMOKE_OUT` configured per agent; raw protocol probes used a
newline-delimited JSON-RPC client against each agent for `initialize`.

## Live Feishu check (OpenCode 2.6.7)

The same OpenCode ACP client was additionally run through a real isolated cola
bridge and the real Feishu client:

- `cola setup --choose-app --json` bound the dedicated test app
  `cola-dev-cli` into the isolated config (launcher page confirmed in Edge via
  `browse_lhp`); the local Agent preflight reported `acp (kind = acp)` with
  `/home/fdr/.opencode/bin/opencode` as ready.
- `cola --config ... doctor --no-turn-check --json` returned `ready: true` and
  `status --json` returned `config_ok: true`, `running: <pid>`, `claimed:
  false`.
- The isolated bridge started its Feishu WebSocket with the ACP client lazy
  (`ACP Agent starts lazily on first demand`). Claiming the Host from the
  `cola-dev-cli` private chat succeeded (`claimed: true`).
- Sending `Reply with the single word ready.` in that private chat produced the
  live Feishu card: `✅ 完成`, reasoning panel, answer `ready`, footer
  `📁 live-work · 📊 上下文 13k/1.0M (1%) · 💰 0 USD`, session `d316ca6`.
  Screenshot: `evidence/live-feishu/opencode-turn-card.png`; redacted log and
  status snapshots are in `evidence/live-feishu/`.

The bridge was stopped by its saved PID and the isolated `RUN_DIR` removed; the
live evidence files were redacted of claim codes, app secret, open IDs and chat
IDs. The Windows agents were verified through the production card renderer on
the Linux host (their real protocol/card evidence is above); repeating the live
tenant turn for each is optional external verification using the same recipe.
