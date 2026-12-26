//! `/client <id>` idle switch (ADR-0145): target validation against the real
//! config file, the target Preflight, the idle write/clear/restart boundary,
//! the Pending Session clearing store operation, and the successor
//! announcement.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::backend::Backend;
use crate::backend::lifecycle::{AttachmentStatus, ClientReport, ClientState};
use crate::bridge::command::{RestartKind, RestartNotify};
use crate::bridge::services::{BridgeServices, RestartAction};
use crate::bridge::session::{PendingClaim, PendingEntry, SessionStore};
use crate::bridge::test_support::*;
use crate::config::{Config, SessionEntry, ThreadKey};
use crate::feishu::card::element::ElementTag;

const OPENCODE_CLIENTS: &str = "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\nkind = \"opencode\"\n";

fn config_text(default_client: Option<&str>, clients: &str) -> String {
    let mut text = String::from(
        "# keep this comment\n[feishu]\napp_id = \"app\"\napp_secret = \"secret\"\n\n\
         [opencode]\nurl = \"http://localhost:1\"\nmodel = \"test/model\"\n\n",
    );
    text.push_str(clients);
    text.push_str("\n[bridge]\n");
    if let Some(id) = default_client {
        text.push_str(&format!("default_client = \"{id}\" # current agent client\n"));
    }
    text.push_str("log_days = 14\n");
    text
}

fn write_config(root: &Path, content: &str) -> PathBuf {
    let dir = root.join("config");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("cola.toml");
    std::fs::write(&path, content).unwrap();
    path
}

fn app_config_for(root: &Path, content: &str) -> Config {
    let parsed: Config = toml::from_str(content).unwrap();
    let mut cfg = test_config(&root.join("sessions.json"));
    cfg.opencode = parsed.opencode;
    cfg.bridge.default_client = parsed.bridge.default_client;
    cfg.clients = parsed.clients;
    cfg
}

struct ScriptedRestart {
    calls: Arc<AtomicUsize>,
    fail_remaining: AtomicUsize,
    error: &'static str,
}

impl ScriptedRestart {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            fail_remaining: AtomicUsize::new(0),
            error: "scripted restart failed",
        })
    }

    fn failing(times: usize, error: &'static str) -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            fail_remaining: AtomicUsize::new(times),
            error,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl RestartAction for ScriptedRestart {
    async fn restart(&self, _flow: &crate::bridge::handles::FlowHandles) -> std::io::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let remaining = self.fail_remaining.load(Ordering::SeqCst);
        if remaining > 0 {
            self.fail_remaining.fetch_sub(1, Ordering::SeqCst);
            return Err(std::io::Error::other(self.error));
        }
        Ok(())
    }
}

fn services(
    restart: Arc<dyn RestartAction>,
    probe: impl Fn(&str) -> Option<Arc<dyn Backend>> + Send + Sync + 'static,
) -> BridgeServices {
    BridgeServices {
        target_probe: Arc::new(move |_cfg, target_id| probe(target_id)),
        restart,
    }
}

fn codex_report(state: ClientState) -> ClientReport {
    ClientReport {
        endpoint: "unix:///tmp/codex-home/app-server-control/app-server-control.sock".into(),
        state,
        detail: "daemon at /tmp/codex-home/app-server-control/app-server-control.sock".into(),
        runtime_binary: Some("/managed/bin/codex".into()),
        version: Some("0.166.0".into()),
        platform: Some("unix/linux".into()),
        surface_source: Some("pinned 0.166.0".into()),
        capabilities: Vec::new(),
        user_clients: Vec::new(),
        client_binary: Some("/usr/bin/codex".into()),
    }
}

fn codex_probe(state: ClientState) -> Arc<dyn Backend> {
    let mut mock = MockBackend::new(realistic_parts());
    mock.client_report = Some(codex_report(state));
    Arc::new(mock)
}

fn opencode_attached_probe() -> Arc<dyn Backend> {
    let mut mock = MockBackend::new(realistic_parts());
    mock.attachment = Some(AttachmentStatus {
        url: "http://localhost:1".into(),
        pid: 7,
        generation: Some("v2".into()),
        evidence: String::new(),
        other_servers: Vec::new(),
    });
    Arc::new(mock)
}

fn opencode_failing_probe() -> Arc<dyn Backend> {
    let mut mock = MockBackend::new(realistic_parts());
    mock.attachment_error = Some("process table unavailable".into());
    Arc::new(mock)
}

struct SwitchEnv {
    _root: tempfile::TempDir,
    app: Arc<App>,
    platform: Arc<RecordingPlatform>,
    config_path: PathBuf,
    sessions_path: PathBuf,
}

async fn build_env(content: &str, app_content: Option<&str>, services: BridgeServices) -> SwitchEnv {
    build_env_with_backend(
        content,
        app_content,
        services,
        Arc::new(MockBackend::new(realistic_parts())),
    )
    .await
}

async fn build_env_with_backend(
    content: &str,
    app_content: Option<&str>,
    services: BridgeServices,
    backend: Arc<dyn Backend>,
) -> SwitchEnv {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join(".cola")).unwrap();
    let config_path = write_config(root.path(), content);
    let cfg = app_config_for(root.path(), app_content.unwrap_or(content));
    let platform = Arc::new(RecordingPlatform::new());
    let layout =
        crate::state::StateLayout::new(cfg.bridge.session_file.clone(), Some(root.path().to_path_buf()));
    let app = Arc::new(
        App::with_layout_and_services(
            cfg,
            layout,
            config_path.clone(),
            backend,
            platform.clone(),
            services,
        )
        .unwrap(),
    );
    app.completion_notice_delay_ms.store(0, Ordering::Relaxed);
    SwitchEnv {
        sessions_path: root.path().join("sessions.json"),
        _root: root,
        app,
        platform,
        config_path,
    }
}

