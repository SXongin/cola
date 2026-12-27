//! ADR-0091's durable-state migration: a version-0 fixture written by the
//! previous release loads with every section intact, is rewritten once in the
//! current form, and a second process reading it writes nothing. The failure
//! modes — corrupt/absent fails open, a future version is refused — stay as
//! they were.

use std::path::Path;

use crate::bridge::access::AccessList;
use crate::bridge::chain::ChainRecords;
use crate::bridge::reminder::ReminderState;
use crate::bridge::session::{SESSIONS_FORMAT_VERSION, SessionStore};
use crate::bridge::surfaces::Surfaces;
use crate::bridge::terminal_record::{TerminalRunRecords, TerminalRunState};
use crate::config::{DEFAULT_CLIENT_ID, ThreadKey, ThreadOrigin};
use crate::state::STATE_FORMAT_VERSION;
use crate::state_format::CHAIN_RECORD_FORMAT_VERSION;

/// The version-0 session mapping the previous release wrote: no `version`, no
/// `client_id`, one mapped session and one pending.
const SESSIONS_V0: &str = r#"{
  "entries": [
    {
      "thread_key": { "chat_id": "chat_1", "thread_id": "chat_1" },
      "session_id": "ses_1",
      "directory": "/work/one"
    }
  ],
  "pending": [
    {
      "thread_key": { "chat_id": "chat_2", "thread_id": "chat_2" },
      "directory": "/work/two"
    }
  ]
}"#;

/// The version-1 session mapping written before Thread Origin existed. The
/// second entry deliberately spells `origin` to prove a previous format cannot
/// smuggle a cola-created claim into the migrated mapping.
const SESSIONS_V1: &str = r#"{
  "version": 1,
  "entries": [
    {
      "client_id": "default",
      "thread_key": { "chat_id": "chat_1", "thread_id": "chat_1" },
      "session_id": "ses_prev_1",
      "directory": "/work/prev-one"
    },
    {
      "client_id": "default",
      "thread_key": { "chat_id": "chat_2", "thread_id": "chat_2" },
      "session_id": "ses_prev_2",
      "directory": "/work/prev-two",
      "origin": "cola_created"
    }
  ],
  "pending": []
}"#;

/// The version-0 Chain Record: every durable section non-empty.
const CHAIN_V0: &str = r#"{
  "records": {
    "ses_1": { "card_message_id": "om_1", "message_id": "msg_1", "directory": "/work/one" }
  },
  "announcements": {
    "ses_1": { "wake_id": "wake_1", "created_ms": 7 }
  },
  "endings": {
    "ses_1": [
      {
        "run": { "key": "call_1", "call_id": "call_1" },
        "endings": [
          { "class": "evidence", "state": "shown" }
        ]
      }
    ]
  },
  "delivered": { "ses_1": "msg_delivered" }
}"#;

/// The version-0 interactive surfaces: one live block, its cached card, and one
/// standalone card.
const SURFACES_V0: &str = r#"{
  "inline": {
    "per_1": {
      "message_id": "om_1",
      "kind": "Permission",
      "session_id": "ses_1",
      "directory": "/work/one",
      "target": "ls"
    }
  },
  "cards": {
    "om_1": { "card": { "v": 1 }, "spans": [] }
  },
  "standalone": {
    "per_2": {
      "kind": "Permission",
      "message_id": "om_2",
      "summary": "ls",
      "directory": "/work/one",
      "session_id": "ses_1"
    }
  }
}"#;

const TERMINAL_V0: &str = r#"{
  "run_id": "run_1",
  "chat_id": "chat_1",
  "thread_id": "chat_1",
  "card_id": "om_card",
  "log_path": "/tmp/terminal.log",
  "command": "ls",
  "cwd": "/work/one",
  "timeout_ms": 1000,
  "pids": [4242],
  "state": "settled",
  "outcome": { "exit_code": 0, "elapsed_ms": 12, "stopped": false, "survivors": false, "output_over_limit": false }
}"#;

const TERMINAL_OWED_V0: &str = r#"{
  "run_id": "run_owed",
  "chat_id": "chat_1",
  "thread_id": "chat_1",
  "card_id": "om_owed",
  "log_path": "/tmp/owed.log",
  "command": "make",
  "cwd": "/work/one",
  "timeout_ms": 2000,
  "pids": [5151],
  "state": "settled",
  "outcome": { "exit_code": 2, "elapsed_ms": 99, "stopped": false, "survivors": true, "output_over_limit": false }
}"#;

