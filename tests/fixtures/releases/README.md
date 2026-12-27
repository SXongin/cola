# Release state fixtures

Sanitized durable-state snapshots from shipped releases (issue #1439), one
directory per release tag. The test suite loads every directory, and the
`cargo xtask release` preflight requires both the previous shipped tag's
directory and the target release's directory.

Maintenance rules live in `CONTRIBUTING.md` "Releasing" (the single source).
