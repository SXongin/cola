# A rate-limited rich-text edit is retried once

> **Extends ADR-0083 §9** and **ADR-0114 decision 1**: the rich-text (`post`)
> message half of a viewer now reads Feishu's frequency limit as its own verdict
> and retries it once in place. ADR-0114's card-write rule — the limit is not
> `is_recoverable_card_write()` and the arrival window decides the freeze — is
> unchanged.

## Context

ADR-0114 decision 1 typed Feishu's per-message frequency limit at the client
boundary so a card PATCH refusal could be told apart from a permanent one. That
typing covered the card path; `Client::edit_message` — the in-place edit of a
viewer's Rich Text Message (ADR-0083 §9) — kept collapsing the same business
codes into `MessageEditOutcome::Refused`.

The two paths read one code two ways. On a card PATCH `230020`/`230429`/
`99991400` means "nothing was written, retry later"; on a rich-text edit the same
code reached `refresh_rich_message` as `Refused`, which the viewer treats as a
terminal failure: it kept the old body and painted 「富文本刷新失败」. A refresh
that merely landed inside the message's update window was therefore lost until
the reader clicked again.

The edit endpoint already returns a verdict enum, so the missing piece was not a
new error type: it was one more class in an enum whose classes are recoverability
classes (`Updated`, `EditLimitReached`, the new `RateLimited`, `Refused`), with
`Err` reserved for "the outcome is unknown, so the edit may have landed".

## Decision

**1. The frequency limit is a verdict, not an error.** `MessageEditOutcome`
gains `RateLimited`. `edit_message` maps every shape the platform uses — the
`230020` business code on an HTTP 400, `230429` on a 200, and the app-level
`99991400` — to it, and normalizes the same code carried by a non-400 refusal
status (an HTTP 429 body, which `classify_body` already types as
`FeishuRateLimited`) to the same outcome. `230072` stays `EditLimitReached` (a
fresh copy replaces the message); everything else stays `Refused`. `Err` still
means only "transport or decoding failed, the edit may have landed".

**2. The viewer retries it exactly once, after a short fixed wait.**
`refresh_rich_message` sleeps `RICH_EDIT_RATE_LIMIT_BACKOFF` (1 s) and sends the
identical body one more time. Success reports the message as current; a second
limit, a plain refusal, an ambiguous error or a timeout keeps the existing copy
and reports the failure on the card, exactly as a terminal refusal did before. A
retry that comes back `EditLimitReached` takes the existing fresh-copy path.

The waiting is one short fixed interval, not an exponential schedule, because
this is a click-driven path with no background queue: the per-message update
window is short and the burst that trips it is a double re-read, while a longer
schedule would only delay the card the reader is watching. The render loop's
repeated-PATCH storm is a different shape, and its retries stay with the
delivery layer (ADR-0114/0115/0116).

**3. The retirement notice keeps its best-effort rule.** The standalone
`retire_rich_message` notice is unchanged: a rate-limited retirement leaves the
old body in place while the card says so (「旧消息仍在 `…`」) — an honest,
self-explanatory degradation with no lost content — so it does not earn the
refresh path's retry. The notice that replaces the body when the refreshed
content no longer fits the post budget still goes through
`refresh_rich_message`, so it inherits the retry with the rest of that path.

## Consequences

- A refresh that meets the update window is now recovered in place instead of
  being reported as a failed refresh; no duplicate message is ever sent, because
  the retry replaces the same body.
- A viewer click that hits the limit can take up to one extra second before the
  card's tracking line settles. Each attempt keeps its own `timeout_ms` bound, so
  the retry doubles the worst-case network wait for a call that would otherwise
  have failed.
- A persistent limit, and every non-limit refusal, behaves exactly as before:
  keep the old message, name it on the card, never duplicate.
- The client's edit path now has the same recoverability vocabulary as the card
  path, so a future caller cannot silently re-collapse the limit into a
  permanent refusal.

## Alternatives considered

- **Return `Err(BridgeError::FeishuRateLimited)`.** Reuses the card path's typed
  error, but breaks `edit_message`'s stronger contract that `Err` means "the
  edit may have landed". The verdict enum is the right channel for a definitive
  platform answer; the card path used the error only because its return type had
  no verdict slot.
- **An exponential retry schedule.** Rejected for a click-driven path: it
  delays the reader, and the long recovery belongs to the delivery layer's owed
  writes, which have a queue to hide behind.
- **Retry the retirement notice too.** Not done: its failure is visible, safe
  and explicitly labelled, and the issue scopes the retry to the refresh.
- **Only type the 200/400 shapes.** Leaves one business code with two signal
  shapes depending on the HTTP status — the same defect one layer down.

Source: #1205. Related: ADR-0083 §9, ADR-0114 decision 1.
