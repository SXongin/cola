//! Shipped-release durable-state fixtures (issue #1439): every directory under
//! `tests/fixtures/releases/` is a sanitized snapshot written by a release.
//! The current loaders must read every populated section, rewrite an older
//! format once, and leave a second load byte-identical.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::bridge::access::AccessList;
use crate::bridge::chain::ChainRecords;
use crate::bridge::reminder::ReminderState;
use crate::bridge::session::SessionStore;
use crate::bridge::surfaces::Surfaces;
use crate::bridge::terminal_record::{TerminalRunRecords, TerminalRunState};
use crate::codex::Authorship;
use crate::config::{DEFAULT_CLIENT_ID, ThreadKey, ThreadOrigin};
use crate::state_format::{
    CHAIN_RECORD_FORMAT, FormatSpec, RELEASE_FIXTURE_FILES, SESSIONS_FORMAT, STATE_FORMAT,
    format_for_state_path,
};

fn releases_root() -> PathBuf {
    if let Some(root) = std::env::var_os("COLA_REPO_ROOT") {
        let path = PathBuf::from(root).join("tests/fixtures/releases");
        if path.is_dir() {
            return path;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            let path = ancestor.join("tests/fixtures/releases");
            if path.is_dir() {
                return path;
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors() {
            let path = ancestor.join("tests/fixtures/releases");
            if path.is_dir() {
                return path;
            }
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/releases");
    assert!(
        manifest.is_dir(),
        "tests/fixtures/releases not found; checked the test executable, cwd, and {}",
        manifest.display()
    );
    manifest
}

fn fixture_dirs() -> Vec<(String, PathBuf)> {
    let mut dirs: Vec<(String, PathBuf)> = std::fs::read_dir(releases_root())
        .expect("read the release fixture root")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .map(|path| (path.file_name().unwrap().to_string_lossy().into_owned(), path))
        .collect();
    dirs.sort();
    assert!(!dirs.is_empty(), "at least one release fixture must exist");
    dirs
}

fn relative_files(dir: &Path) -> BTreeSet<String> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).expect("read fixture directory") {
            let path = entry.expect("fixture entry").path();
            if path.is_dir() {
                walk(root, &path, files);
            } else if path.is_file() {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                files.insert(relative);
            }
        }
    }
    let mut files = BTreeSet::new();
    walk(dir, dir, &mut files);
    files
}

fn declared_version(dir: &Path, relative: &str) -> u32 {
    let raw = std::fs::read_to_string(dir.join(relative)).expect("read fixture JSON");
    let value: serde_json::Value = serde_json::from_str(&raw).expect("fixture is valid JSON");
    value
        .get("version")
        .map(|version| {
            u32::try_from(version.as_u64().expect("version is a non-negative integer"))
                .expect("fixture version fits u32")
        })
        .unwrap_or(0)
}

fn bytes_tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    relative_files(dir)
        .into_iter()
        .map(|relative| {
            let bytes = std::fs::read(dir.join(&relative)).expect("read fixture bytes");
            (relative, bytes)
        })
        .collect()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).expect("read fixture directory") {
        let entry = entry.expect("fixture entry");
        let source = entry.path();
        let target = to.join(entry.file_name());
        if source.is_dir() {
            copy_tree(&source, &target);
        } else {
            std::fs::copy(&source, &target).expect("copy fixture file");
        }
    }
}

fn key(chat: &str, thread: &str) -> ThreadKey {
    ThreadKey::new(chat.into(), thread.into())
}

