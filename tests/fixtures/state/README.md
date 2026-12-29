# Durable-state format fixtures

Sanitized durable-state snapshots keyed by the format versions they cover
(issue #1439, ADR-0091, ADR-0148). Each directory name is part of the contract:
it must match `state-v<state>-chain-v<chain>-sessions-v<sessions>`, listing the
versions inside (for example `state-v1-chain-v3-sessions-v2`).

Validation rules and how to add or update a snapshot live in `CONTRIBUTING.md`
"Releasing" and `src/state_format.rs`.
