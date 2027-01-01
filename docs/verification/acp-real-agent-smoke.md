# ACP real-agent smoke acceptance

Ticket: #1601 (spec #1587) · Run date: 2027-01-01 · Branch:
`test/acp-real-agent-smoke` based on `ec8b726e`, with the permission-outcome
fix recorded below.

This report records the real-agent smoke matrix for the generic
`kind = "acp"` ACP Agent Client (ADR-0147). The four ACP Agents were driven
through the production `AcpClient` and the production Bridge/card renderer
(`App` + `RecordingPlatform`); no mock ACP Agent or mock backend was used. For
OpenCode, a live Feishu tenant Turn was also completed through a real isolated
bridge; for the other three ACP Agents the Turn proof is the production card
JSON emitted through `RecordingPlatform` (see **Live Feishu check** and the
accuracy notes in **Smoke results**).

## Environment

| Machine | Environment |
| --- | --- |
| Local Linux host | Fedora Linux 45 (`45.20261222.0`, COSMIC Atomic), Linux `7.3.10-300.fc45.x86_64`, x86_64; Node `v26.15.1`, npm `11.21.3` |
| Remote Windows host | Windows 11 Pro `10.0.26300`; Node `v24.14.1`, npm `11.11.0` |
| Live Feishu check | dedicated test app `cola-dev-cli` through a real browser session (Windows Edge logged into the Feishu tenant); isolated `--config` in a temporary run directory with isolated `HOME`/XDG; `cola setup --choose-app --json` bound the app (`feishu_app.ready = true`, `local_agent.ready = true`; only the optional Instant Reminder scope was absent) |

All runs used isolated configuration/state/work directories outside the
repository (an external verification cache) and never read or wrote the user's
real `~/.cola` config, session file, access list or credentials. ACP Agent
credentials came from isolated copies or existing ACP Agent auth profiles as
noted per agent.

| ACP Agent | Exact binary / package version | Launch and isolation |
| --- | --- | --- |
| OpenCode (`opencode acp`) | `opencode` `opencode v2.6.7`; `initialize` reports OpenCode `2.6.7` | `args = ["acp"]`; isolated `HOME`/`XDG_CONFIG_HOME`/`XDG_DATA_HOME`/`XDG_STATE_HOME`, copied OpenCode config and store DB |
| Hermes (`hermes-acp`) | `hermes-acp` launcher `1.1.0` (wraps the installed Hermes checkout launcher); `initialize` reports `hermes-agent 1.1.0` | isolated `HERMES_HOME` with copied auth/config/.env, read-only dependency-store links and `HERMES_DISABLE_LAZY_INSTALLS=1` |
| Codex (`codex-acp`) | npm `@agentclientprotocol/codex-acp@2.18.0` (`dist/index.js`, Node `v24.14.1`) over existing `codex-cli 0.167.1` via `CODEX_PATH`; `initialize` reports `@agentclientprotocol/codex-acp 2.18.0`, title Codex | isolated `CODEX_HOME` (explicit DeepSeek provider, `approval_policy = "on-request"`, `sandbox_mode = "read-only"`, no `model_catalog_json`); workspace mirrored at a Windows workspace path |
| Claude Code (Windows) | npm `@zed-industries/claude-code-acp@0.16.2` (`dist/index.js`, Node `v24.14.1`); bundled `@anthropic-ai/claude-agent-sdk@0.2.44` CLI `2.1.44`; `initialize` reports `@zed-industries/claude-code-acp 0.16.2`, title Claude Code; installed `claude.exe` on the host: `2.1.310` and `2.1.302` | existing Windows Claude profile auth (`.claude.json` + `.claude/`); workspace mirrored at a Windows workspace path |

Windows workspace paths were passed as POSIX-looking absolute paths by the
Linux-hosted cola process over SSH; Windows accepted them as root-relative
paths on its system drive. `codex-acp` rejected that spelling for
`AbsolutePathBuf` in `session/new`/`session/resume`, so the temporary smoke
harness used a small stdio proxy translating only the test workspace prefix
between the host path and its Windows mirror. This is a **harness workaround**
for exercising a Windows ACP Agent from a Linux cola process, not a cola
product divergence, and needs no linked issue; native Windows cola passes
native Windows paths. The production `AcpClient` JSON-RPC and card behavior
were unchanged.

## Advertised capabilities (`initialize`)