const PINNED_V0: &str = r#"{
  "pins": [
    { "chat_id": "chat_1", "is_group": false, "user_ids": ["ou_requester"] }
  ]
}"#;

fn key(chat: &str) -> ThreadKey {
    ThreadKey::new(chat.into(), chat.into())
}

fn write_fixture(dir: &Path) {
    std::fs::write(dir.join("sessions.json"), SESSIONS_V0).unwrap();
    std::fs::write(dir.join("chain_records.json"), CHAIN_V0).unwrap();
    std::fs::write(dir.join("interactive_surfaces.json"), SURFACES_V0).unwrap();
    std::fs::write(dir.join("access.json"), r#"{ "host": "ou_host" }"#).unwrap();
    std::fs::write(dir.join("pinned_chats.json"), PINNED_V0).unwrap();
    let runs = dir.join("terminal-runs");
    std::fs::create_dir_all(&runs).unwrap();
    // The record's file name is the Chat/Topic key; ask the store for the path
    // rather than reproducing the slug rule.
    let naming = TerminalRunRecords::new(runs.clone());
    std::fs::write(naming.path(&key("chat_1")), TERMINAL_V0).unwrap();
    let owed = naming.owed();
    std::fs::create_dir_all(owed.dir()).unwrap();
    std::fs::write(owed.path("run_owed"), TERMINAL_OWED_V0).unwrap();
}

/// Every file's bytes, recursively — the nested `terminal-runs/` and its owed
/// journal are part of "the second process did not rewrite" too.
fn file_bytes(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, files: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap().filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, files);
            } else if path.is_file() {
                files.push((
                    path.strip_prefix(root).unwrap().to_string_lossy().into_owned(),
                    std::fs::read(&path).unwrap(),
                ));
            }
        }
    }
    let mut files = Vec::new();
    walk(dir, dir, &mut files);
    files.sort();
    files
}

