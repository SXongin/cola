# Skill Flow

The route work travels through the skills in this repo. `/ask-matt` is the full map; this file is cola's binding of it — the order, the branch decisions, and where each path lands locally.

## Main flow: idea → ship

Keep steps 1–3 in one unbroken context window, so the grilling, spec, and tickets build on the same thinking. A multi-session build then runs as one batch under `/implement-spec`: implementation stays out of the orchestrating window (one implementer sub-agent per ticket), while each ticket's review reports and fix rounds do accumulate there — so each ticket's progress comment is a sanctioned `/compact` boundary, and `/clear` between tickets is needed only when implementing them by hand. If the window approaches the smart zone before tickets exist, `/compact` at the nearest phase boundary rather than pushing on.

1. **`/grill-with-docs`** sharpens the idea by interview and writes what it learns into `GLOSSARY.md` and `docs/adr/` as it goes (`domain.md`). Done when every question is settled, or routed to step 2.
2. **Does a question need a runnable answer?** — a state model, business logic, a UI you have to see. Take the prototype detour:
   - `/handoff` out, open a fresh session on the file,
   - `/prototype` answers the question in throwaway code,
   - `/handoff` back; reference the answer from the idea thread.

   Done when the one design question is answered.
3. **Is this a multi-session build?**
   - **Yes** → `/to-spec` turns the thread into a spec, then `/to-tickets` cuts it into tracer-bullet GitHub issues with native blocking edges (`issue-tracker.md`). Pass `/to-tickets` the spec's issue number so every ticket's `## Parent` points back at it. Then the batch runs in one of two landing modes:
     - **`/implement-spec <spec-number>`** — one integration branch: the frontier's tickets each in their own worktree, implemented by an `implementer` sub-agent and landed linearly by a `merger`, reviewed by the pair at each landing and again over the whole branch, ending in a single PR driven to green. A spec may instead name the **per-ticket** landing mode — one PR per ticket, each cut from the tree the previous merge landed and merged under the user's recorded grant before the next branch, so a ticket stays revertible on its own; the skill carries the mechanics, and the gate rounds and their stop predicates do not move. A tightly coupled spec keeps the frontier at one ticket at a time — the same path, run serially.

     **The landing is linear.** Syncs and landings rebase onto the integration tip and never create a merge commit (`CONTRIBUTING.md` "Branch workflow") — in per-ticket mode the ticket's branch rebases onto `origin/main` and each PR carries the same assertion — so before shipping any batch, assert `git log --merges main..HEAD` is empty and the PR reports `gh api repos/<owner>/<repo>/pulls/<n> --jq .rebaseable` as `true`.

     **The review is the pair, at every review point.** `/code-review` carries both the two axes and the adversarial pass (`CONTRIBUTING.md` "Reviewing"). `/implement-spec` runs the pair on each ticket's window as it lands, and again over the whole branch (`origin/main...HEAD`) at the end — the same diff the PR's Codex gate will review; in **per-ticket** mode the ticket PR's `origin/main...HEAD` is the final scope, and there is no whole-branch pass. A re-review at the **same scope** resumes the reviewers' sessions that raised the findings, handing them the findings and the fix's delta; a **new scope** (a ticket window, then the whole branch), a design-changing fix, or a cross-ticket finding starts fresh reviewers. A finding returns to an implementer — ticket-local to the originating session, cross-ticket to a fresh one — and the pair runs at that scope until no blocking finding remains; a blocking finding the implementer has argued against and the reviewer still raises goes to the user. The orchestrating session always calls the reviewers (`implementer` and `merger` deny `subagent`), and the merger only lands, never judges.

     **The CI gate is the review's authority** — its rounds, finding cap, deferral rule, dossier and stop predicates are `CONTRIBUTING.md` "Reviewing"; this file binds only the local pass above and the batch's end below.

     **The batch ends at a green PR** — the required checks and the Codex gate — before it stops for the user's merge, the same loop as any other task; where the spec records a **merge grant naming the tickets it covers**, the orchestrating session merges each of those green per-ticket PRs itself and the batch ends at the last child's merged PR and the closed spec. The one exception is a gate stop predicate: when one holds, the batch stops at that PR for the user's decision (`CONTRIBUTING.md` "Reviewing"). Implementing the issues by hand with `/implement` stays the fallback.
   - **No** → `/implement` right here, in this context window.
