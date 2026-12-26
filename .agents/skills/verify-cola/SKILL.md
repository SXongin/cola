---
name: verify-cola
description: "Recipe map for verifying the real cola binary and, when the host exposes device or browser adapters, the real Feishu surfaces. Read and driven by the verifier sub-agent dispatched by cola's verification orchestration; do not drive it directly in the orchestrating session."
---

# Verify cola

This skill is cola's project-local verification **map**: what to verify and
what evidence proves it. The **driver** is the `verifier` sub-agent dispatched
by cola's verification orchestration. An orchestrating session must use that
orchestration; if its client exposes no verifier dispatcher, stop and report
verification unavailable rather than running recipes directly. Never read this
map to drive the binary yourself. The verifier reads `features/README.md`, then
follows the matching feature file (or the dispatch's change-specific scope).
The map is written for that driver, not for a human.

The repository owns **what** to verify and **what evidence proves it**. The
user's host profile owns **which machine and tools** can drive it. Never put
machine names, addresses, credentials, or host-specific tool names in this
skill or its feature files.

## Verification tiers

- **Tier 0 — deterministic repo checks.** `CONTRIBUTING.md`'s "Verification
  loop" (`fmt`, `clippy`, `xtask check-*`, `cargo test --workspace --locked`,
  release build). Always required for a PR that touches code; not a substitute
  for the tiers below.
- **Tier 1 — local real binary.** Build the real `cola` binary and drive a
  short-lived CLI command in an isolated `HOME`/XDG tree. No Feishu account or
  model provider is needed. Every feature file has a Tier 1 recipe unless the
  feature is inherently remote.
- **Tier 2 — real device or real service.** A user-facing Feishu/bridge path
  that needs a real app, runtime, desktop client, or browser. Use the host
  adapter named by the user's global host profile. If this host has no adapter
  or its health check fails, record `unavailable` or `skipped` with the unmet
  precondition; never report it as passed and never downgrade it to Tier 1.

## Launch

Run every check from the repository root. Capture the real shell variables
before isolating the app; evidence must outlive the run directory.

```sh
REAL_HOME="$HOME"
BIN="$PWD/target/debug/cola"
EVIDENCE="${COLA_VERIFY_EVIDENCE:-$REAL_HOME/.cache/cola/verify}/$(date +%Y%m%d-%H%M%S)"
RUN_DIR="$(mktemp -d "${TMPDIR:-/tmp}/cola-verify.XXXXXX")"
mkdir -p "$EVIDENCE"
cargo build --locked --bin cola
```

Isolate every local command so it cannot touch the user's real config, state,
log, access list, or running instance:

```sh
cd "$RUN_DIR"
export HOME="$RUN_DIR/home"
export XDG_CONFIG_HOME="$RUN_DIR/config"
export XDG_DATA_HOME="$RUN_DIR/data"
export XDG_STATE_HOME="$RUN_DIR/state"
mkdir -p "$HOME" "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME"
```

For short-lived CLI commands there is no server to keep alive: `Launch` means
the binary is built and each `Drive` step runs in its own isolated `RUN_DIR`.
For a bridge run, start the binary yourself with the isolated `--config` and
`--log-file`; ready means the `cola status --json` snapshot reports the
isolated instance with `config_ok: true`, not merely that a process exists.

Never start against `~/.cola/cola.toml`, `~/.cola/sessions.json`,
`~/.cola/access.json`, or a cola instance you did not start.

## Doctor

Run this before a recipe:

```sh
test -x "$BIN"
"$BIN" --version
test "$HOME" != "$REAL_HOME"
test ! -e "$HOME/.cola/cola.lock"
```

If the binary is missing, run `cargo build --locked --bin cola` before
proceeding. For a configured instance, the repo's own read-only check is:

```sh
"$BIN" --config "$RUN_DIR/cola.toml" doctor --no-turn-check --json
```

`--no-turn-check` avoids provider spend and a scratch thread on the user's
shared daemon. For Tier 2, first check the host adapter named by the user's
global host profile (desktop control, browser control, or SSH) and stop with a
reported `unavailable` if it is not healthy. Do not guess an adapter or invent
a selector.

## Drive

- Start from the baseline preconditions in `features/README.md`. If the
  dispatch names a feature, read that feature file and follow its literal
  recipe. If the dispatch names a **change-specific scope** (no feature file),
  derive literal commands for its stated observable from the requirement/diff,
  record them and their exit codes in the report, and never label it as a
  feature ID; the dispatch supplies the tier and observable (see `verify`).
- Use the literal commands from the feature file or the change-specific scope;
  quote every path. These protocols are POSIX shell; on Windows use Git
  Bash/WSL, or translate the environment setup to PowerShell and record which
  shell ran.
- Exercise the real user path. Do not replace a user action with an internal
  setter, a test-only endpoint, or a dry-run name without observing what it
  actually did.
- Capture the action and the resulting state, plus the side effect where one
  exists (file written, row inserted, message sent, exit code). A status line
  alone is not proof.
- Stop and report an unmet precondition or unavailable host adapter rather than
  weakening the journey to make it pass.

## Evidence

Write evidence under `$EVIDENCE`, outside the repository, for example:

```sh
"$BIN" --config "$RUN_DIR/missing.toml" status --json \
  > "$EVIDENCE/cli-diagnostics.status.json" 2> "$EVIDENCE/cli-diagnostics.status.err"
echo $? > "$EVIDENCE/cli-diagnostics.status.exit"
```

Record the feature ID or `change-specific` scope, entry point, tier, command,
exit code, and evidence path for every proof. Save stdout, stderr, exit codes,
JSON snapshots, terminal transcripts, screenshots, and logs. Redact Feishu
`app_secret`, claim codes, tokens, and personal open IDs before sharing. Never
commit credentials or transient evidence to the repository; put a concise
Before → After result and the evidence path in the PR body's `## How tested`
section.

Cleanup removes scratch state but **never** `$EVIDENCE`; confirm the evidence
files still exist after cleanup.

## Cleanup

Only stop processes and remove directories this run created. Save the PID when
starting a bridge and kill that PID; never use `pkill cola`, process-name
matching, or a port kill. Remove the isolated `RUN_DIR` and any remote scratch
checkout you created, but keep `$EVIDENCE` and any user artifacts you were asked
to retain.

```sh
# after stopping only the PID started by this run
rm -rf "$RUN_DIR"
test -n "$(find "$EVIDENCE" -type f -print -quit)"
```

## Helpers

This skill ships no script; the recipes are literal shell commands. The repo's
sanctioned reusable harnesses are:

- `tests/cli_smoke.rs` — drives the built `cola` binary for introspection
  commands (`cargo test --locked --test cli_smoke`).
- `src/test_http.rs`, `src/test_ws.rs`, `src/codex/test_server.rs` — fake
  Feishu/OpenCode/Codex boundaries for integration tests.
- The opt-in live contract suites and their environment variables are in
  `CONTRIBUTING.md` "Live contract suite"; they complement this skill's Tier 2
  recipes and do not replace user-facing evidence.

For keeping the feature map honest after code changes, use pstack's
`/maintain-verification-skill` when available.
