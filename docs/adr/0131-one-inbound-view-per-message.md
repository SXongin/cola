# One Inbound View per message, and three paths that only shape it

> **Amended 2026-12-13 (#1358)**: §6's `[卡片]` label takes its own line when a
> card view's prose itself opens a fenced block.

> **Amends ADR-0009** (Quoted Context's rendering, its placeholder vocabulary,
> and the image-attachment rule) and **ADR-0076's 2026-10-13 inbound amendment**
> (the per-path attachment policy). The merged-forward transcript's format is
> unchanged except where §4.3–§4.5 says otherwise.
>
> Issues: #1358 (the spec), #1355, #1357, #1359, #1360, and the deferred
> #1362–#1366.

## Context

Four owners decide, independently, what a Feishu message contributes to a
prompt:

- `feishu::message::message_text` — the body;
- `feishu::message::extract_image_keys` / `extract_file_refs` — the refs;
- `feishu::message::needs_rendered_view` — whether a card view is needed;
- `feishu::forward::item_body` — a forward row's body.

Three call sites compose them differently: `feishu::ws::deliver_message`
(direct), `feishu::message::quoted_source` (quoted), and
`feishu::forward::render_rows` (a forward child). The differences are not
deliberate policy; they are drift:

- A `post` child **inside a forward** loses its image: `item_body` calls
  `message_text` and never consults `extract_image_keys`, so a screenshot with a
  caption reads as the caption alone. A card child's view images are dropped the
  same way (`resolve_cards` keeps only prose).
- A `post` child with a caption and a `files[]` entry loses the file marker:
  `message_text` returns the caption before it looks at the files. Inside a
  forward nothing downloads, so the file disappears entirely.
- `needs_rendered_view` uses the placeholder string `[其他消息]` as a control-flow
  sentinel: whether a card needs a second read is decided by comparing rendered
  text, not by the payload's shape.
- `IncomingMessage` carries no `msg_type`, so `ws.rs` computes two booleans
  (`merged_forward`, `unreadable_card`) before the spawn and `deliver_message`
  re-derives the behaviour from them.
- `quoted_view` does not walk a card's native `table` element (its `rows` key);
  cola's own cards render tables as markdown prose and are unaffected, but a
  third-party card's table vanishes.
- `quoted_source` and `render_forward` pass `""` as the bot's open_id to
  `strip_mentions`, while the receive path passes the real id: a bot mention in a
  quote or a forward keeps its name instead of being dropped.
- A directly forwarded Card JSON 2.0 message carries a legacy 1.0 fallback copy
  in its raw content — a title, an upgrade-placeholder image and
  「请升级至最新版本客户端，以查看内容」. The prose now comes from the rendered view
  (#1353), but `extract_image_keys` still attaches the placeholder illustration
  (#1355).

Every new `msg_type` or card shape re-opens the same question in three places.
The spec's answer is one model, not forty-two rules.

## Decision

### 1. One `InboundView` per message, path-independent

`feishu::inbound` defines one value:

```
InboundView {
    kind: MessageKind,      // exhaustive; Unknown is a variant
    origin: Origin,         // Typed | RichText | InlineCard | CardView | Forward | Media | Placeholder | Ignored
    blocks: Vec<Block>,     // Prose | Code | Marker | Rule | Reply
    images: Vec<ImageRef>,  // image_key + where it came from
    files: Vec<FileRef>,    // key + display name + folder
}
```

`read_payload(msg_type, content) -> InboundView` is pure: it parses the payload
shape and decides what the message contributes, including whether a rendered
card view or a forward tree is still needed (`Origin::CardView` /
`Origin::Forward`). `hydrate(feishu, view, message_id, …, deadline)` fills that
in with bounded reads. `render(view, path)` turns the hydrated view into prompt
text for one of three paths.

The card element reader stays `feishu::card::quote::quoted_view`; the forward
tree, roster and truncation stay `feishu::forward`. `inbound` composes them, and
no caller re-parses a payload.

`IncomingMessage` carries the view alongside its `text`: `text` is the
pre-hydration render the access gate reads (`/claim <code>` is a text prefix),
and `deliver_message` replaces it with the hydrated `render(Direct)` before the
bridge's handler sees the message. The two booleans (`merged_forward`,
`unreadable_card`) disappear; the view's origin is the fact.

### 2. Three paths, one policy each

`Path` is an enum with exactly three variants:

- **`Direct`** — the message the user sent. No text cap (the platform's own body
  limit is the boundary); a merged forward's tree keeps its own caps. Card views
  and forward trees hydrate after admission; attachments download after
  admission.
- **`Quoted`** — the parent of a reply, prepended as `[引用消息]:\n{body}\n\n`.
  Text cap 2000 characters for a non-forward parent; a forward keeps its 4000.
  The whole fetch (message + view + forward) shares a 1500 ms outer budget, of
  which the renderer's own reads may spend 1400 ms; a card view inside it is
  capped at 500 ms. Attachments download **outside** that budget, as they do
  today.
- **`ForwardRow`** — one row of a merged-forward transcript. **No downloads**:
  every image/file contributes a marker only. The row is
  `[MM-DD HH:MM] 名字: 首行`, continuation lines indented two spaces per depth; a
  nested forward's body starts with `[合并转发]` and past depth 2 reads
  `[合并转发（更深，已省略）]`. The root transcript carries `[合并转发]` on its own
  first line and a count footer on its last.

The path decides attachments, labels, caps and failure text. It never decides
what the message *is* — that is the view's job.

### 3. Reading rules

One `MessageKind` variant per Feishu `msg_type` the spec names, plus `Unknown`,
matched exhaustively:

- **`text`** — `{"text": …}`. Mentions are replaced at render time (the bot's own
  mention dropped when the caller knows its open_id; a quote or a forward does
  not pay a second lookup, as today).
- **`post`** — the `content_v2` array when present, else `content` (never both,
  so no text or image is counted twice); the top-level `title` first as its own
  line, then one line per outer paragraph; an `a` element is `[text](href)`; an
  `at` keeps its placeholder for mention replacement; an `img` is `[图片]` and a
  ref; a `media` is `[视频]`; an `emotion` is `[表情]`; an `hr` is `---`; a
  `code_block` becomes a fenced block with its language; an `md` block is passed
  through verbatim (it already carries CommonMark/GFM, including fences); the
  top-level `files[]` entries append `[文件: name]`, one per line.
- **`image`** — `[图片]` and one image ref.
- **`file`** — `[文件: name]` and one file ref (a folder entry is a ref with
  `folder: true`, reported as unsupported by the downloader).
- **`audio`** — `[语音]`; no ref (the server cannot read the bytes).
- **`media` / `video`** — `[视频]`; no ref (a `media` cover is not the content).
- **`sticker`** — `[表情]`.
- **`share_chat` / `share_user`** — `[分享]`, or `[分享: 名字]` when a bounded
  name lookup answers (#1366): the payload's `chat_id` / `user_id` names the
  chat or user, one 500 ms read, and a failed, slow or empty answer keeps the
  bare marker. The id is never rendered.
- **`merge_forward`** — no body of its own; `hydrate` renders the `data.items`
  tree. A failed, slow or empty tree keeps `[合并转发]`.
- **`interactive`** — three shapes:
  - raw `content` / `content_v2` (the client's inline card wrapper, which carries
    the user's typed text) reads as an inline body, `Origin::InlineCard`, **no**
    `[卡片]` label;
  - a CardKit wrapper (`{"json_card": …}`) or a raw 1.0 `elements` payload needs
    the rendered view: `Origin::CardView`, body = the view's prose prefixed
    `[卡片] `, refs = the view's `img_key`s (plus the raw keys under §5);
  - a view that fails, times out or has no prose keeps `[其他消息]`, with no
    `[卡片]` label.
- **`system`** — `Ignored`: the event is not delivered to the prompt at all (a
  divider notice is not a user message; today it becomes `[其他消息]` and triggers
  a reply).
- **`Unknown`** — `[其他消息]`; never silently dropped.

The pure reader never compares rendered strings to decide behaviour; the shape
(`json_card`, `content_v2`, a forward's `items`) is the fact.

### 4. Structural rules

**4.1 Body blocks.** Prose blocks join with `\n` (one line per paragraph). A
`Code` block is fenced with a run of backticks longer than any run inside it
(minimum three) and carries its language on the opener. A `md` block is
verbatim. Two adjacent blocks can never glue a closing fence to an opening one
(the six-backtick defect); an attachment's marker keeps its position in the body
even when the path also attaches the bytes.

**4.2 Card body.** The existing `quoted_view` rules: the 2.0 `body` (or a 1.0
top-level card), header excluded, controls excluded, folded panels skipped
unless the card has no unfolded prose or image, images become `[图片]` plus an
`img_key`. A native `table` element is **not read** in this decision (a
third-party-only shape; cola's tables are markdown and already read) — see the
gap ticket.

**4.3 Forward rows.** `[MM-DD HH:MM] 名字: 首行`, continuation lines indented two
spaces per depth. A fenced block inside a row is hoisted to column 0 (opener,
content and closer), then the row's continuation indent resumes — the same
construct-aware rule the card renderer uses, so a depth-2 indent cannot turn a
fence into an indented code block. A row's reply marker comes from §4.4 and
counts toward the transcript's caps.

**4.4 A reply inside a forward (#1360).** `FetchedItem` gains `parent_id` (the
API carries it; only `upper_message_id` is parsed today). When a row's
`parent_id` names another row in the same fetched tree, one compact line is
emitted before its body:

```
↪ 回复 [MM-DD HH:MM] 名字: <parent's first rendered line>
```

The parent's name comes from the same `Roster`; the parent's first line is its
rendered body, never raw JSON. A parent outside the set emits **no** marker and
triggers **no** extra read (the reply body still renders). The marker counts
toward the 30-row and 4000-character caps.

**4.5 Forward header and footer.** A message-level forward begins with
`[合并转发]` on its own line and ends with `（共 N 条）`, or
`（已截断，共 N 条）` when the caps cut it. A nested forward opened as a forward
row does not repeat the footer; its first body line is `[合并转发]`, and past
depth 2 it is `[合并转发（更深，已省略）]`. An empty or failed tree keeps
`[合并转发]` and adds no header/footer.

### 5. Attachment rules

**5.1 Markers are structure; bytes are the path's decision.** Every image and
file contributes its marker to the body on every path. `Direct` and `Quoted`
additionally download and attach the refs; `ForwardRow` never does. This fixes
the forward's lost `[图片]`/`[文件: name]` without making a forward download
unbounded media.

**5.2 A view's images govern the card.** When a rendered card view answers, its
`img_key`s are the card's images. The raw legacy fallback's upgrade-placeholder
image is **decoration**, never a ref: a raw payload whose text carries
「请升级至最新版本客户端」 contributes no raw image key. A real 1.0 raw image (no
fallback text) still contributes its key; the view's keys join it, deduplicated
by key. The guard adds no read — it filters refs the message already carried
(#1355).

**5.3 Mime, size and failure are unchanged.** Only the server-readable mimes
attach (ADR-0076); the 20MB decoded cap is checked per file; an unsupported,
oversize or failed ref appends `未附带：…` and one short reply. Downloads run
after `admit`, so a denied sender's bytes are never fetched (ADR-0035).

### 6. Labels

| Shape | Marker |
|---|---|
| Rendered card view | `[卡片] ` at the body's start |
| Inline client card (`content`/`content_v2`) | none — the user typed the text |
| Merged forward | `[合并转发]` first line; count footer |
| Nested forward past depth | `[合并转发（更深，已省略）]` |
| Share | `[分享]`; `[分享: 名字]` when the lookup lands |
| Image / file / media | `[图片]`, `[文件: name]`, `[视频]`, `[语音]`, `[表情]` |
| Unknown | `[其他消息]` |

`text`, `post`, `audio` and inline cards carry no type prefix: their existing
markers are the structure. No label is emitted for a message that contributes
nothing.

### 7. Budgets

| Path | Text cap | Reads | Failure |
|---|---|---|---|
| Direct | none (platform body limit); a forward tree is 4000 chars / 30 rows / depth 2 | card view 500 ms; forward fetch 1500 ms; sender/share names 500 ms; downloads 10 s image / 30 s file, 20 MB each | per-type placeholder |
| Quoted | 2000 chars (non-forward); a forward keeps 4000 | 1500 ms outer, 1400 ms inner (every read, a share name included), a card view 500 ms; downloads outside the outer budget | quote text omitted; placeholder stands |
| ForwardRow | whole tree 4000 chars / 30 rows / depth 2 | sender/share names 500 ms total; one card view per unreadable child, 500 ms each, in parallel | `成员 N`; per-type placeholder |

Each number has one symbol; the implementation ticket names the literals that
are anonymous today:

- `QUOTE_TEXT_CAP` = 2000 (`QUOTED_TEXT_CAP` today);
- `FORWARD_TEXT_CAP` = 4000, `FORWARD_MAX_ITEMS` = 30, `FORWARD_MAX_DEPTH` = 2
  (`forward.rs`'s private `MAX_CHARS` / `MAX_ITEMS` / `MAX_DEPTH`);
- `CARD_VIEW_BUDGET` = 500 ms;
- `QUOTE_INNER_BUDGET` = 1400 ms (`QUOTED_SOURCE_BUDGET`);
- `QUOTE_TOTAL_BUDGET` = 1500 ms (today a literal in `submit_prompt`);
- `FORWARD_FETCH_BUDGET` = 1500 ms;
- `NAME_LOOKUP_BUDGET` = 500 ms (`feishu::inbound`, shared by the forward roster
  and a share target);
- `IMAGE_DOWNLOAD_TIMEOUT` = 10 s, `FILE_DOWNLOAD_TIMEOUT` = 30 s (today
  literals in the client);
- `MAX_ATTACHMENT_BYTES` = 20 MB (`bridge::handler`).

The invariant is `QUOTE_INNER_BUDGET < QUOTE_TOTAL_BUDGET`; a read that would
cross the inner budget degrades to its placeholder rather than letting the outer
race drop the quote.

### 8. Quoted Context stays full text (#1358 question 7)

A reply prepends the parent's **full** rendered body, not a compact reference.
Cola has no per-session ledger of inbound Feishu message ids: `WaitsHandle`'s
`inbound` is a 120-second routing claim, and the transcript's user messages carry
cola's `msg_cola_*` ids, not Feishu's `om_*`. "The parent is already in history"
can therefore only be guessed from text, which this spec forbids.

A compact form is a future ticket, not a hidden mode. It becomes decidable only
when cola records, per Session, (a) each admitted Feishu message id and its
rendered body, and (b) a compaction/session-switch/fork boundary that says which
side of history the parent is on. The compact form would be a sender + timestamp
+ first line, with the full body as the fallback; it must not be added before
that ledger exists.

### 9. The matrix is executable

`MessageKind` is an exhaustive match, so a new `msg_type` cannot be silently
folded into `Unknown` without editing the reader. `feishu::inbound::matrix` is
one table-driven test module: one case per matrix cell, named
`<kind>_<path>`, asserting the exact rendered body and refs. The ADR's matrix
names those cases; a behaviour change flips one case, and the ADR must change
with it. The structural sub-shapes (`post` blocks, card panels, the legacy
fallback, the reply marker) each get their own named cases.

The implementation sequence is deliberate: the first two tickets are
**behaviour-preserving** (the old strings stay green), and the visible fixes land
in their own tickets by flipping cells. This keeps the refactor and the
behaviour change reviewable apart.

## Matrix

Legend: **正** = body blocks; **标** = markers in the body; **附** = attachment
refs downloaded on that path; **不读** = not delivered to the prompt. Every cell
names its fixture under `feishu::inbound::matrix`; the reader branch is the row's
`read_<kind>` in `feishu::inbound::content`.

### A. What one message contributes (path-independent)

| Kind | Body | Refs | Read? |
|---|---|---|---|
| `text` | prose | none | yes |
| `post` | title + paragraph lines + code/md blocks + markers; `files[]` appends `[文件: name]` | images (`img`), files (`files[]`) | yes |
| `image` | `[图片]` | one image | yes |
| `file` | `[文件: name]` | one file | yes |
| `audio` | `[语音]` | none | yes |
| `media` | `[视频]` | none | yes |
| `video` | `[视频]` | none | yes |
| `sticker` | `[表情]` | none | yes |
| `share_chat` | `[分享]` or `[分享: 名字]` (hydrated) | none | yes |
| `share_user` | `[分享]` or `[分享: 名字]` (hydrated) | none | yes |
| `merge_forward` | transcript (hydrated) | none (markers only) | yes |
| `interactive` | inline body, or `[卡片] ` + view prose, or `[其他消息]` | inline/raw keys, or view keys | yes |
| `system` | — | none | **no** |
| `Unknown` | `[其他消息]` | none | yes |

### B. What a path does

| Path | Prefix | Cap | Attachments | Failure |
|---|---|---|---|---|
| `Direct` | none | none (forward tree 4000/30/2) | download + attach after `admit` | per-type placeholder |
| `Quoted` | `[引用消息]:\n` | 2000 (forward 4000) | download + attach outside the text budget | quote omitted |
| `ForwardRow` | `[stamp] label: ` | tree 4000/30/2 | **none**; markers only | `成员 N` / placeholder |

### C. The 42 cells

| Kind | Direct | Quoted | ForwardRow |
|---|---|---|---|
| `text` | 正 · `text_direct` | 正 · `text_quoted` | 正 · `text_row` |
| `post` | 正+标+附 · `post_direct` | 正+标+附 · `post_quoted` | 正+标 · `post_row` |
| `image` | 标+附 · `image_direct` | 标+附 · `image_quoted` | 标 · `image_row` |
| `file` | 标+附 · `file_direct` | 标+附 · `file_quoted` | 标 · `file_row` |
| `audio` | 标 · `audio_direct` | 标 · `audio_quoted` | 标 · `audio_row` |
| `media` | 标 · `media_direct` | 标 · `media_quoted` | 标 · `media_row` |
| `video` | 标 · `video_direct` | 标 · `video_quoted` | 标 · `video_row` |
| `sticker` | 标 · `sticker_direct` | 标 · `sticker_quoted` | 标 · `sticker_row` |
| `share_chat` | 标 · `share_chat_direct` | 标 · `share_chat_quoted` | 标 · `share_chat_row` |
| `share_user` | 标 · `share_user_direct` | 标 · `share_user_quoted` | 标 · `share_user_row` |
| `merge_forward` | 正+标 · `merge_forward_direct` | 正+标 · `merge_forward_quoted` | 正+标 (nested; deeper at depth 2) · `merge_forward_row` |
| `interactive` | 正/标+附 · `interactive_inline_direct`, `interactive_view_direct`, `interactive_legacy_direct` | 正/标+附 · `interactive_inline_quoted`, `interactive_view_quoted`, `interactive_legacy_quoted` | 正/标 · `interactive_inline_row`, `interactive_view_row`, `interactive_legacy_row` |
| `system` | 不读 · `system_direct` | 不读 · `system_quoted` | 不读 · `system_row` |
| `Unknown` | 标 · `unknown_direct` | 标 · `unknown_quoted` | 标 · `unknown_row` |

The three `interactive` sub-shapes are the reader's own cases (inline wrapper,
rendered view, legacy fallback); the matrix cell names all three rather than
pretending one fixture covers them.

## Gap → ticket

| Gap | Cell / rule | Ticket |
|---|---|---|
| Legacy fallback image attached (#1355) | `interactive_legacy_*`; §5.2 | #1355 |
| Card has no type marker (#1357) | `interactive_view_*`; §6 | #1357 |
| `post` paragraphs / fences / title / links (#1359) | `read_post`; §3, §4.1 | #1359 |
| A reply inside a forward (#1360) | §4.4; `FetchedItem.parent_id` | #1360 |
| Forward `post` image/file markers lost | `post_row`; §5.1 | #1364 / #1365 |
| `IncomingMessage` bools / placeholder sentinel | §1, §9 | #1364 / #1365 |
| Mention bot id inconsistent on quote/forward | §3 (`text`) | #1365 (documented; no new read) |
| Native card `table` not read | §4.2 | #1363 |
| Share name absent (#1351 item 1) | §3 (`share_*`) | #1366 |
| Compact Quoted Context | §8 | #1362 |
| Attachments inside a forward (#1351 item 3; item 4 was #1302/#1353) | §5.1 | closed by this ADR |

## Alternatives considered

- **Per-type extractors at the three call sites.** Rejected: that is the current
  state, and it is exactly what drifted (forward images, forward files, the
  sentinel).
- **A 42-rule matrix in prose.** Rejected: forty-two independent statements
  duplicate the reader and the path policy; the matrix is a table test over one
  reader and three policies.
- **Attach everything inside a forward.** Rejected: a 30-row forward can carry
  dozens of refs, each with a 10 s / 30 s download, and a quoted forward would
  spend the text's 1.5 s window on bytes. Markers are structure; the user can
  quote a single message when the bytes matter.
- **Compact Quoted Context now.** Rejected: no inbound ledger, and text matching
  is guessing (§8).
- **Prefix every `msg_type`.** Rejected: `[文本]`/`[富文本]` duplicate the body,
  and the existing per-shape markers already say what the non-text shapes are.
- **Read native card tables now.** Deferred: cola's own cards use markdown
  tables (already read); a native `table` needs a new walker and long-table
  truncation for a third-party-only shape.
- **Deliver `system` messages.** Rejected: a divider notice is not user content
  and today it triggers a reply.

## Consequences

- The prompt body gains markers that used to be implicit: a captioned `post`
  now shows `[图片]`/`[文件: name]`, and a forward child keeps them. The model
  sees structure it previously had to infer (or never saw); token counts rise
  slightly.
- A `system` message no longer produces a prompt or a reply.
- `needs_rendered_view` and the two booleans disappear; the payload shape decides
  the view read, and a new `msg_type` fails to compile until its row is written.
- The refactor tickets are behaviour-preserving; every user-visible change is a
  named cell flipped by its own ticket.
- The matrix test is the ratchet: an ADR change without a fixture change (or the
  reverse) is a review finding.
- A forward still never downloads; the "quote the single message" escape hatch is
  the answer to a forward full of screenshots, as ADR-0009's amendment already
  argued.

## Domain note

**Inbound View** enters the glossary: one inbound message's path-independent
prompt contribution — its body blocks, markers, attachment refs and origin. A
**Quoted Context** is the view rendered through the `Quoted` path; a **Prompt
Attachment** is the bytes the `Direct`/`Quoted` path downloads for its refs; a
**Merged Forward** is a `MessageKind` whose view is a transcript. The term is not
"rendered message": rendering is the path's job, and the view is what remains
true across paths.

## Out of scope

- Rendering cards for the Feishu client (#1261 / #1262 / #1263).
- The outbound direction (cards, File Messages, completion notices) and the TUI.
- Audio/video transcription, OCR, and previews.
- Multi-level reply chains beyond the depth-1 Quoted Context (ADR-0009).
- Naming a card header title or a share name in the body (the latter is #1351
  item 1, deferred).
- The compact Quoted Context and the inbound ledger it needs (§8).

## Amendment

A rendered card view whose prose itself opens a fenced block is the one
exception: the label takes its own line (`[卡片]`, then the fence at column 0)
because a mid-line opener stops being a fence and its closer would open a stray
block (§4.3). It governs §3's and §A's summaries of the label wherever their
wording says the prose is prefixed.

§3's `interactive` bullet names three shapes; the reader has a fourth. An
inline `content`/`content_v2` wrapper with no readable text and no `files[]` is
`Origin::CardView`, preserving the earlier `needs_rendered_view` view request.

§5.2's placeholder filter matches the legacy fallback's fixed sentence exactly
against its *only* non-empty element text (the recorded copy and its comma-less
variant); a text that continues into the card's own prose keeps its image.

§5.2's raw-image rule is structural: a served view carrying `"schema": "2.0"`
means the raw payload was the fallback, so its payload keys are decoration and
are dropped before the view's `img_key`s fold in. A view without a schema is a
1.0 card's view, so the payload's own keys are the card's images and stay. The
fixed-sentence guard remains for a view that fails or times out.
