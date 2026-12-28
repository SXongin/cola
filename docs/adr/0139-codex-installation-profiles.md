# Codex installation profiles are explicit and binary selection is deterministic

> **Amends ADR-0090 and ADR-0136**: installation topology is explicit and the
> Codex CLI/runtime selection is deterministic across Desktop-only, CLI-only,
> dual-install, and neither-installed machines.

Issue #1459.

## Context

`cola companion` and `codex` discovery assumed a dual install: a standalone
Codex CLI on `PATH` plus ChatGPT Desktop. Windows users commonly have only
ChatGPT Desktop, whose Appx bundle ships `app/resources/codex.exe`, while
CLI-only users have no Desktop at all. Treating every machine as dual made
Desktop-only startup fail with a generic `codex` missing error and made
CLI-only supervision require a Desktop bridge and environment it cannot use.
Silently picking whichever binary happened to exist would hide version drift
between the daemon and the Desktop bundle.

## Decision

1. **Four profiles are detected from the machine:** `desktop-only` (Desktop
   installed, no configured/PATH CLI), `cli-only` (CLI available, Desktop not
   installed), `both`, and `none`; a failed Desktop detection query is reported
   as `unknown` rather than `none`, keeping Desktop supervision and diagnostics
   conservative. Companion `status`/`doctor` report the profile and distinguish
   Desktop installed-but-not-running from not installed.
2. **Binary selection is fixed and visible:** daemon-reported `managedCodexPath`,
   then the managed package under `CODEX_HOME`, then the configured CLI / `codex`
   on `PATH`, then the ChatGPT Desktop bundled runtime (Windows
   `app/resources/codex.exe`, macOS `Contents/Resources/codex`). Management
   commands (`daemon start`/`version`) use the configured/PATH CLI first, then
   the bundled runtime, then the managed package. Companion status/doctor name
   the selected source/path/version and the Desktop bundle version, warning on
   drift instead of switching binaries silently.
3. **Desktop-scoped supervision follows the profile.** `cli-only` and `none`
   never start a Desktop bridge, maintain Desktop environment variables, or
   judge Desktop topology; `companion desktop` reports Desktop not installed.
   `desktop-only` uses the bundled runtime to start/supervise the daemon and
   reports an exact missing/unrunnable bundle path when it cannot run.
4. **Dual-install behavior is unchanged.** Shared/standalone modes, bridge
   loopback ownership, and the companion handoff before Desktop launch keep
   their existing order and `CODEX_APP_SERVER_WS_URL` contract.

## Consequences

- A Windows machine with only ChatGPT Desktop uses its bundled runtime where
  upstream permits execution; permission/encryption limitations surface with
  the exact path and remedy in both `cola doctor` and `cola companion doctor`.
- CLI-only users run the daemon and cola without any Desktop bridge listener or
  Desktop environment claim.
- Detection is cached per process; installing/removing Desktop takes effect on
  the next cola/companion invocation.

## Amendment (2026-12-28): macOS bundled runtime layout compatibility

ChatGPT Desktop on macOS moved its bundled Codex CLI from
`Contents/Resources/codex` to `Contents/Resources/codex-cli/`, with the native
runtime at `Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex`
and the bundled launcher at `Contents/Resources/codex-cli/bin/codex`. Detection
tries the native runtime, the launcher, then the legacy `Contents/Resources/codex`
path; the first candidate that exists and answers `--version` is selected.
An unusable candidate is skipped, and a missing runtime names every supported
path. The old layout remains supported as a fallback.
