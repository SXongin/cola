# CLI config inspection

`cola config` resolves where cola looks for its TOML file, prints the effective
configuration with secrets masked, and validates a file without starting cola.

## Sub-features

- `config-path` prints the resolved config path.
- `config-show-masks-secret` prints effective values with `app_secret` masked.
- `config-validate-good` accepts a minimal valid config.
- `config-validate-bad` rejects malformed TOML with a non-zero exit.

## How to get to it (user POV)

- Run `cola config path` (optionally with `--config <path>`).
- Run `cola config show`.
- Run `cola config validate`.

## Driving it with verify-cola

Preconditions:

- `BIN` is built; `RUN_DIR`, `HOME`, and XDG directories are isolated.
- An empty working directory is active so `./cola.toml` cannot be picked up.

- **Resolved path.** Run
  `"$BIN" --config "$RUN_DIR/missing.toml" config path > "$EVIDENCE/config-path.txt"`.
  Exit code is `0`; stdout is exactly `$RUN_DIR/missing.toml`. The explicit
  path is echoed even when it does not exist.
- **Masked show.** Write a fixture config:
  `printf '[feishu]\napp_id = "cli_test"\napp_secret = "super-secret-value"\n' > "$RUN_DIR/cola.toml"`.
  Run
  `"$BIN" --config "$RUN_DIR/cola.toml" config show > "$EVIDENCE/config-show.toml"`.
  Exit code is `0`; stdout contains `app_id = "cli_test"` and a masked secret
  (`***（18 个字符）`), and must **not** contain `super-secret-value`.
- **Valid config.** Run
  `"$BIN" --config "$RUN_DIR/cola.toml" config validate > "$EVIDENCE/config-validate.good.txt"`.
  Exit code is `0`; stdout contains `配置有效:` followed by the path.
- **Invalid config.** Write malformed TOML with
  `printf 'not = [\n' > "$RUN_DIR/bad.toml"`, then run
  `"$BIN" --config "$RUN_DIR/bad.toml" config validate > "$EVIDENCE/config-validate.bad.txt" 2>&1`
  and save the exit code. Exit code is non-zero; output contains a TOML parse
  failure (`TOML 解析失败`).
- **Proof.** Keep all captured outputs and exit codes in `$EVIDENCE`; confirm
  the secret value never appears in any evidence file.

## Gotchas

- The fallback lookup order is explicit `--config`, then `./cola.toml`, then
  `~/.cola/cola.toml`; an isolated empty working directory and temp `HOME` are
  required to test the fallback without reading the user's real config.
- `config show` masks the secret but still prints effective defaults for other
  tables. Assert the masked marker and the absence of the raw secret.
- `config validate` validates the parsed config and active client; a client
  binary does not need to be running for the config to be valid.
- Do not commit a fixture containing a real-looking secret; use the test value
  above and keep the file under `$RUN_DIR`.
