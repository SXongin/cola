# The companion update and lifecycle follow-up boundaries

**Amends**: ADR-0015, ADR-0136.

Issue #1445 (Phase 1 follow-ups from the Windows companion).

## Context

Phase 1 shipped the Windows companion without a defined way to refresh its
sibling `cola-companion.exe` launcher, with an explicit fail-safe environment
clear that slowed fresh-login startup, with duplicated Win32 spawn flags and
shared log files, and with some lifecycle/protocol questions left open. This
ADR records the decisions that close those follow-ups.

## Decision

1. **Same-version companion refresh.** GitHub Releases self-update extracts and
   replaces `cola` and the sibling `cola-companion` launcher from the same
   archive as one same-version unit; cargo/binstall installs stay on cargo's
   update path. The companion is staged first and rolled back if replacing the
   main binary fails, leaving the old pair usable. Companion staging copies
   the old launcher aside and atomically replaces the target (so the Run-key
   target is never absent during an interrupted update); the launcher is a
   version-agnostic thin re-exec shim, so a new launcher with an old `cola`
   still works during a failed/partial transition. A missing launcher keeps the
   legacy Run-`cola.exe` fallback, and an archive without the launcher leaves an
   existing sibling untouched.
2. **No bridge protocol handshake.** The loopback bridge is a transparent byte
   tunnel between TCP and the daemon's AF_UNIX control socket; it owns no
   protocol or version to negotiate. Compatibility is checked from the daemon
   app-server, managed binary, selected CLI and Desktop bundle versions already
   reported by doctor, not by inventing a cola-side handshake into the upstream
   stream.
3. **Desktop stays user-launched.** The supervisor observes Desktop and reports
   embedded or missing connections with the `cola companion desktop` remedy,
   but does not auto-launch or auto-restart Desktop at sign-in and manages no
   StartupTask. Users open Desktop normally or run `cola companion desktop`.
4. **Operational hardening.** The supervisor, bridge and hidden launcher write
   separate log files. `cola companion repair` holds the supervisor lock and
   skips while a supervisor is running. Windows user-environment updates pass
   name/value through child environment variables instead of PowerShell
   interpolation, and the fail-safe clear runs only for a foreign/unknown bridge
   listener. Hidden Windows helpers use `CreateProcess` with
   `inherit_handles=false` and carry their supervisor marker as a hidden
   command-line argument instead of inheriting a custom environment block.

## Consequences

- Upgrading a GitHub Releases install never leaves old and new companion
  launchers or binaries mismatched without a compatible fallback.
- Doctor explains upstream version drift; it does not add a synthetic bridge
  handshake.
- Desktop launch remains an explicit user action or `cola companion desktop`.
- Fresh Windows login startup no longer pays a PowerShell round-trip before
  cola starts, and PowerShell pipelines around companion commands do not hang
  on inherited redirect handles.
