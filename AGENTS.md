# cola

A bridge bot that brings the OpenCode AI coding experience into Feishu.

## Where the rules live

This file is the index. It names the document that owns each rule, and carries
only what every session needs before opening one — the branch loop, the commit
trailer, the handoff note, and the pitfalls below. Where this file and an owner
disagree, the owner wins.

- **The change contract** — branch loop, commit conventions, the verification
  loop, PR rules, the Codex gate, coverage and security policy, releasing —
  `CONTRIBUTING.md`
- **Code conventions**, the source of the `/code-review` skill's Standards axis —
  `CODING_STANDARDS.md`
- **The refactoring charter** — the growth ratchet, the test and docs contracts,
  and which rules CI enforces versus which stay review-only —
  `docs/adr/0110-the-refactoring-charter.md`
- **The pitfalls in detail** — the mechanism, evidence and owning symbol behind
  each one-line trap below — `docs/agents/pitfalls.md`
- **Which skill runs when** — the main flow, the bug/issue on-ramps, the local
  bindings — `docs/agents/flow.md`
- **Repo-local skills** — shadowing, where a skill lives, compose-vs-fork, the
  upgrade discipline — `docs/agents/skills.md`
- **The issue tracker** — `gh` conventions, specs and tickets, wayfinding —
  `docs/agents/issue-tracker.md`
- **Triage labels** — `docs/agents/triage-labels.md`
- **Domain docs** — `GLOSSARY.md`, `docs/adr/` — `docs/agents/domain.md`
- **Reference trees and upstream docs** (OpenCode, cc-connect, OpenChamber,
  Feishu, Lark) — `docs/agents/references.md`

Two rules outrank the rest. **Review is always the pair**: `/code-review` carries
both the two-axis review and the adversarial pass, and `docs/agents/flow.md` is
what binds *when* it runs. And a skill is invoked as **`#<id>`** in a Feishu
message — never `@skill` (Feishu turns `@` into a person mention); `/skill` opens
the picker and `/skill <id>` is its alias (ADR-0077).

## Branch loop

`main` is the only long-lived branch and always the base. Start on `main`, branch
off it (`<type>/<slug>`), work in small Conventional Commits, rebase onto the
latest `main`, open a PR — and **stop at a green PR: agents never merge a
feature/task PR.** The user verifies and merges; the release cut, `cargo xtask
release`, is one exception (ADR-0033), and a **merge grant recorded in a spec**
is the other (`CONTRIBUTING.md` "Branch workflow"). A gate stop predicate is the
other stop: hand the PR over (`CONTRIBUTING.md` "Reviewing"). Check `git branch --show-current`
before editing; the full contract is `CONTRIBUTING.md`.

Every agent commit ends with one trailer naming the model —
`Co-authored-by: opencode (<Model Display Name>) <noreply@opencode.ai>` —
resolved from the session, never hardcoded (`CONTRIBUTING.md` "Agent
attribution").

Run `CONTRIBUTING.md`'s verification loop before pushing. The git hooks
(lefthook, installed automatically by the first `cargo build`) run the cheap
subset; scope the workspace runs while iterating, since each costs a minute-plus.

## Handoff

The handoff is not a file; it lives on the issue tracker, in two places.

- **The order of work** — what to do next, and in what order — is the pinned
  current-focus issue, **#1286**: `gh issue view 1286 --comments`. It changes
  only when the focus or the order does.
- **One piece of work** — branch, HEAD, CI and gate status, what was tried, why
  it failed, what is next — is a `<!-- handoff -->` comment on that work's own
  issue, appended at each session end and never rewritten. Read the last one;
  the command is `docs/agents/issue-tracker.md`, "Handoff on an issue".

The test for whether a sentence belongs in a handoff: **does it stay true after
the issue closes?** If yes, it belongs in an ADR or `CONTRIBUTING.md`; only
"where this stands now" belongs on the issue. `/handoff` — the skill — is for
leaving the repo's shape (a new harness, a new directory, a colleague, a side
task forked mid-phase), never for the next session on the same work.

## Known pitfalls (learned the hard way)

