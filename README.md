# cola

[![CI](https://github.com/SXongin/cola/actions/workflows/ci.yml/badge.svg)](https://github.com/SXongin/cola/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/SXongin/cola.svg)](https://github.com/SXongin/cola/releases/latest)
[![crates.io](https://img.shields.io/crates/v/colark.svg)](https://crates.io/crates/colark)
[![Codecov](https://codecov.io/gh/SXongin/cola/graph/badge.svg?branch=main)](https://codecov.io/gh/SXongin/cola)
[![OpenSSF Scorecard](https://api.securityscorecards.dev/projects/github.com/SXongin/cola/badge)](https://securityscorecards.dev/viewer/?uri=github.com/SXongin/cola)
[![Platforms](https://img.shields.io/badge/platform-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey)](#1-install)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

**Your coding agent, in Feishu.** Send the bot a message from your phone — the AI
edits code on your machine, and you watch, steer and approve every step without
opening a terminal.

cola bridges [Feishu](https://www.feishu.cn) and the coding agent on your machine
— [OpenCode](https://opencode.ai) by default, or a
[Codex Agent Client](docs/user-guide.md#connect-a-codex-client). Each DM is a
session on that runtime, each turn streams onto one live card, and every
permission request becomes a button.

It is a bot for one person: you bind the Feishu app, you confirm the Host, and
only you can drive it.

*The name: **Co**de with **La**rk — Lark's China brand is Feishu.*

<p align="center">
  <img src="docs/images/turn-card.gif" width="880"
       alt="One shared session seen from both sides: Feishu sends a request, the OpenCode TUI receives and streams, the pending permission appears in both panes, the 允许一次 click on Feishu clears the TUI prompt and lets tests run, the change index settles, and a reply typed in the TUI appears there first before Feishu updates">
</p>

One card per turn, buttons for decisions, and `/cat` / `/diff` / `/run` when you
want to read the code, the diff or the shell's output yourself. That is the
whole surface.

**中文文档**: [用户使用手册（简体中文）](docs/user-guide.zh-CN.md)。

**Already have a coding agent?** Hand it [docs/ai-setup.md](docs/ai-setup.md)
(or paste that GitHub URL) and ask it to configure cola on this machine. The
agent inspects the environment, writes the Agent Client config, runs
`cola setup` for the Feishu binding, and verifies readiness; you still complete
the Feishu scan and Host Claim yourself.

## Try it

About **5 minutes**, and the Feishu side is free: you create a **self-built app**
(企业自建应用) for yourself (model usage bills to whatever provider your agent is
configured with). You need:

- **either** an `opencode` binary on `PATH` (see <https://opencode.ai>) — OpenCode
  **1.18.x (V1) and 2.0.x (V2) both work**; cola attaches to the shared server,
  starting one when none is running, and detects which protocol it speaks (the
  log records the choice) — **or** the Codex CLI (`codex-cli 0.166.0`) on
  `PATH`, signed in with `codex login`, plus a `[clients.<id>]` table with
  `kind = "codex"`. See [Connect a Codex
  client](docs/user-guide.md#connect-a-codex-client) for the app-server daemon
  and the platform notes. **Or** any ACP v1 agent binary via an explicit
  `[clients.<id>] kind = "acp"` table with `command`, `args` and `env` — see
  [Connect an ACP agent](docs/user-guide.md#connect-an-acp-agent) (ADR-0147);
  native OpenCode and Codex remain the peer paths.
- a Feishu account that can create a self-built app — or is its Owner or
  Admin if updating an existing app

### 1. Install

Download the archive for your platform from the [latest GitHub
release](https://github.com/SXongin/cola/releases/latest) and put the binary on
your `PATH` — **in a user-writable directory**. cola's self-update replaces its
own binary in place, which a root-owned path like `/usr/local/bin` would block:

| Platform | Release asset | Install to |
| --- | --- | --- |
| Linux x86_64 | `cola-<version>-x86_64-unknown-linux-gnu.tar.gz` | `~/.local/bin` |
| macOS (Apple Silicon) | `cola-<version>-aarch64-apple-darwin.tar.gz` | `~/.local/bin` |
| Windows x86_64 | `cola-<version>-x86_64-pc-windows-msvc.zip` | `%LOCALAPPDATA%\Programs\cola` |

- **macOS**: the binary is unsigned — clear the quarantine flag after
  extracting (`xattr -d com.apple.quarantine ~/.local/bin/cola`). There is no
  Intel build; Intel users must build from source.
- **Windows**: extract `cola.exe` and `cola-companion.exe` together, add the
  install directory to your user `PATH` (via the Environment Variables dialog),
  then reopen the terminal. `AppData\Local` is user-writable and not roamed,
  unlike `AppData\Roaming`; the no-console `cola-companion.exe` is what the
  companion supervisor registers (see the user guide's *Shared Codex companion*).

Or install with Rust tooling: `cargo binstall colark` fetches the prebuilt
release asset (no compile), while `cargo install colark` (edition 2024) builds
from source — source builds need a C compiler and linker, plus NASM on Windows.
Updates follow the install channel: a cargo-tracked install is updated with
cargo (`/update` prints the command), an archive install uses cola's own
updater. Building from source is `cargo build --release`. The [user
guide](docs/user-guide.md#install) explains each choice in detail.

### 2. Run cola and scan

```bash
cola
```

On an interactive terminal, running `cola` with no valid config starts setup
and, after it succeeds, continues into normal startup — scan once and the bot
is running. To bind or update an app without starting the bot, or in a
non-interactive shell, run `cola setup` instead. Both use Feishu's Device Flow:

1. Open the verification link (or scan the QR code on a TTY that can display
   it) and confirm in Feishu. The launcher page prefills cola's required scopes, the
   `im.message.receive_v1` event and the `card.action.trigger` callback. An
   interactive first run with no valid config lets you create a new app or
   select an existing one on the landing page; a non-interactive/scripted first
   run creates a new app. An existing `[feishu]` config updates only the
   manifest items it is missing (only an app Owner or Admin can scan an update).
   On an interactive terminal an existing config first asks whether to replace
   the app; decline to keep checking/updating it, or run `cola setup
   --choose-app` to skip the question or force the landing-page choice without a
   TTY (selecting an existing app also requires an Owner or Admin scan; switching
   apps requires `cola claim reset` to re-claim an already claimed Host).
2. `cola setup` writes the app's `app_id` / `app_secret` into `~/.cola/cola.toml`
   (or the `--config <path>` you passed) with mode 0600, preserving the rest of
   the file — other tables, comments and formatting. Credentials never appear
   in logs, `cola status --json` or error messages.
3. On an interactive terminal with an unclaimed instance, it shows the scanning
   Feishu user and asks whether to make that user the Host; confirm to record
   the Host, or decline to stay unclaimed and use `/claim <code>` later. Non-TTY
   setup never claims a Host, and an already claimed bot keeps its Host.
   Pending enterprise approval is reported as 待审批, not failure; `cola doctor`
   reads back the app and points any missing required scope, event, callback or
   publish state at `cola setup`, while a missing optional scope points at
   `cola setup --include-optional` or the developer console. `cola setup` still
   reports an app with only optional gaps as ready, and its create and update
   requests never add optional scopes implicitly; pass
   `cola setup --include-optional` to include the optional Instant Reminder
   scope through Device Flow (or add it in the console).
4. After binding (or on an already-ready config), setup runs a read-only local
   Agent Client preflight: it reports Feishu app ready and local Agent ready
   separately without starting servers or spending tokens, writes a minimal
   `[opencode]` / `[clients.codex]` scaffold when no explicit client config
   exists (preserving the file), and exits non-zero if the local client cannot
   answer while keeping the committed binding. Pass `--json` for structured
   output.

On an interactive terminal the QR code is drawn only when the complete
link-plus-QR block fits the detected terminal size; a smaller terminal gets the
link plus a size hint instead, so the code never wraps or scrolls out of view.
Non-TTY: explicit `cola setup` prints the link without a QR and polls within
the device-code expiry (Ctrl-C cancels); bare `cola` with no valid config fails
fast and tells you to run `cola setup`, never waiting for a scan.

**Advanced / headless / fallback.** To create the app by hand in the
[developer console](https://open.feishu.cn/app), or when the host cannot run
Device Flow, follow the [user guide's manual app
setup](docs/user-guide.md#feishu-app-setup) — it maps every required scope (only
Instant Reminder's `im:datasync.feed_card.time_sensitive:write` is optional),
the long-connection event subscription and the publish step — then write the
`[feishu]` credentials from
[Configuration](docs/user-guide.md#configuration). An existing configured but
unclaimed instance can skip Device Flow and claim with `/claim <code>` from the
startup log; see [Claim](docs/user-guide.md#claim-private-by-default) and
`cola claim reset` to replace the Host.

Inspect and control it from the shell: `cola setup`, `cola status` (run state,
autostart, claim, the active Agent Client — its endpoint, whether it is attached
and what it advertises — the attached OpenCode server and its generation;
`--json` for scripts), `cola doctor` (the environment checks a support request
needs — including a real turn on a Codex app-server daemon, which may cost
provider tokens and is skipped with `--no-turn-check`), `cola logs [-f]`,
`cola restart`, `cola claim reset`, `cola config path|show|validate`, and
`cola completions <shell>` (add `--install` to write the script into your
shell's completion directory). On Windows, `cola companion status|doctor|mode|repair|logs`
supervises and diagnoses the shared Codex Desktop setup.

### 3. Keep it running

Stop the foreground instance (Ctrl-C) and register cola to start at boot:

```bash
cola autostart enable
cola autostart status   # confirm it is registered
```

Two instances cannot share the bot — cola takes a singleton lock — so stop this
one first. macOS starts the supervised instance immediately; on Linux the unit
is only enabled, so `systemctl --user start cola` hands over now (otherwise it
comes up at your next login), and a headless machine also needs
`loginctl enable-linger $USER`. **Windows** registers `cola-companion.exe` in
`HKCU\...\Run`, starts the no-console companion supervisor hidden right away,
and keeps it at the next sign-in; the supervisor starts and restarts the Codex
daemon, loopback bridge, and cola itself.

`cola autostart disable` stops the instance and removes the registration;
`cola stop` stops it but keeps it. Enable it **after** installing both cola and
its agent (`opencode`, `codex` for a Codex Agent Client, or the configured ACP
agent command) — the registration
snapshots the binary path and your `PATH`, so re-run `enable` if you move either.
To detach from the terminal instead:
`nohup cola >/dev/null 2>&1 &` on Linux/macOS, or `start /b cola` on Windows.

## What you get

- **OpenCode, Codex or any ACP agent, one bridge.** The default Agent Client is
  OpenCode; add a `[clients.<id>]` table with `kind = "codex"` to drive the
  Codex app-server, or `kind = "acp"` with explicit `command`, `args` and `env`
  to spawn any ACP v1 agent over stdio (ADR-0147; see [Connect an ACP
  agent](docs/user-guide.md#connect-an-acp-agent)). Native OpenCode and Codex
  remain the peer-attachment paths. The same cards and Feishu commands carry
  over, but what each agent surfaces differs: a Codex thread under
  `approval_policy = "never"` (or full access) raises no permission card, its
  questions need the daemon's `default_mode_request_user_input` flag, and
  `/restart-runtime` restarts a runtime where cola may touch it — a Codex
  app-server daemon never is.
- **One card per turn, updated live.** Reasoning, tool calls and the answer
  stream onto a single card with collapsible panels, a phase timer and a live
  todo panel, so a slow turn never looks like a dead one; images in a message or
  a quoted reply ride along for vision-capable models.
- **Decisions are two taps.** Permission requests render as
  Allow / Deny / Always buttons on the card, and questions become a
  multi-select card that accepts custom answers.
  <p align="center">
    <img src="docs/images/permission-card.png" width="360"
         alt="A permission request card: 执行 Shell 命令 python -m unittest -v, with 允许一次 / 始终允许 / 拒绝 and 开启自动授权">
    <img src="docs/images/question-card.png" width="360"
         alt="A multi-select question card: 5（整数分） and 负数 selected, a custom answer 再加一个 1205（两位小数） filled in, with 自定义 / 确定该题 / 无法回答">
  </p>
- **See what changed, and read the code.** A finished turn with edits carries
  `N files · +A −D` and delivers the whole diff as one self-contained red/green
  HTML file — open it anywhere, nothing to install (OpenCode 2; V1 has no
  session diff). `/diff [--base <ref>]` does it for a branch, and `/cat <path>`
  previews any file on the host: paged, markdown/raw toggle, images and
  directory browsing, sendable as a file.
  <p align="center">
    <img src="docs/images/turn-diff.png" width="620"
         alt="The self-contained HTML diff after 查看完整变化: money.py, 1 files, +3 −1, the real yuan() fix">
    <img src="docs/images/file-viewer.png" width="360"
         alt="The /cat file card for guide.md: source preview, 第 1/2 页 · 共 203 个 pager, and 渲染预览 / 重新读取 / 所在目录 / 发为文件">
  </p>
- **The host's terminal, too.** `/run <cmd>` — or any message starting with `!`
  — runs one shell command on the host and replies with a terminal card: the
  cwd, the merged output, the exit code and the elapsed time. `/run` on its own
  pulls that card back to the newest position.
- **As many sessions as you have tasks.** `/new`, `/dir <path>`, `/switch` to
  adopt a session started elsewhere (one line confirming the takeover and its
  status), `/sub`
  for the subagents a turn spawned, and `/status` for the current model, the
  next-message pick and a summary. With OpenCode the Shared Store is shared with
  the CLI and OpenChamber; with Codex, a TUI attached to the same app-server
  daemon shares its sessions. Either way a session begun elsewhere continues
  here — and messages sent from another client come back into Feishu.
  <p align="center">
    <img src="docs/images/sessions.png" width="360"
         alt="The /topic cover card for the demo session 补零测试 on cola-demo · master, shown in a Feishu thread with the reply hint">
  </p>
- **A checkout per task, from your phone.** `/topic --worktree` or
  `/new --worktree` starts the next conversation in its own `git worktree`:
  name a branch and base if you want specific ones (both default), and the first
  message creates the checkout and the session inside it. `/worktree` shows or
  adjusts the pending intent, so an abandoned conversation leaves nothing
  behind.
- **Set it and forget it.** Private by default, autostart at boot, a singleton
  lock, restart and self-update — on Linux, macOS and Windows.

## How it works

```mermaid
flowchart LR
    you(["You · Feishu<br/>phone or desktop"])
    cola["cola"]
    opencode["OpenCode server"]
    codex["Codex app-server"]
    ocstore[("Shared Store")]
    cxstore[("$CODEX_HOME<br/>thread store")]
    other["OpenCode CLI<br/>OpenChamber"]
    tui["Codex CLI / TUI"]

    you <-->|"messages · cards · buttons"| cola
    cola <-->|"HTTP + event stream"| opencode
    cola <-->|"JSON-RPC"| codex
    opencode --- ocstore
    codex --- cxstore
    other <--> opencode
    tui <--> codex
```

cola drives one Agent Client at a time. With OpenCode (the default) it attaches
to a running `opencode serve` on the Shared Store and starts one when none is
running; because that store is shared, the same session can be driven from
Feishu, the OpenCode CLI or OpenChamber. With a Codex Agent Client it attaches
to the app-server daemon and its thread store under `$CODEX_HOME`, which a Codex
CLI or TUI pointed at that same daemon shares — the OpenCode store is not
involved, and OpenChamber never sees those sessions.

## Docs

- **User guide** — [docs/user-guide.md](docs/user-guide.md): where things live,
  full configuration reference, autostart, logs, self-update, singleton &
  restart, every Feishu command, troubleshooting.
- **AI-assisted setup** — [docs/ai-setup.md](docs/ai-setup.md): a task guide to
  hand to a local coding agent for configuration and Feishu binding.
- **用户使用手册（简体中文）** — [docs/user-guide.zh-CN.md](docs/user-guide.zh-CN.md):
  用户手册的简体中文译本（英文版为事实来源；结构漂移由
  `cargo xtask check-doc-drift` 守护）。
- **Contributing** — [CONTRIBUTING.md](CONTRIBUTING.md): commit conventions,
  the verification loop, PR rules.
- **Architecture** — [docs/adr/](docs/adr/), [GLOSSARY.md](GLOSSARY.md),
  [AGENTS.md](AGENTS.md) (includes the hard-won known pitfalls for the OpenCode
  server API and Feishu integration — read before contributing).
- **Code of conduct** — [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

MIT licensed — see [LICENSE](LICENSE).