#[test]
fn a_release_written_fixture_loads_every_section_and_upgrades_once() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());

    // Load every store the daemon does at startup.
    let sessions = SessionStore::for_client(dir.path().join("sessions.json"), DEFAULT_CLIENT_ID).unwrap();
    assert_eq!(sessions.get_active(&key("chat_1")).unwrap().session_id, "ses_1");
    assert_eq!(
        sessions.pending_for(&key("chat_2")).unwrap().directory,
        "/work/two"
    );
    assert_eq!(
        sessions.get_active(&key("chat_1")).unwrap().client_id,
        DEFAULT_CLIENT_ID
    );
    assert_eq!(
        sessions.get_active(&key("chat_1")).unwrap().origin,
        ThreadOrigin::Unknown,
        "a legacy mapping is never guessed cola-created"
    );

    let chains = ChainRecords::load_for(dir.path().join("chain_records.json"), DEFAULT_CLIENT_ID).unwrap();
    assert_eq!(
        chains.entries(),
        vec![(
            "ses_1".to_string(),
            chains.get("ses_1").expect("the migrated record")
        )]
    );
    assert_eq!(chains.announced("ses_1").unwrap().wake_id, "wake_1");
    assert_eq!(chains.endings("ses_1")[0].run.key, "call_1");
    assert_eq!(
        chains.delivered("ses_1").map(|id| id.as_str().to_string()),
        Some("msg_delivered".to_string())
    );

    let surfaces = Surfaces::open(dir.path().join("interactive_surfaces.json"), DEFAULT_CLIENT_ID).unwrap();
    let surface = surfaces.snapshot();
    assert_eq!(surface.inline.get("per_1").unwrap().message_id, "om_1");
    assert_eq!(surface.cards.get("om_1").unwrap().card["v"], 1);
    assert_eq!(surface.standalone.get("per_2").unwrap().message_id, "om_2");

    let terminals = TerminalRunRecords::open(dir.path().join("terminal-runs"), DEFAULT_CLIENT_ID).unwrap();
    let records = terminals.load_all();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].run_id, "run_1");
    assert_eq!(records[0].pids, vec![4242], "migration keeps the pids");
    assert_eq!(
        records[0].state,
        TerminalRunState::Settled,
        "migration keeps the state"
    );
    assert_eq!(
        records[0].outcome.as_ref().and_then(|outcome| outcome.exit_code),
        Some(0),
        "migration keeps the outcome"
    );
    let owed = terminals.owed().load_all().0;
    assert_eq!(owed.len(), 1);
    assert_eq!(owed[0].run_id, "run_owed");
    assert_eq!(owed[0].pids, vec![5151], "the owed journal keeps the pids");
    assert_eq!(owed[0].state, TerminalRunState::Settled);
    assert_eq!(
        owed[0].outcome.as_ref().and_then(|outcome| outcome.exit_code),
        Some(2),
        "the owed journal keeps the outcome"
    );

    // The pinned set migrates at construction, once.
    let pins_path = dir.path().join("pinned_chats.json");
    let _reminder = ReminderState::new(true, Some(pins_path.clone()));

    let access = AccessList::load(&dir.path().join("access.json"));
    assert_eq!(access.host(), Some("ou_host"));

    // Every file now carries the current version and the default client id.
    for name in [
        "sessions.json",
        "chain_records.json",
        "interactive_surfaces.json",
        "access.json",
        "pinned_chats.json",
    ] {
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(name)).unwrap()).unwrap();
        let expected = match name {
            "sessions.json" => SESSIONS_FORMAT_VERSION,
            // The Chain Record's own format version (ADR-0127); its module
            // pins the constant.
            "chain_records.json" => CHAIN_RECORD_FORMAT_VERSION,
            _ => STATE_FORMAT_VERSION,
        };
        assert_eq!(raw["version"], expected, "{name} is versioned");
    }
    for name in ["sessions.json", "chain_records.json", "interactive_surfaces.json"] {
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(name)).unwrap()).unwrap();
        assert!(
            raw.to_string().contains(DEFAULT_CLIENT_ID),
            "{name} records the default client"
        );
    }
    let terminal_raw = std::fs::read_to_string(
        dir.path()
            .join("terminal-runs")
            .read_dir()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path(),
    )
    .unwrap();
    let terminal: serde_json::Value = serde_json::from_str(&terminal_raw).unwrap();
    assert_eq!(terminal["version"], STATE_FORMAT_VERSION);
    assert_eq!(terminal["client_id"], DEFAULT_CLIENT_ID);

    let owed_raw = std::fs::read_to_string(terminals.owed().path("run_owed")).unwrap();
    let owed_json: serde_json::Value = serde_json::from_str(&owed_raw).unwrap();
    assert_eq!(owed_json["version"], STATE_FORMAT_VERSION);
    assert_eq!(owed_json["client_id"], DEFAULT_CLIENT_ID);
    assert_eq!(owed_json["pids"][0], 5151);
    assert_eq!(owed_json["state"], "settled");
    assert_eq!(owed_json["outcome"]["exit_code"], 2);

    // Exactly once: a second process reads the current versions and writes
    // nothing.
    let before = file_bytes(dir.path());
    let sessions = SessionStore::for_client(dir.path().join("sessions.json"), DEFAULT_CLIENT_ID).unwrap();
    assert_eq!(sessions.writes(), 0, "a current-version mapping is not rewritten");
    let chains = ChainRecords::load_for(dir.path().join("chain_records.json"), DEFAULT_CLIENT_ID).unwrap();
    assert_eq!(chains.writes(), 0, "a version-1 Chain Record is not rewritten");
    let _ = Surfaces::open(dir.path().join("interactive_surfaces.json"), DEFAULT_CLIENT_ID).unwrap();
    let _ = TerminalRunRecords::open(dir.path().join("terminal-runs"), DEFAULT_CLIENT_ID).unwrap();
    let _ = AccessList::load(&dir.path().join("access.json"));
    let _ = ReminderState::new(true, Some(pins_path));
    assert_eq!(
        before,
        file_bytes(dir.path()),
        "the second process writes nothing"
    );
}

