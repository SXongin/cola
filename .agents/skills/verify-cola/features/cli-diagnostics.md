# CLI diagnostics

Cola's one-shot diagnostics let a user or agent inspect the installation and
environment without starting a bot: `status`, `doctor`, `version`, and `logs`
return stable facts and exit codes.

## Sub-features

- `diag-status-json` reports a JSON snapshot even when the config is missing.
- `diag-doctor-fail` exposes a failing check and exits non-zero.
- `diag-doctor-json` exposes the same checks as structured JSON.
- `diag-version` prints version and build provenance.
- `diag-logs` prints the tail of an append-only log file.

## How to get to it (user POV)

- Run `cola status --json` to inspect run state, config, claim, and client
  facts.
- Run `cola doctor` or `cola doctor --json` to diagnose a support request;
  add `--no-turn-check` to skip provider spend.
- Run `cola version` (or `cola --version`) for version provenance.
- Run `cola logs -n N` (with `--log-file FILE` when not using the default log).

## Driving it with verify-cola

Preconditions:

- `BIN` is a freshly built binary from `Launch`.
- `RUN_DIR` is isolated as in `SKILL.md`; `EVIDENCE` exists outside the repo.
- No `cola` instance is running in the isolated `HOME`.

- **Status without config.** Run
  `"$BIN" --config "$RUN_DIR/missing.toml" status --json > "$EVIDENCE/status.json"`
  and save the exit code. Exit code is `0`; stdout parses as one JSON document
  with `"config_ok": false` and `config_path` equal to the requested path.
- **Doctor failure without config.** Run
  `"$BIN" --config "$RUN_DIR/missing.toml" doctor --no-turn-check > "$EVIDENCE/doctor.txt" 2>&1`
  and save the exit code. Exit code is non-zero; output names the failed config
  check and includes a ❌ marker. Do not treat this as a broken binary: it is the
  expected missing-config result.
- **Doctor JSON.** Run
  `"$BIN" --config "$RUN_DIR/missing.toml" doctor --no-turn-check --json > "$EVIDENCE/doctor.json"`
  and save the exit code. Exit code is non-zero; the JSON contains `"ready": false`
  and a `配置文件` check with `"status": "fail"`.
- **Version provenance.** Run `"$BIN" --version > "$EVIDENCE/version.txt"`.
  Exit code is `0`; stdout starts with `cola ` and carries the current build
  provenance (including the branch/commit suffix when built from a checkout).
- **Log tail.** Create a fixture log with
  `printf 'alpha\nbeta\ngamma\n' > "$RUN_DIR/test.log"`, then run
  `"$BIN" --log-file "$RUN_DIR/test.log" logs -n 2 > "$EVIDENCE/logs.txt"`.
  Exit code is `0`; stdout is exactly `beta` and `gamma` on two lines.
- **Proof.** Keep the JSON/instructions and saved exit-code files in `$EVIDENCE`;
  confirm they remain after cleanup. Record the feature ID and the evidence
  paths for each command.

## Gotchas

- `status` and `config` are dispatched before config loading, logging, and the
  singleton lock; `doctor` is also intended for a broken install. A missing
  config is a reportable failure, not a crash.
- `doctor` without `--no-turn-check` may create a scratch thread on the shared
  daemon and incur provider spend. Use `--no-turn-check` unless that probe is
  explicitly under test.
- A non-zero exit from `doctor` is expected when a check fails; capture it
  without aborting the rest of the recipe.
- The default log path is `~/.cola/cola.log`; always pass `--log-file` inside
  `$RUN_DIR` for local verification.
- `logs` prints the tail of an append-only file; it does not create or rotate a
  missing file in a way that proves startup.
