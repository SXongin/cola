# Contributing to cola

Welcome! This file is the contract for how changes land in this repo. Agents and
humans alike are expected to follow it — the git hooks, CI, and code review all
assume it.

## Code of conduct

Participation in this project — issues, pull requests, discussions — is covered
by the [Contributor Covenant](CODE_OF_CONDUCT.md). Report unacceptable behavior
to the address in that file.

## Before you start

- Read `AGENTS.md` — especially **Known pitfalls** — before touching the
  OpenCode server API, Feishu card/WS integration, or the bridge protocol. Those
  pitfalls are hard-won and cheap to re-introduce.
- Read `GLOSSARY.md` and `docs/adr/` before designing anything: use the glossary's
  vocabulary and don't silently contradict an existing ADR (surface it instead).
- Keep PRs small and focused on one thing. A reviewable diff is more valuable
  than a big one.

## Branch workflow

This is a **trunk-based (TBD)** repo with **rebase-linear** history. `main` is
the only long-lived branch; it receives merges only. Every piece of work rides
a short-lived branch pulled off `main` and merged back to `main` via PR.

The per-task loop is always:

1. **Start on `main`** — `git switch main && git pull` (check
   `git branch --show-current` first; never start from a stale checkout).
2. **Branch off `main`** with a short descriptive name (`<type>/<slug>`, see
   *Branch naming* below).
3. **Do the work** on that branch, in small Conventional Commits.
4. **Rebase-linear before merging**: `git switch main && git pull`, then
   `git switch <branch> && git rebase main` so the branch sits on the latest
   `main` (a rebase, not a merge — history stays linear).