#[test]
fn a_version_one_mapping_loads_entries_as_unknown_and_rewrites_current() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.json");
    std::fs::write(&path, SESSIONS_V1).unwrap();

    let store = SessionStore::for_client(path.clone(), DEFAULT_CLIENT_ID).unwrap();
    let first = store.get_active(&key("chat_1")).expect("the first v1 entry");
    assert_eq!(first.session_id, "ses_prev_1");
    assert_eq!(first.directory, "/work/prev-one");
    assert_eq!(first.origin, ThreadOrigin::Unknown);
    let second = store.get_active(&key("chat_2")).expect("the second v1 entry");
    assert_eq!(second.session_id, "ses_prev_2");
    assert_eq!(second.directory, "/work/prev-two");
    assert_eq!(
        second.origin,
        ThreadOrigin::Unknown,
        "a previous-format entry is never cola-created, even if its JSON spells so"
    );

    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["version"], SESSIONS_FORMAT_VERSION);
    for entry in raw["entries"].as_array().unwrap() {
        assert_eq!(entry["origin"], "unknown");
    }

    let before = std::fs::read(&path).unwrap();
    let reloaded = SessionStore::for_client(path.clone(), DEFAULT_CLIENT_ID).unwrap();
    assert_eq!(
        reloaded.writes(),
        0,
        "the migrated mapping is not rewritten again"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(
        reloaded.get_active(&key("chat_2")).unwrap().origin,
        ThreadOrigin::Unknown
    );
}

#[test]
fn a_version_one_mapping_with_unrecognized_origin_loads_unknown_and_keeps_every_field() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.json");
    let fixture = r#"{
      "version": 1,
      "entries": [
        {
          "client_id": "default",
          "thread_key": { "chat_id": "chat_1", "thread_id": "chat_1" },
          "session_id": "ses_future",
          "directory": "/work/future",
          "origin": "future_value",
          "agent": "build",
          "model": "provider/model",
          "auto_accept": true
        },
        {
          "client_id": "default",
          "thread_key": { "chat_id": "chat_2", "thread_id": "chat_2" },
          "session_id": "ses_numeric",
          "directory": "/work/numeric",
          "origin": 7
        },
        {
          "client_id": "default",
          "thread_key": { "chat_id": "chat_3", "thread_id": "chat_3" },
          "session_id": "ses_null",
          "directory": "/work/null",
          "origin": null
        }
      ],
      "pending": []
    }"#;
    std::fs::write(&path, fixture).unwrap();

    let store = SessionStore::for_client(path.clone(), DEFAULT_CLIENT_ID).unwrap();
    let future = store.get_active(&key("chat_1")).expect("the future-origin entry");
    assert_eq!(future.session_id, "ses_future");
    assert_eq!(future.directory, "/work/future");
    assert_eq!(future.origin, ThreadOrigin::Unknown);
    assert_eq!(
        future.agent.as_deref(),
        Some("build"),
        "other entry fields survive"
    );
    assert_eq!(future.model.as_deref(), Some("provider/model"));
    assert!(future.auto_accept);
    for (chat, session, directory) in [
        ("chat_2", "ses_numeric", "/work/numeric"),
        ("chat_3", "ses_null", "/work/null"),
    ] {
        let entry = store.get_active(&key(chat)).expect("the migrated entry");
        assert_eq!(entry.session_id, session);
        assert_eq!(entry.directory, directory);
        assert_eq!(
            entry.origin,
            ThreadOrigin::Unknown,
            "an unrecognized or non-string origin is never guessed cola-created"
        );
    }

    let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(raw["version"], SESSIONS_FORMAT_VERSION);
    let entries = raw["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3, "no mapping is dropped by the migration");
    for entry in entries {
        assert_eq!(entry["origin"], "unknown");
    }
    let future_raw = entries
        .iter()
        .find(|entry| entry["session_id"] == "ses_future")
        .expect("the future-origin mapping is rewritten");
    assert_eq!(future_raw["thread_key"]["chat_id"], "chat_1");
    assert_eq!(future_raw["thread_key"]["thread_id"], "chat_1");
    assert_eq!(future_raw["directory"], "/work/future");
    assert_eq!(future_raw["agent"], "build");
    assert_eq!(future_raw["model"], "provider/model");
    assert_eq!(future_raw["auto_accept"], true);

    let reloaded = SessionStore::for_client(path, DEFAULT_CLIENT_ID).unwrap();
    assert_eq!(
        reloaded.writes(),
        0,
        "the migrated mapping is not rewritten again"
    );
}

