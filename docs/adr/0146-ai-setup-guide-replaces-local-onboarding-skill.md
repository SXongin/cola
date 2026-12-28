# A task guide replaces the installed Local Onboarding Skill

> **Amends ADR-0133**: setup's judgement step is a versioned task guide
> (`docs/ai-setup.md`) handed to the user's existing local coding agent; there
> is no installable built-in skill and no `cola config apply` in this
> iteration.
> **Relates to ADR-0090, ADR-0132.** Refs #1409, #1403.

## Context

ADR-0133 kept deterministic CLI primitives for App Binding and preflight, and
assigned client choice and intent-preserving config repair to a built-in Local
Onboarding Skill installed by `cola skill install`, backed by a
`cola config apply --from <candidate>` safe-write primitive.

First-run setup is one-time: the user needs guidance once, before cola runs.
Users who want agent help already have a local coding agent (OpenCode, Codex,
Claude Code, and similar), and a plain task guide can be handed to any of them
without shipping, installing, versioning or discovering a skill in
`.agents/skills/`. The deterministic primitives from ADR-0133's decisions 1, 2
and 5 already provide the contract: `cola setup` owns Device Flow, credentials,
Host Claim, the minimal scaffold and the shared read-only preflight;
`cola setup --json` and `cola doctor --json` expose structured facts.

## Decision

1. **A repository task guide orchestrates setup judgement.** `docs/ai-setup.md`
   tells an existing local coding agent how to inspect the machine, choose
   `opencode` or `codex` (asking the user when both are available, and
   recognizing ChatGPT Desktop's bundled runtime via
   `cola companion status --json`), write or repair `cola.toml` while
   preserving comments and intent, run `cola setup` for Feishu binding, and
   verify readiness. It is read from the repository or its GitHub URL; no skill
   is embedded in the binary or installed into `.agents/skills/`.
2. **The agent edits config with explicit guardrails.** It must leave
   `[feishu]` untouched, never read a raw config containing `[feishu]` into
   model context (inspect only redacted views that hide the whole `[feishu]`
   table, and apply edits without emitting it), never disclose credentials or
   call Feishu APIs directly, show only a diff with `[feishu]` omitted or
   redacted, ask before installs/logins/spending probes, take a mode-0600
   backup, get confirmation before writing, and finish with
   `cola config validate`. `cola config apply --from <candidate>` is deferred,
   not required for this flow; if a deterministic write primitive is needed
   later, it returns as a separate CLI change.
3. **The CLI stays the deterministic fallback and owner of binding.** No
   changes to `cola setup` App Binding, Host Claim, `--json` outputs, minimal
   scaffold, or `cola doctor` checks. A broken client config is still not
   rewritten silently; its diagnostic points to the public guide URL (release
   archives ship only binaries) and `cola config validate`.
4. **Runtime injection stays separate.** Injecting skills or tools into a
   running cola session is not an onboarding path and remains tracked
   independently (#1306); first-run setup cannot depend on cola running.

## Consequences

- ADR-0133 decisions 3 and 4 are superseded by this ADR; its decisions 1, 2
  and 5 stand.
- Setup guidance ships with the repository/GitHub rather than the binary; the
  runtime error uses the public URL so it works from an archive install.
- The cost is a markdown contract tested for its key rules and client-choice
  branch; evolving it needs no new CLI or skill distribution surface.

## Alternatives considered

- **Install a built-in skill (`cola skill install`).** Rejected: one-time
  guidance does not justify a new command, embedded resource and versioned
  `.agents/skills/` lifecycle, and the user's agent can read a document.
- **Require `cola config apply --from`.** Deferred: backup, preview,
  confirmation and `cola config validate` cover the one-time edit; a CLI apply
  primitive can be added later if agents damage configs in practice.
- **Keep only manual CLI setup.** Rejected: it cannot ask about client choice
  or preserve arbitrary user intent in broken TOML; the guide supplies that
  judgement without putting a model in the deterministic CLI.
