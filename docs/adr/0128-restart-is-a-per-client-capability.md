# Restart is a per-client capability with honest outcomes

> **Amends ADR-0085** (the restart outcome set gains a pure plan and a neutral
> command), **ADR-0013** (a restart never starts a runtime), and **ADR-0090
> decision 3** (Codex keeps `NotOwned`; the rule is unchanged, it is now stated
> for the command surface). Issue #965.

## Context

`/restart-opencode` is the only restart command, and its implementation is
already client-neutral: `Command::RestartOpenCode` calls
`handles.flow.backend.restart_server()`, the **active Agent Client**'s lifecycle.
The name is the only provider-specific part, and on a `kind = "codex"` client it
lies — the command reports Codex's outcome while claiming to restart OpenCode.
The other three names in the space already mean different things: `/restart`
restarts the cola process, `/agent` selects an agent inside a session, and
"restart the agent" therefore names none of them.

Now that a second Agent Client exists (`ClientKind::{Opencode, Codex}`,
ADR-0090), the restartable set is visibly different per client:

| client | runtime | restart |
| --- | --- | --- |
| OpenCode | Owned Server (`opencode serve --port`) | cola may kill and re-raise it |
| OpenCode | V2 Shared Service (`serve --service`) | `opencode service restart`, bounded wait |
| OpenCode | Coexistent Server (OpenChamber, a manual launch) | never — another tool owns it |
| Codex | app-server daemon | never — ADR-0090 decision 3: cola does not own, signal or reap the user's daemon |

Two further problems surfaced while deciding:

- `restart_server()` **decides and acts in one call**, so the bridge cannot tell
  "this runtime is not mine" from "this runtime is not mine *and* I just asked
  you to interrupt three turns for nothing". OpenCode already computes a pure
  `discovery::restart_plan`; Codex's answer is three lines of discovery.