#[test]
fn a_current_format_mapping_with_unrecognized_origin_keeps_the_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.json");
    let fixture = format!(
        r#"{{
          "version": {SESSIONS_FORMAT_VERSION},
          "entries": [
            {{
              "client_id": "default",
              "thread_key": {{ "chat_id": "chat_1", "thread_id": "chat_1" }},
              "session_id": "ses_future",
              "directory": "/work/future",
              "origin": "future_value"
            }},
            {{
              "client_id": "default",
              "thread_key": {{ "chat_id": "chat_2", "thread_id": "chat_2" }},
              "session_id": "ses_created",
              "directory": "/work/created",
              "origin": "cola_created"
            }}
          ],
          "pending": []
        }}"#
    );
    std::fs::write(&path, fixture).unwrap();

    let store = SessionStore::for_client(path.clone(), DEFAULT_CLIENT_ID).unwrap();
    let future = store
        .get_active(&key("chat_1"))
        .expect("the future-origin mapping");
    assert_eq!(future.session_id, "ses_future");
    assert_eq!(future.directory, "/work/future");
    assert_eq!(future.origin, ThreadOrigin::Unknown);
    let created = store
        .get_active(&key("chat_2"))
        .expect("the known-origin mapping");
    assert_eq!(created.session_id, "ses_created");
    assert_eq!(created.origin, ThreadOrigin::ColaCreated);

    let reloaded = SessionStore::for_client(path, DEFAULT_CLIENT_ID).unwrap();
    assert_eq!(
        reloaded.writes(),
        0,
        "a current-version mapping is not wiped or rewritten"
    );
}

#[tokio::test]
async fn creation_records_cola_created_origin_after_reload() {
    use crate::bridge::test_support::{
        MockBackend, build_app, incoming, realistic_parts, seed_entry, send_command, test_config,
        test_work_dir,
    };

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions_path = dir.path().join("sessions.json");
    let cfg = test_config(&sessions_path);
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = crate::paths::canonical_or_plain(proj.path())
        .to_string_lossy()
        .to_string();
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key("chat_1"), "ses_old", proj_dir),
    )
    .await;
    send_command(&app, "/new", "msg_new").await;
    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;
    let mapped = app
        .sessions
        .lock()
        .await
        .get_active(&key("chat_1"))
        .cloned()
        .expect("the materialised mapping");

    let reloaded = SessionStore::for_client(sessions_path, DEFAULT_CLIENT_ID).unwrap();
    let entry = reloaded.get_active(&key("chat_1")).expect("reloaded mapping");
    assert_eq!(entry.origin, ThreadOrigin::ColaCreated);
    assert_eq!(entry.session_id, mapped.session_id);
    assert_eq!(entry.thread_key, key("chat_1"));
}

#[tokio::test]
async fn fresh_session_creation_records_cola_created_origin_after_reload() {
    use crate::bridge::test_support::{
        MockBackend, build_app, incoming, realistic_parts, seed_entry, test_config, test_work_dir,
    };

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions_path = dir.path().join("sessions.json");
    let cfg = test_config(&sessions_path);
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_id("ses_fresh");
    backend.stale_session_mapping();
    let (app, _platform) = build_app(cfg, backend).await;
    let proj = tempfile::tempdir().unwrap();
    let proj_dir = crate::paths::canonical_or_plain(proj.path())
        .to_string_lossy()
        .to_string();
    seed_entry(
        &app,
        crate::config::SessionEntry::new(key("chat_1"), "ses_dead", proj_dir),
    )
    .await;

    app.handle_message(incoming(
        "msg_1".into(),
        "chat_1".into(),
        "p2p".into(),
        None,
        "hi".into(),
        None,
    ))
    .await;

    let reloaded = SessionStore::for_client(sessions_path, DEFAULT_CLIENT_ID).unwrap();
    let entry = reloaded
        .get_active(&key("chat_1"))
        .expect("the recreated mapping");
    assert_eq!(entry.session_id, "ses_fresh");
    assert_eq!(
        entry.origin,
        ThreadOrigin::ColaCreated,
        "a 404 recreate goes through create_fresh_session and records cola-created"
    );
}

