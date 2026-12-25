---
name: verify
description: "Run one verify-cola feature recipe via the small-model `verifier` sub-agent in an isolated context and report its evidence. Use before a PR or when checking user-facing CLI/bridge behavior; in Feishu invoke as #verify <feature>."
---

Dispatch `verifier` (`opencode-go/hy4-flash#high`) instead of driving `#verify-cola` in the calling session, so tool output and screenshots stay out of the main context. The driver owns Launch/Doctor/Drive/Evidence/Cleanup; this skill owns only feature selection and the handover.

## 1. Resolve the feature

Take an exact feature ID from the **Features** list in `.agents/skills/verify-cola/features/README.md` (`cli-diagnostics`, `cli-config`, `cli-completions`, `feishu-setup-claim`, `feishu-turn-card`). If none was named or it is not an exact ID, list the current IDs and stop; do not guess a near match.

## 2. Dispatch

Spawn one `verifier` sub-agent from the orchestrating session with refs only — never pasted contents or logs:

- Feature ID and `.agents/skills/verify-cola/features/<id>.md`
- `verify-cola` skill path (`.agents/skills/verify-cola/SKILL.md`) and host profile (`~/.config/opencode/AGENTS.md`)
- Requirement to follow the driver's own protocol and return its ≤20-line evidence report

## 3. Report

Relay the report verbatim or lightly cleaned, keeping the `Evidence:` path. On `unavailable`/`skipped`, report the exact unmet precondition — never claim a pass or downgrade Tier 2 to Tier 1. On `failed`, return diagnosis and fixes to the main flow; this skill never edits code.
