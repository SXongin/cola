# Release state fixtures

Each directory is a sanitized durable-state snapshot from a shipped release
(issue #1439), keyed by its release tag. The fixture test loads every directory
with the current loaders; the `cargo xtask release` preflight checks the
previous release's directory against the format contracts in
`src/state_format.rs`.

When a release cuts, add `releases/<version>/` for it (or refresh the previous
one when no state format changed) and append the shipped format version to
`src/state_format.rs`. Older directories stay until an explicit policy change.
