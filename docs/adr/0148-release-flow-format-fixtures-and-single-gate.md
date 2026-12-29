# Release cuts use format-version fixtures and one pre-tag gate

> **Amends ADR-0091, ADR-0033 and ADR-0134**: durable-state fixtures are keyed
> by format version rather than release tag, and the release PR is the single
> cross-platform test gate before the tag workflow publishes.

## Context

A release used to pass through three separate gates:

1. A fixture-snapshot PR copied `tests/fixtures/releases/<previous>/` to
   `tests/fixtures/releases/<target>/` before `cargo xtask release` would run.
   When durable formats did not change, the copy tested the same format version
   twice and added release ceremony rather than upgrade coverage.
2. The `release/*` PR ran the macOS and Windows test legs, the advisory live
   Codex checks, and the audit/doc checks before merge.
3. The tag-triggered `release.yml` repeated a three-platform workspace test
   matrix before publishing, as a backstop for hand-pushed tags.

The safety concern behind step 1 is real: an older install's durable state must
stay readable after an upgrade. The right place to enforce that is the change
that modifies a durable format, not every release cut. The duplicated test
matrix in step 3 also pays twice for the common path even though step 2 already
tested the release commit on every platform.

## Decision

1. **Fixtures track format versions, not release tags.** Durable-state fixtures
   live under `tests/fixtures/state/`, named by the format versions they cover
   (for example `state-v1-chain-v3-sessions-v2`). The normal workspace test
   suite loads every snapshot, checks populated sections survive, verifies
   older formats are rewritten once to current, and requires at least one
   fixture for every shipped format version and each current writer version.
   A PR that bumps a durable writer version adds the migration, fixture, and
   shipped-list entry in the same change; CI refuses a gap. Releasing without
   a format change adds no fixture.
2. **The release preflight validates the fixture catalog only.** Before any
   cut action, `cargo xtask release` validates the checked-in format-version
   fixtures against `src/state_format.rs`. It does not require a per-release
   target snapshot. A clean main at the right version can be cut directly.
   Directory names are validated against the versions inside:
   `state-v<state>-chain-v<chain>-sessions-v<sessions>`.
3. **The release PR is the single pre-tag gate.** A non-draft `release/*` PR
   runs the three-platform `Test` matrix (Linux, macOS, Windows), the advisory
   live Codex matrix, the dependency audit, and docs drift. A red gate blocks
   the merge and therefore the tag.
4. **The tag workflow verifies, then builds and publishes.** `release.yml`
   starts with a `verify` job: the tag commit must be on `main`, match
   `Cargo.toml`, be the merge commit of a merged `release/<tag>` PR whose gate
   checks passed, and have the same tree as that PR's head. The tree equality
   closes the rebase-merge gap where newer `main` commits could enter the
   tagged tree after the PR checks ran. To keep that equality reachable,
   `cargo xtask release` refuses to merge if `main` advanced while the release
   branch waited (the release branch must be rebased and re-tested), and a
   resumed merged cut verifies the merged PR head's tree before tagging. Only
   then does the three-platform build matrix run; `publish` needs the build,
   not a repeated test matrix. A hand-pushed tag on an unrelated or unverified
   commit still cannot publish.
5. **The smoke test stays human.** `cargo xtask release` keeps its Feishu smoke
   checklist before creating the release PR, because real-client card behavior
   cannot be fully exercised in CI.

## Consequences

- A normal release is one command and one release PR; there is no separate
  fixture-preparation PR, and no target fixture directory appears on every
  release.
- Upgrade compatibility is tested on every PR that changes a durable format,
  and the existing historical snapshots keep guarding older formats from
  format-version bumps.
- The tag workflow no longer runs the workspace tests a second time. Its verify
  job replaces that safety net with an explicit check of the merged release PR
  and its recorded gate results.
- A release whose durable formats did not change consists only of the manifest
  bump on the release PR and the tag-triggered build/publish.

## Alternatives considered

- **Keep per-release snapshot copies.** Rejected: identical format versions
  repeat the same test and force an extra PR before every release.
- **Move compatibility checks into `cargo xtask release` only.** Rejected:
  regressions would be found at release time instead of on the PR that changed
  the format.
- **Drop the tag workflow's gate check and rely on tag permissions alone.**
  Rejected: a hand-pushed tag could then publish an untested tree; verifying
  the merged release PR preserves the backstop without repeating the tests.
- **Keep the three-platform test matrix in `release.yml`.** Rejected: it
  duplicates the release PR's platform gate and slows every publish for a case
  the verify job can catch directly.