| ACP Agent | `loadSession` / session capabilities | Prompt capabilities | Auth methods |
| --- | --- | --- | --- |
| OpenCode 2.6.7 | `loadSession: true`; `sessionCapabilities`: `additionalDirectories`, `close`, `delete`, `fork`, `list`, `resume` (no `title`) | `image`, `embeddedContext` | agent-type `opencode-login` (`opencode auth login`) |
| Hermes 1.1.0 | `loadSession: true`; `sessionCapabilities`: `close`, `fork`, `list`, `resume` (no `delete`/`title`) | `image` | agent-type `custom`; terminal-type `hermes-setup` (never invoked) |
| Codex 2.18.0 | `loadSession: true`; `sessionCapabilities`: `additionalDirectories`, `close`, `delete`, `fork`, `list`, `options`, `resume`, `systemPrompt`, `title` | `image`, `embeddedContext` | agent-type `api-key`; `chat-gpt`; `chat-gpt-device-code` |
| Claude Code 0.16.2 | `loadSession: true`; `sessionCapabilities`: `fork`, `list`, `resume` (no `close`/`delete`/`title`) | `image`, `embeddedContext` | agent-type `claude-login` |

Raw `initialize` evidence is retained externally as each ACP Agent's
`initialize-raw.json`.

## Smoke results

Each ACP Agent passed every applicable surface:

| Surface | OpenCode 2.6.7 | Hermes 1.1.0 | Codex 2.18.0 | Claude Code 0.16.2 |
| --- | --- | --- | --- | --- |
| Turn card proof | ✅ live Feishu tenant card `✅ 完成`, answer `ready`; production card JSON also captured (`turn-card.json`, `turn-result.json`, live screenshot) | ✅ production card JSON `✅ 完成`, answer `ready` (`turn-card.json`, `turn-result.json`); live tenant turn not run | ✅ production card JSON `✅ 完成`, answer `ready` (`turn-card.json`, `turn-result.json`); live tenant turn not run | ✅ production card JSON `✅ 完成`, answer `ready` (`turn-card.json`, `turn-result.json`); live tenant turn not run |
| Tool call / Permission | ✅ `write` tool completed, file created (`tool-result.json`); no agent permission request in build mode (`permissions: []`) | ✅ edit permission card exchanged (`allow_once`, `deny`), `write_file` completed, file written (`tool-result.json`, `tool-transcript.json`) | ✅ `exec_command` tool completed; three `session/request_permission` rounds answered with `allow_once` / `accept_execpolicy_amendment` (`tool-result.json`) | ✅ `Write` permission card exchanged (`allow`, `allow_always`, `reject`), tool completed and file written (`tool-result.json`, `tool-transcript.json`) |
| `/stop` cancels | ✅ card `⏹ 已停止` while turn was busy (`stop-card.json`, `stop-result.json`) | ✅ card `⏹ 已停止` while turn was busy (`stop-card.json`, `stop-result.json`) | ✅ card `⏹ 已停止` while turn was busy (`stop-card.json`, `stop-result.json`) | ✅ card `⏹ 已停止` while turn was busy (`stop-card.json`, `stop-result.json`) |
| Restart recovery | ✅ restored with second prompt answering `after` (`restart-result.json`) | ✅ restored with second prompt answering `after` (`restart-result.json`) | ✅ restored with second prompt answering `after` (`restart-result.json`) | ✅ restored with second prompt answering `after`; prior context echoed (`restart-result.json`) |
| Host callback / config / auth path | ✅ session config options `model` (`10` choices) and `mode` (`build`/`plan`); model write and mode selection recorded (`surface-result.json`) | ✅ config options `edit_approval_policy`, `model`, `reasoning_effort`; `edit_approval_policy` write `ask` → `workspace_session` and `switch_session_agent` restoring `ask` recorded (`surface-result.json`) | ✅ config options `model`, `mode`, `collaboration_mode`; model write `deepseek-flash` → `gpt-6.1-sol` and mode selection/restore recorded (`surface-result.json`) | ✅ legacy modes `default`/`acceptEdits`/`plan`/`dontAsk`/`bypassPermissions` read; `switch_session_agent` selecting `default` and restoring `Default` recorded; `Write` used the host `fs/write_text_file` callback (`surface-result.json`, `tool-result.json`) |

### Per-agent notes

- **OpenCode 2.6.7.** `write` and `shell` tool calls completed in the
  default build mode without raising a `session/request_permission`; the tool
  call and its file side effect are the tool/permission proof for this ACP
  Agent's default policy. Config options are `model` and `mode` (build/plan);
  the model write (`opencode/big-pickle` → `opencode/crux-alpha-free`) and a
  mode selection were recorded. Restore succeeded and answered a fresh prompt.
- **Hermes 1.1.0.** Editing a workspace file raised
  `session/request_permission` with options `allow_once`/`deny`; answering
  `allow_once` let `write_file` complete and write the file (this failed before
  the permission-outcome fix below). Config options are
  `edit_approval_policy` (`ask`/`workspace_session`/`session`), `model`, and
  `reasoning_effort`; `surface-result.json` records a write of
  `edit_approval_policy` from `ask` to `workspace_session` and a
  `switch_session_agent` restoring `ask`. No model write was recorded in this
  smoke.
