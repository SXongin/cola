//! The file I/O the Session mapping and its best-effort JSON companions share
//! (the Chain Record, the interactive surfaces, the Instant Reminder's pin
//! set).
//!
//! One convention, one implementation (CODING_STANDARDS: extract shared logic
//! instead of duplicating it): a **load** that fails open — a missing,
//! unreadable or corrupt file reads as the empty record, because a sidecar
//! only feeds a restart's recovery and must never wedge the process reading
//! it — and an atomic **write** (temp file + rename), so a crash mid-write
//! cannot leave a half-file. [`store`] wraps it best-effort for the sidecars
//! whose in-memory state is authoritative; the Session mapping calls
//! [`write_atomic`] directly because its loss is not recoverable, and an
//! empty record removes the file instead of persisting one.
//!
//! Each module keeps its own record type, its own semantics and its own
//! format tests; only the bytes-on-disk mechanics live here.

use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// The format a JSON header declares (ADR-0091). Only the exact integer `0`
/// (or an absent header) is version 0, only the exact integer this build writes
/// is current, and **every** other value is unsupported — `2.0`, `"2"`,
/// `"2-beta"`, `-1`, `null`. Those are never downgraded to "corrupt and read as
/// empty": that would let a later write replace state this build cannot
/// understand.
pub(crate) enum DeclaredVersion {
    /// Version 0, or no `version` field at all.
    Legacy,
    /// The version this build writes.
    Current,
    /// A readable older version of a file that bumped its own format ahead of
    /// the rest of the sidecars: readable, with the additions defaulted, and
    /// rewritten once at load.
    Previous,
    /// Any other declared value, carrying its raw JSON spelling for the message.
    Unsupported(String),
}

/// Classify a parsed header's `version` against one format contract
/// (ADR-0091): 0 is legacy, current is this build, and every version from the
/// oldest shipped floor through current is readable and migratable.
pub(crate) fn classify_version_for(
    value: Option<&serde_json::Value>,
    format: &crate::state_format::FormatSpec,
) -> DeclaredVersion {
    let Some(value) = value else {
        return DeclaredVersion::Legacy;
    };
    if let serde_json::Value::Number(number) = value
        && let Some(integer) = number.as_u64()
    {
        if integer == 0 {
            return DeclaredVersion::Legacy;
        }
        if integer == u64::from(format.current) {
            return DeclaredVersion::Current;
        }
        if u32::try_from(integer).is_ok_and(|version| format.accepts(version)) {
            return DeclaredVersion::Previous;
        }
    }
    DeclaredVersion::Unsupported(value.to_string())
}

/// Classify a parsed header's `version`, **and** reject a duplicate top-level
/// `version` key. `serde_json::Value` keeps only the last duplicate, so without
/// this the text `{"version":2,"version":1}` would look current. The scan is
/// depth-aware and skips strings, so a nested record body's `version` field and
/// a `"version"` string value never trip it.
pub(crate) fn classify_raw_version(raw: &str, value: &serde_json::Value) -> DeclaredVersion {
    classify_raw_version_for(raw, value, &crate::state_format::STATE_FORMAT)
}

/// [`classify_raw_version`] against one durable format's contract.
pub(crate) fn classify_raw_version_for(
    raw: &str,
    value: &serde_json::Value,
    format: &crate::state_format::FormatSpec,
) -> DeclaredVersion {
    if duplicate_top_level_version_keys(raw) {
        return DeclaredVersion::Unsupported("duplicate \"version\" keys".to_string());
    }
    classify_version_for(value.get("version"), format)
}

/// Whether the top-level object spells a `version` key more than once.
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

/// The index just past the string that starts at `start` (a quote), honouring
/// JSON's backslash escapes.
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