Each *pitfall* has a **slug**, and the rest of the docs cite it as *pitfall* + that
slug (e.g. *pitfall attach*), never by position; ADR-0084 records the convention
and the map from the old numbers. The mechanism, evidence and owning symbol for
each trap are in [`docs/agents/pitfalls.md`](docs/agents/pitfalls.md) — the
one-liners below keep only what the code cannot teach.

- **`generations`** — two OpenCode API generations are mounted (V1 unprefixed,
  V2 `/api`), each with its own route strategy; classify the generation before
  adding a route call, and read older ADRs knowing the prefix's meaning flipped.
  Detail: [`generations`](docs/agents/pitfalls.md#generations).
- **`wire-shapes`** — event JSON is camelCase, so a missing `#[serde(rename)]`
  silently nulls a field, and part payloads carry no `id`, so text and reasoning
  dedupe on **content**. Detail: [`wire-shapes`](docs/agents/pitfalls.md#wire-shapes).
- **`codex-request-ids`** — Codex restarts its server-request counter on every
  reconnect, so long-lived state keys on the adapter's neutral id, never the bare
  wire id, and an "already handled" replay must still carry feedback. Detail:
  [`codex-request-ids`](docs/agents/pitfalls.md#codex-request-ids).
- **`attach`** — one store, many clients: attach to whatever `opencode serve` is
  on the default store, never a private data dir, and Basic auth needs both
  username and password; a foreground V2 server ignores
  `OPENCODE_SERVER_USERNAME`, so the probe retries once as `opencode`.
  Detail: [`attach`](docs/agents/pitfalls.md#attach).
- **`ws-lifecycle`** — frames are binary protobuf (pbbp2), so answer ping with
  pong and keep a read timeout, **ack every event** (an unacked callback shows
  「目标回调服务超时」 and re-delivery never stops), and dedupe at-least-once
  delivery on `header.event_id` plus a 5-minute age.
  Detail: [`ws-lifecycle`](docs/agents/pitfalls.md#ws-lifecycle).
- **`mentions`** — Feishu @mentions arrive as opaque `@_user_N` tokens, so strip
  the bot's own mention and resolve the rest to `@名字`, or the prompt leaks
  tokens and the AI cannot see who was referenced. Detail:
  [`mentions`](docs/agents/pitfalls.md#mentions).
- **`child-session-permissions`** — a `task` subagent's permission/question
  carries a child `sessionID` that is not in cola's SessionStore, so walk the
  parent chain and carry the owning `directory` on the card, or it is silently
  dropped. Detail: [`child-session-permissions`](docs/agents/pitfalls.md#child-session-permissions).
- **`card-budgets`** — the per-surface budgets are **cola's**, not Feishu's,
  every clip goes through `feishu/card/clip.rs`, and a markdown split must stay
  construct-aware: a fence or table crossing a budget is closed and re-opened,
  and a fence run is clamped to `FENCE_RUN_CAP` before any pass parses it.
  Detail: [`card-budgets`](docs/agents/pitfalls.md#card-budgets).
- **`card-repaints`** — every card PATCH rebuilds the body and wipes a live
  form's unsubmitted text, so the render pass writes nothing while a free-text
  answer field is unanswered, every write advances the signature cache, and a
  control-less replacement must ride the click's **ack**, not a PATCH.
  Detail: [`card-repaints`](docs/agents/pitfalls.md#card-repaints).
- **`card-inputs`** — a typed input (`form` + `input`) must sit at the card's
  **end**, because the Android client scrolls the message's bottom to the
  keyboard's top on focus; one open question at a time, and never a `form` inside
  a `collapsible_panel`. Detail: [`card-inputs`](docs/agents/pitfalls.md#card-inputs).
- **`info-probe`** — `GET /api/info` cannot be classified by status alone (V1's
  catch-all answers 200 `text/html`); the evidence and the rule are
  `src/opencode/generation.rs`'s, and `[opencode] generation` overrides it.
  Detail: [`info-probe`](docs/agents/pitfalls.md#info-probe).
- **`shared-target`** — a `target/` shared between checkouts bakes the
  **building** checkout into every `env!(…)` artifact, so `repo_root()` resolves
  at runtime; a new `env!` path re-opens the hole (#850).
  Detail: [`shared-target`](docs/agents/pitfalls.md#shared-target).
