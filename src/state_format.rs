//! The durable-state format contract (ADR-0091, issue #1439): every state
//! file family's current writer version and the shipped versions this build
//! must keep reading. The loaders and `xtask`'s release preflight share this
//! table, so a format a release shipped cannot silently fall out of range.

/// One durable format family's version support.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FormatSpec {
    /// The format version this build writes.
    pub(crate) current: u32,
    /// Non-zero versions written by shipped releases, ascending. Append when
    /// a release starts writing a new version; removing one is a deliberate
    /// migration-policy change (issue #1439).
    pub(crate) shipped: &'static [u32],
}

impl FormatSpec {
    /// The oldest non-zero format a shipped release wrote.
    pub(crate) const fn oldest_shipped(&self) -> u32 {
        let mut index = 0;
        let mut oldest = self.current;
        while index < self.shipped.len() {
            if self.shipped[index] != 0 && self.shipped[index] < oldest {
                oldest = self.shipped[index];
            }
            index += 1;
        }
        oldest
    }

    /// Whether a declared top-level `version` is readable: 0 (or no field) is
    /// legacy, current is this build, and every version from the oldest
    /// shipped floor through current migrates. Gaps stay readable because a
    /// later shipped version can skip an intermediate unreleased one.
    pub(crate) const fn accepts(&self, version: u32) -> bool {
        version == 0
            || version == self.current
            || (version >= self.oldest_shipped() && version < self.current)
    }
}

/// Files using the shared state format: `STATE_FORMAT_VERSION`.
pub(crate) const STATE_FORMAT: FormatSpec = FormatSpec {
    current: 1,
    shipped: &[1],
};

/// `sessions.json`: version 1 shipped in 0.16.3–0.17.1; version 2 (Thread
/// Origin) is the unshipped current format on main.
pub(crate) const SESSIONS_FORMAT: FormatSpec = FormatSpec {
    current: 2,
    shipped: &[1],
};

/// `chain_records.json`: version 1 shipped in 0.16.3, version 3 in 0.17.x;
/// version 2 never shipped.
pub(crate) const CHAIN_RECORD_FORMAT: FormatSpec = FormatSpec {
    current: 3,
    shipped: &[1, 3],
};

pub(crate) const STATE_FORMAT_VERSION: u32 = STATE_FORMAT.current;
pub(crate) const SESSIONS_FORMAT_VERSION: u32 = SESSIONS_FORMAT.current;
pub(crate) const CHAIN_RECORD_FORMAT_VERSION: u32 = CHAIN_RECORD_FORMAT.current;

/// Non-terminal files every release fixture snapshot must carry.
#[allow(dead_code)]
pub(crate) const RELEASE_FIXTURE_FILES: &[&str] = &[
    "sessions.json",
    "chain_records.json",
    "interactive_surfaces.json",
    "authored_turns.json",
    "access.json",
    "pinned_chats.json",
];

/// The shared-state files in a release fixture directory.
const STATE_FILES: &[&str] = &[
    "interactive_surfaces.json",
    "authored_turns.json",
    "access.json",
    "pinned_chats.json",
    "companion.json",
];

/// The format contract for one path relative to a release fixture directory
/// (`/`-separated). Shared with `xtask`, where only the release preflight uses
/// it, hence the allow.
#[allow(dead_code)]
pub(crate) fn format_for_state_path(relative: &str) -> Option<&'static FormatSpec> {
    let path = relative.replace('\\', "/");
    match path.as_str() {
        "sessions.json" => Some(&SESSIONS_FORMAT),
        "chain_records.json" => Some(&CHAIN_RECORD_FORMAT),
        name if STATE_FILES.contains(&name) => Some(&STATE_FORMAT),
        path if (path.starts_with("terminal-runs/") || path.starts_with("terminal-runs-owed/"))
            && path.ends_with(".json") =>
        {
            Some(&STATE_FORMAT)
        }
        _ => None,
    }
}