#[tokio::test]
async fn same_thread_switch_preserves_cola_created_origin_after_reload() {
    use crate::bridge::test_support::{
        MockBackend, build_app, list_session, realistic_parts, seed_entry, send_command, test_config,
        test_work_dir,
    };

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions_path = dir.path().join("sessions.json");
    let cfg = test_config(&sessions_path);
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_owned123abc",
        "本项目会话",
        "/work/cola",
        100,
    )]);
    let (app, _platform) = build_app(cfg, backend).await;
    let mut entry = crate::config::SessionEntry::new(key("chat_1"), "ses_owned123abc", "/work/cola");
    entry.origin = ThreadOrigin::ColaCreated;
    seed_entry(&app, entry).await;

    // `/switch <keyword>` hits the thread's mapped session and re-activates it;
    // the store must keep its recorded origin instead of recording Adopted.
    send_command(&app, "/switch 本项目", "msg_switch").await;

    let reloaded = SessionStore::for_client(sessions_path, DEFAULT_CLIENT_ID).unwrap();
    let entry = reloaded.get_active(&key("chat_1")).expect("reloaded mapping");
    assert_eq!(entry.session_id, "ses_owned123abc");
    assert_eq!(entry.origin, ThreadOrigin::ColaCreated);
}

#[tokio::test]
async fn takeover_records_adopted_origin_after_reload() {
    use crate::bridge::test_support::{
        MockBackend, build_app, list_session, realistic_parts, send_command, test_config, test_work_dir,
    };

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let sessions_path = dir.path().join("sessions.json");
    let cfg = test_config(&sessions_path);
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_foreign123abc",
        "外部会话",
        "/work/foreign",
        100,
    )]);
    let (app, _platform) = build_app(cfg, backend).await;
    send_command(&app, "/switch ses_foreign123abc", "msg_switch").await;

    let reloaded = SessionStore::for_client(sessions_path, DEFAULT_CLIENT_ID).unwrap();
    let entry = reloaded.get_active(&key("chat_1")).expect("reloaded mapping");
    assert_eq!(entry.origin, ThreadOrigin::Adopted);
    assert_eq!(entry.session_id, "ses_foreign123abc");
    assert_eq!(entry.directory, "/work/foreign");
    assert_eq!(entry.thread_key, key("chat_1"));
}

#[test]
fn a_corrupt_or_absent_file_still_fails_open() {
    let dir = tempfile::tempdir().unwrap();

    // Absent: empty stores, no error.
    let sessions = SessionStore::for_client(dir.path().join("sessions.json"), DEFAULT_CLIENT_ID).unwrap();
    assert!(sessions.all_entries().is_empty());
    let chains = ChainRecords::load_for(dir.path().join("chain_records.json"), DEFAULT_CLIENT_ID).unwrap();
    assert!(chains.entries().is_empty());
    let surfaces = Surfaces::open(dir.path().join("interactive_surfaces.json"), DEFAULT_CLIENT_ID).unwrap();
    assert!(surfaces.snapshot().inline.is_empty());

    // Corrupt: the same empty stores, and the bytes are left for a human to
    // inspect instead of being replaced by an empty version-1 file.
    let corrupt = dir.path().join("corrupt");
    std::fs::create_dir_all(&corrupt).unwrap();
    std::fs::write(corrupt.join("sessions.json"), "{not json").unwrap();
    std::fs::write(corrupt.join("chain_records.json"), "{not json").unwrap();
    std::fs::write(corrupt.join("interactive_surfaces.json"), "{not json").unwrap();
    let sessions = SessionStore::for_client(corrupt.join("sessions.json"), DEFAULT_CLIENT_ID).unwrap();
    assert!(sessions.all_entries().is_empty());
    let chains = ChainRecords::load_for(corrupt.join("chain_records.json"), DEFAULT_CLIENT_ID).unwrap();
    assert!(chains.entries().is_empty());
    let surfaces = Surfaces::open(corrupt.join("interactive_surfaces.json"), DEFAULT_CLIENT_ID).unwrap();
    assert!(surfaces.snapshot().inline.is_empty());
    for name in ["sessions.json", "chain_records.json", "interactive_surfaces.json"] {
        assert_eq!(
            std::fs::read_to_string(corrupt.join(name)).unwrap(),
            "{not json",
            "{name} is untouched"
        );
    }

    let terminals = TerminalRunRecords::open(corrupt.join("terminal-runs"), DEFAULT_CLIENT_ID).unwrap();
    assert!(terminals.load_all().is_empty());

    // Valid JSON with a body the version-0 shape cannot parse: fail open, and
    // leave the bytes alone (only a parsed version-0 body is migrated).
    let wrong_shape = r#"{"entries":"not a list"}"#;
    std::fs::write(corrupt.join("sessions.json"), wrong_shape).unwrap();
    let sessions = SessionStore::for_client(corrupt.join("sessions.json"), DEFAULT_CLIENT_ID).unwrap();
    assert!(sessions.all_entries().is_empty());
    assert_eq!(
        std::fs::read_to_string(corrupt.join("sessions.json")).unwrap(),
        wrong_shape,
        "an unparsable version-0 body is not rewritten"
    );
}