/// What a durable file's format header says (ADR-0091). A file with no
/// `version` field — or a pre-ADR-0041 bare JSON array — is [`Self::Legacy`]:
/// version 0, read as the shape the release before ADR-0091 wrote. A declared
/// value that is not exactly 0 or the current version is [`Self::Unsupported`],
/// never silently read as 0.
pub(crate) enum VersionedRead {
    /// No file at the path.
    Missing,
    /// The file exists but could not be read.
    Unreadable,
    /// The file is not valid JSON.
    Corrupt,
    /// Version 0, or no `version` field at all.
    Legacy(String),
    /// The version this build writes.
    Current(String),
    /// A readable older version of a file with its own format version.
    Previous(String),
    /// Any other version, with its raw value.
    Unsupported(String),
}

/// Read `path` and classify its format header without parsing the body.
///
/// The classification fails open (a missing, unreadable or corrupt file is
/// reported, never an error) except for an unsupported version, which the
/// caller must refuse rather than rewrite as its own older shape. `what` names
/// the record in the warning lines ("Wake watermark", "Chain Record", ...).
pub(crate) fn read_versioned(path: &Path, what: &str) -> VersionedRead {
    read_versioned_for(path, what, &crate::state_format::STATE_FORMAT)
}

/// [`read_versioned`] against one durable format's contract (ADR-0091).
pub(crate) fn read_versioned_for(
    path: &Path,
    what: &str,
    format: &crate::state_format::FormatSpec,
) -> VersionedRead {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return VersionedRead::Missing,
        Err(e) => {
            tracing::warn!(
                "could not read {} ({e}); starting with an empty {what}",
                path.display()
            );
            return VersionedRead::Unreadable;
        }
    };
    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(e) => {
            tracing::warn!(
                "could not parse {} ({e}); starting with an empty {what}",
                path.display()
            );
            return VersionedRead::Corrupt;
        }
    };
    match classify_raw_version_for(&raw, &value, format) {
        DeclaredVersion::Legacy => VersionedRead::Legacy(raw),
        DeclaredVersion::Current => VersionedRead::Current(raw),
        DeclaredVersion::Previous => VersionedRead::Previous(raw),
        DeclaredVersion::Unsupported(declared) => VersionedRead::Unsupported(declared),
    }
}

/// Load the record `T` from `path`, or `T::default()` (the empty record) when
/// the file is missing, unreadable or unparseable. `what` names the record in
/// the warning lines ("Wake watermark", "live-card record", ...). Never an
/// error: a broken sidecar fails open.
pub(crate) fn load<T>(path: &Path, what: &str) -> T
where
    T: DeserializeOwned + Default,
{
    match read_versioned(path, what) {
        VersionedRead::Legacy(raw) | VersionedRead::Current(raw) | VersionedRead::Previous(raw) => {
            match serde_json::from_str::<T>(&raw) {
                Ok(record) => record,
                Err(e) => {
                    tracing::warn!(
                        "could not parse {} ({e}); starting with an empty {what}",
                        path.display()
                    );
                    T::default()
                }
            }
        }
        VersionedRead::Missing | VersionedRead::Unreadable | VersionedRead::Corrupt => T::default(),
        VersionedRead::Unsupported(version) => {
            tracing::error!(
                "{} declares unsupported format version {version} (this build writes {}); \
                 refusing to read it as version 0",
                path.display(),
                crate::state::STATE_FORMAT_VERSION
            );
            T::default()
        }
    }
}

/// Write `record` to `path` atomically (temp file + rename), best-effort: a
/// failure logs under `what` and changes nothing else. `empty` records remove
/// the file instead of writing one. Returns whether the record is now durable —
/// a caller whose in-memory state must never outrun the disk (a Location Form
/// dismissal, ADR-0103) checks it; every other caller ignores it because its
/// in-memory state stays authoritative.
pub(crate) fn store<T: Serialize>(path: &Path, what: &str, record: &T, empty: bool) -> bool {
    if empty {
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("{what}: could not remove {}: {}", path.display(), e);
            return false;
        }
        return true;
    }
    let data = match serde_json::to_string(record) {
        Ok(data) => data,
        Err(e) => {
            tracing::warn!("{what}: could not serialize the record: {e}");
            return false;
        }
    };
    match write_atomic(path, data.as_bytes()) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("{what}: could not write {}: {}", path.display(), e);
            false
        }
    }
}

