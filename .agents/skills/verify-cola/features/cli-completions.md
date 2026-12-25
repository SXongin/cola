# CLI shell completions

`cola completions` prints a shell completion script or installs it into an
isolated user completion directory, with a dry-run and an overwrite guard.

## Sub-features

- `completions-print` writes a valid completion script for a named shell.
- `completions-install` infers the shell from `$SHELL` and writes the script.
- `completions-idempotent` reports an up-to-date file on a second install.
- `completions-dry-run` reports the target and writes nothing.
- `completions-refuse-foreign` refuses to overwrite a hand-written file.

## How to get to it (user POV)

- Run `cola completions bash`, `cola completions zsh`, or
  `cola completions fish` to print a script.
- Run `cola completions --install` to install into the shell's completion
  directory.
- Add `--install --dry-run` to preview the write.

## Driving it with verify-cola

Preconditions:

- `BIN` is built; `HOME`, `XDG_CONFIG_HOME`, and `XDG_DATA_HOME` are isolated.
- Start with an empty completion tree under the isolated XDG roots.

- **Print a script.** Run
  `"$BIN" completions bash > "$EVIDENCE/cola.bash"`. Exit code is `0`; the file
  is non-empty and contains `_cola()`. Do not pipe this command to `head`.
- **Install for zsh.** Run
  `SHELL=/bin/zsh "$BIN" completions --install > "$EVIDENCE/completions-install.txt"`.
  Exit code is `0`; `$XDG_DATA_HOME/zsh/site-functions/_cola` exists, is
  non-empty, and stdout names that path and the `fpath` hint.
- **Second install.** Run the same command again with
  `SHELL=/bin/zsh "$BIN" completions --install > "$EVIDENCE/completions-repeat.txt"`.
  Exit code is `0`; stdout contains `already up to date`.
- **Dry-run writes nothing.** Run
  `"$BIN" completions fish --install --dry-run > "$EVIDENCE/completions-dry-run.txt"`.
  Exit code is `0`; stdout says `would write` and names
  `$XDG_CONFIG_HOME/fish/completions/cola.fish`; that file does not exist.
- **Refuse a foreign file.** Create
  `mkdir -p "$XDG_CONFIG_HOME/fish/completions"` and
  `printf 'complete -c cola -a mine\n' > "$XDG_CONFIG_HOME/fish/completions/cola.fish"`.
  Run `"$BIN" completions fish --install > "$EVIDENCE/completions-foreign.txt" 2>&1`
  and save the exit code. Exit code is non-zero; output says it refuses to
  overwrite, and the file still contains only the hand-written line.
- **Proof.** Keep the generated script and all outputs/exit codes in `$EVIDENCE`.

## Gotchas

- Automatic `--install` is Unix-only; PowerShell users redirect the printed
  script and source it from `$PROFILE`.
- The `SHELL` variable selects the target only when the shell argument is
  omitted with `--install`; pass an explicit shell when testing another target.
- Do not pipe completion output to `head` or another short-lived consumer: a
  broken pipe can panic the writer. Redirect to a file first.
- The install path honors `XDG_DATA_HOME`/`XDG_CONFIG_HOME`; a test that uses
  the real home can overwrite the user's completion file.
- Symlinked completion files or symlinked directory components are refused;
  assert the refusal rather than deleting the user's file.