#[test]
fn a_future_version_refuses_to_load_instead_of_reading_version_zero() {
    let dir = tempfile::tempdir().unwrap();
    let future = format!(
        "{{\"version\": {}, \"entries\": []}}",
        SESSIONS_FORMAT_VERSION + 1
    );
    std::fs::write(dir.path().join("sessions.json"), &future).unwrap();
    let error = SessionStore::for_client(dir.path().join("sessions.json"), DEFAULT_CLIENT_ID)
        .err()
        .expect("a future sessions.json is refused");
    assert!(
        error.to_string().contains(&format!(
            "unsupported format version {}",
            SESSIONS_FORMAT_VERSION + 1
        )),
        "the existing version error names the future version: {error}"
    );

    let chain = format!(
        "{{\"version\": {}, \"records\": {{}}}}",
        CHAIN_RECORD_FORMAT_VERSION + 1
    );
    std::fs::write(dir.path().join("chain_records.json"), &chain).unwrap();
    assert!(
        ChainRecords::load_for(dir.path().join("chain_records.json"), DEFAULT_CLIENT_ID).is_err(),
        "a future chain_records.json is refused"
    );

    let surfaces = format!("{{\"version\": {}, \"inline\": {{}}}}", STATE_FORMAT_VERSION + 1);
    std::fs::write(dir.path().join("interactive_surfaces.json"), &surfaces).unwrap();
    assert!(
        Surfaces::open(dir.path().join("interactive_surfaces.json"), DEFAULT_CLIENT_ID).is_err(),
        "a future interactive_surfaces.json is refused"
    );

    let runs = dir.path().join("terminal-runs");
    std::fs::create_dir_all(&runs).unwrap();
    let mut record: serde_json::Value = serde_json::from_str(TERMINAL_V0).unwrap();
    record["version"] = serde_json::json!(STATE_FORMAT_VERSION + 1);
    std::fs::write(runs.join("chat.json"), record.to_string()).unwrap();
    assert!(
        TerminalRunRecords::open(runs, DEFAULT_CLIENT_ID).is_err(),
        "a future terminal record is refused"
    );

    let access = format!(
        "{{\"version\": {}, \"host\": \"ou_host\"}}",
        STATE_FORMAT_VERSION + 1
    );
    std::fs::write(dir.path().join("access.json"), &access).unwrap();
    let list = AccessList::load(&dir.path().join("access.json"));
    assert_eq!(list.host(), None, "a future Access List is not read as version 0");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("access.json")).unwrap(),
        access,
        "a refused file is never rewritten"
    );

    let malformed_sessions = r#"{"version":"2-beta","entries":[]}"#;
    std::fs::write(dir.path().join("sessions.json"), malformed_sessions).unwrap();
    assert!(
        SessionStore::for_client(dir.path().join("sessions.json"), DEFAULT_CLIENT_ID).is_err(),
        "a suffixed version string is refused, not read as 0"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sessions.json")).unwrap(),
        malformed_sessions
    );

    let malformed = r#"{"version":"2-beta","host":"ou_host"}"#;
    std::fs::write(dir.path().join("access.json"), malformed).unwrap();
    let list = AccessList::load(&dir.path().join("access.json"));
    assert_eq!(list.host(), None, "a malformed Access List version is refused");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("access.json")).unwrap(),
        malformed,
        "a malformed version is left untouched"
    );

    let malformed_pins = r#"{"version":"2-beta","pins":[]}"#;
    std::fs::write(dir.path().join("pinned_chats.json"), malformed_pins).unwrap();
    let _ = ReminderState::new(true, Some(dir.path().join("pinned_chats.json")));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("pinned_chats.json")).unwrap(),
        malformed_pins,
        "a malformed pin version is left untouched"
    );

    // The file is untouched — refusing must never rewrite what it cannot read.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sessions.json")).unwrap(),
        malformed_sessions
    );
}