- **Codex 2.18.0 over existing `codex-cli 0.167.1`.** With the isolated
  `CODEX_HOME` approval policy `on-request`, the file-write prompt produced
  three permission requests (the ACP Agent's own labels/kinds preserved), all
  answered; the tool call completed and created `acp-smoke-tool.txt` in the
  mirrored Windows workspace. Config options are `model`, `mode`, and
  `collaboration_mode`; `surface-result.json` records the model write
  `deepseek-flash` → `gpt-6.1-sol` and a mode selection/restore. Restore
  answered a fresh prompt.
- **Claude Code ACP Agent 0.16.2.** The `Write` tool raised a permission
  request with `allow_always`/`allow`/`reject` options; after answering
  `allow`, the ACP Agent called the host `fs/write_text_file` callback and
  wrote the expected content (the smoke harness ran cola on Linux against the
  Windows ACP Agent, so the callback path named in the transcript is the
  Windows spelling; native Windows cola would write the matching local path).
  `surface-result.json` records the legacy modes list and
  `switch_session_agent` selecting `default` and restoring `Default`; no
  distinct mode change was exercised in this smoke. Restore answered a fresh
  prompt and retained previous context.

All four ACP Agents advertise `session/resume`; `AcpClient` prefers it when
advertised, and each restarted Session answered a fresh prompt. The smoke
harness could not observe the wire method directly.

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
approval out to a denial (`Tool write_file returned error (300.02s)` with the
approval-denied message; the ACP Agent then fell back to a terminal write). `claude-code-acp` 0.16.2, `codex-acp` 2.18.0 and the ACP v1 schema use
the same nested shape.

**Fix:** `src/acp/host.rs` now sends the nested outcome for selected and
cancelled results; the ACP wire/permission/subagent tests pin the nested shape.
After the fix, Hermes' permission request completed in ~4 seconds and wrote the
file; the Claude and Codex permission rounds completed with the same shape.
This is recorded as an append-only update to ADR-0147.

## Capability absences (not failures)

Per ADR-0147, the ACP Agent Client declares absent surfaces honestly rather
than inventing them: background-run read, session/turn diff read, MCP status
pull, `session/fork` wiring, `session.notices`, and ACP Agent slash-command
catalog UI. ACP Agents whose `initialize` omits `sessionCapabilities` entries
above do not offer those session calls; cola does not send them. OpenCode's
default build mode did not emit an ACP Agent permission request in this smoke;
tool call and side effect succeeded. Terminal-type auth methods (Hermes
`hermes-setup`) are shown as instructions only and are never invoked;
agent-type auth methods were reported but not needed because the smoke ACP
Agents were already authenticated.

## Evidence and reproduction

No smoke driver is committed to the repository. The run used a temporary
ignored test module over the production `AcpClient` + Bridge `App` /
`RecordingPlatform`, configured per ACP Agent with environment variables for
the command, argument array, environment map, project directory and output
directory, plus a newline-delimited JSON-RPC probe for `initialize` and an
isolated live bridge for the Feishu check. Exact commands, machine paths and
environment values are kept with the external evidence for the PR/issue
comment rather than in this committed report.

Evidence is retained outside the repository in an external verification cache:
per ACP Agent `initialize-raw.json`, `turn-card.json`, `turn-result.json`,
`turn-transcript.json`, `tool-result.json`, `tool-transcript.json`,
`stop-card.json`, `stop-result.json`, `restart-result.json`,
`surface-result.json`, plus `live-feishu/` for the live check.

## Live Feishu check (OpenCode 2.6.7)

The OpenCode 2.6.7 ACP Agent was run through a real isolated cola bridge and
the real Feishu surface:

- `cola setup --choose-app --json` bound the dedicated test app `cola-dev-cli`
  into the isolated config (launcher page confirmed in a real browser session);
  the local ACP Agent preflight reported `acp (kind = acp)` with the configured
  command resolved and ready.
- `cola --config ... doctor --no-turn-check --json` returned `ready: true` and
  `status --json` returned `config_ok: true`, `running: <pid>`, `claimed:
  false`.
- The isolated bridge started its Feishu WebSocket with the ACP Agent lazy
  (`ACP Agent starts lazily on first demand`). Claiming the Host from the
  `cola-dev-cli` private chat succeeded (`claimed: true`).
- Sending `Reply with the single word ready.` in that private chat produced the
  live Feishu card: `✅ 完成`, reasoning panel, answer `ready`, footer
  `📁 live-work · 📊 上下文 13k/1.0M (1%) · 💰 0 USD`, session `d316ca6`.
  The screenshot, redacted log and status snapshots are in the external
  `live-feishu/` evidence directory.

The bridge was stopped by its saved PID and the isolated run directory removed;
the evidence files were redacted of claim codes, app secret, open IDs and chat
IDs. No other ACP Agent had a live Feishu tenant turn in this run: their Turn
proof is the production card JSON emitted through `RecordingPlatform` (final
card header/body) and their protocol/card evidence listed above, not a live
Feishu card update.