fn load_all(dir: &Path) {
    let chat = key("oc_fixture_chat", "omt_fixture_chat");
    let pending = key("oc_fixture_pending", "omt_fixture_pending");

    let sessions = SessionStore::for_client(dir.join("sessions.json"), DEFAULT_CLIENT_ID).unwrap();
    let entry = sessions.get_active(&chat).expect("fixture session mapping");
    assert_eq!(entry.session_id, "ses_release_fixture");
    assert_eq!(entry.directory, "/work/cola-fixture");
    assert_eq!(entry.agent.as_deref(), Some("build"));
    assert_eq!(entry.model.as_deref(), Some("provider/model-fixture"));
    assert_eq!(entry.variant.as_deref(), Some("high"));
    assert!(entry.auto_accept);
    assert_eq!(
        entry.origin,
        ThreadOrigin::Unknown,
        "a shipped pre-origin mapping never becomes cola-created"
    );
    let pending_entry = sessions.pending_for(&pending).expect("fixture pending entry");
    assert_eq!(pending_entry.directory, "/work/cola-pending");
    assert_eq!(pending_entry.title.as_deref(), Some("Fixture pending"));

    let chains = ChainRecords::load_for(dir.join("chain_records.json"), DEFAULT_CLIENT_ID).unwrap();
    let record = chains.get("ses_release_fixture").expect("fixture chain record");
    assert_eq!(record.card_message_id, "om_card_fixture");
    assert_eq!(record.message_id.as_str(), "msg_fixture");
    assert_eq!(record.created_ms, Some(1_700_000_000_000));
    assert_eq!(record.directory.as_deref(), Some("/work/cola-fixture"));
    assert_eq!(record.reply_to.as_deref(), Some("om_reply_fixture"));
    let cursor = record.cursor.as_ref().expect("fixture rendered cursor");
    let frontier = cursor.frontier.as_ref().expect("fixture cursor frontier");
    assert_eq!(frontier.delivered_chars, 42);
    assert_eq!(
        chains
            .announced("ses_release_fixture")
            .expect("fixture watermark")
            .wake_id,
        "wake_fixture"
    );
    let endings = chains.endings("ses_release_fixture");
    assert_eq!(endings.len(), 1);
    assert_eq!(endings[0].run.key, "call_fixture");
    assert_eq!(
        chains
            .delivered("ses_release_fixture")
            .map(|id| id.as_str().to_string()),
        Some("msg_delivered_fixture".to_string())
    );

    let surfaces = Surfaces::open(dir.join("interactive_surfaces.json"), DEFAULT_CLIENT_ID).unwrap();
    let snapshot = surfaces.snapshot();
    assert_eq!(snapshot.inline["per_fixture"].message_id, "om_card_fixture");
    assert_eq!(snapshot.cards["om_card_fixture"].card["schema"], "2.0");
    assert_eq!(
        snapshot.standalone["per_fixture_standalone"].message_id,
        "om_standalone_fixture"
    );
    assert!(snapshot.location_forms.contains_key("per_fixture_form"));
    assert_eq!(
        surfaces
            .companion("per_fixture")
            .map(|delivery| delivery.message_id),
        Some("om_companion_fixture".to_string())
    );

    let authorship = Authorship::open(dir.join("authored_turns.json"), DEFAULT_CLIENT_ID).unwrap();
    assert!(authorship.is_trusted());
    assert!(authorship.is_authored("thread_fixture", Some("turn_fixture")));

    let access = AccessList::load(&dir.join("access.json"));
    assert_eq!(access.host(), Some("ou_fixture_host"));

    let _reminder = ReminderState::new(true, Some(dir.join("pinned_chats.json")));

    let terminals = TerminalRunRecords::open(dir.join("terminal-runs"), DEFAULT_CLIENT_ID).unwrap();
    let records = terminals.load_all();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].run_id, "run_fixture");
    assert_eq!(records[0].pids, vec![4242]);
    assert_eq!(records[0].state, TerminalRunState::Settled);
    assert_eq!(
        records[0].outcome.as_ref().and_then(|outcome| outcome.exit_code),
        Some(0)
    );
    let (owed, complete) = terminals.owed().load_all();
    assert!(complete, "the owed journal is readable");
    assert_eq!(owed.len(), 1);
    assert_eq!(owed[0].run_id, "run_owed_fixture");
    assert_eq!(owed[0].pids, vec![5151]);
    assert_eq!(
        owed[0].outcome.as_ref().and_then(|outcome| outcome.exit_code),
        Some(2)
    );
}

#[test]
fn every_release_fixture_uses_a_shipped_readable_format() {
    let mut seen_sessions = BTreeSet::new();
    let mut seen_chain = BTreeSet::new();
    let mut seen_state = BTreeSet::new();

    for (release, dir) in fixture_dirs() {
        let files = relative_files(&dir);
        for required in RELEASE_FIXTURE_FILES {
            assert!(
                files.contains(*required),
                "release {release} fixture is missing {required}"
            );
        }
        assert!(
            files.iter().any(|file| file.starts_with("terminal-runs/")),
            "release {release} fixture needs a terminal-run record"
        );
        assert!(
            files.iter().any(|file| file.starts_with("terminal-runs-owed/")),
            "release {release} fixture needs an owed terminal record"
        );

        for relative in &files {
            let format = format_for_state_path(relative)
                .unwrap_or_else(|| panic!("release {release} fixture has unknown state file {relative}"));
            let version = declared_version(&dir, relative);
            assert!(
                format.accepts(version),
                "release {release} {relative} version {version} is outside reader support \
                 (writes {}, shipped {:?})",
                format.current,
                format.shipped
            );
            if version != 0 {
                assert!(
                    format.shipped.contains(&version),
                    "release {release} {relative} version {version} is not listed as shipped"
                );
            }
            let seen = match relative.as_str() {
                "sessions.json" => &mut seen_sessions,
                "chain_records.json" => &mut seen_chain,
                _ => &mut seen_state,
            };
            seen.insert(version);
        }
    }

    for version in SESSIONS_FORMAT.shipped {
        assert!(
            seen_sessions.contains(version),
            "no release fixture covers shipped sessions version {version}"
        );
    }
    for version in CHAIN_RECORD_FORMAT.shipped {
        assert!(
            seen_chain.contains(version),
            "no release fixture covers shipped Chain Record version {version}"
        );
    }
    for version in STATE_FORMAT.shipped {
        assert!(
            seen_state.contains(version),
            "no release fixture covers shipped state version {version}"
        );
    }
}

