# Known pitfalls — detail

`AGENTS.md` carries one line per trap and owns the slug list; this file
holds the mechanism, the evidence, and the symbol or ADR each rule is
pinned to. The heading is the slug, so a citation links to
`docs/agents/pitfalls.md#<slug>`.

## generations

Two OpenCode API generations are mounted: the unprefixed
routes are **V1** (`src/opencode/v1/`), `/api/...` is **V2**
(`src/opencode/v2/`). Older ADRs (0001/0007/0026) wrote `/api/*` for the
*other* generation — the prefix's meaning flipped upstream, so read them with
that in mind. A per-generation **strategy** owns its generation's routes, so a
call is generation-specific even where the path is shared, and the split is not
cosmetic: permissions are the bare global `GET /permission` +
`POST /permission/{id}/reply` on V1 (whose old per-session list returned empty,
which is why the list is global there) but location-scoped
`GET /api/permission/request?location[directory]=…` + session-scoped
`POST /api/session/{id}/permission/{requestID}/reply` on V2; and V1's
`switch_session_model` is deliberately a **no-op** — its model rides each
prompt — where V2's is durable. Check the generation before adding a route call.

## wire-shapes

OpenCode event JSON is camelCase (`callID`, `sessionID`,
`assistantMessageID`, `textID`, `reasoningID`), so serde structs need
`#[serde(rename = "...")]` — a missing rename silently nulls the field. Part
payloads carry **no `id`** (it is a database column, not serialised), so dedupe
text and reasoning on **content**: a poll-keyed dedupe never fires and the text
doubles.

## codex-request-ids

Codex's app-server numbers its **server-initiated**
requests per connection and restarts the counter on every reconnect, so the bare
wire id (`0`, `1`, …) does not identify a request across connections. The bridge
keys long-lived process state by the neutral request id — the double-click
guard, the poller's `seen` set, snapshot claims, persisted card surfaces — so a
reused id aliased a request an *earlier* connection had already answered: the
card's click was re-served as "already answered", and for an inline question
that replay was a completely empty ack (no card, no toast), so the option
button did nothing at all (#896; the sibling wedge of #893). The adapter mints
the neutral id with its connection's random tag (`n:0@3f9a1c2b`,
`Approvals::request_key`, `src/codex/approvals.rs`); never mint or hardcode a
bare id, and never make an "already handled" replay carry neither feedback.

## attach