async fn replied_texts(platform: &RecordingPlatform) -> Vec<String> {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyText { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn saved_store(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn saved_entry_ids(path: &Path) -> Vec<String> {
    saved_store(path)["entries"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry["session_id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn read_notify(app: &Arc<App>) -> RestartNotify {
    let path = crate::bridge::command::restart_notify_path(&app.layout);
    let raw = std::fs::read_to_string(path).expect("the switch wrote the restart notice");
    serde_json::from_str(&raw).unwrap()
}

async fn seed_two_pendings(app: &Arc<App>) {
    for (chat, dir) in [("chat_2", "/work/pending-a"), ("chat_3", "/work/pending-b")] {
        seed_pending(
            app,
            PendingEntry::new(ThreadKey::new(chat.into(), chat.into()), dir),
        )
        .await;
    }
}

async fn seed_mapped_session(app: &Arc<App>, session_id: &str) {
    seed_entry(
        app,
        SessionEntry::new(
            ThreadKey::new("chat_4".into(), "chat_4".into()),
            session_id,
            "/work/mapped",
        ),
    )
    .await;
}

/// Bare `/client` returns temporary usage text (the selector card follows)
/// without touching the config, Pending Sessions, or restart action.
#[tokio::test]
async fn bare_client_returns_usage_without_mutating_anything() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client", "msg_client_help").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("/client [id]"), "{}", texts[0]);
    assert!(texts[0].contains("Agent Client"), "{}", texts[0]);
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// An unknown id refuses with the configured ids (including the implicit
/// `default`) and changes neither the file, Pending Sessions, nor restart.
#[tokio::test]
async fn unknown_client_id_lists_available_ids_and_changes_nothing() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;
    seed_mapped_session(&env.app, "ses_keep").await;

    send_command(&env.app, "/client ghost", "msg_client_unknown").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    for expected in ["ghost", "default", "ada", "bob"] {
        assert!(texts[0].contains(expected), "missing {expected}: {}", texts[0]);
    }
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    assert_eq!(restart.calls(), 0);
}

/// Asking for the already-active id is a no-op notice: no write, no clear,
/// no restart.
#[tokio::test]
async fn already_active_client_id_is_a_no_op_notice() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client ada", "msg_client_noop").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("无需切换"), "{}", texts[0]);
    assert!(texts[0].contains("Agent Client"), "{}", texts[0]);
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// The implicit `default` client is also a no-op when it is the running one.
#[tokio::test]
async fn implicit_default_already_active_is_a_no_op_notice() {
    let _wd = test_work_dir();
    let content = config_text(None, OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client default", "msg_client_default_noop").await;

    let texts = replied_texts(&env.platform).await;
    assert!(
        texts[0].contains("无需切换") && texts[0].contains("`default`"),
        "{texts:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(restart.calls(), 0);
}

/// A structurally invalid candidate refuses naming the offending key and
/// leaves the file and Pending Sessions untouched.
#[tokio::test]
async fn structural_error_refuses_naming_the_offending_key() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let disk_content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\nkind = \"opencode\"\nunknown_setting = 1\n",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(
        &disk_content,
        Some(&app_content),
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client bob", "msg_client_broken").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("clients.bob.unknown_setting"),
        "the offending key is named: {}",
        texts[0]
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), disk_content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// A failed target Preflight refuses naming the failed check label and
/// detail, before any write.
#[tokio::test]
async fn failed_preflight_refuses_naming_the_check_and_detail() {
    let _wd = test_work_dir();
    let content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\nkind = \"opencode\"\nstart_server = \"never\"\n",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |id| match id {
            "bob" => Some(opencode_failing_probe()),
            _ => Some(opencode_attached_probe()),
        }),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client bob", "msg_client_preflight").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("共享 OpenCode 服务器"), "{}", texts[0]);
    assert!(texts[0].contains("process table unavailable"), "{}", texts[0]);
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// A startable-but-absent service is a Warn hint, not a refusal.
#[cfg(not(windows))]
#[tokio::test]
async fn startable_absent_service_is_allowed_as_a_hint() {
    let _wd = test_work_dir();
    let content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\nkind = \"codex\"\nstart_server = \"auto\"\n",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |id| match id {
            "bob" => Some(codex_probe(ClientState::Absent)),
            _ => Some(opencode_attached_probe()),
        }),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client bob", "msg_client_codex").await;

    let texts = replied_texts(&env.platform).await;
    assert!(
        texts[0].contains("Agent Client") && texts[0].contains("`bob`"),
        "{texts:?}"
    );
    assert!(texts[0].contains("提示"), "the Warn hint is surfaced: {texts:?}");
    let parsed: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(parsed.active_client().unwrap().id, "bob");
    assert_eq!(restart.calls(), 1);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
}

/// An idle valid switch writes only `bridge.default_client` with the shared
/// preserving writer, clears every Pending Session in one persisted commit,
/// preserves mappings/chain/surfaces/terminal records, writes the notice, and
/// invokes the restart action exactly once.
#[tokio::test]
async fn idle_switch_writes_only_the_key_clears_pendings_and_restarts_once() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace(
        "default_client = \"ada\" # current agent client",
        "default_client = \"bob\" # current agent client",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_mapped_session(&env.app, "ses_keep").await;
    seed_two_pendings(&env.app).await;
    let chains_path = env.app.layout.chain_records();
    let surfaces_path = env.app.layout.interactive_surfaces();
    let terminal_dir = env.app.layout.terminal_runs();
    let terminal_sentinel = terminal_dir.join("sentinel");
    std::fs::create_dir_all(&terminal_dir).unwrap();
    std::fs::write(&chains_path, b"chain-sentinel").unwrap();
    std::fs::write(&surfaces_path, b"surface-sentinel").unwrap();
    std::fs::write(&terminal_sentinel, b"terminal-sentinel").unwrap();

    send_command(&env.app, "/client bob", "msg_switch").await;

    let updated = std::fs::read_to_string(&env.config_path).unwrap();
    assert_eq!(updated, expected, "only bridge.default_client changed");
    let parsed: Config = toml::from_str(&updated).unwrap();
    let active = parsed.active_client().unwrap();
    assert_eq!(active.id, "bob");
    assert_eq!(active.kind, crate::config::ClientKind::Opencode);
    assert_eq!(parsed.bridge.log_days, 14);
    assert_eq!(parsed.opencode.model.as_deref(), Some("test/model"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&env.config_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the written config is owner-only");
    }
    let names: Vec<String> = std::fs::read_dir(env.config_path.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["cola.toml".to_string()], "no backup or temp file");

    let store = saved_store(&env.sessions_path);
    assert!(
        store["pending"].as_array().is_none_or(Vec::is_empty),
        "all Pending Sessions are absent from the persisted file: {store}"
    );
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    {
        let guard = env.app.sessions.lock().await;
        assert!(
            guard
                .pending_for(&ThreadKey::new("chat_2".into(), "chat_2".into()))
                .is_none()
        );
        assert!(
            guard
                .pending_for(&ThreadKey::new("chat_3".into(), "chat_3".into()))
                .is_none()
        );
    }
    assert_eq!(std::fs::read(&chains_path).unwrap(), b"chain-sentinel");
    assert_eq!(std::fs::read(&surfaces_path).unwrap(), b"surface-sentinel");
    assert_eq!(std::fs::read(&terminal_sentinel).unwrap(), b"terminal-sentinel");

    assert_eq!(restart.calls(), 1, "the restart action is invoked once");
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("bob"));
    assert_eq!(notify.chat_id, "chat_1");
    assert_eq!(notify.thread_id.as_deref(), Some("chat_1"));
    assert_eq!(notify.message_id.as_deref(), Some("msg_switch"));
    let texts = replied_texts(&env.platform).await;
    assert!(
        texts[0].contains("Agent Client") && texts[0].contains("`bob`"),
        "{texts:?}"
    );
    assert!(!texts[0].contains("runtime"), "{texts:?}");
    assert_eq!(env.app.active_client_id, "ada", "the test process never exits");
}

/// Switching back to the implicit OpenCode client writes an explicit
/// `default_client = "default"`.
#[tokio::test]
async fn switch_back_to_default_writes_explicit_default_value() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace("default_client = \"ada\"", "default_client = \"default\"");
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client default", "msg_switch_default").await;

    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    let parsed: Config = toml::from_str(&expected).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("default"));
    let active = parsed.active_client().unwrap();
    assert_eq!(active.id, "default");
    assert_eq!(active.kind, crate::config::ClientKind::Opencode);
    assert_eq!(restart.calls(), 1);
    assert_eq!(read_notify(&env.app).target_client.as_deref(), Some("default"));
}

/// A restart failure after the write replies with the error, keeps the new
/// config value, leaves this process on the old client, and lets a later
/// `/client <old>` switch the config back.
#[tokio::test]
async fn restart_failure_keeps_config_and_a_later_old_client_switches_back() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::failing(1, "spawn denied");
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client bob", "msg_switch_fail").await;

    let texts = replied_texts(&env.platform).await;
    assert!(
        texts.iter().any(|text| text.contains("重启失败：spawn denied")),
        "{texts:?}"
    );
    let updated = std::fs::read_to_string(&env.config_path).unwrap();
    let parsed: Config = toml::from_str(&updated).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
    assert_eq!(env.app.active_client_id, "ada");
    assert_eq!(restart.calls(), 1);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());

    send_command(&env.app, "/client ada", "msg_switch_back").await;

    let switched_back = std::fs::read_to_string(&env.config_path).unwrap();
    let parsed: Config = toml::from_str(&switched_back).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("ada"));
    assert_eq!(restart.calls(), 2);
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("ada"));
}