#[test]
fn every_release_fixture_loads_with_every_populated_section_intact() {
    for (_release, source) in fixture_dirs() {
        let dir = tempfile::tempdir().unwrap();
        copy_tree(&source, dir.path());
        let chains_version = declared_version(dir.path(), "chain_records.json");
        load_all(dir.path());

        // The 0.17.1 Chain Record also carries the later sections; the 0.16.3
        // one predates them and must still load with its own sections intact.
        let chains =
            ChainRecords::load_for(dir.path().join("chain_records.json"), DEFAULT_CLIENT_ID).unwrap();
        if chains_version >= 3 {
            assert_eq!(chains.delivered_compactions("ses_release_fixture").len(), 1);
            assert_eq!(
                chains
                    .turn_record("ses_release_fixture")
                    .expect("fixture Turn Record")
                    .anchor
                    .message_id
                    .as_str(),
                "msg_fixture"
            );
        } else {
            assert!(chains.delivered_compactions("ses_release_fixture").is_empty());
            assert!(chains.turn_record("ses_release_fixture").is_none());
        }
        let pins: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("pinned_chats.json")).unwrap())
                .unwrap();
        assert_eq!(pins["pins"][0]["chat_id"], "oc_fixture_chat");
        let authored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("authored_turns.json")).unwrap())
                .unwrap();
        assert_eq!(
            authored["pending"]["default"]["thread_fixture"][0]["id"],
            "msg_cola_pending_fixture"
        );
    }
}

#[test]
fn every_release_fixture_upgrades_to_current_format_once() {
    for (_release, source) in fixture_dirs() {
        let dir = tempfile::tempdir().unwrap();
        copy_tree(&source, dir.path());
        let before = bytes_tree(dir.path());
        let mut versions = BTreeMap::new();
        for relative in before.keys() {
            versions.insert(relative.clone(), declared_version(dir.path(), relative));
        }

        load_all(dir.path());
        let after_first = bytes_tree(dir.path());
        for (relative, format) in before.keys().map(|relative| {
            (
                relative,
                format_for_state_path(relative).expect("fixture path has a format"),
            )
        }) {
            let after: serde_json::Value =
                serde_json::from_slice(&after_first[relative]).expect("rewritten JSON");
            assert_eq!(
                after["version"], format.current,
                "{relative} is rewritten to the current format"
            );
            if versions[relative] == format.current {
                assert_eq!(
                    before[relative], after_first[relative],
                    "{relative} was already current and must not be rewritten"
                );
            } else {
                assert_ne!(
                    before[relative], after_first[relative],
                    "outdated {relative} is rewritten once"
                );
            }
        }

        load_all(dir.path());
        assert_eq!(
            after_first,
            bytes_tree(dir.path()),
            "a second load reads current versions and writes nothing"
        );
    }
}

#[test]
fn every_shipped_format_version_stays_readable_and_future_versions_are_refused() {
    for spec in [STATE_FORMAT, SESSIONS_FORMAT, CHAIN_RECORD_FORMAT] {
        assert!(spec.accepts(0), "legacy version 0 stays readable");
        for &version in spec.shipped {
            assert!(
                spec.accepts(version),
                "shipped version {version} must be readable by current {}",
                spec.current
            );
        }
        for version in spec.oldest_shipped()..spec.current {
            assert!(
                spec.accepts(version),
                "version {version} in the migration range must be readable"
            );
        }
        assert!(spec.accepts(spec.current));
        assert!(
            !spec.accepts(spec.current + 1),
            "a future version is refused, never read as version 0"
        );
    }
}

#[test]
fn a_gap_below_a_future_current_does_not_raise_the_floor() {
    let future = FormatSpec {
        current: 4,
        shipped: &[1, 3],
    };
    assert_eq!(future.oldest_shipped(), 1);
    assert!(future.accepts(1));
    assert!(future.accepts(2));
    assert!(future.accepts(3));
    assert!(future.accepts(4));
    assert!(!future.accepts(5));
}
