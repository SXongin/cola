---
name: verify
description: "Verify the current change on the real binary or real device via the small-model `verifier` sub-agent: pick the relevant verify-cola feature recipes from the diff and report their evidence. Use before a PR or when checking user-facing CLI/bridge behavior; in Feishu invoke as #verify."
---

Dispatch `verifier` (`opencode-go/hy4-flash#high`) instead of driving `#verify-cola` in the calling session, so tool output and screenshots stay out of the main context. This is change-targeted real-binary / real-device verification, not the Tier 0 regression suite (`cargo test`, clippy, `xtask check-*`, CI). The driver owns Launch/Doctor/Drive/Evidence/Cleanup; this skill owns only scope selection and the handover.

## 1. Choose the feature recipes

Read `.agents/skills/verify-cola/features/README.md` and its Features list (`cli-diagnostics`, `cli-config`, `cli-completions`, `feishu-setup-claim`, `feishu-turn-card`). Pick the feature(s) whose user-facing behavior this change touches, using `BASE=$(git merge-base main HEAD)` and `git diff --stat "$BASE"` plus `git status --short` for uncommitted work, and the caller's description of the requirement when given. An explicit feature ID in the invocation selects that feature instead. If no feature can be mapped confidently, list the current IDs and stop; do not guess or run every feature by default.

## 2. Dispatch

Spawn one `verifier` sub-agent from the orchestrating session per selected feature, with refs only — never pasted contents or logs:

- Feature ID and `.agents/skills/verify-cola/features/<id>.md`
- `verify-cola` skill path (`.agents/skills/verify-cola/SKILL.md`) and host profile (`~/.config/opencode/AGENTS.md`)
- Requirement to follow the driver's own protocol and return its ≤20-line evidence report

## 3. Report

Relay each report verbatim or lightly cleaned, keeping the `Evidence:` path. On `unavailable`/`skipped`, report the exact unmet precondition — never claim a pass or downgrade Tier 2 to Tier 1. On `failed`, return diagnosis and fixes to the main flow; this skill never edits code.