/// A hand edit that changes the target's viability while Preflight is
/// awaiting its probe is caught by the commit loop: the source-unchanged
/// write refuses the stale candidate, and the retry re-runs structural
/// validation and target Preflight on the changed bytes, refusing before any
/// write/clear/restart.
#[tokio::test]
async fn source_change_during_preflight_is_rechecked_and_refused() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let blocking_content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\nkind = \"opencode\"\nstart_server = \"never\"\n",
    );
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join(".cola")).unwrap();
    let config_path = write_config(root.path(), &content);
    let cfg = app_config_for(root.path(), &content);
    let platform = Arc::new(RecordingPlatform::new());
    let layout =
        crate::state::StateLayout::new(cfg.bridge.session_file.clone(), Some(root.path().to_path_buf()));
    let restart = ScriptedRestart::new();
    let probe_path = config_path.clone();
    let probe_content = blocking_content.clone();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls_for_closure = Arc::clone(&probe_calls);
    let service = services(restart.clone(), move |_id| {
        let call = calls_for_closure.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 2 {
            std::fs::write(&probe_path, &probe_content).unwrap();
        }
        if call >= 3 {
            Some(opencode_failing_probe())
        } else {
            Some(opencode_attached_probe())
        }
    });
    let app = Arc::new(
        App::with_layout_and_services(
            cfg,
            layout,
            config_path.clone(),
            Arc::new(MockBackend::new(realistic_parts())),
            platform.clone(),
            service,
        )
        .unwrap(),
    );
    app.completion_notice_delay_ms.store(0, Ordering::Relaxed);
    let sessions_path = root.path().join("sessions.json");
    seed_two_pendings(&app).await;

    send_command(&app, "/client bob", "msg_switch_race").await;

    let texts = replied_texts(&platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("Startup-viability Preflight 未通过")
            && texts[0].contains("共享 OpenCode 服务器")
            && texts[0].contains("process table unavailable"),
        "the changed target's failed Preflight is named: {}",
        texts[0]
    );
    assert!(
        probe_calls.load(Ordering::SeqCst) >= 3,
        "the commit retry re-ran Preflight on the changed bytes"
    );
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        blocking_content,
        "the concurrent hand edit is preserved, not overwritten"
    );
    assert_eq!(saved_pending_dirs(&sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&app.layout).exists());
}

/// A failed post-write notification reply is best-effort: the committed
/// switch still requests the restart exactly once.
#[tokio::test]
async fn progress_reply_failure_still_restarts_after_committed_switch() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;
    env.platform.fail_reply_text_count.store(1, Ordering::SeqCst);

    send_command(&env.app, "/client bob", "msg_switch_reply_fail").await;

    let updated = std::fs::read_to_string(&env.config_path).unwrap();
    let parsed: Config = toml::from_str(&updated).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(restart.calls(), 1);
    assert_eq!(read_notify(&env.app).target_client.as_deref(), Some("bob"));
}

/// A failed progress reply still attempts the restart, and a failed restart
/// reports its error reply when the transport recovers.
#[tokio::test]
async fn progress_reply_failure_still_reports_a_restart_failure() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::failing(1, "spawn denied");
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;
    env.platform.fail_reply_text_count.store(1, Ordering::SeqCst);

    send_command(&env.app, "/client bob", "msg_switch_reply_fail_err").await;

    let texts = replied_texts(&env.platform).await;
    assert!(
        texts
            .iter()
            .any(|text| text.contains("配置已更新，但重启失败：spawn denied")),
        "{texts:?}"
    );
    let updated = std::fs::read_to_string(&env.config_path).unwrap();
    let parsed: Config = toml::from_str(&updated).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(restart.calls(), 1);
}

