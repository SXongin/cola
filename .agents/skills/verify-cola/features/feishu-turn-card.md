# Feishu turn card

A Host sends a message in a Feishu chat and watches cola drive the configured
Agent Client on one live card: turn text streams, permission and question
controls appear, and Host commands read files, show diffs, and manage the
session. This is the primary user-facing surface and is Tier 2: it needs a real
test Feishu app/chat, an Agent runtime, and a host adapter that can observe and
act on the Feishu client.

## Sub-features

- `turn-create-session` sends a DM that creates a session and starts a live card.
- `turn-stream-card` shows streamed text and the settled turn state.
- `permission-card` shows a real permission request and proves the button's
  decision reaches the runtime.
- `question-card` shows a pending question and proves the reply is delivered.
- `host-commands` covers `/status`, `/cat`, `/diff`, `/run`, and `/new` on the
  isolated session.
- `continue-card` proves the Continue/stop control or a follow-up message acts
  on the same session.

## How to get to it (user POV)

- Send a normal message to the bot in a private chat (or a Feishu topic) to
  create or continue the session.
- Click a button on the live card or a permission/question card.
- Send `/new`, `/status`, `/cat <path>`, `/diff`, or `/run <command>` in the
  chat.
- Click Continue or send another message after a turn settles.

## Driving it with verify-cola

Preconditions (Tier 2):

- Dedicated test app and test Host, isolated `RUN_DIR`, `HOME`, and XDG trees,
  and an isolated `--config "$RUN_DIR/cola.toml"` with a test workspace
  directory. Never use the user's real Feishu conversation, session store, or
  app.
- A configured Agent Client (OpenCode V1/V2, Codex, or an explicit `kind =
  "acp"` ACP Agent command) whose binary and runtime are available to the
  isolated instance; run `cola doctor --no-turn-check --json` first and record
  its preflight.
- A host adapter that can observe and interact with the Feishu client
  (desktop/browser UI or an equal user-facing surface) plus a way to verify the
  underlying workspace side effect. If no adapter is available, record the
  feature `unavailable`; do not synthesize card screenshots or mark it passed.
- A clean, small test workspace containing a known file and a known dirty diff
  so `/cat` and `/diff` have deterministic subjects.

- **Launch the isolated bridge.** Start
  `"$BIN" --config "$RUN_DIR/cola.toml" --log-file "$RUN_DIR/cola.log"` in the
  background, save its PID, and wait for the isolated `status --json` to report
  `config_ok: true` and a running instance. Capture the startup log excerpt.
- **Create and stream a turn.** Through the Feishu client adapter, send a
  harmless prompt such as `reply with the single word ready`. Observe a live
  card appears in that chat, streams or updates to a settled result, and the
  isolated log records the session id. Capture before/streaming/settled
  screenshots or snapshots that show the chat identity and card content.
- **Permission control.** Ask the turn to perform an action that triggers a real
  permission request (choose a test command whose approval gate is visible).
  Observe the permission card, click its allow/deny control through the
  adapter, and verify the runtime outcome and a log/state side effect match the
  chosen button. Capture the card and result evidence.
- **Question control.** Trigger a question/elicitation path with a test prompt
  and answer it from the card; verify the answer reaches the runtime and no
  reply is injected into a different session.
- **Host commands.** In the same test chat run `/status`, then
  `/cat <test-file>`, `/diff`, and `/run <known-command>`. Observe each reply
  or card names the isolated session/workspace, `/cat` shows the file bytes,
  `/diff` emits the expected review artifact, and `/run` reports the command's
  actual output. Capture the commands and resulting cards plus the workspace
  side effect.
- **Cleanup proof.** Stop the saved PID only, close/remove the test chat
  artifacts you created if required, and confirm screenshots, logs, and saved
  output remain in `$EVIDENCE`.

## Gotchas

- Only the Host in the Access List may act; an unclaimed or wrong-user chat is
  refused. Keep the test Host identity explicit and do not use a real user's
  personal chat.
- The live card is patched in place; wait for the settled state or a specific
  status, not a fixed sleep. Some cards are replaced by a control-less ack, not
  a PATCH.
- Card repaints wipe unsubmitted form input; capture the form state before a
  click and do not expect typed text to survive a rebuild.
- `/cat` and `/diff` read the Host's filesystem and can expose real data; use a
  dedicated test workspace and redact any paths or content in shared evidence.
- `/diff` sends a self-contained HTML File Message, and an empty diff sends no
  file; confirm the test workspace has a known change before asserting it.
- Real Feishu rate limits, permission prompts, and network latency can make
  repeated clicks race; use the adapter's user-facing wait/observation instead
  of coordinate or process-name shortcuts.
- Never kill by process name or port. Save the PID started by this run and
  stop only that PID; preserve `$EVIDENCE` across cleanup.
