# Codex thread discovery and bounded follow notifications

**Relates**: ADR-0008, ADR-0017, ADR-0137. Issue #1441.

## Context

Codex threads created by ChatGPT Desktop or the Codex CLI share the same
app-server store as cola's frozen sessions, but Feishu could only find them by
typing `/switch <id|title>`. The Codex `thread/list` wire row also carries an
`originator` recorded at creation, which tells Desktop, CLI and cola threads
apart, while the existing neutral session-list row did not carry it. A user
wanting to bring a new external thread into Feishu had no notification or
one-click entry point; polling the whole store would violate the bounded recent
window established by ADR-0137.

## Decision

### Discovery fields and the `/sync` card

- The neutral session-list and single-session rows gain an optional
  `originator` field. Codex fills it from the thread's `originator` (falling
  back to a string `source` for older threads); OpenCode leaves it `None`.
  Timestamps normalize to milliseconds so the card can show last activity.
- `/sync` is a Codex-only command. Its card reuses the existing `/switch` card
  and its bounded recent-200 root query, scoped to the conversation's current
  project by default (the card's 全部 toggle widens it). Each row shows title,
  directory, short thread id, originator label when present (`Desktop`, `CLI`,
  `Cola`) and last activity; adopting a row uses the existing switch-card
  adoption path.
- `/sync`, `/sync follow` and `/sync off` are also indexed in `/help`.

### Durable follow baseline and the poller

- `/sync follow` toggles following for the conversation. Enabling records the
  current project directory and the ids in its bounded recent-200 root window
  as the baseline. The state is persisted per Feishu conversation in a versioned
  sidecar (`codex_sync_follows.json`) beside `sessions.json`, so following and
  the already-seen set survive a restart.
- The background poller runs only on an attached Codex client and only while a
  conversation is following. It re-reads the bounded recent-200 root window per
  followed directory, deduplicates repeated ids/pages and sends at most one
  notification card per new Desktop/CLI thread. Cola-created threads and
  unknown originators do not notify.
- Delivery is a two-phase durable claim: a new external id is written to the
  follow entry's `pending` set before the card is sent, then sent with a
  deterministic Feishu message `uuid` (≤50 chars) derived from the conversation
  and thread id, and only a confirmed response moves it from `pending` to
  `seen`. A crash before the send retries the pending claim; a crash after
  Feishu accepted the card but before the local confirmation retries the same
  uuid, which Feishu deduplicates for one hour, then confirms it. A failed send
  stays pending for the next poll.
- The notification card shows the same discovery fields and one 接管 button
  carrying the existing switch-card adopt action. Following never changes the
  Active Session: only an explicit click or `/switch <id>` adopts the thread.
  `/sync off` (or a second `/sync follow`) removes the follow and stops
  notifications.

## Consequences

- ADR-0017's rule that non-active external sessions are not followed stands:
  following only detects a new thread and offers to map it, never replays
  historical sessions or switches the Active Session silently.
- The latest bounded recent window is the only list read a follower performs;
  `/sync` uses the same query/card as `/switch`, so ADR-0137's window boundary,
  truncation and pagination behavior remain unchanged.
- The follow sidecar adds one small durable file per state directory. Its
  `version` follows ADR-0091: a missing, unreadable or corrupt file fails open
  as no follows, while an unsupported declared version refuses startup rather
  than being silently overwritten. The one-hour UUID dedupe window bounds
  exactly-once delivery across an immediate restart; notifications are reminder
  cards, not ledger entries, so a longer outage may re-offer a still-recent
  thread.
