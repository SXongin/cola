# Bounded recent session cards and the expected-window boundary

**Amends**: ADR-0008, ADR-0022, ADR-0052. Spec #1429, issue #1437.

## Context

The `/switch` and `/dir` cards were the last user-facing surfaces that read the
whole shared session store through the 30 s cache. On a large store that walk is
up to the 100-page safety cap, and its warning-style `TRUNCATED_LIST_NOTICE`
conflated two different states: the expected newest-200 root-session browsing
window, and a genuinely incomplete read (a keyword search cut short by the
safety cap). The backend-neutral structural query (`SessionListQuery`:
`parent`, optional `directory`, optional newest-first `limit`) landed with
#1436; this ADR records the card behaviour built on it.

## Decision

### Two read modes

- **Bounded recent** — an unfiltered `/switch` card (empty keyword) and the
  `/dir` card read the newest 200 root sessions (`RootsOnly`, `limit=200`,
  newest-first); a directory-scoped `/switch` card adds `directory=<current>`
  and shows the newest 200 roots of that directory. Rows paginate locally six
  per page; no server cursor rides in a stateless card payload.
- **Explicit full-list search** — a non-empty `/switch` keyword reads the full
  list (no `limit`, still bounded by the backend safety cap), with the current
  directory filter when scoped, then applies `matches_keyword` locally (title ·
  directory · id, whitespace-token AND). ADR-0052's filter reset/clamp and
  truncated-miss hint stand. `/dir`'s keyword stays a local path filter over its
  bounded recent union, not a full-store search.
- **Exact ids** keep the single-session read path from #1436 (`/switch <id>`,
  `/attach`, `/topic --adopt`).

### The `truncated` contract and the two boundaries

`SessionList { sessions, truncated }` keeps one boolean whose contract is that
**the caller cannot assume the returned rows are complete** — page-cap cut-off,
limit cut-off, or the conservative `rows.len() == limit` case where the backend
cannot prove there is no next row. The card layer classifies the result into
`ListBoundary`:

- `Complete` — the read returned all matching rows;
- `RecentWindow` — a bounded recent query returned its full 200-row window
  (`truncated && rows == 200`): the expected browsing boundary, not an
  incomplete read;
- `Truncated` — a bounded recent query stopped short of its window, or any
  full-list keyword read was truncated by the safety cap: matches or sessions
  may lie outside the read range.

`ListBoundary::Truncated` alone renders the warning-style
`TRUNCATED_LIST_NOTICE` and turns a keyword miss into the “may be outside the
truncated list” hint. `ListBoundary::RecentWindow` renders neutral wording and
a last-page reminder (below).

### `/switch` card UI

An unfiltered capped `/switch` card shows neutral recent-window wording on every
page (`仅显示最近 200 个根会话 · 搜索可查找全部`), never the warning-style
top notice; the last page of the window adds
`已到最近 200 条 · 更早会话请用搜索或完整 ID`. A keyword `/switch` card whose
full-list read was truncated by the safety cap keeps `TRUNCATED_LIST_NOTICE` and
the truncated-miss wording.

### `/dir` card and Recent Directories

Recent Directories comes from the bounded recent-200 root window, unioned with
cola-mapped directories and the conversation's current directory in ADR-0052's
existing order (session-derived by last activity, mapped most-recently-mapped
first, current at the front only when absent). Keyword narrows the union
locally. A capped recent window uses neutral wording naming the window and the
escape hatches (`📁 浏览目录`, `/dir <path>`) instead of the warning-style top
notice, plus a last-page hint when the directory list reaches the window edge.
An old unmapped directory with no session in the window is no longer listed;
that is accepted, with the Directory Browser and `/dir <path>` remaining the
escape hatches. Old mapped directories still survive through `sessions.json`.

## Consequences

- Unfiltered `/switch` and `/dir` reads are bounded to 200 roots; the explicit
  `/switch` card search remains the lossless find-any-root-session path within
  the safety cap, and exact ids resolve by single-session read.
- ADR-0008's discovery reads now use the neutral structural query and the two
  read modes; ADR-0022's switch-card default/search keeps its scope rules under
  the bounded recent window and full-list keyword search; ADR-0052's union,
  pagination and filter preservation stand over the bounded recent source.
- The `truncated` boolean is the backend seam; the UI distinction is a card
  layer classification, so every backend (V1, V2, Codex) keeps identical
  wording and never presents an expected window limit as a warning.
- No server cursor, persisted history or new card state is added.
