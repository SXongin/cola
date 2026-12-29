//! The durable-state format contract (ADR-0091, issue #1439): every state
//! file family's current writer version and the shipped versions this build
//! must keep reading. The loaders, the test suite and `xtask`'s release
//! preflight share this table and the fixture validator so a shipped format
//! cannot silently drop out.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// One durable format family's version support.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FormatSpec {
    /// The format version this build writes.
    pub(crate) current: u32,
    /// Non-zero versions written by shipped releases, ascending. Append when
    /// a release starts writing a new version; removing one is a policy change.
    pub(crate) shipped: &'static [u32],
}

/// What a durable file's declared top-level `version` says (ADR-0091).
#[derive(Debug)]
pub(crate) enum DeclaredVersion {
    /// Version 0, or no `version` field.
    Legacy,
    /// The current writer version.
    Current,
    /// A readable older version inside the shipped floor.
    Previous,
    /// Any other declared value, carrying its raw spelling or refusal reason.
    Unsupported(String),
}

impl FormatSpec {
    /// The oldest non-zero format a shipped release wrote.
    pub(crate) const fn oldest_shipped(&self) -> u32 {
        let mut index = 0;
        let mut oldest = self.current;
        while index < self.shipped.len() {
            if self.shipped[index] < oldest {
                oldest = self.shipped[index];
            }
            index += 1;
        }
        oldest
    }

    /// Whether a declared version is readable: 0 is legacy, current is this
    /// build, and every version from the oldest shipped floor through current
    /// migrates (gaps included, because a shipped bump can skip an unreleased
    /// one).
    pub(crate) const fn accepts(&self, version: u32) -> bool {
        version == 0
            || version == self.current
            || (version >= self.oldest_shipped() && version < self.current)
    }

    /// Classify a parsed raw header, rejecting duplicate top-level `version`
    /// keys before interpreting the body. The depth-aware scan ignores strings
    /// and nested bodies so a record's own field never trips it.
    pub(crate) fn classify(&self, raw: &str, value: &serde_json::Value) -> DeclaredVersion {
        if duplicate_top_level_version_keys(raw) {
            return DeclaredVersion::Unsupported("duplicate \"version\" keys".to_string());
        }
        self.classify_value(value.get("version"))
    }

    fn classify_value(&self, value: Option<&serde_json::Value>) -> DeclaredVersion {
        let Some(value) = value else {
            return DeclaredVersion::Legacy;
        };
        if let serde_json::Value::Number(number) = value
            && let Some(integer) = number.as_u64()
        {
            if integer == 0 {
                return DeclaredVersion::Legacy;
            }
            if integer == u64::from(self.current) {
                return DeclaredVersion::Current;
            }
            if u32::try_from(integer).is_ok_and(|version| self.accepts(version)) {
                return DeclaredVersion::Previous;
            }
        }
        DeclaredVersion::Unsupported(value.to_string())
    }
}

fn duplicate_top_level_version_keys(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut index = 0;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if bytes.get(index) != Some(&b'{') {
        return false;
    }
    let mut depth = 0usize;
    let mut keys = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                let start = index;
                index = skip_string(bytes, index);
                if depth == 1
                    && let Ok(key) = serde_json::from_str::<String>(&raw[start..index])
                    && key == "version"
                {
                    let mut next = index;
                    while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                        next += 1;
                    }
                    if bytes.get(next) == Some(&b':') {
                        keys += 1;
                    }
                }
            }
            b'{' | b'[' => {
                depth += 1;
                index += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                index += 1;
            }
            _ => index += 1,
        }
    }
    keys > 1
}

fn skip_string(bytes: &[u8], start: usize) -> usize {
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

/// The durable-state format families covered by fixtures and the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StateFormatFamily {
    State,
    ChainRecord,
    Sessions,
}

impl StateFormatFamily {
    pub(crate) const ALL: [Self; 3] = [Self::State, Self::Sessions, Self::ChainRecord];

