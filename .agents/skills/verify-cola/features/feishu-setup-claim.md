# Feishu setup and Host claim

A user binds cola to a Feishu custom app through Device Flow, reads back whether
the app is ready, and claims the machine's Host identity from a private chat.
This is a Tier 2 path: it needs a real Feishu test app and a browser/desktop or
TTY path supplied by the host profile.

## Sub-features

- `setup-create-app` creates a test app from the Device Flow landing page.
- `setup-update-existing` updates an existing app's missing manifest items.
- `setup-readiness` reports Feishu and local Agent readiness without starting a
  service or spending provider tokens.
- `setup-claim` confirms the scanning user as Host or leaves the instance
  unclaimed.
- `claim-reset` returns the Access List to unclaimed and reissues a fresh claim
  code.

## How to get to it (user POV)

- Run `cola setup` in an interactive terminal and open the verification link or
  scan the QR code in Feishu.
- Run `cola setup --json` for scripted binding/readiness output (progress goes
  to stderr).
- Run `cola claim reset` on the machine, then send `/claim <code>` from a
  private chat with the bot.
- Run `cola doctor` or `cola doctor --json` to read back scopes, grants, events,
  callbacks, publish state, and the local Agent preflight.

## Driving it with verify-cola

Preconditions (Tier 2):

- A dedicated Feishu test app/tenant and test user; never use the user's
  personal app or `~/.cola/cola.toml`.
- A host adapter that can open the Device Flow page in a browser and observe
  the confirmation, or a real TTY session as described by the user's global host
  profile. Check the adapter's health before starting; otherwise mark this
  feature `unavailable`.
- Isolated `RUN_DIR`, `HOME`, and XDG trees; use
  `--config "$RUN_DIR/cola.toml"` and a log file under `RUN_DIR`.
- A clean repo/binary at the commit under test.

- **Bind a test app.** Run
  `"$BIN" --config "$RUN_DIR/cola.toml" --log-file "$RUN_DIR/cola.log" setup --json > "$EVIDENCE/setup.json" 2> "$EVIDENCE/setup.err"`.
  Complete the verification page through the browser/desktop adapter or TTY.
  Observe exit code `0`, a JSON object containing separate Feishu-ready and
  local-Agent-ready verdicts, and that `$RUN_DIR/cola.toml` was written with
  mode `0600` and contains `app_id`/`app_secret`. Capture a sanitized
  screenshot of the confirmation page and the JSON output; redact the secret.
- **Read back readiness.** Run
  `"$BIN" --config "$RUN_DIR/cola.toml" doctor --no-turn-check --json > "$EVIDENCE/setup-doctor.json"`.
  Observe the Feishu checks and local Agent checks match the setup report; a
  pending enterprise approval is a warning (`待审批`), not a failure.
- **Claim or stay unclaimed.** On a non-TTY run observe the instance remains
  unclaimed and `cola setup --json` does not write a Host. On an interactive
  run, confirm the scanning user as Host only if the test account is the
  intended Host; otherwise decline and record that outcome. When unclaimed,
  read the claim code from the isolated startup log, send `/claim <code>` from
  the test user's private chat, and verify the Access List file records the
  test Host.
- **Reset claim.** Run
  `"$BIN" --config "$RUN_DIR/cola.toml" claim reset --yes > "$EVIDENCE/claim-reset.txt" 2>&1`.
  Observe exit code `0`; the Access List is unclaimed and the next start (or
  the restarted isolated instance) prints a fresh claim code. Re-claim only if
  the test scenario requires it.
- **Proof.** Keep sanitized setup JSON, doctor JSON, confirmation screenshot,
  log excerpts, config mode evidence, and exit codes in `$EVIDENCE`. Never
  include `app_secret` or claim codes in shared evidence.

## Gotchas

- `cola setup` writes credentials only after the scan succeeds; non-TTY runs
  print the link without a QR and never claim a Host.
- Setup updates only missing required manifest items; `--include-optional` is
  needed to request optional scopes such as Instant Reminder. Missing optional
  scopes still report ready.
- Only an app Owner or Admin can scan an update; choosing an existing app also
  requires that role.
- `/claim` is refused in group chats; a rebuilt Feishu app changes every
  `open_id`, so the old claim cannot be reused.
- Never print or commit the test app's secret or a live claim code; redact them
  from logs and screenshots.
- Stop only the cola PID this run started, and delete only the test config /
  scratch state; leave the evidence directory intact.
