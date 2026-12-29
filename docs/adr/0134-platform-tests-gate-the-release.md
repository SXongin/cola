# Platform tests gate the release, not every pull request

> **Amended by ADR-0148**: the release PR remains the sole platform test gate;
> `release.yml` verifies its passed checks instead of repeating the tests.

> **Supersedes ADR-0099**: the macOS and Windows test legs no longer run on
> every pull request; they run on the `release/*` PR before the tag and are
> repeated in `release.yml` before publication.

## Context

ADR-0099 restored `Test (macos-latest)` and `Test (windows-latest)` to the
required set on every pull request, rejecting ADR-0097's event-dependent split
because a temporary capacity event should be answered with a re-run rather than
a demoted platform. That kept the platform signal before merge, but every PR
and every push to `main` paid for workspace compiles on both platforms; macOS
hosted runners regularly starve (ADR-0097 records the ~15-minute queue), the
legs add flake surface, and the three operating systems rarely diverge. The
OS-specific failures that do occur are path and filesystem cases that a release
gate can still catch.

The release path also had a gap for that trade: `cargo xtask release` tags the
merged commit before `release.yml` runs, `release.yml` only built on
macOS/Windows without running their tests, and the `release/*` PR skipped the
platform test steps. Only the build matrix gated publication, so a platform
test failure could not stop the tag.

## Decision

1. **Platform tests run on the `release/*` PR.** The `Test` matrix keeps its
   two required contexts and the `cargo test --workspace --locked` step, but
   the steps run only on a non-draft pull request whose head branch starts
   with `release/`. Every other event dispatches each matrix entry on
   `ubuntu-latest` with every step skipped, so the required checks report
   success without acquiring a macOS or Windows runner. `main: CI` stays
   unchanged (seven required contexts, no bypass); a red release-PR leg blocks
   the merge, and `cargo xtask release` tags only after the merge, so the
   automated cut cannot tag a platform-failing tree (#1426).
2. **The advisory `Live Codex` matrix follows the same split.** Linux stays on
   ordinary PRs; macOS and Windows run on the non-draft `release/*` PR, with their
   ordinary runs dispatched on ubuntu and skipped.
3. **`release.yml` repeats the tests before publication.** Its `test` job is a
   three-platform matrix, and `publish` still needs both `release` (the
   three-platform build) and `test`. A hand-pushed tag therefore still cannot
   publish a GitHub Release or the crate to crates.io when any platform test or
   build fails.

   **(Superseded by ADR-0148: `release.yml` verifies the merged release PR's
   gate checks and tree instead of repeating the test matrix.)**
4. **The release watch absorbs one flake.** `cargo xtask release` re-runs
   failed workflow jobs once when the `release/*` PR checks fail; a second
   failure is reported with the manual `gh run rerun --failed <run-id>` path.
5. **The tag ruleset is unchanged.** `tags: create` still restricts tagging to
   the admin role, so a hand-cut tag can exist; Decision 3 stops publication.
   Removing the admin bypass for tag creation is out of scope.

## Consequences

- Ordinary PRs and pushes to `main` no longer acquire macOS or Windows runners
  or wait on their flakes; the critical path is Linux-only. The required check
  names and the `main: CI` ruleset do not change.
- A platform-specific regression is discovered on the `release/*` PR, not on
  the PR that introduced it; fixing it before the release means fixing or
  reverting on `main` first. That is the accepted cost of this trade, rather
  than ADR-0097's response to one capacity window.
- A macOS runner shortage or flake at release time delays the release rather
  than PRs. The xtask retry covers one flake; repeated failures need
  `gh run rerun --failed` and re-running `cargo xtask release`.
- `cargo xtask metrics` counts a normal code run through the `Coverage` job's
  executed instrumented-test step (the `Test` legs execute only on `release/*`
  PRs), so the CI wall-time sample stays populated on ordinary PRs.

## Alternatives considered

- **Keep both platform legs required on every PR (ADR-0099).** Rejected: the
  per-PR resource and flake cost is continuous, and the platforms rarely
  produce a signal the Linux suite lacks.
- **Remove macOS/Windows from CI and rely on `release.yml` alone.** Rejected:
  the tag would exist before the platform tests ran.
- **Run the platform tests only in `release.yml`.** Rejected for the same
  tag-order reason: `release.yml` starts after the tag is pushed. Running them
  on the `release/*` PR puts them before merge and tag and reuses the existing
  required checks.
- **Add required status checks to the tag ruleset.** Deferred: it would require
  the checks to run on the merged `main` SHA and a change to how the cut waits
  for them; the `release/*` PR gate plus the `release.yml` test matrix covers
  both the tag and publication paths without a ruleset change.
