# Durable-state format fixtures

Sanitized durable-state snapshots keyed by the format versions they cover
(issue #1439, ADR-0091). Directory names list the versions of every state file
family in the snapshot, e.g. `state-v1-chain-v3-sessions-v2` means shared state
v1, Chain Record v3, and Session v2.

The test suite loads every directory and checks that the current binary reads
each populated section, upgrades older formats once, and leaves a second load
byte-identical. CI also requires at least one fixture for every shipped format
version and the current writer version of each family.

Add a directory only when a durable writer format changes, in the same change
that bumps the version and adds the migration. Formatting-only or release-only
changes do not add a new snapshot.

Maintenance rules live in `CONTRIBUTING.md` "Releasing" and `src/state_format.rs`.