    pub(crate) fn spec(self) -> &'static FormatSpec {
        match self {
            Self::State => &STATE_FORMAT,
            Self::ChainRecord => &CHAIN_RECORD_FORMAT,
            Self::Sessions => &SESSIONS_FORMAT,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::ChainRecord => "chain_records",
            Self::Sessions => "sessions",
        }
    }

    fn fixture_component(self) -> &'static str {
        match self {
            Self::State => "state",
            Self::ChainRecord => "chain",
            Self::Sessions => "sessions",
        }
    }
}

/// The shared state format: `sessions.json` has its own; the other state
/// files share this one.
pub(crate) const STATE_FORMAT: FormatSpec = FormatSpec {
    current: 1,
    shipped: &[1],
};

/// `sessions.json`: version 1 shipped in 0.16.3–0.17.1; version 2 (Thread
/// Origin) shipped in 0.17.2.
pub(crate) const SESSIONS_FORMAT: FormatSpec = FormatSpec {
    current: 2,
    shipped: &[1, 2],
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

/// Non-terminal files every state fixture snapshot must carry.
pub(crate) const STATE_FIXTURE_FILES: &[&str] = &[
    "sessions.json",
    "chain_records.json",
    "interactive_surfaces.json",
    "authored_turns.json",
    "access.json",
    "pinned_chats.json",
];

const STATE_FILES: &[&str] = &[
    "interactive_surfaces.json",
    "authored_turns.json",
    "access.json",
    "pinned_chats.json",
    "platform_context.json",
    "companion.json",
];

/// One validated file from a state fixture snapshot.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct StateFixtureFile {
    pub(crate) relative: String,
    pub(crate) family: StateFormatFamily,
    pub(crate) version: u32,
    pub(crate) current: u32,
}

fn family_for_state_path(relative: &str) -> Option<StateFormatFamily> {
    let path = relative.replace('\\', "/");
    match path.as_str() {
        "sessions.json" => Some(StateFormatFamily::Sessions),
        "chain_records.json" => Some(StateFormatFamily::ChainRecord),
        name if STATE_FILES.contains(&name) => Some(StateFormatFamily::State),
        path if (path.starts_with("terminal-runs/") || path.starts_with("terminal-runs-owed/"))
            && path.ends_with(".json") =>
        {
            Some(StateFormatFamily::State)
        }
        _ => None,
    }
}

fn fixture_directory_name(versions: &BTreeMap<StateFormatFamily, u32>) -> Result<String, String> {
    let component = |family: StateFormatFamily| {
        versions
            .get(&family)
            .map(|version| format!("{}-v{version}", family.fixture_component()))
            .ok_or_else(|| format!("fixture is missing a {} state file", family.label()))
    };
    Ok(format!(
        "{}-{}-{}",
        component(StateFormatFamily::State)?,
        component(StateFormatFamily::ChainRecord)?,
        component(StateFormatFamily::Sessions)?
    ))
}

/// Validate a format-version fixture snapshot against the shared contract:
/// every JSON file is a known state path whose declared version is readable
/// and listed as shipped, with the required durable files present.
/// Shared with `xtask` and the test suite, not called by the daemon binary.
#[allow(dead_code)]
pub(crate) fn validate_state_fixture(dir: &Path) -> Result<Vec<StateFixtureFile>, String> {
    if !dir.is_dir() {
        return Err(format!(
            "{} is missing; add the durable-state fixture for that format (issue #1439)",
            dir.display()
        ));
    }
    let mut relatives = Vec::new();
    collect_files(dir, dir, &mut relatives)?;
    relatives.sort();
    if relatives.is_empty() {
        return Err(format!("{} contains no state files", dir.display()));
    }
    let mut files = Vec::with_capacity(relatives.len());
    for relative in relatives {
        let raw = std::fs::read_to_string(dir.join(&relative))
            .map_err(|error| format!("read {relative}: {error}"))?;
        files.push(validate_fixture_file(&relative, &raw)?);
    }
    for required in STATE_FIXTURE_FILES {
        if !files.iter().any(|file| file.relative == *required) {
            return Err(format!(
                "{} is missing required state file {required}",
                dir.display()
            ));
        }
    }
    if !files
        .iter()
        .any(|file| file.relative.starts_with("terminal-runs/"))
    {
        return Err(format!("{} is missing a terminal-runs/ record", dir.display()));
    }
    if !files
        .iter()
        .any(|file| file.relative.starts_with("terminal-runs-owed/"))
    {
        return Err(format!(
            "{} is missing a terminal-runs-owed/ record",
            dir.display()
        ));
    }
    Ok(files)
}

