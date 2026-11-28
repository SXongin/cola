# A rejected tenant token proves nothing landed, so any business call may be retried once

> **Amends ADR-0067**: its "creates are not retried" rule is scoped to
> ambiguous failures; a tenant-token rejection is a proven-not-applied failure,
> so the shared send path retries the same request once after a refetch.

## Context

ADR-0067 refuses to retry `reply_card` / `send_card`: Feishu has no idempotency
key, so a retry after an **ambiguous** failure can double-post. That rule is
right for a transport error, a timeout, a 5xx or a 429 — none of them says
whether the create landed. ADR-0071's "an API error may have landed" caution
reads the same way.

A business response carrying `99991663` (tenant access token invalid) or `20013`
("The tenant access token passed is invalid") is a different shape. The platform
rejected the credential before processing the request, so nothing was created,
updated, pinned or uploaded. Issue #1133 is the mirror image of that certainty:
cola kept replaying the same rejected token for up to two hours, and every card
write failed with no line explaining why.

## Decision

A response body whose `code` is in the tenant-token-invalid set is a
**proven-not-applied** failure. The client's shared authorized send path:

- invalidates the cached token — only if it is still the one just rejected, so a
  concurrent refetch's fresh token survives;
- refetches the tenant token;
- retries the SAME request **exactly once**;
- and leaves the cache empty if the refetched token is rejected too, surfacing
  that second rejection unchanged (no loop).

The retry covers creates as well as updates, because the rejection proves no
create landed. Every other failure keeps ADR-0067's scope: only `update_message`
is queued as a Pending Card Update; creates stay single-shot.

The set is `{99991663, 20013}`. `99991668` is deliberately **not** in it: the
platform's error table names it for a **user** access token, which a
tenant-token refetch cannot fix.

A binary success body is never scanned as JSON — a downloaded image whose bytes
happen to spell a token error is data, not an envelope. A text endpoint is always
scanned, whatever content type it declares, because the acceptance criterion
does not condition recovery on a header.

## Consequences

- A create can be sent twice on the wire, and only when the first attempt was
  rejected at authorization — never after a failure that could have landed.
- A body read that fails **after** the status arrived stays
  `BridgeError::FeishuParse` (ambiguous, not retried), so the create rule still
  holds wherever the outcome is unknown.
- The retry is one request, not a loop; a surviving rejection is a genuine
  permanent failure.
- No single-flight: concurrent rejections may each refetch. Bounded (one per
  request, each still retries once), and the token cache had no single-flight
  before this decision either.
