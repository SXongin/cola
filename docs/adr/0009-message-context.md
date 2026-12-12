# Feishu message context: quote injection & image attachment

> **Amended by ADR-0131**: an inbound message is read once into an **Inbound
> View**, and the direct, quoted and forwarded paths only shape it. The
> Quoted Context stays **full text** (no compact form until cola keeps an
> inbound message ledger), a non-forward parent keeps the 2000-character cap,
> and a card view's placeholder image never attaches. The rules below that
> ADR-0131 does not restate still hold.

A reply to a Feishu message used to reach the model as bare text: `parent_id` was
parsed but dropped, so the model never knew which message it was answering, and
non-text messages leaked raw JSON (`{"image_key":"..."}`) into the prompt.

## Decision

- **Quoted Context**: when a message carries a Feishu `parent_id`, cola fetches
  that parent message (`GET /im/v1/messages/{id}?card_msg_content_type=raw_card_content`),
  extracts its text (mentions replaced with names), caps it at 2000 chars, and
  prepends `[引用消息]:\n{text}\n\n` to the prompt. Fetch is depth-1 and wrapped
  in a short timeout; any failure degrades silently to text-only (the pre-change
  behavior).
- **Image Attachment**: images are downloaded (`GET /im/v1/messages/{id}/resources/{key}?type=image`)
  and attached to the prompt as data-URL `file` parts
  (`{type:"file", mime, url:"data:<mime>;base64,..."}`) sent to
  `POST /session/{id}/message`. Covered: standalone `image` messages, images
  inside `post` (rich-text) messages, and the parent of a reply when it is an
  image. A model without vision support errors — accepted; the user switches
  model.
- **Placeholders**: non-text, non-card messages become `[图片]`/`[视频]`/`[语音]`/
  `[文件]`/`[表情]`/`[其他消息]` instead of leaking raw content JSON.
- **Feishu permissions**: no new scopes beyond the message ones cola already
  holds — reading a message by id and downloading its media both work with
  `im:message` alone (per Feishu's docs for 获取消息中的资源文件). Missing
  permission degrades the corresponding feature.

## Alternatives considered

- **Rely on session-history adjacency** (no fetch): the parent is usually already
  in the session's transcript, but the reply *relationship* is lost — the model
  cannot tell which earlier message the reply points to, and lobby-session
  switches / compactions drop the parent entirely.
- **Multi-level reply chains** (cc-connect traces up to 5): deferred. Deeper
  parents are almost always consecutive messages already present in session
  history; each extra level is another API call + latency for an edge case.
- **Temp-file file parts** (`file://` URIs): rejected. A data URL needs no temp
  file lifecycle or cleanup, survives server restarts, and matches how OpenCode
  itself encodes file parts.
- **Only standalone image messages**: rejected. Feishu delivers "screenshot +
  caption" from the composer as a single `post` message, so rich-text embedded
  images are the common case, not an edge case.

## Amendment (2026-10-13): the inbound attachment term generalizes

The **Image Attachment** concept above is now the image case of a broader
inbound **Prompt Attachment** — a platform file or image attached to a prompt.
A `file` message and a rich-text message's top-level `files[]` entries attach
their bytes too; only the mimes the server reads as model content are attached
(text files normalized to `text/plain`), and an unattachable file leaves a note
in the prompt instead of vanishing. See the ADR-0076 amendment of the same date
for the decision and the quoted-context budget change.

## Amendment (2026-12-12): a merged forward renders as a transcript (#1350)

A **Merged Forward** (`msg_type: merge_forward`) carries no readable content of
its own: `GET /im/v1/messages/{id}` answers with `data.items` = the root plus
every sub-message, linked by `upper_message_id`, and cola kept only `items[0]`.
Both quoting one and receiving one directly therefore read as `[合并转发]`.

- **One renderer, two paths.** `src/feishu/forward.rs` turns the rows into a
  transcript, used by the received path (a bounded 1.5 s `get_message` after
  admission) and by Quoted Context. A failed, slow or empty fetch leaves
  `[合并转发]`; the placeholder is decided before the caller's race, never by it.
- **Rendering.** `[MM-DD HH:MM] 名字: 首行` per row, continuation lines
  indented two spaces and a nested forward two more. Depth ≤ 2 — a deeper
  forward emits `[合并转发（更深，已省略）]`; ≤ 30 rows and ≤ 4000 characters
  across the tree, a cut row ends in `…`, and a cut tree ends with
  `（已截断，共 N 条）`. `create_time` renders in local time.
- **Sender labels.** The real name when `contact:user.base:readonly` answers —
  one lookup per distinct sender, in parallel, 500 ms total — otherwise a
  stable `成员 1`, `成员 2` by first appearance. `sender_type: "app"` renders
  `机器人` and consumes no member number. An open_id never reaches the prompt.
  A row's bot mention keeps its display name, exactly as a quoted message's
  does; resolving the bot id per forward would add a lookup.
- **Attachments** inside a forward are markers only — `[图片]`, `[文件: name]`
  — nothing inside is downloaded in this amendment.
- **Budgets.** The 2000-character quote cap moves from the caller into
  `quoted_source`, where it applies to a non-forward parent; a rendered
  forward keeps the renderer's own 4000-character tree cap.