/// Replace `path` with `data` atomically: write a sibling temp file, then
/// rename it over the target, so a crash mid-write can never leave a half
/// file. A failed write or replace removes the temp file it wrote. The
/// checked sibling of [`store`] — it reports the failure instead of logging
/// it, for the one sidecar whose loss is not recoverable: the session
/// mapping, whose reader routes every Chat/Topic to its Session.
pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    ensure_parent(path)?;
    let target = replace_target(path);
    let tmp = target.with_extension("tmp");
    if let Err(e) = std::fs::write(&tmp, data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // Keep the replaced file's permissions (the temp file was born with the
    // umask's, and the rename would otherwise install those).
    if let Ok(metadata) = std::fs::metadata(&target) {
        let _ = std::fs::set_permissions(&tmp, metadata.permissions());
    }
    if let Err(e) = std::fs::rename(&tmp, &target) {
        // A failed rename leaves the target in place; drop the temp so the
        // failure leaves nothing behind.
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// The path the atomic replace actually targets: a symlinked sidecar is
/// written through, not replaced — renaming onto the link would install a
/// regular file in its place. Unix-only; Windows symlinked sidecars need
/// privileges and do not have this surprise, so their paths stay verbatim.
fn replace_target(path: &Path) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }
    #[cfg(not(unix))]
    {
        path.to_path_buf()
    }
}