/// A config write failure leaves the file, Pending Sessions, and restart
/// untouched.
#[cfg(unix)]
#[tokio::test]
async fn config_write_failure_leaves_file_pendings_and_restart_untouched() {
    use std::os::unix::fs::PermissionsExt;
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;
    let config_dir = env.config_path.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    send_command(&env.app, "/client bob", "msg_switch_write_fail").await;

    std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let texts = replied_texts(&env.platform).await;
    assert!(
        texts.iter().any(|text| text.contains("无法写入配置")),
        "{texts:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A pending-clear failure after the write is reported, keeps the new config
/// value, leaves Pending Sessions, and does not restart.
#[tokio::test]
async fn pending_clear_failure_after_write_reports_and_does_not_restart() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;
    env.app.sessions.lock().await.fail_writes_after(0);

    send_command(&env.app, "/client bob", "msg_switch_clear_fail").await;

    let texts = replied_texts(&env.platform).await;
    assert!(
        texts
            .iter()
            .any(|text| text.contains("清除 Pending Session 失败")),
        "{texts:?}"
    );
    let updated = std::fs::read_to_string(&env.config_path).unwrap();
    let parsed: Config = toml::from_str(&updated).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// Direct seam: `SessionStore::clear_pendings` removes every Pending Session
/// in one persisted write, retains all mappings (across clients), invalidates
/// stale materialisation/epochs, and adds no `client_id` schema.
#[tokio::test]
async fn clear_pendings_removes_every_pending_and_keeps_mappings_and_schema() {
    let _wd = test_work_dir();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sessions.json");
    {
        let mut other = SessionStore::for_client(path.clone(), "other").unwrap();
        other
            .activate(SessionEntry::new(
                ThreadKey::new("chat_other".into(), "chat_other".into()),
                "ses_other",
                "/work/other",
            ))
            .unwrap();
    }
    let mut store = SessionStore::for_client(path.clone(), "ada").unwrap();
    store
        .activate(SessionEntry::new(
            ThreadKey::new("chat_ada".into(), "chat_ada".into()),
            "ses_ada",
            "/work/ada",
        ))
        .unwrap();
    let key_a = ThreadKey::new("chat_2".into(), "chat_2".into());
    let key_b = ThreadKey::new("chat_3".into(), "chat_3".into());
    store
        .set_pending(PendingEntry::new(key_a.clone(), "/work/pending-a"))
        .unwrap();
    store
        .set_pending(PendingEntry::new(key_b.clone(), "/work/pending-b"))
        .unwrap();
    let old_epoch = store.pending_epoch_for(&key_a);
    let PendingClaim::Claimed(_, generation) = store.claim_pending_for_creation(&key_a) else {
        panic!("the pending is claimable");
    };
    let store_json = saved_store(&path);
    let pending = store_json["pending"].as_array().unwrap();
    assert_eq!(pending.len(), 2);
    for entry in pending {
        assert!(
            entry.get("client_id").is_none(),
            "PendingEntry schema has no client_id: {entry}"
        );
    }

    let removed = store.clear_pendings().unwrap();

    assert_eq!(removed, 2);
    assert!(store.pending_for(&key_a).is_none());
    assert!(store.pending_for(&key_b).is_none());
    assert_eq!(store.pending_epochs(), 0);
    assert_eq!(saved_pending_dirs(&path).len(), 0);
    let persisted = saved_store(&path);
    assert!(persisted["pending"].as_array().is_none_or(Vec::is_empty));
    let entries = persisted["entries"].as_array().unwrap();
    let mut names: Vec<(String, String)> = entries
        .iter()
        .map(|entry| {
            (
                entry["session_id"].as_str().unwrap().to_string(),
                entry["client_id"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            ("ses_ada".to_string(), "ada".to_string()),
            ("ses_other".to_string(), "other".to_string()),
        ]
    );

    let mut stale = SessionEntry::new(key_a.clone(), "ses_stale", "/work/pending-a");
    stale.client_id = "ada".into();
    assert!(
        !store.activate_created(stale, generation).unwrap(),
        "a stale materialisation cannot promote after the pending was cleared"
    );
    assert_eq!(saved_entry_ids(&path).len(), 2);

    store
        .set_pending(PendingEntry::new(key_a.clone(), "/work/new-pending"))
        .unwrap();
    assert!(
        store.pending_epoch_for(&key_a) > old_epoch,
        "a later pending takes a fresh epoch, never the cleared one"
    );
    let new_pending = saved_store(&path)["pending"].as_array().unwrap()[0].clone();
    assert!(
        new_pending.get("client_id").is_none(),
        "the schema still has no client_id: {new_pending}"
    );
}

/// A failed clear write leaves the Pending Sessions and the materialisation
/// claim intact (the single commit is atomic).
#[tokio::test]
async fn clear_pendings_write_failure_keeps_pendings_and_claim() {
    let _wd = test_work_dir();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sessions.json");
    let mut store = SessionStore::for_client(path, "ada").unwrap();
    let key = ThreadKey::new("chat_2".into(), "chat_2".into());
    store
        .set_pending(PendingEntry::new(key.clone(), "/work/pending"))
        .unwrap();
    let PendingClaim::Claimed(_, generation) = store.claim_pending_for_creation(&key) else {
        panic!("the pending is claimable");
    };

    store.fail_writes_after(0);
    let error = store.clear_pendings().unwrap_err();

    assert!(
        error.to_string().contains("injected session-store write failure"),
        "{error}"
    );
    assert!(store.pending_for(&key).is_some());
    assert!(store.creation_is_current(&key, generation));
}

/// The successor announcement names the Agent Client actually activated.
#[tokio::test]
async fn client_switch_announcement_reports_the_activated_client() {
    let _wd = test_work_dir();
    let content = config_text(Some("bob"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart, |_| Some(opencode_attached_probe())),
    )
    .await;

    env.app
        .announce_restart(&RestartNotify::client_switch(
            &ThreadKey::new("oc_1".into(), "oc_1".into()),
            "om_cmd",
            "bob",
        ))
        .await;

    let calls = env.platform.calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    match &calls[0] {
        PlatformCall::SendCard { card, .. } => {
            let text = card_text(card);
            assert!(text.contains("Agent Client 已切换为 `bob`"), "{text}");
            assert!(text.contains("opencode"), "{text}");
            assert_eq!(card["header"]["template"], "green");
        }
        other => panic!("expected a lobby card, got {other:?}"),
    }
}

/// A requested-vs-actual mismatch is reported instead of claiming success.
#[tokio::test]
async fn client_switch_announcement_reports_a_target_mismatch() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart, |_| Some(opencode_attached_probe())),
    )
    .await;

    env.app
        .announce_restart(&RestartNotify::client_switch(
            &ThreadKey::new("oc_1".into(), "oc_1".into()),
            "om_cmd",
            "bob",
        ))
        .await;

    let calls = env.platform.calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    match &calls[0] {
        PlatformCall::SendCard { card, .. } => {
            let text = card_text(card);
            assert!(text.contains("未生效"), "{text}");
            assert!(text.contains("`bob`"), "{text}");
            assert!(text.contains("`ada`"), "{text}");
            assert!(!text.contains("已切换为"), "{text}");
            assert_eq!(card["header"]["template"], "orange");
        }
        other => panic!("expected a lobby card, got {other:?}"),
    }
}

/// A topic-issued switch announcement replies inside the topic.
#[tokio::test]
async fn client_switch_announcement_replies_inside_the_topic() {
    let _wd = test_work_dir();
    let content = config_text(Some("bob"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart, |_| Some(opencode_attached_probe())),
    )
    .await;

    env.app
        .announce_restart(&RestartNotify::client_switch(
            &ThreadKey::new("oc_1".into(), "omt_1".into()),
            "om_cmd",
            "bob",
        ))
        .await;

    let calls = env.platform.calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    match &calls[0] {
        PlatformCall::ReplyCard { reply_to, card } => {
            assert_eq!(reply_to, "om_cmd");
            assert!(card_text(card).contains("Agent Client 已切换为 `bob`"));
        }
        other => panic!("expected an in-topic reply card, got {other:?}"),
    }
}

/// A failed topic reply falls back to the chat announcement.
#[tokio::test]
async fn client_switch_announcement_topic_failure_falls_back_to_chat() {
    let _wd = test_work_dir();
    let content = config_text(Some("bob"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart, |_| Some(opencode_attached_probe())),
    )
    .await;
    env.platform
        .given_reply_card_outcomes(ReplyOutcome::Failed, ALWAYS);

    env.app
        .announce_restart(&RestartNotify::client_switch(
            &ThreadKey::new("oc_1".into(), "omt_1".into()),
            "om_cmd",
            "bob",
        ))
        .await;

    let calls = env.platform.calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    match &calls[0] {
        PlatformCall::SendCard { receive_id, card } => {
            assert_eq!(receive_id, "oc_1");
            assert!(card_text(card).contains("Agent Client 已切换为 `bob`"));
        }
        other => panic!("expected the chat fallback, got {other:?}"),
    }
}

/// A topic-issued `/client` notice carries the topic reply target.
#[tokio::test]
async fn topic_issued_switch_notice_targets_the_topic() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    let topic = ThreadKey::new("oc_1".into(), "omt_1".into());

    send_command_in(
        &env.app,
        "/client bob",
        topic,
        "om_cmd",
        crate::config::ConversationKind::Topic,
    )
    .await;

    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("bob"));
    assert_eq!(notify.chat_id, "oc_1");
    assert_eq!(notify.thread_id.as_deref(), Some("omt_1"));
    assert_eq!(notify.message_id.as_deref(), Some("om_cmd"));
    assert_eq!(restart.calls(), 1);
}