- The reply copy is hardcoded in the bridge and names OpenCode ("这个 **OpenCode**
  服务器不是 cola 启动的"), which is wrong on the Codex client even though the
  outcome (`NotOwned`) is right.

## Decision

**1. Restart is a per-client capability, and the command is neutral.** The
command is `/restart-runtime`, takes no target, and acts on the active Agent
Client's **Runtime** — the one process that client attaches to or owns. That is
the same scope `/restart-opencode` already had in fact (one active client per
process, ADR-0090 decision 5), now stated honestly. `/restart-opencode` stays as
a **hidden alias**: it parses, and `/help restart-opencode` still answers, but it
is not listed in the help index — a new reader learns one name.

"May touch" is not "owns": the V2 Shared Service is restartable without being an
**Owned Server**, because `opencode service restart` is its own supported path
(ADR-0085), and a service started outside cola is still restartable that way.
The copy says so; what remains never-touched is a **Coexistent Server** and
Codex's daemon.

**2. The surface is a capability, not a promise.** Every Agent Client can answer
the command; the answer may be that the runtime is not cola's to restart.
`RestartOutcome` keeps its four neutral variants (`Restarted`,
`RestartedService`, `NotOwned`, `NoServer`). No `Unsupported` variant is added:
no client needs one today, and neutral DTOs are earned from a real producer
(ADR-0105), never reserved for an imagined client.

**3. Plan before act.** `ServerLifecycle::restart_plan` answers, with no side
effects, whether the runtime is restartable (`Restartable`, `NotOwned`,
`NoServer`). It is a **pre-flight answer, not a held reservation**: when the act
runs, `restart_server` re-derives the plan from a fresh scan and re-verifies
ownership against the live process, so a runtime that started, exited or was
replaced in between is treated as it is now, never as the stale plan — a pid
recycled or a record that no longer matches is never signalled. The bridge
therefore tells the user "not mine" before it asks for confirmation, never after.

The gap is real and accepted: a confirmation card can sit for minutes, and the
canonical server can change under it. Between two restartable classes (an Owned
Server and the Shared Service) the command's scope is the client's runtime, not
a pid, so the current canonical runtime is the one restarted; if what appeared is
someone else's (a Coexistent server) the act answers `NotOwned`, and if nothing
is left it answers `NoServer`. A plan token that pinned the pid was considered
and rejected: it needs a fifth outcome for "the runtime changed", and turning a
canonical hand-off into an error is worse than doing what the command means.

**4. A restart never starts.** `NoServer` reports the absence and points at the
existing start paths — Lazy Start (ADR-0013) and the client's `start_server`
policy — including the `never` case, which a restart command must not bypass.
Starting is a different promise with its own consent.

**5. Interruption is declared, and confirmed only when it would hit cola's own
work.** A restart ends every in-flight Turn, drops pending questions and
permissions, and kills live background runs. When cola is idle it restarts
immediately. When it is not, it posts one confirmation card carrying cola-wide
counts — live Turns, pending requests, live runs — plus the blind spot: other
clients on the same runtime may be interrupted in ways cola cannot see. A
pending request counts whether it renders on a standalone card or inline on a
live one (the same request has exactly one surface). The card
is a snapshot ("发起时的状态") and the click recomputes: idle now means restart
with 「已无进行中的回合」, anything else means proceed as clicked. There is no
hard expiry — a click always has an outcome.

The count is not a snapshot over admission, and the ordering is two-part
because the two kinds of work are not visible to the same lock.

A **Turn** is admitted under `waits.inflight`, and the claim sets its flag under
that same lock: a Turn admitted before the claim is in the recount the
confirmation shows, and one that arrives after is refused with
「正在重启 runtime，请稍后再发」. A runtime write that **admits no Turn** — a
Supplement's steer, the Unreceived card's interrupt+resume — instead holds the
submission gate's read guard across its backend call, and the claim takes that
gate's write guard while it sets the flag, so such a write finishes before the
restart begins. Neither path has a check-then-await window.

The gate wait is **bounded** (`SUBMISSION_SETTLE`, five seconds). A transport
that deliberately has no total timeout must not park the command that fixes a
wedged runtime, so past the bound the claim proceeds. The bound cannot lose a
submission, because of the order the two sides take: the claim sets the flag
**before** it waits for the gate, and a submission increments its counter
**before** it reads the flag. A submission that finds the flag clear is
therefore already counted when the recount runs — even if the wait gave up on
it — and one that arrives after refuses. That counter is its own interruption
axis (「正在提交的请求」), so a restart that would cut one still asks first. It
is the recount, which takes the `inflight` lock, that orders Turn admission.

The click never waits for the claim either: it acks with the progress card and
the spawned task takes the claim, so a busy gate cannot push the callback past
Feishu's budget and lose the card write. One claim exists at a time, so a
replayed click or a second command changes nothing.

The card's outcome is PATCHed only after the callback's ack budget has passed:
Feishu restores the pre-click card when the ack lands, so a result written
inside the handler would be overwritten (pitfall `card-repaints`). The card's
own message id records what it decided — `Cancelled`, `Running` once it started
a restart, then `Done` with the outcome text once that landed — for ten
minutes, so a replayed callback can neither reverse nor repeat the click. A
replay after the outcome acknowledges with the same result, never a progress
card that would overwrite it; one that arrives between the restart and its
write still answers as running.

**6. Copy belongs to the bridge, per client.** `RestartOutcome` carries no
user-facing string. The bridge assembles the reply from the active `ClientKind`,
naming the Runtime and, where one exists, the exact manual command
(`codex app-server daemon restart`; a Coexistent OpenCode server names the tool
that started it). A `NoServer` outcome is re-planned before the reply, because
the runtime can vanish between the plan and the act and the reply must not claim
`start_server = "never"` when it is `auto`.

## Consequences

- `restart_plan` is a new neutral seam: OpenCode lifts its existing
  `discovery::restart_plan` (canonical-pick aware); Codex answers `NotOwned` for a
  running daemon and `NoServer` otherwise. The ownership check stays in
  `restart_server`, so the plan is advice, never authority.
- The confirmation card is the first command-level confirmation in the bridge; it
  is cola's own card (buttons, ack, no hard expiry) rather than a second text
  prompt.
- `/restart-opencode` remains parseable and must keep its detailed help text,
  rewritten to say it is an alias for the active client's runtime.
- Docs that name the command move together: `src/feishu/card/help.rs`,
  `docs/user-guide.md`, `docs/user-guide.zh-CN.md`, `README.md` (the line that
  promises "only restarts a server cola started"), and the `/help` index.
- ADR-0013 and ADR-0085 keep their ownership rules verbatim; only the command
  surface and the pre-flight plan are new, and each gains a pointer here.
