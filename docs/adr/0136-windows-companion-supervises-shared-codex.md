# The Windows companion supervises the shared Codex setup

> **Amended by ADR-0139**: companion supervision follows the detected Codex
> installation profile (Desktop-only, CLI-only, both, none), selecting a
> deterministic CLI source and naming the selected CLI and Desktop bundle
> versions in status/doctor.
>
> **Amended by ADR-0140**: on Linux the same companion supervisor runs headless
> from the systemd user unit, starting the shared app-server daemon and cola
> with no Desktop bridge or Desktop environment.
>
> **Amended by ADR-0141**: on macOS the same companion supervisor runs from a
> LaunchAgent and supervises the shared app-server daemon plus cola;
> **amended further by ADR-0141's #1580 amendment**: macOS shared mode uses
> the same loopback WebSocket bridge, managing `CODEX_APP_SERVER_WS_URL`
> through `launchctl` and observing/relaunching ChatGPT.app over the bridge.
>
> **Amended by ADR-0143**: #1445 follow-ups refresh `cola-companion` with
> `cola` as one same-version self-update unit, record that the bridge has no
> protocol handshake, keep ChatGPT Desktop user-launched, and harden helper
> logs, repair locking, user-env updates and Windows process spawning.

**Amends**: ADR-0013, ADR-0039.

Issue #1048 (design recorded there and in #986/#1295).

## Context

Windows ChatGPT Desktop only joins the shared Codex app-server daemon through
the undocumented `CODEX_APP_SERVER_WS_URL` override and a loopback TCP↔AF_UNIX
bridge. The working setup had been a shortcut plus user-maintained PowerShell
scripts, with no crash recovery for cola on Windows (#1257) and no single place
to inspect the topology. Desktop also drives its per-thread capability config,
which cola must not copy or fabricate (#1295).

## Decision

1. **`cola companion` is a supervisor, not a server.** It lives in the cola
   workspace and supervises the official `codex app-server daemon`, a tiny
   loopback-only bridge on `127.0.0.1:4500`, and cola. It never forks or wraps
   an app-server, never requires admin/SYSTEM, and has no WSL or source-tree
   dependency. The bridge binds IPv4 loopback only, rejects other local users'
   connections on Windows, and caps concurrent connections.
2. **A thin no-console Windows entry owns login startup.** `cola-companion.exe`
   (`windows_subsystem = "windows"`) re-execs `cola companion run` detached and
   hidden. Windows `cola autostart enable` registers that sibling entry in
   `HKCU\...\Run`, starts the supervisor immediately, and `cola autostart
   status` reports whether it is running. This also gives Windows cola crash
   recovery instead of a bare Run value (#1257).
3. **Mode is explicit and persisted.** `~/.cola/companion.json` stores `shared`
   (default) or `standalone`. On Windows and (since the #1580 amendment to
   ADR-0141) macOS the supervisor maintains `CODEX_APP_SERVER_WS_URL` in the
   user environment for shared mode and removes it for standalone. Status/doctor
   report drift between the saved mode and the actual environment instead of
   claiming shared.
4. **Topology is observable and truthful.** `cola companion status` and
   `doctor` check the daemon, bridge loopback exposure, cola singleton lock,
   managed/app-server version agreement, and Desktop processes (an embedded
   `codex app-server` child or a missing bridge connection produces an
   actionable failure with the relaunch remedy). `cola stop` and uninstall stop
   the supervisor and bridge first so the supervisor cannot revive cola.
5. **No per-thread Desktop config is copied.** Capability parity, Desktop
   resume refresh, and discovery/follow follow-ups stay in #1440/#1441/#1442;
   the bridge and env shim are deleted when upstream exposes a supported attach
   path (#986).

## Consequences

- Login startup on Windows no longer shows a console window and restarts
  crashed daemon/bridge/cola components with bounded backoff; `cola stop` is
  still terminal (it stops the supervisor too).
- The user environment now carries a bridge URL in shared mode and none in
  standalone mode; switching modes requires fully restarting Desktop.
- `cola-companion.exe` ships beside `cola.exe` in release archives; a missing
  sibling keeps the legacy Run-`cola.exe` fallback with a warning.
- Phase 2/3 remains open under #1048: capability refresh prompts, Desktop
  auto-restart and StartupTask handling, the companion update flow, bridge
  protocol/version checks, richer repair/uninstall, and the macOS LaunchAgent
  port. Real Windows logon validation is still a manual check.
  **(superseded by ADR-0143: the companion update flow and bridge
  protocol/version checks are decided there; Desktop auto-restart and
  StartupTask handling remain user-launched/manual.)**
