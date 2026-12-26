# `/client` switches the active Agent Client by config edit and cola restart

> **Amends ADR-0090**: its deferred `/client` arrives as a process-wide switch
> of the single active Agent Client — rewrite `bridge.default_client`, then
> restart cola — not per-chat multi-client routing; per-chat routing and
> per-card client labels remain deferred.
> **Relates to ADR-0091, ADR-0133.** Issue #1414.

## Context

A config may declare several Agent Clients (`[clients.<id>]`, plus `[opencode]`
as the implicit `default`), but one cola process activates exactly one, selected
by `bridge.default_client` (ADR-0090). Changing it meant hand-editing the file
and restarting cola; #1414 asks for a Feishu command instead.

Three existing facts shape the answer:

- Durable state is already client-scoped by client id (ADR-0091): Session
  Mapping entries, Chain Records, surfaces and terminal records live under
  `client_id`. Pending Sessions are not scoped and are small unlanded intent.
- `/runtime` already means the backend process an Agent Client attaches to
  (OpenCode server, Codex app-server daemon), and `/restart-runtime` acts on
  it. Selecting which configured Agent Client is active is not selecting a
  runtime, and the change restarts cola itself.
- `cola setup` already edits the config textually while preserving comments,
  formatting and untouched tables, with atomic source-unchanged replacement;
  the shared read-only startup-viability Preflight (ADR-0133) already decides
  whether a client would be usable at startup.

## Decision

1. **One process-wide active Agent Client, changed by `/client` through config
   plus restart.** `/client` lists the configured Agent Clients (including the
   implicit `default` OpenCode client) and marks the active one; `/client <id>`
   rewrites `bridge.default_client` and restarts cola. It never routes
   chats/topics to different clients in one process. User-facing copy says
   **Agent Client**; the slash command name is `/client`, not `/runtime`.
2. **Feishu-only first slice.** A no-argument `/client` posts a selectable card
   (each non-current Agent Client has a switch button; the current one is not
   switchable), and the text form `/client <id>` is equivalent. A card click
   runs the same flow as `/client <id>`: idle switches immediately, busy asks
   first. No CLI subcommand is added in this change; the deterministic CLI
   config surface stays for the later unified design (#1409).
3. **Validate the candidate before writing anything.** Parse the full candidate
   config, resolve `active_client()`, then run the shared read-only
   startup-viability Preflight for the target client. A structural error,
   unknown id, or Preflight failure refuses the switch and writes nothing; an
   absent service that the client's `start_server` policy can start is a hint
   and allowed. Replies name the available ids, the offending key, or the
   failed check. Asking for the already-active id is a no-op notice.
4. **Write only `bridge.default_client`.** Switching back to the implicit
   OpenCode client writes `default_client = "default"` explicitly. Reuse the
   comment/format-preserving textual edit and atomic source-unchanged write
   with 0600 permissions from `cola setup`; all other tables, comments and
   formatting stay untouched, and no extra backup file is kept. A failed
   candidate validation or write leaves the user's file alone.
5. **Activation: idle restarts immediately; busy confirms first.** After a
   successful write, an idle cola restarts through the existing process restart
   path and announces the new Agent Client after boot. When a restart would
   interrupt work, `/client` first posts a confirmation card carrying the
   cola-wide interruption counts (in-flight turns, pending requests, live runs,
   unresolved submissions; the `RestartClaim` and count shared with
   `/restart-runtime`). Only the confirmed click writes the config and
   restarts; cancelling changes nothing.
6. **Client-scoped state stays isolated; a successful switch clears unlanded
   Pending Sessions.** Session Mappings, Chain Records, surfaces and terminal
   records keep their `client_id` partition: the new client sees none of the
   old client's mapped sessions, and switching back restores them. A successful
   switch clears every Pending Session; they have no Backend identity yet and
   are not client-scoped, so no `client_id` schema is added to them. Declare a
   fresh `/new`, `/dir` or `/topic` under the new client.
7. **No automatic rollback after the write.** A failed immediate restart spawn
   replies with the error while the process keeps running the old client and
   the config already names the new one; `/client <old>` can switch back. A new
   process that fails to boot must be repaired locally; the write-time
   Preflight is the mitigation, matching `/restart`'s contract.

## Consequences

- Switching Agent Clients becomes a repeatable Feishu action; no local shell
  or hand edit is needed.
- A switch is deliberately destructive to in-flight cola-wide work, like any
  cola restart; busy switches always ask first.
- Mapped sessions survive a round trip to another client and back, but
  unlanded Pending Sessions do not survive any switch.
- Per-chat multi-client routing and per-card client labels remain deferred;
  ADR-0090's one-active-client rule still stands.
- The CLI `cola config ...` surface is unchanged; any CLI switch waits for the
  unified design around #1409.

## Considered options

- **Call it `/runtime` or fold it into `/restart-runtime`.** Rejected: Runtime
  is the server/daemon process an Agent Client attaches to, and
  `/restart-runtime` never restarts Codex's daemon or reloads cola's config.
- **Per-chat client routing now.** Rejected for the same structural reasons as
  ADR-0090: the shared core, client registry and neutral DTOs are not ready;
  that remains a separate later ADR.
- **Add `client_id` to Pending Sessions.** Rejected: keeping unlanded intent
  across a switch costs schema and migration complexity for state a user is
  unlikely to remember or want; clearing Pending Sessions is simpler and lets
  the user declare a fresh intent with confidence.
- **Add a CLI `cola config set-client` in this slice.** Deferred: a narrow CLI
  switch adds little over hand-editing today and scripted cola use is rare
  since a Session follows; a unified deterministic CLI config surface belongs
  with #1409.
- **Write config first and ask later, or roll back a failed restart.** Rejected:
  a cancelled confirmation must not leave config pointing at another client,
  and automatic rollback cannot cover a supervisor restart where this process
  has already exited; Preflight plus the explicit error keeps `/restart`'s
  contract.
