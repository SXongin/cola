---
description: "Run one verify-cola feature recipe (Tier 1 or Tier 2) on the small model and return compact evidence."
agent: verifier
model: opencode-go/hy4-flash#high
subagent: true
---

Verify feature: $ARGUMENTS

Self-contained dispatch brief; do not ask for more context:

- Skill: `verify-cola` (`.agents/skills/verify-cola/SKILL.md`), index `.agents/skills/verify-cola/features/README.md`, then the single feature file matching `$ARGUMENTS`. The tier comes from that feature file: `This is a Tier 2` or `Preconditions (Tier 2)` means Tier 2; otherwise it is Tier 1 (local real binary). Drive only the declared tier — never promote a Tier 2 path to Tier 1 to make it pass, and never demand a device or browser for a Tier 1 feature.
- If `$ARGUMENTS` is empty or matches no feature file, list the available feature files and stop.
- Tier 1: disposable `RUN_DIR` with isolated `HOME`/XDG; build the real binary from the repository root; no Feishu account, network account, or model provider is required.
- Tier 2: drive the user-facing Feishu/bridge path through the host adapter named in the user's global host profile (`~/.config/opencode/AGENTS.md`: desktop control, browser control, or SSH); never guess an adapter or invent a selector. Preflight its health first; if it fails or the test Feishu app/runtime is unavailable, stop with `unavailable` plus the exact attempted command and unmet precondition. Use a dedicated test Feishu app/chat and an isolated `--config "$RUN_DIR/cola.toml"`; stop only PIDs started by this run (never `pkill cola`, process-name matching, or a port kill).
- Common: capture `REAL_HOME="$HOME"` before isolating `HOME`, then write evidence to `${COLA_VERIFY_EVIDENCE:-$REAL_HOME/.cache/cola/verify}/<run-id>/` (as in `verify-cola`'s Launch), outside the repository and `RUN_DIR` so cleanup never deletes it; never touch the user's real `~/.cola`; redact `app_secret`, claim codes, tokens, and personal open IDs.

Report ≤20 lines per the `verifier` agent's Report section: feature ID, entry point, tier, shell, command → exit code → Before → After, evidence path, and result (`passed` / `failed` / `unavailable` / `skipped` with the exact unmet precondition). Do not diagnose or propose fixes.