**One store, many clients**: cola attaches to whatever
`opencode serve` is on the default store, whoever started it, and starts one of
its own only when `start_server` allows it (`auto` by default, `never` for
attach-only, ADR-0013). Never use a private data dir — it silently breaks that
sharing — and a mapped session that 404s is a leftover from another store,
recreated automatically. Discovery resolves each server process through
`sysinfo`: a classic `serve --port P` keeps its port in argv and its credentials
in the environment (`OPENCODE_SERVER_PASSWORD`, and `OPENCODE_SERVER_USERNAME`
on V1 only), while a V2 `serve --service` has no `--port` and is reached through
its registration file (`$XDG_STATE_HOME/opencode/service.json` — the server's
own state home, not cola's), always with the username `opencode`. The attach
forces `opencode` on V2 once the generation is classified, and the probe retries
once as `opencode` when the environment username answers inconclusively with a
reachable server — a foreground V2 server with a poisoned variable still
attaches (#763). Either way Basic auth needs **both** halves — the
server compares the username, so a missing or wrong one 401s even with a correct
password. (On OpenChamber's server the global SSE connection is ended every few
seconds — cosmetic; cola renders by polling.)

## ws-lifecycle

Feishu WS frames are binary protobuf (pbbp2), parsed by
hand in `src/feishu/pbbp2.rs`; answer "ping" frames with "pong" and keep a read
timeout, so a half-dead connection reconnects (`handle_connection`,
`src/feishu/ws.rs`). Also send your own keepalive ping and require a peer pong
within two intervals: inbound heartbeats alone only prove the server→client
path, while an ESTAB socket whose outbound half is blackholed otherwise wedges
forever. Feishu answers a ping only when it carries the endpoint URL's
`service_id` query value and encodes the required zero `SeqID`/`LogID` fields
(service 0 and omitted fields are silently ignored, so every connection would
fail the pong watchdog at the timeout). Do not re-dial on five-minute event
silence: an idle bot normally receives no events, and a healthy re-dial opens a
gap where Feishu replays messages past the stale cutoff (#1470). A one-hour
event-idle watchdog still replaces a socket whose subscription stopped
delivering while pongs answer (#1391). **Ack every event**:
a card callback needs its ack frame or Feishu shows "目标回调服务超时", and an
unacked event is re-delivered forever until the client is treated as dead and
stops receiving events at all (symptom: the bot goes silent while its TCP
connection still reads ESTAB). Message delivery is at-least-once, so
`im.message.receive_v1` is deduped on `header.event_id` and dropped when its
`create_time` is older than 5 minutes — both optional fields, so a payload
carrying neither passes through. Feishu retries an unacked event about 315s
after creation (observed; no client cursor controls it), so a missed event lands
past that cutoff; a replay whose `create_time` falls in a known reconnect gap's
five-minute recoverable tail is recovered instead of dropped. Every write on the receive
loop is queued to a spawned writer and bounded, so a blocked send surfaces as an
error and reconnects; per-chat ordered preprocessing workers with a bounded
queue keep a stalled mention lookup from letting a later message overtake it
while each delivery still runs on its own task; a stale replay is logged under
the message span and answered on Feishu with a bounded reply (unless it is a
system notice) rather than dropped silently.

## mentions

Feishu @mentions arrive as opaque `@_user_N` tokens, so a
prompt leaks `@_user_1` and the AI cannot see who was referenced unless they are
resolved: strip the bot's own mention (it needs `bot_open_id` from
`GET /open-apis/bot/v3/info`) and replace the rest with `@名字`
(`strip_mentions`, `src/feishu/message.rs`). Feishu also only pushes group
messages that @ the bot — a server-side permission, not fixable in cola.

## child-session-permissions

The `task` tool gives each subagent its own
child session, so its tool permissions and questions come back with a
`sessionID` that is not in cola's SessionStore → no chat mapping → the card is
silently dropped ("No reply target or chat"). Resolve the target by walking the
parent chain (`resolve_card_target`, `src/bridge/pollers.rs`), and carry the
owning `directory` on the card so the reply routes without the map
(`handle_card_action`, `src/bridge/request/flow.rs`).

## card-budgets

The per-surface budgets (`feishu/card/budget.rs`:
`CARD_ELEMENT`, `TIMELINE_ENTRY`, `TOOL_PANEL`, …) are **cola's own** budgets,
not Feishu limits, and the doc comment there holds the evidence. Every clip
goes through `feishu/card/clip.rs`, and a whole surface's budget lives in
`budget.rs`. A width that is NOT a whole surface — a picker row, a task
label, a receipt residue, a per-line field — stays its module's own constant,
wrapped at the call site as `SurfaceBudget::chars(…)`; never pass a bare
number to a clip. A tool panel deliberately exceeds 3000 chars, so its size
is not a bug and splitting it buys nothing.
**A markdown split must stay construct-aware** (#1096): Feishu parses each
card element on its own, so a fence or table crossing a budget goes through
`card::clip`'s markdown split (`sanitize::split_construct_aware` behind it;
element splits) or the timeline entry's `lead` plus `part_continuation_lead`
(card splits), which close the construct on one side and re-open it on the
other. A bare continuation renders code as prose
and turns the original closer into a new opener, swallowing the prose after
it. A fence resumes from its own opener line; a table that fits is moved
whole to the next element, and one that outgrows an element is fenced (a
repeated header would count as another table against the per-card cap).
A fence's own run — its opener, and the run that closes it — is clamped to
`sanitize::FENCE_RUN_CAP` **before any pass parses the text**:
`CardMarkdown::clean` and the splitter both, the cleaner after its list hoist.
The lead and the closer are the same run, so a fence wider than an element
can carry cannot be re-established, and cutting it away afterwards
contradicts the cleaner's code/prose decision and leaks raw `<` (#1305,
#1307, #1309). Never answer that with a per-chunk forfeit or escape rule;
bound the run instead. Only syntax is clamped — a wide run inside a code
block, an indented one, or one mid-line is content and keeps its ticks.

## card-repaints

Every card PATCH rebuilds `body.elements`, and a form
input's unsubmitted text lives only in the client, so **any** repaint wipes
what the Host is typing (issue #917). Two rules follow.

**The render pass writes nothing while the card renders an unanswered
free-text answer field** (`awaits_typed_answer`): content included, not just
the header's second, the ledger's rows/clock/entries and a panel's activity —
a pass can render a part, pause for its reads and resume after the form
landed, so its own "content" is a stale view. The pass must not **consume**
the read either (plan no entry, apply no ledger, spend no liveness read), or
every later read sees "no difference" and the fact never reaches a card. The
check, the apply and the build share ONE card-write-lock acquisition, and
block insertion takes that lock too (`Turn::add_question` /
`add_permission`), so "insert, then flush" is ordered against every write:
the form's own flush either lands first (the pass stands down having applied
nothing, and its content flushes once the freeze lifts) or after it. The
form's own writes (its arrival, a click's ack, the answer) and the
settlement are not the render pass and still land.

**A refused arrival is the one exception** (ADR-0114, issue #1103): a live
block is written by exactly one write — the flow's arrival flush — so a card
that renders its box and then never receives it has no control at all (a card
titled 「等待你的回答」 showing only the prose). A question block's insert
opens a 45 s retry window (`BLOCK_ARRIVAL_WINDOW`, `owe_block_arrival` /
`close_arrival_window` / `note_arrival_failure`, `src/bridge/turn/`), and
`awaits_typed_answer` is false while it is open — the freeze guards a box the
card **shows**, and this one is not there.

**The window is closed around every write that can carry the block** (before
the live PATCH and the continuation create), so a write that lands — or whose
outcome a cancellation swallows — leaves the freeze engaged over the box the
card may show; only a refusal that **proves** nothing was written re-opens it —
an allow-list (content rejection, frequency limit, business refusal, 4xx but
408), because a lost or unparseable response (`FeishuParse`) may still have
applied the PATCH. Expiry is reported once by the predicate that closes the
freeze, since no write runs afterwards.
A body that renders no tail (a finalized prefix, an intermediate slice) touches
neither. A card already guarding a sibling question's box opens no window (typed text outranks a second block),
and a second insert while the window is open joins it rather than re-opening
it. Feishu's frequency limit (`230020`/`230429`, a business code inside the
body) is typed `BridgeError::FeishuRateLimited` for exactly this reason — never
log it as a permanent refusal. That type is **not** made recoverable: the
keyless drain retry does not read this freeze. The queue never takes a
live-block arrival; it takes only a body that renders no tail — the
**ending's** own body, or a split's **finalized prefix** — which the flush
claims explicitly (`owe_rate_limited_write`, ADR-0115/0116, issues
#1201/#1208). A claim over a card that may still show a typed answer is
**parked**: owed, but withheld from the drain until the answer resolves
(`release_card_write`), so no retry repaints the box.

One user-initiated repaint is allowed while a box holds text: switching to
another question (ADR-0100). It is a form **submit**, so the text arrives with
it (keyed `custom_<i>`), the handler records it as that question's draft
before painting, and the repaint seeds the new box with `default_value` — the
one moment Feishu hands the text to the server at all. It writes through
`refresh_question_block`, never the render pass, so the freeze above cannot
swallow it. Typing and then tapping a **multi-select option** still loses the
text: a non-submit click carries no `form_value`.

**Every card write advances the render gate's signature cache** — the flush
does it (`advance_sent_signatures`, `src/bridge/turn/flush.rs`), and so must
an out-of-band write that restamps the header (`Turn::mark_header_shown` for
a click's ack, once the eager patches landed). The cache records what the card
last SHOWED, so a stale one makes the next render tick re-PATCH an identical
body — the "it refreshed by itself and ate my text" report. The render pass
never pre-advances it, so a suppressed or refused write still owes its PATCH.

**A PATCH issued inside a card-action handler is undone by that click's ack.**
Feishu restores the pre-click card when the callback response carries no
`card`, so a terminal replacement written only by `update_message` flashes for
~300 ms and then reverts to the live controls (the 「稍后」 form, #1254: the
PATCH lands, `update_message` returns success, no WARN, and the raw card is
the form again). A control-less replacement must ride the **ack**
(`CardActionResult.card`, which the reject/answer completions already use);
never PATCH the card the click landed on. A card the click did NOT land on may
be PATCHed, but only while the click's own answer claim is held (so a
concurrent answer there takes the replay path instead of settling under the
write) and with a short budget (`DEFER_OTHER_CARD_TIMEOUT_MS`) that leaves the
2 s ack room. A handler that misses the budget cannot repair the clicked card
afterwards — the late result is dropped (ADR-0038).

## card-inputs

A typed card input (`form` + `input`, the only free-text
component Feishu has) must sit at the card's **end**: the Android client
scrolls the **message's bottom** to the keyboard's top when an input takes
focus, so more than about half a screen of card below the box pushes it off
the top of the screen — the box is on screen but the caret and the typed text
are not. It is layout, not a repaint race (static, never-patched cards
reproduce it, and one box stays bad while its neighbours behave), and a
**folded** panel below the input costs only its header. Hence one open
question at a time (`question_elements`) — the reader picks which, and the
switch is a form **submit** so the open question's draft travels with it
(ADR-0100) — search forms after the rows and pager (`search_form` call
sites), and a folded tail beyond a Session Card's one-shot **read** (#917,
ADR-0100); a render-owned follow's seeded question still keeps its input at
the card's end.
One form per question block, at the body's top level: a `form` inside a
`collapsible_panel` is rejected (200621), a panel inside the form is legal.

## info-probe

The generation is probed with `GET /api/info`, and the
status alone cannot classify it: V1's web-UI catch-all serves `index.html` for
every unknown path, so V1 answers 200 `text/html`. The rule — 200 + V2's JSON
info envelope = V2; 200 `text/html` or 404 = V1; anything else, including 401,
503 and a transport error, = inconclusive — is `src/opencode/generation.rs`'s,
evidence included; `[opencode] generation` overrides it.

## shared-target

A `target/` shared between checkouts (a
`CARGO_TARGET_DIR` naming another checkout, or a worktree built with
`--target-dir` into one) bakes the **building** checkout into every artifact
that reads `env!(…)`. `target/debug/xtask` carried a worktree's
`CARGO_MANIFEST_DIR`, so `cargo xtask release` bumped that worktree and the
main checkout's commit failed with "nothing to commit" (cutting 0.12.3); the
same leak failed 18 repository-scanning tests after the worktree was removed
(#850). `repo_root()` (`xtask/src/main.rs`) now resolves at runtime — override
`COLA_REPO_ROOT`, else the checkout owning the running binary's `target/`,
else a walk up from cwd — so the compile-time path is only the last resort;
**a new `env!` path re-opens the hole**. Inspect a suspect binary with
`strings target/debug/<bin> | grep -o '/[^[:space:]]*<crate>'`.