/// `/restart` also runs through the injected action seam and reports a failed
/// spawn exactly as before.
#[tokio::test]
async fn restart_command_uses_the_action_seam_and_reports_failure() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::failing(1, "spawn denied");
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/restart", "msg_restart").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(
        texts,
        vec![
            "♻️ 正在重启，稍候…".to_string(),
            "重启失败：spawn denied".to_string(),
        ]
    );
    assert_eq!(restart.calls(), 1);
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::Restart);
    assert_eq!(notify.target_client, None);
}

// ---- busy confirmation tests (#1556) ----

async fn posted_card(platform: &RecordingPlatform) -> Option<serde_json::Value> {
    platform.calls.lock().await.iter().find_map(|call| match call {
        PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
        _ => None,
    })
}

fn click(card: &serde_json::Value, op: &str) -> serde_json::Value {
    click_value(card, op, None)
}

async fn wait_for_done(app: &Arc<App>, message_id: &str) {
    for _ in 0..200 {
        if app
            .restart_cards
            .lock()
            .unwrap()
            .get(message_id)
            .is_some_and(|(decided, _, _)| *decided == crate::bridge::restart::Decided::Done)
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("card {message_id} did not reach Done");
}

async fn wait_for_patch_text(platform: &RecordingPlatform, message_id: &str, needle: &str) -> Vec<String> {
    let mut patches = Vec::new();
    for _ in 0..200 {
        patches = patches_to(platform, message_id)
            .await
            .into_iter()
            .map(|card| card_text(&card))
            .collect();
        if patches.iter().any(|text| text.contains(needle)) {
            return patches;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no patch to {message_id} contained {needle:?}: {patches:?}");
}

fn busy_services(restart: Arc<dyn RestartAction>) -> BridgeServices {
    services(restart, |_| Some(opencode_attached_probe()))
}

/// An invalid busy `/client <id>` refuses with the offending key and posts no
/// confirmation card, changing nothing.
#[tokio::test]
async fn invalid_busy_target_refuses_without_a_confirmation_card() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let disk_content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\nkind = \"opencode\"\nunknown_setting = 1\n",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(&disk_content, Some(&app_content), busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());

    send_command(&env.app, "/client bob", "msg_busy_invalid").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("clients.bob.unknown_setting"), "{}", texts[0]);
    assert!(
        posted_card(&env.platform).await.is_none(),
        "validation runs before offering confirmation"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), disk_content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A busy valid `/client <id>` posts one confirmation card with the same
/// interruption sentence as `/restart-runtime`, names the target Agent Client,
/// binds both controls to the target and routing, and mutates nothing.
#[tokio::test]
async fn busy_client_switch_posts_confirmation_without_mutating() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    seed_mapped_session(&env.app, "ses_keep").await;
    env.app.inflight.lock().await.insert("ses_busy".into());

    send_command(&env.app, "/client bob", "msg_busy_card").await;

    let card = posted_card(&env.platform)
        .await
        .expect("busy valid switch asks first");
    let text = card_text(&card);
    assert!(text.contains("将中断 1 个正在进行的回合"), "{text}");
    assert!(text.contains("Agent Client") && text.contains("`bob`"), "{text}");
    assert!(!text.contains("runtime"), "{text}");
    assert!(!text.contains("运行时"), "{text}");
    assert!(card_header(&card).contains("Agent Client"), "{text}");
    assert!(!card_has_tag(&card, ElementTag::Form), "{card}");
    assert!(card_inputs(&card).is_empty(), "{card}");
    let confirm = click(
        &card,
        crate::feishu::card::client_switch::CLIENT_SWITCH_CONFIRM_OP,
    );
    let cancel = click(&card, crate::feishu::card::client_switch::CLIENT_SWITCH_CANCEL_OP);
    for (value, op) in [(&confirm, "confirm"), (&cancel, "cancel")] {
        assert_eq!(value["action"], "client_switch");
        assert_eq!(value["op"], op);
        assert_eq!(value["target_client"], "bob");
        assert_eq!(value["chat_id"], "chat_1");
        assert_eq!(value["thread_id"], "chat_1");
    }
    assert!(replied_texts(&env.platform).await.is_empty());
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// An idle valid `/client <id>` still switches immediately with no card.
#[tokio::test]
async fn idle_client_switch_posts_no_confirmation_card() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;

    send_command(&env.app, "/client bob", "msg_idle_no_card").await;

    assert!(posted_card(&env.platform).await.is_none());
    assert_eq!(restart.calls(), 1);
    let parsed: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
}

/// Cancel is terminal: it acks a cancelled card and changes nothing; a later
/// confirm on the same card stays cancelled and cannot run the switch.
#[tokio::test]
async fn busy_confirmation_cancel_is_terminal_and_replay_confirm_cannot_run() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client bob", "msg_busy_cancel").await;
    let card = posted_card(&env.platform).await.expect("busy asks first");

    let cancelled = env
        .app
        .host_action_on_message(click(&card, "cancel"), "om_cancel_card")
        .await
        .expect("cancel is answered");
    let cancelled_card = cancelled.card.expect("cancel acks the card");
    let cancelled_text = card_text(&cancelled_card);
    assert!(cancelled_text.contains("已取消") && cancelled_text.contains("Agent Client"));
    assert!(!cancelled_text.contains("runtime"));
    assert!(card_buttons(&cancelled_card).is_empty());
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());

    let replay = env
        .app
        .host_action_on_message(click(&card, "confirm"), "om_cancel_card")
        .await
        .expect("replayed confirm is answered");
    let replay_card = replay.card.expect("replay acks");
    assert!(card_text(&replay_card).contains("已取消"));
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// Confirm acks progress immediately (buttonless, form-free), then under the
/// claim writes only `bridge.default_client`, clears every Pending Session,
/// preserves mappings, writes the notice and restarts exactly once.
#[tokio::test(start_paused = true)]
async fn busy_confirmation_confirm_writes_clears_notifies_and_restarts_once() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace(
        "default_client = \"ada\" # current agent client",
        "default_client = \"bob\" # current agent client",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    seed_mapped_session(&env.app, "ses_keep").await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client bob", "msg_busy_confirm").await;
    let card = posted_card(&env.platform).await.expect("busy asks first");

    let result = env
        .app
        .host_action_on_message(click(&card, "confirm"), "om_confirm_card")
        .await
        .expect("confirm is answered");
    let ack = result.card.expect("confirm acks progress");
    let ack_text = card_text(&ack);
    assert!(ack_text.contains("正在切换到 Agent Client `bob`"), "{ack_text}");
    assert!(!ack_text.contains("runtime"));
    assert!(card_buttons(&ack).is_empty(), "progress is buttonless");
    assert!(card_inputs(&ack).is_empty(), "progress has no form/input");

    wait_for_done(&env.app, "om_confirm_card").await;
    let patches = wait_for_patch_text(&env.platform, "om_confirm_card", "已切换到 Agent Client `bob`").await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("已切换到 Agent Client `bob`")),
        "{patches:?}"
    );
    assert!(patches.iter().all(|text| !text.contains("runtime")));

    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    let store = saved_store(&env.sessions_path);
    assert!(store["pending"].as_array().is_none_or(Vec::is_empty));
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    assert_eq!(restart.calls(), 1);
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("bob"));
    assert_eq!(notify.chat_id, "chat_1");
    assert_eq!(notify.thread_id.as_deref(), Some("chat_1"));
    assert_eq!(notify.message_id.as_deref(), Some("om_confirm_card"));
}

