---
name: verify
description: "Verify the current change on the real binary or real device via the small-model `verifier` sub-agent: pick the relevant verify-cola feature recipes, or a change-specific scope, and report their evidence. Use before a PR, after merge, or for any ad-hoc real-binary/real-device check — including when the PR must stay untouched; in Feishu invoke as #verify."
---

Dispatch `verifier` (`opencode-go/hy4-flash#high`) instead of driving `#verify-cola` in the calling session, so tool output and screenshots stay out of the main context. **This applies to every real-binary or real-device verification request** — before a PR, after a PR is green, after merge, or an ad-hoc follow-up. "Do not change the PR" constrains delivery, not dispatch: the calling session must not push, edit, or comment on the PR, while the verifier still runs in its isolated context and returns the evidence. This is change-targeted real-binary / real-device verification, not the Tier 0 regression suite (`cargo test`, clippy, `xtask check-*`, CI). The driver owns Launch/Doctor/Drive/Evidence/Cleanup; this skill owns only scope selection and the handover.

## 1. Choose the feature recipes

Read `.agents/skills/verify-cola/features/README.md` and its Features list (`cli-diagnostics`, `cli-config`, `cli-completions`, `feishu-setup-claim`, `feishu-turn-card`). Pick the feature(s) whose user-facing behavior this change touches, using `BASE=$(git merge-base main HEAD)` and `git diff --stat "$BASE"` plus `git status --short` for uncommitted work, and the caller's description of the requirement when given. An explicit feature ID in the invocation selects that feature instead.

If no feature maps confidently but the change names a concrete user-facing behavior or the caller supplied a specific verification request, do not guess or stretch a recipe: dispatch `verifier` with a **change-specific scope** — the commit/PR or working tree, the exact requirement and observable, the tier (Tier 1 local real binary; Tier 2 for a real device/service path), and the host profile. The verifier follows the same `verify-cola` Launch/Doctor/Drive/Evidence/Cleanup protocol and reports the scope as change-specific, making the missing map feature visible. List the current feature IDs and stop only when no user-facing observable or tier can be named.

## 2. Dispatch

Spawn one `verifier` sub-agent from the orchestrating session per selected feature or change-specific scope, with refs only — never pasted contents or logs:

- Feature ID and `.agents/skills/verify-cola/features/<id>.md`, or `change-specific` plus the commit/diff ref, requirement, and observable to prove
- `verify-cola` skill path (`.agents/skills/verify-cola/SKILL.md`) and host profile (`~/.config/opencode/AGENTS.md`)
- Requirement to follow the driver's own protocol and return its ≤20-line evidence report

## 3. Report

Relay each report verbatim or lightly cleaned, keeping the `Evidence:` path. On `unavailable`/`skipped`, report the exact unmet precondition — never claim a pass or downgrade Tier 2 to Tier 1. On `failed`, return diagnosis and fixes to the main flow; this skill never edits code. Verification never edits, commits, pushes, or comments on the repository or PR; when the caller asked to keep the PR untouched, relay the report in chat and, if needed, record it in the work issue's handoff comment instead.
