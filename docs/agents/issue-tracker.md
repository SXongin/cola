# Issue tracker: GitHub

Issues and specs for this repo live as GitHub issues on `SXongin/cola`. Use the `gh` CLI for all operations.

## Conventions

- **Create an issue**: `gh issue create --title "..." --body "..."`. Use a heredoc or `--body-file` for multi-line bodies.
- **Read an issue**: `gh issue view <number> --comments`, filtering comments by `jq` and also fetching labels.
- **List issues**: `gh issue list --state open --limit 1000 --json number,title,body,labels,comments --jq '[.[] | {number, title, body, labels: [.labels[].name], comments: [.comments[].body]}]'` with appropriate `--label` and `--state` filters. `gh issue list` returns 30 rows by default and `--json` does not auto-paginate — pass a `--limit`, and treat a result whose length equals it as truncated (raise the limit, or fall back to `gh api --paginate`) so a list that feeds a batch is never silently cut short.
- **Comment on an issue**: `gh issue comment <number> --body "..."`
- **Apply / remove labels**: `gh issue edit <number> --add-label "..."` / `--remove-label "..."`
- **Close**: `gh issue close <number> --comment "..."`

Infer the repo from `git remote -v`; `gh` does this automatically when run inside a clone.

## Handoff on an issue

A session's state for a unit of work is a comment on that work's **own issue**,
never a file: the marker `<!-- handoff -->` is its first line, and a new comment
is appended at each session end instead of rewriting the body. The body is the
problem, and the comment history is what stops the next session re-walking a fix
that already failed.

```bash
gh api --paginate --slurp "repos/{owner}/{repo}/issues/<n>/comments" \
  | jq -r 'add | map(select(.body | startswith("<!-- handoff -->"))) | last | .body'
```

`gh issue view --json comments` stops at the first 100 comments and these issues
are append-only, so the read paginates. The filter matches the marker at the
body's **start**, not `contains`, so a later comment that quotes the marker
cannot shadow the real handoff.

The comment carries the branch and HEAD, the PR, what was tried and why it
failed, what is next, and the files and tests that matter. It is public and
permanent: facts and pointers, not a diary. The order across work items is the
pinned current-focus issue — a work issue never carries it.

## Pull requests as a triage surface

**PRs as a request surface: no.** _(Set to `yes` if this repo treats external PRs as feature requests; `/triage` reads this flag.)_

When set to `yes`, PRs run through the same labels and states as issues, using the `gh pr` equivalents:

- **Read a PR**: `gh pr view <number> --comments` and `gh pr diff <number>` for the diff.
- **List external PRs for triage**: `gh pr list --state open --json number,title,body,labels,author,authorAssociation,comments` then keep only `authorAssociation` of `CONTRIBUTOR`, `FIRST_TIME_CONTRIBUTOR`, or `NONE` (drop `OWNER`/`MEMBER`/`COLLABORATOR`).
- **Comment / label / close**: `gh pr comment`, `gh pr edit --add-label`/`--remove-label`, `gh pr close`.

GitHub shares one number space across issues and PRs, so a bare `#42` may be either: resolve with `gh pr view 42` and fall back to `gh issue view 42`.

## When a skill says "publish to the issue tracker"

Create a GitHub issue.

## When a skill says "fetch the relevant ticket"

Run `gh issue view <number> --comments`.

## Specs and tickets

A spec is an issue; its tickets are standalone issues linked back to it by a `## Parent` body reference. `/to-tickets` writes the reference when the spec issue is the source it was given, so pass the spec's issue number to `/to-tickets`. A spec may also carry a `## Landing` section naming how `/implement-spec` ships it — `integration` (the default: one integration branch, one PR) or `per-ticket` (one PR per ticket) — and, for per-ticket, the user's **merge grant** for that batch, **naming the tickets it covers** (`merges #11, #12, …`), since it is the one thing that lets the orchestrating session merge instead of stopping at each green PR. To resolve a spec's batch: list the spec's open children (every open issue whose `## Parent` names the spec issue) and keep the `ready-for-agent` ones as the runnable set; every other child is a reported drop, never a silent omission.

**Every acceptance criterion names what decides it** — a code symbol, a wire field, a recorded fixture, or a command the reviewer can run. A criterion that names a lifecycle word — *accepted*, *delivered*, *rendered*, *committed* — cites its predicate (`FlushOutcome::accepted`, or the shape in words: "a delivered-only drain"), never the word alone: "persist only after the write is **accepted** … a write still owed a retry by the outbox does not record" is self-contradictory where `accepted` already includes owed, and it costs a review round to untangle (#1105: all four spec gaps in the sample were criteria that named nothing decidable).

`ready-for-agent` is reserved for an issue whose criteria meet that; one that does not is not fully specified (`triage-labels.md`) and stays `needs-triage`. Finding a criterion undecidable mid-flight is free to fix — correct the issue, then carry the fix into the next review round (convert the PR to draft, push, and mark it ready); the gate re-reads linked issues every round, never on an issue edit alone, and an unchanged head is not re-reviewed.

## Wayfinding operations

Used by `/wayfinder`. The **map** is a single issue with **child** issues as tickets.

- **Map**: a single issue labelled `wayfinder:map`, holding the Notes / Decisions-so-far / Fog body. `gh issue create --label wayfinder:map`.
- **Child ticket**: an issue linked to the map as a GitHub sub-issue (`gh api` on the sub-issues endpoint). Where sub-issues aren't enabled, add the child to a task list in the map body and put `Part of #<map>` at the top of the child body. Labels: `wayfinder:<type>` (`research`/`prototype`/`grilling`/`task`). Once claimed, the ticket is assigned to the driving dev.
- **Blocking**: GitHub's **native issue dependencies**, the canonical, UI-visible representation. Add an edge with `gh api --method POST repos/<owner>/<repo>/issues/<child>/dependencies/blocked_by -F issue_id=<blocker-db-id>`, where `<blocker-db-id>` is the blocker's numeric **database id** (`gh api repos/<owner>/<repo>/issues/<n> --jq .id`, _not_ the `#number` or `node_id`). GitHub reports `issue_dependencies_summary.blocked_by` (open blockers only, the live gate). Where dependencies aren't available, fall back to a `Blocked by: #<n>, #<n>` line at the top of the child body. A ticket is unblocked when every blocker is closed.
- **Frontier query**: list the map's open children (`gh issue list --state open`, scoped to the map's sub-issues / task list), drop any with an open blocker (`issue_dependencies_summary.blocked_by > 0`, or an open issue in the `Blocked by` line) or an assignee; first in map order wins.
- **Claim**: `gh issue edit <n> --add-assignee @me`, the session's first write.
- **Resolve**: `gh issue comment <n> --body "<answer>"`, then `gh issue close <n>`, then append a context pointer (gist + link) to the map's Decisions-so-far.

## Archive: pre-GitHub local tracker

`.scratch/` is a **frozen archive** of the local-markdown era (before 2026-09-12). Do not create or edit files there.

- The 22 in-flight tickets were migrated to issues #98–#119 (now all closed); each issue body back-links its `.scratch/` source file.
- The 26 resolved tickets and all specs stay in `.scratch/` as history.
- Four specs from that era stay there as historical design records: `.scratch/architecture-deepening/spec.md`, `command-redesign/spec.md`, `supplement-message/spec.md`, `test-surface/spec.md`. Their migrated issues are closed; read them for context, and new specs publish to GitHub.
- The old `Status:` lines are inert — the issue labels are authoritative.
- The archive cites `AGENTS.md` pitfalls by their **pre-slug numbers**; `docs/adr/0084-pitfall-slugs.md` maps them.
