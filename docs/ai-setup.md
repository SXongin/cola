# Set up cola with an AI coding agent

This is a task guide for a **local coding agent** already running on the user's
machine (OpenCode, Codex, Claude Code, and similar). It is not a cola skill and
nothing needs to be installed for it. When the user hands you this document — or
its GitHub URL — configure cola on the machine where you are running.

Your goal is a machine where:

- `cola config validate` accepts the configuration and resolves one active
  Agent Client;
- the Feishu app is bound by `cola setup` (or you truthfully report what still
  needs the user's scan, confirmation, or enterprise approval);
- `cola doctor --no-turn-check --json` reports the local Agent Client ready and
  no blocking configuration or Feishu problems.

## Rules

1. **Never read or disclose credentials.** Never open or read a raw config
   file that contains `[feishu]` into your context, and do not print, echo, log,
   or ask the user to paste `[feishu]` values or tokens. Inspect only a redacted
   view produced by a local command that masks or removes the whole `[feishu]`
   table before printing (`cola config show` masks `app_secret` but still shows
   `app_id`, so prefer a redacted view). A unified diff can include `[feishu]`
   lines as context, so omit or redact them from every diff you show. Apply
   edits with a local script or command that keeps `[feishu]` opaque and never
   prints it; if your tools cannot do that without reading the raw file, stop
   and ask the user to apply the change. Never edit `[feishu]` by hand;
   `cola setup` owns it.
2. **Feishu app binding goes through `cola setup` only.** Never call Feishu
   APIs directly. The user must open the verification link or scan the code and
   complete any Host Claim themselves; agent shells cannot do either for them.
3. **Ask before side effects.** Installing packages or binaries, network
   installs, login flows (`codex login`), starting or stopping daemons, and
   running `cola doctor` without `--no-turn-check` (its real-turn probe writes a
   scratch thread and may spend provider tokens) all need explicit user
   confirmation.
4. **Preserve the user's file.** Keep existing tables, comments, and formatting;
   change only what is needed. Before editing, keep a backup, preserve mode
   `0600`, show the user the diff with `[feishu]` omitted or redacted, and get
   explicit confirmation. Run `cola config validate` after every edit once
   `[feishu]` is present; before binding, its missing-`[feishu]` error is
   expected and `cola setup` owns that table.
5. **No silent repair.** If validation reports a broken config, explain the
   error and show the proposed fix; never rewrite a broken config unreviewed.
   There is no `cola config apply` command in this release — use the guarded
   local-script flow below (backup, redacted preview, confirmation, validation).

## 1. Inspect the machine

Run these read-only checks first:

```bash
command -v cola || true
cola --version 2>/dev/null || true
command -v opencode || true
command -v codex || true
cola config path 2>/dev/null || true
```

- If `cola` is missing, tell the user how to install it from the
  [latest release](https://github.com/SXongin/cola/releases/latest) (or
  `cargo binstall colark`), ask before downloading or installing anything, and
  stop.
- `cola config path` resolves the config in this order: `--config <path>`
  verbatim, else `./cola.toml` when it exists, else `~/.cola/cola.toml`. If the
  user uses `--config <path>`, pass the same flag to every `cola` command.
- If a config exists, run `cola config validate` now and report the result
  before changing anything. Note that validation also fails when `[feishu]` is
  missing — that is expected before `cola setup` creates the binding.

## 2. Choose the Agent Client

The supported kinds are `opencode`, `codex` and `acp`. `[opencode]` is the
implicit Agent Client with id `default`; `[bridge] default_client` selects a
named `[clients.<id>]` instead. Exactly one Agent Client is active per cola
process, and a named Agent Client does not inherit `[opencode]`. The first two
are the native peer-attachment paths (ADR-0090); `kind = "acp"` configures an
explicit generic ACP v1 ACP Agent Client (ADR-0147) with no preset or PATH
discovery — see [Connect an ACP Agent](user-guide.md#connect-an-acp-agent) when
the user already has an ACP Agent command and wants cola to spawn it.

Check availability from both `PATH` and the Codex installation profile:
`opencode` is available when it is on `PATH`; `codex` is available when it is
on `PATH` or when `cola companion status --json` reports
`installation.profile` as `desktop-only` or `both` (ChatGPT Desktop's bundled
runtime on Windows and macOS; other values are `cli-only`, `none`, `unknown`).

- Only one client is available: use it.
- Both available: ask the user which one they want; do not pick silently.
- Neither available: ask the user to install one (OpenCode is the default) only
  when the profile is `none` or no runtime is usable; do not install it
  yourself without confirmation.

`cola setup`'s automatic scaffold picks `[opencode]` unless `codex` is on
`PATH` and `opencode` is not. So if no config file exists, you may skip editing
only when the user chose OpenCode, or `codex` is on `PATH` and `opencode` is
not. Otherwise — the user chose Codex while `opencode` is on `PATH`, or a
`desktop-only` Codex runtime has neither binary on `PATH` — write the chosen
`[clients.codex]` table and `[bridge] default_client = "codex"` before step 3
(keeping the file at mode `0600`); `cola setup` preserves it and adds
`[feishu]`.

### OpenCode (default)

`[opencode]` is entirely optional. If the file has no explicit client config
(neither `[opencode]` nor `[clients.*]`), `cola setup` writes the minimal
`[opencode]` scaffold itself. Add options only when the user asks for them:

```toml
[opencode]
# url = "http://localhost:4096"   # preferred/fallback port
# start_server = "auto"           # auto (default) | never | eager
# generation = "auto"             # auto (default) | v1 | v2 — rarely needed
# model = "provider/model"        # unset uses the OpenCode server's default model
```

Do not set `model` unless the user names a model that exists on the server;
leaving it unset is the recommended default.

### Codex

Use this when a Codex runtime is available — `codex` on `PATH` or ChatGPT
Desktop's bundled runtime — and the user chooses it:

```toml
[clients.codex]
kind = "codex"
# start_server = "auto"           # auto (default) | never | eager
# sandbox = "workspace-write"     # new-thread default: read-only | workspace-write | danger-full-access
# approval_policy = "on-request"  # new-thread default: untrusted | on-request | never
# reasoning_summary = "auto"      # auto (default) | concise | detailed | none
# computer_use = false            # Windows-only capability opt-in

[bridge]
default_client = "codex"
```

- Use a stable id such as `codex`; never use `[clients.default]`, which
  duplicates `[opencode]`.
- Do not enable `sandbox = "danger-full-access"` or `approval_policy = "never"`
  unless the user explicitly asks and understands that permission cards stop
  arriving for cola-created Codex threads.
- `kind = "codex"` accepts only `start_server`, `sandbox`, `approval_policy`,
  `reasoning_summary`, and `computer_use`; any other key fails validation.
  See [Connect a Codex client](user-guide.md#connect-a-codex-client) for the
  Codex CLI, login, shared daemon, and platform requirements.
- Codex needs a signed-in runtime: run `codex login` for the CLI, or sign in to
  ChatGPT Desktop for its bundled runtime, and keep `$CODEX_HOME` available to
  the daemon. If sign-in is missing, tell the user and ask before starting a
  login flow. Codex CLI versions older than the pinned `0.166.0` are rejected;
  newer versions are probed.

Leave unrelated `[bridge]`, `[review]`, and `[worktree]` values untouched.

### Applying a config edit safely

When an existing config needs a change (for example a broken client table or a
switch to Codex):

1. Never open the raw file into context. Inspect only a redacted view with the
   whole `[feishu]` table masked or removed.
2. Prepare the smallest line-oriented edit with a local script or command that
   preserves comments and formatting, leaves `[feishu]` opaque and untouched,
   and never prints raw `[feishu]` values. Do not write to the config yet.
3. Create a backup with mode `0600`, show the user a diff that omits or redacts
   `[feishu]` lines and context (a standard unified diff can expose
   `app_secret` beside the change), and get explicit confirmation before
   writing. Only then apply the prepared edit.
4. Keep the config file at mode `0600`.
5. Run `cola config validate` once `[feishu]` is present; before binding, the
   expected missing-`[feishu]` error is fine. If validation fails for any other
   reason, restore the backup, fix the candidate, and show the user the new
   diff.

## 3. Bind the Feishu app

Run `cola setup`. On a fresh machine this enters Feishu's Device Flow: it prints
a verification link (and a QR code only when an interactive terminal fits it).
Tell the user to open the link or scan the code and confirm in Feishu; keep the
command alive while it polls. In a non-TTY agent shell the link is printed and
`cola setup` waits within the device-code expiry — do not kill it early. If the
user prefers, ask them to run `cola setup` themselves in an interactive
terminal.

What to expect from `cola setup`:

- On a fresh machine, the interactive landing page can create a new app or
  choose an existing app the user owns or administers; a non-interactive run
  creates a new app. Pass `--choose-app` only when the user asks to choose or
  switch apps.
- An existing app has only its missing manifest items added; only its Owner or
  Admin can scan an update. Do not add `--include-optional` unless the user
  wants the optional Instant Reminder scope.
- Credentials are written only after a successful scan, to the resolved config
  path with mode `0600`, preserving the rest of the file.
- After binding (or when the app is already ready), setup runs a read-only local
  Agent Client preflight and writes the minimal client scaffold when the config
  has no `[opencode]` or `[clients.*]`. Pass `--json` when you need the
  structured result; progress stays on stderr.
- A non-TTY `cola setup` never claims the Host. Tell the user to start cola and
  send `/claim <code>` from a private chat with the bot, using the one-time
  `认领码` printed at startup (also in `~/.cola/cola.log`). An interactive
  `cola setup` asks the user to confirm the scanning Feishu user as Host.
- Pending enterprise approval is reported as `待审批`, not failure. Report that
  state honestly; `cola doctor` shows what is still missing.
- A local Agent Client failure is reported separately from the Feishu verdict
  and exits non-zero without rolling back committed credentials. Do not treat
  the installation as ready until the local client is fixed.

If the user wants to configure the Feishu app manually instead of Device Flow,
stop and point them to [Manual console setup](user-guide.md#manual-console-setup-advanced--headless-fallback);
do not perform the console steps or call the API yourself.

## 4. Verify and report

Run the read-only checks without spending tokens:

```bash
cola config validate
cola doctor --no-turn-check --json
```

- `cola doctor --no-turn-check --json` reports `ready`, `local_agent`, and
  `checks`. `local_agent.ready` must be `true` and `ready` should be `true`; if
  a check fails, explain the failing row and follow its remedy rather than
  masking it.
- `cola status --json` reports the running state, claim state, and active Agent
  Client if the user wants to inspect the installation.
- Do not run `cola doctor` without `--no-turn-check` unless the user agrees to
  the token spend of its real-turn probe.

If the user chose Codex after `cola setup` already wrote an OpenCode scaffold,
edit the config in step 2, then re-run `cola setup --json` (an already-ready app
skips the scan) or `cola doctor --no-turn-check --json` to verify.

When the checks are ready, tell the user how to start cola: run `cola` in a
terminal, or `cola autostart enable` to register it for login. Do not leave a
foreground `cola` process running from your tool session unless the user asks.

## Reference

- [User guide](user-guide.md) — full configuration reference and troubleshooting.
- [README](../README.md) — install, first run, and normal usage.
- `cola.toml.example` — copyable configuration with optional settings.