/// Confirm revalidates against the fresh file under the claim; a now-invalid
/// target releases the claim, writes nothing, clears no Pending Session and
/// replies with the error on the clicked card.
#[tokio::test(start_paused = true)]
async fn confirm_click_revalidates_and_refuses_a_now_invalid_target() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let invalid = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\nkind = \"opencode\"\nunknown_setting = 1\n",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client bob", "msg_busy_stale").await;
    let card = posted_card(&env.platform).await.expect("busy asks first");
    // The card is a snapshot: the file becomes invalid before the click.
    std::fs::write(&env.config_path, &invalid).unwrap();

    let ack = env
        .app
        .host_action_on_message(click(&card, "confirm"), "om_stale_confirm")
        .await
        .expect("confirm is answered");
    assert!(ack.card.is_some());
    wait_for_done(&env.app, "om_stale_confirm").await;
    let patches = wait_for_patch_text(&env.platform, "om_stale_confirm", "clients.bob.unknown_setting").await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("clients.bob.unknown_setting")),
        "the click replies with the validation error: {patches:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), invalid);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
    // The claim was released on failure.
    let claim = crate::bridge::restart::RestartClaim::take(&env.app.flow_handles())
        .await
        .expect("validation failure released the claim");
    drop(claim);
}

/// Clicking confirm for a target that is already current is a no-op: no
/// config write, no Pending clear, no notice, no restart.
#[tokio::test(start_paused = true)]
async fn confirm_click_on_already_current_target_is_a_no_op() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;

    let payload = serde_json::json!({
        "action": "client_switch",
        "op": "confirm",
        "target_client": "ada",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let ack = env
        .app
        .host_action_on_message(payload, "om_noop_confirm")
        .await
        .expect("confirm is answered");
    assert!(ack.card.is_some());
    wait_for_done(&env.app, "om_noop_confirm").await;
    let patches = wait_for_patch_text(&env.platform, "om_noop_confirm", "已是当前活动项").await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("无需切换") && text.contains("Agent Client")),
        "{patches:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A confirm clicked while another restart or switch holds the claim is
/// answered as already in progress without touching the config or restarting;
/// the losing card stays closed once the claim frees.
#[tokio::test]
async fn confirm_click_with_held_claim_does_not_switch_or_restart() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    let claim = crate::bridge::restart::RestartClaim::take(&env.app.flow_handles())
        .await
        .expect("the test holds the shared claim");

    let payload = serde_json::json!({
        "action": "client_switch",
        "op": "confirm",
        "target_client": "bob",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let first = env
        .app
        .host_action_on_message(payload.clone(), "om_held_confirm")
        .await
        .expect("confirm is answered");
    let first_card = first.card.expect("ack card");
    let first_text = card_text(&first_card);
    assert!(
        first_text.contains("已经在重启或切换 Agent Client"),
        "{first_text}"
    );
    assert!(card_buttons(&first_card).is_empty());
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());

    drop(claim);
    let replay = env
        .app
        .host_action_on_message(payload, "om_held_confirm")
        .await
        .expect("replay is answered");
    let replay_text = card_text(&replay.card.expect("replay acks"));
    assert!(
        replay_text.contains("已经在重启或切换 Agent Client"),
        "the card stays closed after the claim frees: {replay_text}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// Replaying confirm while it runs or after it finished returns the same
/// terminal progress/result and never validates, writes or restarts twice.
#[tokio::test(start_paused = true)]
async fn confirm_replay_after_start_and_finish_is_idempotent() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace("default_client = \"ada\"", "default_client = \"bob\"");
    let restart = ScriptedRestart::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&probe_calls);
    let service = services(restart.clone(), move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Some(opencode_attached_probe())
    });
    let env = build_env(&content, None, service).await;
    seed_two_pendings(&env.app).await;
    let payload = serde_json::json!({
        "action": "client_switch",
        "op": "confirm",
        "target_client": "bob",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let first = env
        .app
        .host_action_on_message(payload.clone(), "om_replay_confirm")
        .await
        .expect("first confirm is answered");
    assert!(card_text(&first.card.expect("ack")).contains("正在切换"));

    let replay = env
        .app
        .host_action_on_message(payload.clone(), "om_replay_confirm")
        .await
        .expect("replay during running is answered");
    let replay_text = card_text(&replay.card.expect("replay acks"));
    assert!(
        replay_text.contains("已经在重启或切换 Agent Client"),
        "{replay_text}"
    );
    wait_for_done(&env.app, "om_replay_confirm").await;
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert_eq!(restart.calls(), 1);
    let calls_after_done = probe_calls.load(Ordering::SeqCst);

    let done_replay = env
        .app
        .host_action_on_message(payload, "om_replay_confirm")
        .await
        .expect("replay after finish is answered");
    let done_text = card_text(&done_replay.card.expect("replay acks"));
    assert!(
        done_text.contains("已切换到 Agent Client `bob`"),
        "replay returns the same result, not a progress card: {done_text}"
    );
    assert_eq!(restart.calls(), 1, "no second restart");
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        calls_after_done,
        "replay revalidated nothing"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
}

/// Cancel and confirm racing on one card have exactly one winner: either the
/// cancel leaves everything untouched, or the confirm runs exactly once.
#[tokio::test(start_paused = true)]
async fn cancel_and_confirm_race_has_one_winner() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace("default_client = \"ada\"", "default_client = \"bob\"");
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    let cancel_payload = serde_json::json!({
        "action": "client_switch",
        "op": "cancel",
        "target_client": "bob",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let confirm_payload = serde_json::json!({
        "action": "client_switch",
        "op": "confirm",
        "target_client": "bob",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });

    let (cancel_result, confirm_result) = tokio::join!(
        env.app.host_action_on_message(cancel_payload, "om_race_card"),
        env.app.host_action_on_message(confirm_payload, "om_race_card"),
    );
    assert!(cancel_result.and_then(|r| r.card).is_some());
    assert!(confirm_result.and_then(|r| r.card).is_some());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let updated = std::fs::read_to_string(&env.config_path).unwrap();
    if updated == expected {
        // Confirm won: wait for the spawned work to finish and verify the one restart.
        wait_for_done(&env.app, "om_race_card").await;
        assert_eq!(restart.calls(), 1);
        assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    } else {
        // Cancel won: nothing changed and no spawned switch runs.
        assert_eq!(updated, content);
        assert_eq!(restart.calls(), 0);
        assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
        assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
    }
}

/// A switch and `/restart-runtime` share one claim: a held claim blocks both;
/// an idle `/client` holds it across the write/restart so `/restart-runtime`
/// cannot start while the switch is in progress.
#[tokio::test]
async fn switch_and_restart_runtime_share_the_claim_both_directions() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_restart(
        crate::backend::RestartPlan::Restartable,
        crate::backend::RestartOutcome::Restarted,
    );
    let runtime_restart_calls = backend.restart_calls.clone();
    let env = build_env_with_backend(&content, None, busy_services(restart.clone()), Arc::new(backend)).await;
    seed_two_pendings(&env.app).await;

    let claim = crate::bridge::restart::RestartClaim::take(&env.app.flow_handles())
        .await
        .expect("the test holds the shared claim");
    send_command(&env.app, "/restart-runtime", "msg_runtime_blocked").await;
    let texts = replied_texts(&env.platform).await;
    assert!(
        texts.iter().any(|text| text.contains("已经在重启 runtime")),
        "{texts:?}"
    );
    assert_eq!(runtime_restart_calls.load(Ordering::SeqCst), 0);
    send_command(&env.app, "/client bob", "msg_client_blocked").await;
    let texts = replied_texts(&env.platform).await;
    assert!(
        texts
            .iter()
            .any(|text| text.contains("已经在重启或切换 Agent Client")),
        "{texts:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(posted_card(&env.platform).await.is_none());
    drop(claim);

    // The reverse: an idle `/client` holds the claim while its restart action
    // is in flight, so a concurrent `/restart-runtime` is refused.
    struct BlockingRestart {
        calls: Arc<AtomicUsize>,
        entered: Arc<tokio::sync::Semaphore>,
        release: Arc<tokio::sync::Semaphore>,
    }
    #[async_trait::async_trait]
    impl RestartAction for BlockingRestart {
        async fn restart(&self, _flow: &crate::bridge::handles::FlowHandles) -> std::io::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.add_permits(1);
            self.release.acquire().await.unwrap().forget();
            Ok(())
        }
    }
    let blocking = Arc::new(BlockingRestart {
        calls: Arc::new(AtomicUsize::new(0)),
        entered: Arc::new(tokio::sync::Semaphore::new(0)),
        release: Arc::new(tokio::sync::Semaphore::new(0)),
    });
    let mut blocking_backend = MockBackend::new(realistic_parts());
    blocking_backend.with_restart(
        crate::backend::RestartPlan::Restartable,
        crate::backend::RestartOutcome::Restarted,
    );
    let runtime_calls = blocking_backend.restart_calls.clone();
    let env = build_env_with_backend(
        &content,
        None,
        busy_services(blocking.clone()),
        Arc::new(blocking_backend),
    )
    .await;
    let app_for_switch = Arc::clone(&env.app);
    let switch_task = tokio::spawn(async move {
        send_command(&app_for_switch, "/client bob", "msg_switch_in_flight").await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), blocking.entered.acquire())
        .await
        .expect("the switch reached the restart action")
        .unwrap()
        .forget();
    assert!(
        env.app
            .flow_handles()
            .waits
            .restart_in_progress
            .load(Ordering::SeqCst),
        "the switch holds the shared claim across the restart action"
    );
    send_command(&env.app, "/restart-runtime", "msg_runtime_during_switch").await;
    let texts = replied_texts(&env.platform).await;
    assert!(
        texts.iter().any(|text| text.contains("已经在重启 runtime")),
        "{texts:?}"
    );
    assert_eq!(runtime_calls.load(Ordering::SeqCst), 0);
    blocking.release.add_permits(1);
    switch_task.await.unwrap();
    assert_eq!(blocking.calls.load(Ordering::SeqCst), 1);
}

/// An unsettled submission forces confirmation instead of reading as idle.
#[tokio::test(start_paused = true)]
async fn unsettled_submission_forces_confirmation() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    let flow = env.app.flow_handles();
    let gate = Arc::clone(&flow.waits.submission_gate);
    let submitting = gate.read().await;
    let _slot = crate::bridge::restart::SubmissionSlot::new(&flow.waits);

    send_command(&env.app, "/client bob", "msg_unsettled").await;

    let card = posted_card(&env.platform)
        .await
        .expect("the unsettled submission forces confirmation");
    let text = card_text(&card);
    assert!(text.contains("1 个正在提交的请求"), "{text}");
    assert!(text.contains("Agent Client") && text.contains("`bob`"), "{text}");
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
    drop(submitting);
}

/// The confirmation click acks progress before the work; the result PATCH
/// waits for the ack budget so Feishu's restore of the pre-click card cannot
/// overwrite it.
#[tokio::test(start_paused = true)]
async fn confirmation_progress_rides_ack_and_result_patch_waits_for_ack_budget() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    let payload = serde_json::json!({
        "action": "client_switch",
        "op": "confirm",
        "target_client": "bob",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let result = env
        .app
        .host_action_on_message(payload, "om_timing_card")
        .await
        .expect("confirm is answered");
    let ack = result.card.expect("confirm acks progress");
    assert!(card_text(&ack).contains("正在切换到 Agent Client `bob`"));
    assert!(card_buttons(&ack).is_empty());
    assert!(patches_to(&env.platform, "om_timing_card").await.is_empty());

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        patches_to(&env.platform, "om_timing_card").await.is_empty(),
        "no PATCH before the ack budget has passed"
    );
    tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
    let patches = wait_for_patch_text(&env.platform, "om_timing_card", "已切换到 Agent Client `bob`").await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("已切换到 Agent Client `bob`")),
        "{patches:?}"
    );
    assert_eq!(restart.calls(), 1);
}

