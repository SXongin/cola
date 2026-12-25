# A privileged elicitation is answered, not declined

> **Amends ADR-0102's Auto-Accept scope** — by the operator's decision of
> 2026-11-30, Auto-Accept covers ordinary Codex MCP tool-call approvals; a
> browser authorization, a Browser site-access grant and a host-only
> verification stay the user's decision.
> **Follows ADR-0090's Peer Attachment** — a request cola cannot answer is never
> resolved on another client's behalf.

## Context

Codex delivers a privileged approval as a standard `form` elicitation whose
`requestedSchema` is **empty by contract**; the decision lives in `_meta`
(`codex_approval_kind`, `tool_name`, `tool_params`, `persist`, `origin`,
`browser_auth_challenge_id`, `fields`, …). #1093 taught the adapter to capture
`_meta` and to trace each shape; #1094 is the behavior fix.

Before it, every form elicitation was projected from
`requestedSchema.properties` alone:

- `mcp_tool_call` and `browser_auth` became a **zero-field form**. A zero-field
  form has no submit control (`answered_count > 0` gates it), so the card
  offered only 「拒绝」. A cola user could not approve **any** Codex MCP tool
  call.
- An unexpressible `openai/form`/`openaiForm`, a `url` mode, and a
  `openai/userVerification` reached `Decode::CannotExpress` and were
  **silently declined**. That is not only a lost card: every attached client
  receives the request (ADR-0090), so cola's decline resolved a prompt a Desktop
  peer was waiting on.

A real `openai/userVerification` carries `title`/`description`/`challenge` and
no `message`, so the old struct could not decode it at all.

## Decision

**1. `_meta` is read leniently, never trusted as a schema.** Every fact is an
`Option`; `persist` accepts a string or an array; unknown keys are ignored. An
absent or changed discriminator keeps the ordinary form projection, so a newer
wire shape degrades instead of failing the request.

**2. A privileged kind is projected onto the surface it can be answered on.**
`PermissionRequest` gains a neutral `decision` — `Ordinary` or `Explicit`
(ADR-0107: the adapter names the decision, the surface owns copy). A request
cola cannot express at all is not a permission: it becomes an action-required
question.

- **`mcp_tool_call`** → `Ordinary` permission. The card names the server/tool
  and a **bounded** `tool_params` summary; secret-like keys (`password`,
  `token`, `secret`, …) are redacted before the summary reaches the shared
  card. The persistent scope comes from **this request's** `_meta.persist`
  (`session` or `always`, in the string or array), not from the method-level
  advertised set; when both are offered, the single 「始终允许」 control grants
  the narrower `session`. Accept echoes the offered mode in
  `_meta: {"persist": …}`; a stale "always" against a request without an offer
  declines rather than approximating.
- **`browser_auth`** → `Explicit` permission. The card shows `origin` and
  `reason`; it never renders a credential field. Approving only lets the host's
  browser broker start the sign-in — the credential stays on the host — so the
  reply echoes `browser_auth_challenge_id` on both accept and decline. A
  browser authorization that offers its own `_meta.persist` gets the same
  per-request persistent scope as an MCP tool call: the card offers 「始终允许」
  only then, and the accept echoes the offered mode beside the challenge id.
- **`openai/userVerification`** → an action-required question. The device
  proof belongs to the host; cola names the request and offers only reject.
- **An empty or absent schema, an unexpressible OpenAI form, or an unknown
  privileged kind (any mode, `url` included)** → a question card with
  `UncollectableReason::ActionRequired`: the request's title and the reason
  copy, and only the reject control. Never a zero-field form, never a silent
  decline. The request stays **pending**, so a peer client can still answer it.

**3. A secret field is still uncollectable.** The shared-card rule is unchanged
(`UncollectableReason::SecretInput`): a secret-format field makes the whole form
uncollectable. A `browser_auth` goes further and never projects its fields at
all, because the credential never travels through cola.

**4. Auto-Accept's scope is the request's decision.** `/autoaccept` answers only
`Ordinary` requests. `Explicit` (a browser authorization) is never auto-approved,
at either entry point (the sweep's `prepare` and `/autoaccept on`'s
pending-approval pass). The card also omits the 「开启自动授权」 control for it,
because enabling the flag would not approve that request — a promise the surface
must not make.

`mcp_tool_call` is `Ordinary` by the operator's **2026-11-30 decision**: an MCP
tool call is treated like any other permission, so the persisted flag covers it.
This is an intentional amendment to #1094's original "outside `/autoaccept`"
criterion; the alternative — the flag silently not covering the request the card
shows — was rejected as the more misleading behavior. The decision remains the
operator's to revisit without a model change.

**Amendment (2026-12-25, #1054):** a Browser site-access consent is the
exception. The host delivers `access_browser_origin` (connector `browser-use`,
with an `origin`) as a `mcp_tool_call`, but it is user consent for a site, not an
ordinary tool call, so it projects as `Explicit` and `/autoaccept` never answers
it. Ordinary `mcp_tool_call` requests keep the `Ordinary` decision above.

## Consequences

- A Codex MCP tool call is approvable from a Feishu card, with its session scope
  and its `persist` echo; a browser authorization is approvable as a **host
  flow**, and a device verification is visible but host-only.
- A privileged request cola cannot express produces a user-visible
  action-required card and stays unresolved — the Peer Attachment rule survives
  the new shapes.
- The decision survives restarts: it is carried by the neutral request and by
  the card callback (`permission_decision`), so a rebuilt fallback never
  re-introduces a control the surface withheld.
- The `browser_auth` accept path is **unverified on a real host**. The pinned
  app-server has no browser implementation; the observed 0.167.1 Desktop is the
  owner of the flow. The Windows Desktop test (does an accept from cola start
  the host's sign-in?) is tracked by #1095. If it does not, the card narrows to
  the deny-only handoff without a model change.