4. **`/implement` drives `/tdd`** — one red-green slice at a time — and closes with the repo's paired review, **`/code-review`**, before the PR. Done when the pair raises no blocking finding, or its blocking findings are fixed and re-reviewed clean.

   A fix that touches a **staged** or durable mechanism starts with its invariant: write the one sentence the change must keep true and the predicate that decides it, then check that predicate against every path that can end the write (no write at all / delivered / owed / refused / split-prefix / continuation / takeover-lost) and against the stage's own lifecycle — eviction, discard, supersession (`CODING_STANDARDS.md` "Code conventions") — **before** writing code. The pair is the **verification** gate, not a design loop: a round that changes the *design* sends you back to that sentence rather than into another patch, and the design work belongs before the first round — not spread across a chain of review rounds.

All of it runs under `CONTRIBUTING.md`'s branch workflow and verification loop.

## Verification

Real-binary / real-device verification (`verify` / Feishu `#verify`) always
dispatches the `verifier` sub-agent to drive the `verify-cola` map; the
orchestrating session never drives `verify-cola` itself. This includes
post-merge and ad-hoc follow-ups, and "do not change the PR" constrains only
delivery (no PR/head edits; relay the report in chat and record it in the issue
handoff), not dispatch. When no feature recipe matches a concrete requested
check, dispatch a change-specific scope rather than weakening the check. Tier 0
stays the verification loop above.

## Handoff between sessions

A session that stops mid-work leaves its state where the work already lives: a
`<!-- handoff -->` comment on the work's own issue (`issue-tracker.md`, "Handoff
on an issue"), plus the pinned current-focus issue when the focus or the order
changed. A fresh session reads the issue, not a file, so `/clear` between
sessions loses nothing.

`/handoff` stays for the phase boundary it is named for: a **new harness**, a
**new directory**, a **colleague**, or a side task forked **mid-phase** — the
cases that need a file that travels outside the repo.

## PR body

`/pr` is model-invoked whenever a PR body is written. It layers on the repo's own template (`.github/pull_request_template.md`), never replaces it: keep `## What` / `## Why` / `## How tested` and the `CONTRIBUTING.md` "Pull request rules", and take the skill's rendering:

- `## What` opens with the smallest visual — a diff sketch, tree, sequence diagram, or pseudocode — then the paragraph.
- `## How tested` reads as **Before:** → **After:** — failing → passing test, old log → new log, card screenshots for visual changes — ahead of the verification-loop commands.
- Add `## Merge Danger` only when the change is non-trivial: **Door** (two-way, or one-way naming what reversal would cost) and **Blast Radius**. A one-way door is where an ADR is due.
- The gate dossier and the body's `## Deferred findings` are in `CONTRIBUTING.md` "Reviewing"; this section covers only the body's rendering.

## On-ramps

A starting situation that generates work, then merges onto the main flow.

- **Raw issues piling up** → **`/triage`**. For issues you didn't create — bug reports and incoming requests, never the tickets `/to-tickets` already produced. It applies the triage labels that make an issue agent-ready (`triage-labels.md`), and `/implement` picks it up from there.
- **Something's broken** → **`/diagnosing-bugs`**. For the bug that resists a first glance: it refuses to theorise until one command already goes red on *this* bug, then fixes with a regression test. A post-mortem that finds no seam to lock the bug down hands off to `/improve-codebase-architecture`.
- **A huge, foggy effort** → **`/wayfinder`**. When the way from here to the destination isn't visible, it charts a shared map of decision tickets and resolves them until the fog lifts, then hands off to `/to-spec`, which collapses the map into a buildable plan before `/to-tickets`. Save it for work too big for one session; a well-scoped feature goes straight to step 3.

## Upkeep

- **`/improve-codebase-architecture`** — when there's a spare moment, it surfaces deepening opportunities; the one you pick becomes an idea for `/grill-with-docs`.

Standalone skills live in `/ask-matt`, along with the five phase-boundary options: **Continue**, `/clear`, `/handoff`, **subagent**, `/compact`.
