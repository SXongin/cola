# Linux schedules the shared Codex daemon through the companion supervisor

**Amends**: ADR-0013, ADR-0039, ADR-0136.

Issue #1447 (Linux measurements recorded in #1295).

## Context

Linux has no supported ChatGPT Desktop: the Desktop transport variables and
loopback bridge exist only for Windows/macOS Desktop clients. Codex's
single-writer thread lock is platform-independent, though: two app-server
processes over one `$CODEX_HOME` fight `thread-writer-locks/<thread-id>.lock`
and the second `thread/resume` fails with `already has an active writer`.
Codex CLI/TUI attaches directly to the managed app-server daemon over the AF_UNIX control
socket (`codex --remote unix://[PATH]`, or implicitly), and newer clients even
auto-start the daemon when none is running; a client forced with `--no-daemon`
or config that opts out still runs an embedded server and shares nothing.

The Linux systemd user unit launched `cola` directly. Nothing started the
managed daemon at login before cola or a user client, `cola companion mode`
described a Desktop transport that does not exist on Linux, and
`cola companion status/doctor` could call an old cola-only unit "registered but
not running". A legacy user-opened TUI started before cola's first prompt could
fall back to an embedded server.

## Decision

1. **Linux autostart runs `cola companion run`.** `cola autostart enable`
   writes the systemd user unit with `ExecStart=<cola> companion run` and
   `KillMode=process` instead of launching `cola` directly, snapshotting
   `PATH` and a set `CODEX_HOME` so the login supervisor reaches the user's
   store. When the active
   client is Codex and the configured `start_server` policy permits a start,
   the supervisor starts the shared Codex daemon first, then supervises cola
   (a non-Codex active client supervises cola only). It starts no Desktop bridge,
   manages no Desktop environment variable, and does not judge Desktop
   topology. Existing cola-only units are diagnosed by companion status/doctor
   with the `cola autostart enable` migration remedy.
2. **Stopping or restarting cola leaves the shared daemon running.** The unit
   uses `KillMode=process`; the companion supervisor handles SIGTERM/SIGINT by
   stopping the cola/bridge it spawned and exiting cleanly, without signalling
   the Codex daemon. `cola stop` still reports the observed lock holder as
   stopped when the companion stop already reaped it. `cola autostart disable`
   or `cola companion uninstall` removes the registration while the daemon
   remains the user's shared service (stop it with
   `codex app-server daemon stop` if desired).
3. **Linux topology is the direct AF_UNIX control socket.** No loopback TCP
   bridge is created on Linux: Codex CLI/TUI clients attach to
   `$CODEX_HOME/app-server-control/app-server-control.sock` directly (implicit
   attachment, `codex --remote unix://` or `codex --remote unix://PATH`). No
   Linux CLI/TUI client injects per-thread capability config overrides; threads
   use the global config and plugins only. `--no-daemon` remains an embedded
   client; `cola doctor` diagnoses embedded or unreachable clients with the
   attach remedy using Linux `/proc` descriptor evidence plus `ss -x -e` peer
   pairing. An unofficial client that only speaks
   WebSocket would need a relay workaround tracked with #986 rather than a
   default Linux transport.
4. **Companion commands report Linux truthfully.** On Linux, companion status
   shows the direct shared-daemon topology (not a Desktop `shared` mode or
   `ws://127.0.0.1:4500` bridge URL); mode/doctor checks report Desktop
   transport as not applicable, the bridge and Desktop topology as skipped
   with the platform reason, and `cola companion desktop`/`mode` explain that
   Linux has no ChatGPT Desktop and name the direct Codex attach path. There is
   no separate `cola companion stop` command: `cola stop`/systemd unit stop
   stops the supervised cola/helpers, and `companion uninstall --yes` also
   removes the registration. The desktop-only `mode shared|standalone` state
   remains persisted for Desktop platforms only.

## Measurements

- **2026-12-22, Linux x86_64 (WSL2), Codex CLI `0.179.0` (spot-checked
  `0.166.0`), isolated `CODEX_HOME`:** bare `codex` TUI attaches directly to a
  running managed daemon over the AF_UNIX control socket, and auto-starts the
  daemon then attaches when none runs; `--remote unix://` and
  `--remote unix://PATH` attach explicitly; `--no-daemon` and
  `--disable daemon_auto_start` stay embedded; no Linux CLI/TUI per-thread
  capability config overrides are injected. Recorded in #1295.

## Consequences

- A Linux login starts exactly one managed daemon before cola and before
  user-opened clients; a TUI started earlier either auto-starts the same
  daemon or is reported by `cola doctor` when it is embedded.
- `systemctl --user restart cola.service` (the update/restart path) restarts
  the companion supervisor and cola without killing the shared Codex daemon;
  stopping the service stops only its supervised cola/helpers.
- Users with a pre-existing `~/.config/systemd/user/cola.service` must re-run
  `cola autostart enable` (then restart the unit or sign in again) to migrate
  to the companion-launched unit.
- No capability parity is claimed for Linux Desktop-like clients: the
  platform-independent capability audit remains in #1295, and unofficial
  Desktop/IDE wrappers stay tracked with #986.
