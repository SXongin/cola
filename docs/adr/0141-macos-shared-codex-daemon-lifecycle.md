# macOS companion supervises the shared-daemon Desktop lifecycle

**Amends**: ADR-0013, ADR-0039, ADR-0136, ADR-0140.

Issue #1448 (source-derived macOS evidence recorded in #986 and #1295).

## Context

On macOS, ChatGPT Desktop falls back to its bundled embedded app-server
(`ChatGPT.app/Contents/Resources/codex`, or the current
`Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex` layout; see
ADR-0139's amendment) unless the bundle's local-daemon branch is active. Two
app-server processes over one `$CODEX_HOME` fight
`thread-writer-locks/<thread-id>.lock`; the second `thread/resume` fails with
`-32600 thread-store conflict: ... already has an active writer`, leaving
history visible but input blocked.

macOS does not need the Windows loopback WebSocket bridge: the bundle attaches
directly to `$CODEX_HOME/app-server-control/app-server-control.sock` when
`CODEX_APP_SERVER_USE_LOCAL_DAEMON=1` and the daemon version check passes. That
path is source-derived from the bundle, not yet verified with a signed or
App Store build on a real Mac. The macOS LaunchAgent also launched `cola`
directly, so nothing started the shared daemon before cola and no supervisor
restarted crashed components.

## Decision

1. **The macOS LaunchAgent runs `cola companion run`.** `cola autostart enable`
   writes `ProgramArguments` naming the resolved `cola` binary followed by
   `companion run`, snapshots `PATH` and a set `CODEX_HOME` under
   `EnvironmentVariables`, and reloads the agent (`bootout` then `bootstrap`,
   with `load -w` fallback) so it takes effect immediately. A legacy plist that
   launches cola directly is flagged by companion status/doctor with the
   `cola autostart enable` migration remedy.
2. **macOS shared mode is the direct AF_UNIX control socket, with no bridge.**
   The supervisor starts the official `codex app-server daemon` first when the
   active Codex client's `start_server` policy allows it, then supervises cola.
   It never starts a loopback bridge on macOS and stops any orphaned owned one.
   Shared mode sets `CODEX_APP_SERVER_USE_LOCAL_DAEMON=1` through
   `launchctl setenv`; standalone mode removes it with `launchctl unsetenv`.
   The shared value is only kept while the daemon is ready, and status/doctor
   read it back with `launchctl getenv` and report drift instead of claiming
   shared.
3. **Desktop topology is observed truthfully.** Status/doctor distinguish a
   running Desktop with an embedded `codex ... app-server` child, a Desktop
   connected to the shared daemon, a running Desktop not connected to it, and
   an unobservable attachment. On macOS the connection is matched with `lsof`
   kernel socket addresses against the daemon control path; an unavailable
   probe stays unknown, never healthy. A mismatch names the
   `cola companion desktop` relaunch remedy.
4. **`cola companion desktop` launches or relaunches ChatGPT.app with the
   chosen mode.** On macOS it applies the mode's `launchctl` environment,
   quits a running Desktop completely through `osascript`, waits for every
   ChatGPT process to exit, and opens `ChatGPT.app` again with `open -n -a`.
   If Desktop will not exit, it reports the remaining PIDs instead of launching
   a second instance. Changing mode with `cola companion mode` also relaunches
   a running Desktop on macOS; standalone removes the env and leaves cola's
   daemon untouched.
5. **Stopping keeps the shared daemon and registration semantics explicit.**
   `cola stop` / `autostart disable` boot out the LaunchAgent and the
   supervisor stops its supervised cola/helpers while leaving the shared Codex
   daemon running; `cola companion uninstall --yes` also removes the plist and
   clears the shared environment. `cola restart` keeps going through
   `launchctl kickstart -k` when launchd owns the instance.
6. **Desktop's per-thread config is never copied or fabricated.** macOS
   Desktop's per-thread overrides (including `cua_repl`) remain Desktop-owned;
   capability gaps and pending-request limits stay tracked in #1295, #1440, and
   #1442.

## Verification status

- Unit tests cover the generated LaunchAgent plist, XML escaping, environment
  snapshot parsing, legacy plist detection, macOS mode/service rules, direct
  desktop topology and doctor outcomes, and `lsof` socket-address pairing.
- Real-Mac acceptance for a signed or App Store `ChatGPT.app` (GUI env
  inheritance through `launchctl`, no embedded child, bidirectional shared
  thread, standalone relaunch, and attachment detection) remains a manual
  check before claiming the topology verified end to end.

## Consequences

- At macOS login, when the active client is Codex and its `start_server`
  policy permits a start, the supervisor brings up the shared daemon before
  cola; non-Codex clients are supervised without starting a Codex daemon.
- Users with a pre-existing `com.cola.bot.plist` launch plist must re-run
  `cola autostart enable` to migrate to the companion supervisor.
- The local-daemon environment variable is undocumented and its direct
  branch is unreachable on current Desktop builds (#1580). The macOS direct
  env shim is retired by the #1580 amendment, while the loopback bridge remains
  the compatibility shim to be deleted when upstream exposes a supported
  shared attach path.
- A thread kept loaded by a subscriber still ignores a fresh Desktop
  `thread/resume` override; subscription release stays #1442 and capability
  diagnosis #1440.

## Amendment (2026-12-28, #1580): shared mode uses the loopback bridge

The bundle's direct local-daemon branch (`CODEX_APP_SERVER_USE_LOCAL_DAEMON=1`)
is unreachable on current ChatGPT Desktop: local sessions always return at
least one `getConfigOverrides()` entry (the `codex-app-tools` plugin override,
plus feature/secret-auth overrides), while that branch requires the array to be
empty. Desktop therefore remains on its embedded stdio server regardless of
daemon state or restart.

macOS shared mode now uses the same loopback WebSocket bridge as Windows:
the companion supervisor starts the shared daemon and broker on
`127.0.0.1:4500`, applies `CODEX_APP_SERVER_WS_URL=ws://127.0.0.1:4500` with
`launchctl setenv`, clears the legacy local-daemon variable, and Desktop
connects through that bridge instead of the direct AF_UNIX branch. Desktop
attachment is proven from `lsof` established TCP connections to the bridge
port; the daemon and cola remain alive when Desktop exits. Because the bridge
does not carry Desktop's per-launch `-c` overrides or ephemeral browser/app-tool
environment, Desktop-only Computer Use/Browser tooling may be reduced; a
Desktop-owned `CODEX_CLI_PATH` wrapper remains the future option if full
Desktop tool parity is required. Decision 2's direct-socket transport and the
direct-topology verification bullets above are superseded by this amendment.