5. **Open a PR** with base `main`, pass the verification loop, and let `main`
   receive a rebase-merge (the repo's PR merge setting: rebase merges keep
   the branch's commits verbatim on `main`; squash is disabled in settings).
   The branch is deleted once merged.
6. **Return to `main`** for the next task — a fresh branch, never reusing one.

Keep one PR to one thing (see *Before you start*) and the branch short-lived.

This rule applies to agents too: **agents never merge a feature/task PR.**
They run the loop up to the green PR — branch, work, commit, rebase, open the
PR, get CI and review green — and then stop, or hand the PR over when a gate
stop predicate fires (*Reviewing*). The user verifies the change
themselves and gives the explicit go-ahead (or merges it themselves). Two
exceptions: the release cut, where `cargo xtask release` performs its own
CI-gated merge after the user confirms the smoke test (ADR-0033); and a **merge
grant recorded in a spec** (`docs/agents/issue-tracker.md`, "Specs and
tickets"), which is the user's explicit go-ahead given in advance for that
batch. Do not stop at "branch off `main`" or ask which base to use; the base is
always `main`.

### Branch naming

A branch name is `<type>/<slug>`:

- **`type`** is the Conventional Commits type, matching the change's nature:
  `feat/`, `fix/`, `docs/`, `refactor/`, `test/`, `chore/`, `ci/`, `build/`,
  `perf/`, `revert/`. A branch that only touches docs (including `.scratch/`)
  is `docs/`; a release cut uses the branch-only `release/` type
  (`release/<version>`), the one type that is not a commit type.
- **`slug`** is short, `kebab-case`, and says what the branch changes — the
  noun of the change, not the whole sentence. One feature, one fix, one branch.

Examples:

```
feat/bridge-dir-recent-card
fix/switch-card-action-tag
docs/feishu-permissions
release/0.6.2
```

## Commit conventions

Enforced locally by `cargo xtask check-commit-msg` (via lefthook `commit-msg`) and
checked by anyone reviewing:

- Subjects follow Conventional Commits: `<type>(<scope>)?: <subject>`
- Allowed types: `feat`, `fix`, `docs`, `style`, `refactor`, `test`, `chore`,
  `ci`, `build`, `perf`, `revert`
- `scope` is optional and lowercase (`fix(bridge): ...`)
- Subject line ≤ 72 characters
- `Merge` / `Revert` prefixes are tolerated by the hook

Examples:

```
feat(bridge): permission card gains an auto-accept toggle
fix(feishu): cap question form name under Feishu's 100-char limit
docs(adr): turn footer shows work context
```

### Agent attribution

Commits created by an agent (opencode) end with one `Co-authored-by:` trailer
that names the agent and the model that produced the commit:

```
Co-authored-by: opencode (<Model Display Name>) <noreply@opencode.ai>
```

For example:

```
Co-authored-by: opencode (DeepSeek V4.1 Flash) <noreply@opencode.ai>
```

The email is always the agent vendor's `noreply@` address, so the trailer never
links to a personal account. Resolve the model name from the session — never
hardcode it.

## Verification loop (must pass before pushing)

Git hooks (lefthook) enforce the cheap ones automatically — `pre-commit` runs
`fmt` + `clippy` on the bin target when Rust files are staged, `commit-msg`
checks Conventional Commits, `pre-push` runs the full `clippy --all-targets`
(which also lints test code), the structure ratchet and the dependency audit.
The full loop CI runs:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo xtask check-generation
cargo xtask check-client-seam
cargo xtask check-structure
cargo xtask check-fixture-format
cargo xtask check-doc-drift
cargo xtask check-doc-links
cargo test --workspace --locked
cargo build --release --locked
```

### While iterating

The block above is the gate **before a push**, not a loop to re-run after every
edit. Measured on a 6-core host with a warm `target/` (2026-11-04), one touched
Rust file costs `clippy --workspace` 32 s, `clippy --all-targets` 101 s,
`build --release` 87 s, and `test --workspace` five minutes — and CI re-runs
every one of them on the push regardless. So iterate on the module you touched
(`cargo test --bin cola <filter>`, or `cargo test --workspace <module>::` when
the change crosses modules) and run the whole block once, on the tree that
ships, immediately before pushing.

The hook split assumes the same boundary: `pre-commit` deliberately stops at the
bin target (32 s, not 101 s), so a lint in `#[cfg(test)]` code is caught by
`pre-push` and CI — not by the commit that introduced it.

## Measuring the charter

The refactoring charter (`docs/adr/0110-the-refactoring-charter.md`) is judged by
three numbers, and one read-only command prints them:

```bash
cargo xtask metrics
cargo xtask metrics --prs 60 --runs 40 --since 2026-09-01
```

It reads `gh` and the local tree only — no new service, no token beyond the `gh`
login the repo already uses — and it writes nothing:

1. **Gate blocking rounds** — the last N merged PRs filtered to diffs of at most
   300 changed lines, each PR's gate review comments (posted by the
   `github-actions` bot; the verdict is the last non-blank line's
   `CODEX_REVIEW_VERDICT: PASS|FAIL`; a `FAIL` is a blocking round) and their
   median. A person or other bot quoting a verdict is not a round. The PR's
   `<!-- gate-dossier -->` comment remains the human record of rounds spent and
   deferred findings; the command does not read it, and a dossier that quotes a
   verdict is not counted as a round. PRs over the cap, release cuts, and
   Dependabot PRs are reported as excluded, never silently dropped.
2. **CI wall time** — the last N completed `CI` runs, per job (median and max
   from each job's `started_at`/`completed_at`). The `Test` legs print with
   their bound (≤ 11 min on a warm cache — ADR-0110's banner); a run whose
   `Cargo.lock` changed compiles every dependency first, so its leg reads above
   it, and the banner's separate 4-minute execution bound comes from the job
   log's `test result:` line rather than from this report. The overall wall is
   the latest attempt's job span (first job start to last job end), so the wait
   before the first job starts and the gap between rerun attempts are excluded;
   a job acquired late still widens the span by its own start, which is why
   that number is reported but not bounded. Cancelled runs and runs
   without an executed test step (docs-only, draft; neither a `Test` leg nor
   the `Coverage` job ran) are excluded, so the wall reported is the one a code
   PR pays.
3. **Commit mix and module growth** — the `fix` and `feat` shares of the commits
   since the window start, and every production module over 2,000 lines as
   `check-structure` counts them.

The baseline the charter is measured against is the report recorded in #1114;
compare against it rather than re-deriving the numbers.

`cargo xtask check-generation` is the V1 coupling guard (spec #364): V1 route
literals and wire field names may live only in the V1 generation strategy
(`src/opencode/v1/`) or the explicitly allow-listed tool-render surface, so V1
retirement stays a deletion rather than a scavenger hunt.

`cargo xtask check-client-seam` is the client seam guard (spec #860): no file
under `src/` outside `src/opencode/` may name the OpenCode adapter's module path
(`crate::opencode`). The seam's vocabulary is `crate::backend` — the DTOs in
`crate::backend::types`, the `Backend` trait, the neutral read model — and the
bridge reaches the active client through `SharedCore::client`, so a second
adapter does not have to edit the bridge to exist (ADR-0090). The only
exemptions are the adapter's own modules and, until #875, its attach/lifecycle
plumbing (`generation`, `strategy`, `transport`), listed one item at a time.

`cargo xtask check-structure` is the structure ratchet (decided in #1109,
landed by #1117): six counters — clippy's `cognitive_complexity` (25) and
`too_many_lines` (100) on the production bin target, production-file size
(2,000 lines for a new file, 10% headroom over a baselined one), new
`#[allow(clippy::too_many_arguments)]` sites (a new one needs a reason and a
tracking issue), new `#[cfg(test)]` production sites, `["tag"]` card-JSON
probes outside `src/feishu/card`, and the comment ratio (a production file's
comment lines are at most 35% of its production region; every file over the
budget is baselined and may only go down). A passing run prints the measured
comment total and how many files are over the budget but at baseline. It fails
only on a **new** offender or a **worse** score against the committed
`xtask/structure-baseline.json`; a rename
is a move, not a new entry — the entry records a fingerprint of the function's
body, so a rename or a move is recognised by the body it keeps, and an unrelated
same-score replacement is still new growth. `--bless` lowers the baseline (a
removal, a rename that keeps its body), and refuses to raise a value — the only
way up is a reviewable edit of the JSON in a diff. `clippy.toml` pins the two thresholds so a toolchain bump cannot move
the bar. It costs ~35 s of clippy on an edited tree, about a second when the
target directory is warm. Which rules a guard enforces and which only a
reviewer can, and how a review-only rule earns a guard, is ADR-0110's ratchet
table.

`cargo xtask check-fixture-format` is the fixture format gate: the Codex proxy
fixture (`src/codex/fixtures/proxy_fixture.rs`) is compiled by `rustc` from an
`include_str!` file outside the crate's module tree, so `cargo fmt` never sees
it; this runs `rustfmt --check` on it with the edition it is compiled under.

`cargo xtask check-doc-drift` is the translation drift guard: it compares the
Simplified Chinese user guide (`docs/user-guide.zh-CN.md`) with its English
source (`docs/user-guide.md`) structurally — heading levels, fenced code
blocks, table shapes, indented code blocks, links and in-page anchors. Prose is
translated and never compared; a source edit that adds or removes structure
fails CI until the translation follows.

`cargo xtask check-doc-links` is the doc-link guard: it resolves every
`ADR-NNNN`, `docs/research/…` / `docs/reference/…` / `docs/agents/…` path
(including an in-page `#anchor`) and `src/…:line` pin cited from `docs/`,
`AGENTS.md`, `GLOSSARY.md`, `CONTRIBUTING.md` and `CODING_STANDARDS.md`, and
fails with the citing file and line on a dead one. A pin is checked for
existence and range, never for the statement at the line.
`docs/research/` is dated evidence: its ADR and doc-path citations are checked,
but its `src/…:line` pins are left as written, because the files they name have
since moved by ordinary refactoring. It also warns (never fails) on an ADR
carrying 3+ `… by ADR-NNNN` amendment banners — the mandatory read at review
(ADR-0110 §3).

Note: CI's Format job is `cargo fmt --all -- --check` — clippy and rustc do
**not** check formatting, so a clean clippy does not mean a clean fmt.

`Dependency audit` runs `cargo deny check` on every push and PR; a scheduled
`Advisory audit` workflow re-runs `cargo deny check advisories` weekly, so
newly published RUSTSEC advisories surface even when nothing is pushed.

## Local development

**Worktrees live in `.worktrees/<task-name>`** — `git worktree add
.worktrees/<task-name> origin/<branch>`, and a committed `opencode.json` points
OpenCode's own worktree tool at the same place, so an agent-made worktree and a
hand-made one land together. The directory is gitignored.

The `post-checkout` hook keeps a **worktree-local** CodeGraph index
(`codegraph init -y .` on a linked worktree's first checkout, `codegraph sync -q
.` after) — but only when lefthook is installed, so a worktree older than the
hook, or one without CodeGraph, still has none: CodeGraph's up-walk then reaches
the main checkout's index and serves *its* source, so read the file in your own
worktree or run `codegraph init -y .` there.

## Live contract suite

The live suite (ADR-0057) is opt-in: every test is `#[ignore]`-gated and runs one
generation per test, always in a fresh isolated XDG tree (never the default
store). The V1 chains need the pinned OpenCode V1 binary (the one
`.github/actions/install-opencode-v1` installs — never V2); CI installs it on
`PATH` and runs `cargo test --locked -- --ignored live_v1`. The V2 chains need a
2.x binary, spawned directly with relocated XDG trees; point
`COLA_LIVE_OPENCODE_V2_BIN` at one (`opencode2` on `PATH` is the fallback), and
the same job's V2 steps install the exact-version + sha256 pin via
`.github/actions/install-opencode-v2` (npm-based, version-keyed cache) and run
`cargo test --locked -- --ignored live_v2`. The two installs expose different
names — `opencode` and `opencode2` — so neither shadows the other and the V1
step deliberately runs before V2 is installed. `--list` names the chains:

```bash
COLA_LIVE_OPENCODE_BIN=/path/to/opencode cargo test --locked -- --ignored live_v1
COLA_LIVE_OPENCODE_V2_BIN=/path/to/opencode2 cargo test --locked -- --ignored live_v2
cargo test --locked -- --ignored --list
```

Set `COLA_LIVE_CAPTURE_DIR=<dir>` on either run to re-record the raw transcript
responses into the fixture format; sanitize them by hand before committing under
`src/opencode/wire/fixtures/`.

The Codex live contract has the same shape (ticket #953). Its two new tiers are
`#[ignore]`-gated and read `COLA_LIVE_CODEX_BIN` (falling back to `codex` on
`PATH`); each starts in a fresh temp `CODEX_HOME` whose control path fits the
platform's `sun_path` limit, never the user's store:

```bash
# tier-1 (all platforms): real listener, scripted Responses provider, proxy dial
COLA_LIVE_CODEX_BIN=/path/to/codex cargo test --locked -- --ignored live_codex_tier1

# tier-2 (Ubuntu, macOS): the real managed daemon and its start policy
COLA_LIVE_CODEX_BIN=/path/to/codex cargo test --locked -- --ignored live_codex_tier2
```

The four `COLA_LIVE_CODEX_*` variables:

- `COLA_LIVE_CODEX_BIN` — the pinned binary the new tiers spawn (fallback:
  `codex` on `PATH`) and the older `live_initialize…` test's proxy binary.
- `COLA_LIVE_CODEX_SOCKET` — the older `live_initialize…` test's control socket;
  that test **skips** when it or `COLA_LIVE_CODEX_BIN` is unset.
- `COLA_LIVE_CODEX_HOME` — the older `live_attach_to_the_running_daemon` test's
  daemon home (ambient `CODEX_HOME` is the fallback); that test **skips** when
  neither is set.
- `COLA_LIVE_CODEX_PID_FILE` — optional cleanup marker for the new tiers. When
  set, each test writes the pids and runtime paths it proved gone so the CI
  orphan-guard step can re-check them after the test process exits.

Unlike the older tests, the new tiers do **not** skip when the binary is
missing: `codex` on `PATH` is the fallback, and a missing or unpinned binary is
a failure. Tier-1 installs the 0.166.0 release asset with
`.github/actions/install-codex`; tier-2 installs the 0.166.0 main npm tarball,
whose SHA-256 is pinned in the workflow (ADR-0057's exact version + artifact
digest), then runs its shim. Both tiers share **one job per OS** — the job pays
one compile of the crate instead of two — so the three advisory checks are,
exactly as GitHub reports them:
`Live Codex (ubuntu-latest)`, `Live Codex (macos-latest)` and
`Live Codex (windows-latest)`. The Windows one runs tier-1 only: tier-2's
managed daemon refuses an elevated token, and hosted Windows runners are
elevated. Each test asserts its daemon, listener,
proxy children and temp home are gone before it returns; the CI step re-checks
the marker after the process exits. On ordinary PRs only the Linux leg runs;
macOS and Windows run on the non-draft `release/*` PR (ADR-0134).

## Pull request rules

1. **Title** is a Conventional Commits subject (kept verbatim by the rebase
   merge — it lands on `main` as the commit message's subject, so make it
   accurate and complete).
2. **Description** answers: what changed, why, and how it was verified.
3. **Reference an issue — always.** The Codex gate collects references from the
   PR body and from `Refs: #N` commit trailers, and fails the review workflow
   before the model runs when neither carries one, so a change with no issue yet
   **creates one first** (a ticket under its spec; `docs/agents/issue-tracker.md`).
   Reference the originating issue/spec (a GitHub issue number; archive specs
   live under `.scratch/<feature>/`). `Closes #N` is for an issue this PR
   completes; `Refs: #N` links one it merely relates to. A dependency batch is
   the one recurring case that skips the per-change ticket: it references the
   standing deps spec (#733) with `Refs`, never `Closes` — which is what gives
   the gate a spec for a change whose own body is a generated version table. To
   auto-close on merge, give **every** number its own keyword — `Closes #10,
   closes #11, closes #12`; GitHub closes only the first issue of a bare comma
   list after a single keyword (`Closes #10, #11`).
4. Record architectural decisions as ADRs in `docs/adr/` when the change is
   hard to reverse.

   **An accepted ADR's body is append-only: existing text is never altered or
   deleted; additions are allowed.** A later decision is appended as a top
   banner naming the ADR **and stating in one line what changed** — for example
   `> **Amended by ADR-NNNN**: …`, `> **Superseded by ADR-NNNN**: …`,
   `> **Retired by ADR-NNNN**: …`, `> **Reopened by ADR-NNNN**: …`, or
   `> **Ratified by ADR-NNNN**: …`. A dated `Amended (date)` banner is
   historical. Each banner states its own scope (the whole ADR or named claims);
   a later banner overrides an earlier one where their scopes overlap, and the
   file's existing order is kept.

   Additions: that banner; an inline `**(superseded by ADR-NNNN: …)**` marker at
   a sentence that would mislead; a trailing `## Amendment` / `## Update` section
   (which may accompany the banner, never replace it); and a `Status:` line
   immediately after the title, used only when the whole ADR is superseded (a
   scoped supersession is stated in the banner). The heading-only amendments
   already in the tree — ADR-0056/0076/0103 among them — are grandfathered.

   Allowed body edits: a **factual** typo, link or number fix, and that `Status:`
   line. Nothing that changes the decision; a number the decision rests on is not
   a typo — amend it or write a new ADR.

   A change that needs the decision restated is a **new ADR**: the old one gains
   `> **Superseded by ADR-NNNN**: …` and `Status: superseded by ADR-NNNN`, and
   the new one opens with `> **Supersedes ADR-XXXX**: …` (a forward rule;
   existing edges stated in prose are historical).

   **Folding is the one exception to append-only, and it is a change with a
   reason, not tidying.** It deletes superseded text while keeping the decision,
   and it lands only when (a) the surviving body is mostly dead — a minority of
   the file, or a whole section has died — and (b) the change is docs-only and
   its diff *is* the deleted text. An ADR carrying 3+ banners is a mandatory
   read at review, not an automatic fold. A superseded or retired ADR folds,
   whole, to a **5-line pointer**: title, `Status:` line, the one-line decision,
   `Superseded/Retired by ADR-NNNN`, and the originating issue — within one
   release of the decision, git being the record. A new ADR is soft-capped at
   150 lines: a longer one is usually two decisions (ADR-0110 counts this as a
   review nit).

   There is no central index: every forward banner names its ADR, and a new ADR
   names what it supersedes.

5. Do not merge until CI (fmt, clippy, test, release build, dependency audit) is
   green. Agent-authored PRs additionally wait for the user's own verification
   and explicit go-ahead before merging (see *Branch workflow*; the release cut
   is the ADR-0033 exception, and a spec-recorded merge grant is the other).
6. **Open it as a draft, and flip it to ready when the code is final.** A draft
   PR runs only the cheap jobs — `Classify`, `Format`, `Dependency audit`,
   `Docs drift`; `Check`, `Coverage` and the live suites skip until the PR is
   marked **ready for review**, which is the event that spends the full suite
   once instead of once per push. The local loop (see *Verification loop*)
   already covers Linux, so the expensive half CI adds on a ready PR is the
   instrumented run, the live contracts and the dependency audit; the macOS and
   Windows tests run on the non-draft `release/*` PR instead (ADR-0134).

   A skipped check reports success, so **a draft's green required set means
   "nothing ran yet"**, not "it passed". Mark ready only when the local loop is
   green and the code is final, and treat that run as the gate. The Codex gate
   also skips drafts, so a fix push costs no review round while the PR is
   draft: after a review round, convert the PR back to draft
   (`gh pr ready <n> --undo`), push the fix, and flip it ready again to request
   the next round. A push to a ready PR is treated as its new head and runs
   one round (cancelling an in-flight one). Opening a PR non-draft is still
   legal — it runs the gate on `opened`.

The `main: CI` ruleset requires seven checks: `Format`, `Check`,
`Test (macos-latest)`, `Test (windows-latest)`, `Live OpenCode`,
`Dependency audit` and `Docs drift` — judge merge-readiness with `gh pr checks
<branch> --required`, not by eyeballing every check. The release PR additionally
runs `Test (ubuntu-latest)`; it is not in the seven-check ruleset, but
`cargo xtask release` watches every check on the release PR and `release.yml`
requires it to pass before publishing, so it still gates the cut.

Both live contract suites run in the one `Live OpenCode` job: they need
different pinned binaries but the same compiled test binary, so two jobs built
the crate twice to run a handful of `#[ignore]` tests.

The three-platform workspace `Test` matrix (Linux, macOS, Windows) runs on the
non-draft `release/*` PR, not on ordinary PRs (ADR-0134, ADR-0148, superseding
ADR-0099): a platform regression is caught before the tag, while ordinary PRs
and pushes to `main` stay on Linux through `Coverage`. The `Test` matrix still
dispatches its contexts everywhere, but outside a `release/*` PR `runs-on`
selects `ubuntu-latest` and every step skips — the checks report success
without acquiring a macOS/Windows runner. The release PR runs the real
`cargo test --workspace --locked` on all three platforms. A red macOS/Windows
leg blocks the merge (`main: CI` has no bypass), and `cargo xtask release`
watches every check — including `Test (ubuntu-latest)` — before merging, so a
red leg on any platform blocks the tag. That release PR is the single
cross-platform test gate: `release.yml` verifies the merged PR's gate checks
passed and that the tagged tree matches the PR head tree, instead of repeating
the matrix for a hand-pushed tag. A capacity event or flake on the
release gate is met with the automatic single re-run in `cargo xtask release`
(or `gh run rerun --failed`), never another platform drop.

Docs-only PRs skip the code-dependent work (Format, Check, Coverage, the live
suites, and the Test steps): a skipped job or step reports success, so the
required checks still satisfy the `main: CI` ruleset and the PR stays
mergeable without running the code-dependent gates. Release PRs (`release/*`)
skip Format, Check, Coverage and `Live OpenCode` because their diff is only the
version bump, but a non-draft one runs all three `Test` legs
(`ubuntu-latest`, `macos-latest`, `windows-latest`) and the three advisory
`Live Codex` legs, so the release gate is the one place the full workspace
suite runs before the tag. The Test job and all the live jobs still dispatch (idling
for a few seconds) — a job-level skip leaves the matrix unexpanded or the
required checks unreported, and the advisory Codex checks missing, so only
their steps are gated.
`Dependency audit` and `Docs drift` always run: the two doc guards are not gated
by `classify` precisely because a docs-only PR, which skips every code gate, is
where the guide pair can drift and a citation can dangle.

### Security scanning

CodeQL was retired on 2026-09-30 (ADR-0064): ~640 runs reported 52 alerts and
no true positive, and the credential class it kept flagging is covered by
secret scanning with push protection (enabled on this repository). Dependencies
are guarded by `cargo-deny` (`Dependency audit`), the hand-written WS parser by
the weekly fuzz job, and everything else by review. Do not re-add a scanner for
Scorecard's `SAST` check alone — ADR-0034 records that check as a deliberate
no.

### Coverage

`Coverage` is the primary-platform test gate and the coverage source: it runs
the workspace tests under LLVM instrumentation and uploads lcov to Codecov,
which posts the advisory `codecov/project` and `codecov/patch` statuses. Neither
is required — merge-readiness is still `gh pr checks <branch> --required` — and
`patch` stays at `target: auto` on purpose. Its reds have caught real untested
branches (`src/bridge/turn/follow.rs`, `src/bridge/chain/records.rs`), and it
is the only per-PR signal that new production lines are executed at all. Do not
make it `informational`, lower its target, or drop whole files from the report:
a diff touching `src/main.rs` or `src/bridge/discovery.rs` would otherwise stop
being measured.

One class of lines genuinely cannot light up in the hermetic job — the
**process/OS boundary and the entry paths**:

- the self-start spawn/kill glue (`spawn_self_server`, `spawn_own_server`,
  `restart_self_spawned_server`, `force_kill`) and the lazy-start call in
  `src/bridge/pollers.rs::reconcile`: they only run by raising a real
  `opencode serve` against the default store, which no test may do (ADR-0013;
  the fake `TestHttpServer` and the opted-in live harness are the sanctioned
  stand-ins);
- `main()`'s boot/logging/CLI arms: the process entry point;
- `resolve_candidate` / `candidate_transport` in `src/bridge/attach.rs`: the
  proxy-respecting attach entry the wire tests deliberately bypass in favour of
  the `_over` seams (ADR-0031);
- the `systemctl`/network glue in `src/autostart.rs` and `src/update.rs`;
- lines already excluded by path in `codecov.yml` (`src/opencode/live/**`,
  `src/codex/live/**`, the machine-local `src/bridge/attach_live.rs`).

When `codecov/patch` goes red, read its comment: if the missing lines are only
that boundary, merge on the required checks; anything else is a real signal —
cover the new logic, or say in the PR why it stays uncovered. Two rules, in the
same spirit as *Security scanning*: never restructure or obfuscate code just to
move a line out of the report, and never add an assertion-free "coverage
filler" test. `#[coverage(off)]` is still nightly-only — re-checked on stable
1.99.1, where it is rejected with `error[E0658]` ("the `coverage` attribute is
an experimental feature", rust-lang/rust#84605) — so line-level exclusion is
not an option; a permanently-unreachable file or region goes on the `ignore`
list with its reason, or into the boundary list above.

The description template is `.github/pull_request_template.md` — keep its
`## What` / `## Why` / `## How tested` sections and take the rendering from the
`/pr` skill (`docs/agents/flow.md`, "PR body").

## Reviewing

Reviews check two axes separately:

- **Spec**: does the diff implement what the originating issue/spec asked for?
- **Standards**: does it follow `CODING_STANDARDS.md` and the repo conventions?

Flag any place where the diff contradicts an existing ADR explicitly rather than
silently overriding it.

Every non-draft in-repo PR gets a Codex review, except the skips noted below
(`.github/workflows/codex-review.yml`, ADR-0034). It runs on `opened`,
`synchronize`, `reopened`, `ready_for_review` and `edited` — drafts are
skipped until `ready_for_review`, so convert the PR back to draft before a fix
push and flip it ready to request the next round (a push to a ready PR is its
new head and spends one round, cancelling an in-flight older run). It reviews
the diff read-only on the two axes above plus an adversarial correctness/test-adequacy pass
(`.github/codex/prompts/review.md`), and — when it finds
nothing blocking — `github-actions[bot]` approves. The prompt embeds every
issue the PR references — body keywords and `Refs:` commit trailers,
deduplicated and capped — fetched before the model runs; a PR with no
reference, or an unfetchable one, fails the workflow instead of reviewing
without a spec (#555). A head that already has a Codex review comment is
skipped on any later event, so `edited` re-runs only when the prior run failed
before posting a review (for example, a body correction adding a missing
reference) and an unchanged head is never re-reviewed. The approval is
deterministic: the workflow posts the review as a comment, records that
comment's ID, and the approve step reads back exactly that comment and approves
only when its final line is `CODEX_REVIEW_VERDICT: PASS`, pinned to the
reviewed commit. A `FAIL`, a missing marker, or prose after the marker never
approves, and it fails the check, so `gh pr checks`'s green/red mirrors the
verdict (red means no approval; the check is advisory, the approval is what
gates). That approval is what satisfies the `main: review` ruleset's required
review for solo work. A blocking review is a comment with a `FAIL` verdict and
no approval, not a `request-changes`: Actions bots cannot dismiss their own
review and would lock the PR. Fork PRs are skipped (no secrets) and Dependabot
PRs are skipped (their runs get no repository secrets). Release PRs
(`release/*`) are skipped too: their diff is a version bump of code already
reviewed on `main`, and the cut merges with the admin bypass. The admin bypass
remains for emergencies; the bot can never lock the maintainer out.

**Only blocking findings decide the verdict, and blocking is defined.** The
prompt carries the definition (`.github/codex/prompts/review.md`, "What blocks
the merge"): a concrete input, state, or timing the diff newly fails; an unmet
acceptance criterion of a linked issue the PR closes (`Closes`, `Fixes` or
`Resolves`, not `Refs`); a regression the PR introduces; or a silent
contradiction of an accepted ADR. A failure on a changed path whose origin
cannot be established also blocks; flag only issues the PR introduces, and never
turn unchanged code into a blocking finding. Pre-existing defects the diff
neither creates nor makes newly reachable, out-of-scope suggestions, naming and
style,
speculative edge cases, "could add a guard", and tests for impossible inputs are
non-blocking: the gate lists them under `Backlog (non-blocking)` and they never
decide the verdict. A change that adds a guard for an input that cannot occur is
itself a non-blocking finding. The gate reports at most 3 blocking and 5
non-blocking findings in full per review, lists any held-back blocking findings
as one-line stubs (`file:line` and one clause), and exempts a security or
data-loss finding the PR introduces or makes newly reachable, marking it
`critical` and blocking. A missing or failed part of the review — an unreadable
diff, or an in-scope claimed criterion (one the diff, the PR metadata or the
appended issues can decide) that the review could not check — is blocking too.

**A ready head the gate reviews is a new review round.** The approval is pinned to
the reviewed commit and `main: review` requires the last push to be approved,
so a fix, a rebase, or any later commit needs its own PASS. Batch the blocking
findings a round raised — and answer each non-blocking one and carry it to the
PR's deferred list rather than fixing it — re-run the local pair at the same
scope, convert the PR back to draft, push once, then flip it ready to spend
one new round. A push made while the PR is ready also runs a round for the new
head (and cancels the in-flight run for the old head). Once the gate passes,
push again only for a real finding (yours or the user's) or a required rebase
(draft, push, ready), and wait for that round's PASS; never merge on a stale
approval. That reviewed head is a new round like any other.

**Gate rounds run autonomously until a stop predicate.** Round 1 is broad
discovery; every later round verifies the remediation and the paths it directly
touches, with the author assembling the fix and the gate re-reading the whole
diff. A round never waits for the user: fix every blocking finding it raised,
answer every non-blocking one into the dossier, re-run the local pair at the
same scope, and push once. Continue while the work is converging — that is the
default, not an exception.

Stop and hand the PR over — without waiting — only when one of these predicates
holds:

- **Design-level** — the finding needs a decision the diff cannot make: a
  public contract, an accepted ADR, a schema, or behaviour beyond the linked
  issue's acceptance criteria.
- **Oscillation** — a finding the PR has already fixed reappears, or the same
  failure mode (the same rule, not merely the same category) appears at a new
  site in two consecutive rounds.
- **Non-convergence** — the blocking count has not fallen across two
  consecutive rounds, counting only findings the previous fix did not itself
  introduce; a fix-introduced regression is fixed and does not count as
  evidence for that round.
- **Harm** — fixing the finding would leave the code worse than the defect:
  over-defensive code, a guard for an input that cannot occur, a test for an
  unreachable state, or deleting or replacing a real design. Record the finding
  and why the fix would do more harm than the defect.
- **Backstop** — six gate rounds have been spent. Fix the sixth round's blocking
  findings in one final push; that verification round is the last — a PASS ends
  the loop, a FAIL hands the PR over. A round that fixes a `critical` security
  or data-loss finding does not count toward this number.

A `critical` security or data-loss finding the diff introduces or makes newly
reachable is fixed and pushed in its own round first; it is never deferred and
never waived by a stop predicate. Only non-blocking and out-of-scope findings,
and pre-existing defects the diff neither creates nor makes newly reachable, may
be deferred, into the PR's dossier — a blocking finding is never deferred.
Whenever the loop ends — green or handed over — a non-empty deferred list
becomes a follow-up issue linked from the dossier, a PASS included.

On a stop, write the matched predicate and the remaining findings into the
dossier, leave the PR at its last head, and notify the user; each further gate
round, merging with the admin bypass, or closing the PR is theirs to decide,
never the agent's, and a further round needs a change to the head — an unchanged
head is never re-reviewed. The backstop counts every gate run that posts a
review — a non-draft `opened`, a non-draft `synchronize` push, a `reopened`
run, a `ready_for_review` flip (first or later), or an `edited` run before any
review exists for the head. A draft push triggers no run, and a head with a
review comment is skipped on every later event. A run that fails before the model (an unfetchable reference, a credential
failure) posts none and is not a round, and the agent never re-runs the gate on
an unchanged head to fish for a different verdict. The local pair still runs
until no blocking finding remains (`docs/agents/flow.md`).

**The dossier is a PR comment, not the body.** A comment whose first line is
`<!-- gate-dossier -->` records the rounds spent and the deferred findings; it is
updated with `gh api --method PATCH` after each round and before stopping. A
comment does not trigger the gate, so the record never spends a round and cannot
re-review an approved or handed-over head. The body carries
`## Deferred findings` only when the linked issue itself defers an acceptance
criterion, written when the PR opens so the gate can see it.

## Releasing

A release is cut with one command from a clean, up-to-date `main` (ADR-0033):

```bash
cargo xtask release 1.2.3
```

The command is the whole process — do not hand-edit the version or tag by hand:

1. Prints the [release smoke test](#release-smoke-test) and waits for
   confirmation. `--yes` skips the prompt; pass it only after a human confirmed
   the smoke test (agents: ask in chat first).
2. Bumps `Cargo.toml`/`Cargo.lock`, commits `chore(release): bump version to
   1.2.3` on a `release/1.2.3` branch and pushes it.
3. Opens the PR and watches every check — the release cut is the one flow where
   the advisory checks gate too. The PR skips `Format`, `Check`, `Coverage`,
   `Live OpenCode` and the automated review (the cut merges with the admin
   bypass), so what it waits on is the three `Test` legs (`Test (ubuntu-latest)`,
   `Test (macos-latest)` and `Test (windows-latest)`), the three advisory
   `Live Codex` legs, `Dependency audit` and `Docs drift`. If the checks fail,
   the command re-runs the failed workflow jobs once before reporting the
   failure.
4. Rebase-merges with the admin bypass once every check is green (the
   `main: review` ruleset requires a PR and one approval — the admin role
   bypasses both; the `main: CI` ruleset has no bypass, so the checks are
   always enforced; `cargo xtask release` watches every check including
   `Test (ubuntu-latest)`, so a failing Linux, macOS or Windows test stops the
   cut here).
5. Pulls `main` and tags the **merged** commit `1.2.3`, then pushes the tag.

Tags are strict semver **without** a `v` prefix and must match `Cargo.toml`'s
`version` (the embedded version drives self-update — a mismatch reports "update
available" forever, ADR-0015). The tag must sit on the commit `main` actually
contains: a rebase merge can rewrite the branch commit, so a tag created
before the merge can be left behind (the `0.7.0` failure ADR-0033 cites). The
command enforces both invariants.

Re-running the command after a failure resumes from the state it finds (fresh
cut, release branch before the merge, or merged cut with the tag missing); it
never force-pushes and never moves a tag. If `main` advances while the release
PR is open, the command refuses to merge and asks for the release branch to be
rebased onto `origin/main` and the cut re-run, so the new tree is tested before
the tag; before tagging a resumed merged cut it also verifies the merged PR
head's tree matches the tagged tree.

Durable-state compatibility is enforced by format-version fixtures under
`tests/fixtures/state/`, not by per-release snapshot PRs (issue #1439,
ADR-0148):
directory names must list the `state-v…-chain-v…-sessions-v…` format versions
they contain (the validator rejects a mismatch), and the normal workspace test
suite loads every snapshot, checks each populated section survives, and
verifies an older format is rewritten once to current.
CI requires at least one fixture for every shipped version and each current
writer version. When a durable format changes — in the same PR that bumps the
writer version and adds the migration — add a fixture directory covering the
new format version and append it to the matching shipped list in
`src/state_format.rs`. A release that does not change a durable format adds no
fixture. Before any cut action, `cargo xtask release` runs the same fixture
catalog preflight against the tree it is about to bump and tag; there is no
target-release fixture to prepare.

`.github/workflows/release.yml` verifies that the tag commit is on `main`,
matches `Cargo.toml`, belongs to a merged `release/*` PR whose gate checks
passed, and has the same tree as that PR's head (a rebase merge must not smuggle
in untested commits); it then builds all three platforms, attaches the binaries +
`SHA256SUMS` to a GitHub release, and publishes the crate to crates.io as
`colark`. The release PR is the single cross-platform test gate (ADR-0148), so the tag
workflow does not repeat the test matrix. Any gate, platform build, or binary
identity failure blocks both the GitHub Release and crates.io, including for a
hand-pushed tag. The GitHub release runs first on purpose (ADR-0030): its
assets are the self-update channel and must appear atomically, and a crates.io
release cannot be revoked. Two operational rules follow:

- If the crates-io job fails after a release, rerun it (or cut a patch
  version) — a GitHub release with no crates.io version means cargo installs
  cannot reach that version.
- If a version must be yanked on crates.io, remove the matching GitHub Release
  too, or GitHub-channel installs keep receiving it.

Release notes are LLM-generated highlights prepended to the native
`generate_release_notes` list (ADR-0047): the `notes` job reads the merged PRs
since the previous tag and makes one tool-free model call, and `notes-apply`
edits the published release — a generation failure leaves the native list as
the body. A release that ships a user-visible compatibility change should
still verify the highlights call it out; `gh release edit <version>` is the
correction channel, and the automated pass only repeats what a merged PR's
body says (e.g. the PR for ADR-0041's `sessions.json` format change, which
older binaries read as an empty mapping). Rehearse on an existing tag range
with
`gh workflow run release.yml -f tag=<tag>`: it prints the notes and edits
nothing.

### Release smoke test

`cargo xtask release` prints this checklist and waits for confirmation
(`--yes` skips it). It is the only check that Feishu itself accepts the cards
cola builds, so run it in a real Feishu chat — no second bot or test group is
needed:

1. **Send a message** — the Done card renders and updates in place as the turn
   progresses (reasoning collapses, tool panels appear in call order, text
   streams) without duplicated text.
2. **Tool permission** — with `/autoaccept` off, make the agent call a gated
   tool (e.g. ask it to run a shell command). The permission card's
   允许一次 / 始终允许 / 拒绝 buttons round-trip and the answer reaches the
   tool.
3. **Question tool** — ask the agent to use the `question` tool. The question
   card's buttons round-trip and the turn continues with the chosen answer.
4. **`/cat`** — send `/cat <a file of a few hundred lines>`. The viewer card
   renders with its pager, and 「重新读取」 / 「发送为文件」 round-trip.
5. **`/model`** — the model picker card appears, and a picked model shows in
   the next message's footer.
6. **`/dir <non-git directory>`** — the session starts there without error.