/// Regression for #1556 review: the card-decision claim must distinguish the
/// caller that inserts a decision from a concurrent caller that finds the same
/// `Running` decision, so only one racing confirm can proceed.
#[test]
fn racing_card_decision_claim_has_one_winner() {
    use crate::bridge::restart::{CardClaim, CardDecisions, Decided, claim_card_decision};
    let decisions: CardDecisions = std::sync::Mutex::new(std::collections::HashMap::new());
    let barrier = std::sync::Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let first = {
            let decisions = &decisions;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                claim_card_decision(decisions, "om_race_claim", Decided::Running)
            })
        };
        let second = {
            let decisions = &decisions;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                claim_card_decision(decisions, "om_race_claim", Decided::Running)
            })
        };
        vec![first.join().unwrap(), second.join().unwrap()]
    });
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, CardClaim::Claimed(Decided::Running)))
            .count(),
        1,
        "exactly one caller owns the action: {results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, CardClaim::Already(Decided::Running)))
            .count(),
        1,
        "the racing loser sees the standing Running decision: {results:?}"
    );
}

/// Regression for #1556 review: two confirm callbacks arriving concurrently on
/// different worker threads cannot both spawn the switch; exactly one acks the
/// progress card, writes/restarts once, and the duplicate acks the standing
/// decision.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_confirm_callbacks_write_and_restart_once() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace("default_client = \"ada\"", "default_client = \"bob\"");
    let restart = ScriptedRestart::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&probe_calls);
    let service = services(restart.clone(), move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Some(opencode_attached_probe())
    });
    let env = build_env(&content, None, service).await;
    seed_two_pendings(&env.app).await;
    seed_mapped_session(&env.app, "ses_keep").await;
    let payload = serde_json::json!({
        "action": "client_switch",
        "op": "confirm",
        "target_client": "bob",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let app = Arc::clone(&env.app);
        let payload = payload.clone();
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            app.host_action_on_message(payload, "om_concurrent_confirm").await
        }));
    }
    let mut progress = 0;
    let mut already = 0;
    for task in tasks {
        let result = task.await.unwrap().expect("confirm callback answered");
        let text = card_text(&result.card.expect("callback acks"));
        if text.contains("正在切换到 Agent Client") {
            progress += 1;
        }
        if text.contains("已经在重启或切换 Agent Client") {
            already += 1;
        }
    }
    assert_eq!(progress, 1, "exactly one confirm owns the action");
    assert_eq!(already, 1, "the concurrent duplicate acks the standing decision");

    wait_for_done(&env.app, "om_concurrent_confirm").await;
    // Give any erroneously spawned loser time to act before asserting.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(restart.calls(), 1, "only one restart hook invocation");
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        1,
        "only one target validation ran"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("bob"));
}