/// Validate the whole fixture catalog under `root`: every snapshot must pass
/// the per-file contract, its directory name must list the format versions it
/// contains, and every shipped writer format version of each family must be
/// represented by at least one snapshot. Returns the number of snapshots.
#[allow(dead_code)]
pub(crate) fn validate_state_fixtures(root: &Path) -> Result<usize, String> {
    if !root.is_dir() {
        return Err(format!("{} is missing", root.display()));
    }
    let mut dirs: Vec<(String, PathBuf)> = std::fs::read_dir(root)
        .map_err(|error| format!("read {}: {error}", root.display()))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path()))
        .collect();
    dirs.sort();
    if dirs.is_empty() {
        return Err(format!("{} contains no fixture directories", root.display()));
    }

    let snapshot_count = dirs.len();
    let mut seen: BTreeMap<StateFormatFamily, BTreeSet<u32>> = BTreeMap::new();
    for (name, dir) in dirs {
        let files = validate_state_fixture(&dir).map_err(|error| format!("{name} state fixture: {error}"))?;
        let mut versions = BTreeMap::new();
        for file in &files {
            if let Some(previous) = versions.insert(file.family, file.version)
                && previous != file.version
            {
                return Err(format!(
                    "{name} state fixture mixes {} format versions {previous} and {}",
                    file.family.label(),
                    file.version
                ));
            }
            seen.entry(file.family).or_default().insert(file.version);
        }
        let expected =
            fixture_directory_name(&versions).map_err(|error| format!("{name} state fixture: {error}"))?;
        if name != expected {
            return Err(format!(
                "{name} state fixture directory name must be `{expected}` to match its format versions"
            ));
        }
    }

    for family in StateFormatFamily::ALL {
        let spec = family.spec();
        let seen_versions = seen.get(&family);
        for &version in spec.shipped {
            if !seen_versions.is_some_and(|versions| versions.contains(&version)) {
                return Err(format!(
                    "no state fixture covers shipped {} format version {version}; \
                     add a snapshot under {} when the format changes",
                    family.label(),
                    root.display()
                ));
            }
        }
    }
    Ok(snapshot_count)
}

fn validate_fixture_file(relative: &str, raw: &str) -> Result<StateFixtureFile, String> {
    let family = family_for_state_path(relative)
        .ok_or_else(|| format!("{relative} is not a known durable state file"))?;
    let format = family.spec();
    let value: serde_json::Value =
        serde_json::from_str(raw).map_err(|error| format!("{relative} is not valid JSON: {error}"))?;
    let version = match value.get("version") {
        None => 0,
        Some(version) => version
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| format!("{relative} has a non-integer version {version}"))?,
    };
    if let DeclaredVersion::Unsupported(reason) = format.classify(raw, &value) {
        return Err(format!(
            "{relative} declares unsupported format version {reason} \
             (this build writes {}, shipped {:?})",
            format.current, format.shipped
        ));
    }
    if version != 0 && !format.shipped.contains(&version) {
        return Err(format!(
            "{relative} version {version} is not in the shipped-version list {:?}; \
             append it in src/state_format.rs",
            format.shipped
        ));
    }
    Ok(StateFixtureFile {
        relative: relative.to_string(),
        family,
        version,
        current: format.current,
    })
}

fn collect_files(root: &Path, dir: &Path, files: &mut Vec<String>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|error| format!("read {}: {error}", dir.display()))? {
        let entry = entry.map_err(|error| format!("read an entry of {}: {error}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_files(root, &path, files)?;
        } else if path.is_file() {
            let relative = path
                .strip_prefix(root)
                .map_err(|error| format!("{}: {error}", path.display()))?
                .to_string_lossy()
                .replace('\\', "/");
            files.push(relative);
        }
    }
    Ok(())
}