/// Create `path`'s parent directory. A bare relative filename has an **empty**
/// parent (`Path::new("sessions.json").parent() == Some("")`): nothing to
/// create, and `create_dir_all("")` errors — attempting it would fail every
/// write for a relative `session_file`.
fn ensure_parent(path: &Path) -> std::io::Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => std::fs::create_dir_all(parent),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
    struct Record {
        #[serde(default)]
        values: Vec<String>,
    }

    #[test]
    fn store_round_trips_and_an_empty_record_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        store(
            &path,
            "test record",
            &Record {
                values: vec!["a".into()],
            },
            false,
        );
        assert_eq!(
            load::<Record>(&path, "test record"),
            Record {
                values: vec!["a".into()]
            }
        );
        // No temp file survives the rename.
        assert!(!path.with_extension("tmp").exists());

        store(&path, "test record", &Record::default(), true);
        assert!(!path.exists(), "an empty record removes the file");
    }

    #[test]
    fn a_missing_or_corrupt_file_loads_the_empty_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        assert_eq!(load::<Record>(&path, "test record"), Record::default());

        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(
            load::<Record>(&path, "test record"),
            Record::default(),
            "a corrupt file reads as the empty record"
        );
    }

    /// The checked writer's contract: it replaces the file, no temp file
    /// survives, and an unwritable target reports the failure instead of
    /// pretending success.
    #[test]
    fn write_atomic_replaces_the_file_and_reports_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        write_atomic(&path, b"one").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one");
        assert!(!path.with_extension("tmp").exists());

        write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");

        // A directory at the target cannot be replaced by a file.
        let occupied = dir.path().join("occupied");
        std::fs::create_dir(&occupied).unwrap();
        assert!(write_atomic(&occupied, b"x").is_err());
        assert!(
            !occupied.with_extension("tmp").exists(),
            "a failed replace leaves no temp file behind"
        );
    }

    /// A symlinked sidecar is written through: the link survives and its
    /// target is replaced.
    #[cfg(unix)]
    #[test]
    fn write_atomic_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        std::fs::write(&real, "old").unwrap();
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_atomic(&link, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        assert!(
            std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "the link is not replaced by a regular file"
        );
    }

    /// Replacing a file keeps its mode instead of installing the temp file's
    /// umask-derived one.
    #[cfg(unix)]
    #[test]
    fn write_atomic_keeps_the_replaced_files_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        write_atomic(&path, b"new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the replaced file keeps its mode");
    }

    /// A bare relative filename has an empty parent: the writer must skip the
    /// parent creation instead of failing on `create_dir_all("")`, and a
    /// parent that genuinely cannot be created is still reported.
    #[test]
    fn ensure_parent_skips_an_empty_parent_and_reports_a_real_failure() {
        assert!(ensure_parent(Path::new("sessions.json")).is_ok());

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        assert!(ensure_parent(&file.join("child/record.json")).is_err());
    }

    /// ADR-0091: only the exact integer 0 (or no `version`) is legacy, and only
    /// the exact current integer is current. Every other declared value —
    /// float, string, suffixed string, negative, null — is unsupported with its
    /// raw spelling, never "corrupt and empty".
    #[test]
    fn only_integer_zero_and_the_current_version_are_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");

        std::fs::write(&path, "{}").unwrap();
        assert!(matches!(
            read_versioned(&path, "test record"),
            VersionedRead::Legacy(_)
        ));

        std::fs::write(&path, r#"{"version":0}"#).unwrap();
        assert!(matches!(
            read_versioned(&path, "test record"),
            VersionedRead::Legacy(_)
        ));

        std::fs::write(
            &path,
            format!(r#"{{"version":{}}}"#, crate::state::STATE_FORMAT_VERSION),
        )
        .unwrap();
        assert!(matches!(
            read_versioned(&path, "test record"),
            VersionedRead::Current(_)
        ));

        let current = crate::state::STATE_FORMAT_VERSION;
        for declared in [
            (current + 1).to_string(),
            format!("{}.0", current + 1),
            format!("\"{}\"", current + 1),
            format!("\"{}-beta\"", current + 1),
            "-1".to_string(),
            "null".to_string(),
        ] {
            std::fs::write(&path, format!(r#"{{"version":{declared}}}"#)).unwrap();
            match read_versioned(&path, "test record") {
                VersionedRead::Unsupported(raw) => {
                    assert_eq!(raw, declared, "the refusal carries the raw declared value")
                }
                _ => panic!("{declared} must be unsupported, not corrupt or version 0"),
            }
        }
    }

    /// A duplicate top-level `version` key is a refusal, not "the last value
    /// wins"; a nested record body or a string value that spells the word must
    /// not trip the scan.
    #[test]
    fn a_duplicate_top_level_version_key_is_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("record.json");
        let current = crate::state::STATE_FORMAT_VERSION;

        std::fs::write(
            &path,
            format!(r#"{{"version":{},"version":{current}}}"#, current + 1),
        )
        .unwrap();
        match read_versioned(&path, "test record") {
            VersionedRead::Unsupported(raw) => {
                assert!(raw.contains("duplicate"), "the reason names duplicates: {raw}")
            }
            _ => panic!("a duplicate version key must be unsupported"),
        }

        std::fs::write(
            &path,
            format!(r#"{{"version":{current},"body":{{"version":{}}}}}"#, current + 1),
        )
        .unwrap();
        assert!(matches!(
            read_versioned(&path, "test record"),
            VersionedRead::Current(_)
        ));

        std::fs::write(
            &path,
            format!(r#"{{"version":{current},"note":"\"version\": {}"}}"#, current + 1),
        )
        .unwrap();
        assert!(matches!(
            read_versioned(&path, "test record"),
            VersionedRead::Current(_)
        ));
    }

    /// Every version a release shipped stays readable by its file's format
    /// contract, while the next unshipped version is refused.
    #[test]
    fn every_shipped_format_version_is_classified_readable() {
        for format in [
            &crate::state_format::STATE_FORMAT,
            &crate::state_format::SESSIONS_FORMAT,
            &crate::state_format::CHAIN_RECORD_FORMAT,
        ] {
            for &version in format.shipped {
                let raw = format!(r#"{{"version":{version}}}"#);
                let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                match classify_raw_version_for(&raw, &value, format) {
                    DeclaredVersion::Current | DeclaredVersion::Previous => {}
                    DeclaredVersion::Unsupported(declared) => {
                        panic!("shipped version {version} was refused as {declared}")
                    }
                    DeclaredVersion::Legacy => panic!("version {version} was read as legacy"),
                }
            }
            let future = format!(r#"{{"version":{}}}"#, format.current + 1);
            let value: serde_json::Value = serde_json::from_str(&future).unwrap();
            assert!(matches!(
                classify_raw_version_for(&future, &value, format),
                DeclaredVersion::Unsupported(_)
            ));
        }
    }
}
