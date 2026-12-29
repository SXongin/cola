//! Durable-state format-version fixtures (ADR-0091): every directory under
//! `tests/fixtures/state/` is a sanitized snapshot of a format combination.
//! The current loaders must read every populated section, rewrite an older
//! format once, and leave a second load byte-identical.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::bridge::access::AccessList;
use crate::bridge::chain::ChainRecords;
use crate::bridge::reminder::ReminderState;
use crate::bridge::session::SessionStore;
use crate::bridge::surfaces::Surfaces;
use crate::bridge::terminal_record::{TerminalRunRecords, TerminalRunState};
use crate::bridge::test_support::RecordingPlatform;
use crate::codex::Authorship;
use crate::config::{DEFAULT_CLIENT_ID, ThreadKey, ThreadOrigin};
use crate::feishu::Platform;
use crate::state_format::{
    CHAIN_RECORD_FORMAT, FormatSpec, SESSIONS_FORMAT, STATE_FORMAT, StateFixtureFile, StateFormatFamily,
    validate_state_fixture, validate_state_fixtures,
};

fn fixtures_root() -> PathBuf {
    if let Some(root) = std::env::var_os("COLA_REPO_ROOT") {
        let path = PathBuf::from(root).join("tests/fixtures/state");
        if path.is_dir() {
            return path;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors() {
            let path = ancestor.join("tests/fixtures/state");
            if path.is_dir() {
                return path;
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors() {
            let path = ancestor.join("tests/fixtures/state");
            if path.is_dir() {
                return path;
            }
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/state");
    assert!(
        manifest.is_dir(),
        "tests/fixtures/state not found; checked the test executable, cwd, and {}",
        manifest.display()
    );
    manifest
}

fn fixture_dirs() -> Vec<(String, PathBuf)> {
    let mut dirs: Vec<(String, PathBuf)> = std::fs::read_dir(fixtures_root())
        .expect("read the state fixture root")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .map(|path| (path.file_name().unwrap().to_string_lossy().into_owned(), path))
        .collect();
    dirs.sort();
    assert!(!dirs.is_empty(), "at least one state fixture must exist");
    dirs
}

fn bytes_tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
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
                files.insert(relative, std::fs::read(&path).expect("read fixture bytes"));
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(dir, dir, &mut files);
    files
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

fn copy_fixture(name: &str, to: &Path) {
    copy_tree(&fixtures_root().join(name), to);
}

fn key(chat: &str, thread: &str) -> ThreadKey {
    ThreadKey::new(chat.into(), thread.into())
}

fn file_version(files: &[StateFixtureFile], relative: &str) -> u32 {
    files
        .iter()
        .find(|file| file.relative == relative)
        .unwrap_or_else(|| panic!("fixture file {relative} is missing"))
        .version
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

    let _platform_context =
        crate::bridge::platform_context::open_delivered(dir.join("platform_context.json"), DEFAULT_CLIENT_ID)
            .unwrap();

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
fn every_state_fixture_passes_the_format_contract() {
    validate_state_fixtures(&fixtures_root()).unwrap();
}

#[test]
fn every_state_fixture_loads_with_every_populated_section_intact() {
    for (fixture, source) in fixture_dirs() {
        let dir = tempfile::tempdir().unwrap();
        copy_tree(&source, dir.path());
        let files = validate_state_fixture(dir.path()).unwrap();
        let chains_version = file_version(&files, "chain_records.json");
        load_all(dir.path());

        // Chain Record v3 carries the later sections; v1 predates them and
        // must still load with its own sections intact.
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
        let authored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("authored_turns.json")).unwrap())
                .unwrap();
        assert_eq!(
            authored["pending"]["default"]["thread_fixture"][0]["id"], "msg_cola_pending_fixture",
            "fixture {fixture}"
        );
    }
}

#[tokio::test]
async fn state_fixture_pins_are_read_by_the_startup_orphan_sweep() {
    for (fixture, source) in fixture_dirs() {
        let dir = tempfile::tempdir().unwrap();
        copy_tree(&source, dir.path());
        let platform = Arc::new(RecordingPlatform::new());
        let reminder = ReminderState::new(true, Some(dir.path().join("pinned_chats.json")));
        let feishu: Arc<dyn Platform> = platform.clone();
        reminder.clear_orphans(&feishu).await;
        assert_eq!(
            platform.reminders().await,
            vec![(
                "oc_fixture_chat".to_string(),
                false,
                vec!["ou_fixture_requester".to_string()],
                false,
            )],
            "state fixture {fixture} pin was cleared"
        );
    }
}

#[test]
fn every_state_fixture_upgrades_to_current_format_once() {
    for (_fixture, source) in fixture_dirs() {
        let dir = tempfile::tempdir().unwrap();
        copy_tree(&source, dir.path());
        let before = bytes_tree(dir.path());
        let files = validate_state_fixture(dir.path()).unwrap();
        let versions: BTreeMap<String, (u32, u32)> = files
            .into_iter()
            .map(|file| (file.relative, (file.version, file.current)))
            .collect();

        load_all(dir.path());
        let after_first = bytes_tree(dir.path());
        for (relative, (original, current)) in &versions {
            let after: serde_json::Value =
                serde_json::from_slice(&after_first[relative]).expect("rewritten JSON");
            assert_eq!(
                after["version"], *current,
                "{relative} is rewritten to the current format"
            );
            if original == current {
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
fn missing_shipped_current_format_coverage_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("state-v1-chain-v3-sessions-v1");
    copy_fixture("state-v1-chain-v3-sessions-v1", &dir);
    let error = validate_state_fixtures(root.path()).expect_err("current sessions coverage is required");
    assert!(
        error.contains("no state fixture covers shipped sessions format version 2"),
        "{error}"
    );
}

#[test]
fn missing_shipped_older_format_coverage_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("state-v1-chain-v1-sessions-v2");
    copy_fixture("state-v1-chain-v3-sessions-v2", &dir);
    let chain_path = dir.join("chain_records.json");
    let chain = std::fs::read_to_string(&chain_path).unwrap();
    let chain = chain.replacen("\"version\": 3", "\"version\": 1", 1);
    std::fs::write(&chain_path, chain).unwrap();
    let error = validate_state_fixtures(root.path()).expect_err("older sessions coverage is required");
    assert!(
        error.contains("no state fixture covers shipped sessions format version 1"),
        "{error}"
    );
}

#[test]
fn mislabeled_state_fixture_directory_is_refused() {
    let root = tempfile::tempdir().unwrap();
    copy_fixture(
        "state-v1-chain-v3-sessions-v2",
        &root.path().join("state-v1-chain-v3-sessions-v1"),
    );
    let error = validate_state_fixtures(root.path()).expect_err("a mislabeled directory is refused");
    assert!(
        error.contains("directory name must be `state-v1-chain-v3-sessions-v2`"),
        "{error}"
    );
}

#[test]
fn mixed_state_format_versions_in_one_fixture_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("state-v1-chain-v1-sessions-v1");
    copy_fixture("state-v1-chain-v1-sessions-v1", &dir);
    std::fs::write(dir.join("access.json"), r#"{"host":"ou_fixture_host"}"#).unwrap();
    let error = validate_state_fixtures(root.path()).expect_err("mixed state versions are refused");
    assert!(error.contains("mixes state format versions 0 and 1"), "{error}");
}

#[test]
fn empty_state_fixture_root_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let error = validate_state_fixtures(root.path()).expect_err("an empty root is refused");
    assert!(error.contains("contains no fixture directories"), "{error}");
}

#[test]
fn missing_state_fixture_root_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let missing = root.path().join("does-not-exist");
    let error = validate_state_fixtures(&missing).expect_err("a missing root is refused");
    assert!(error.contains("is missing"), "{error}");
}

#[test]
fn current_format_versions_are_listed_as_shipped() {
    for family in StateFormatFamily::ALL {
        let spec = family.spec();
        assert!(
            spec.shipped.contains(&spec.current),
            "{} writer version {} must be listed in shipped {:?}",
            family.label(),
            spec.current,
            spec.shipped
        );
    }
}

#[test]
fn every_shipped_format_version_stays_readable() {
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
    }
}

#[test]
fn a_future_format_version_is_refused() {
    for spec in [STATE_FORMAT, SESSIONS_FORMAT, CHAIN_RECORD_FORMAT] {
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
