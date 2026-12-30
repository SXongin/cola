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

/// A restart hook that parks inside `restart` until the test releases it, so a
/// regression test can interleave commands after the switch cleared Pending
/// Sessions but while the claim still holds the restart.
struct GatedRestart {
    calls: Arc<AtomicUsize>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl GatedRestart {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Arc::new(AtomicUsize::new(0)),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl RestartAction for GatedRestart {
    async fn restart(&self, _flow: &crate::bridge::handles::FlowHandles) -> std::io::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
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

/// Bare `/client` posts one form-free selector card listing every configured
/// Agent Client plus implicit `default` in deterministic order, marks the
/// running process's active client, and gives every non-current client a switch
/// button carrying the dedicated action/op, target id and thread key.
#[tokio::test]
async fn bare_client_posts_selector_card_with_all_clients_order_and_controls() {
    let _wd = test_work_dir();
    let content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\nkind = \"opencode\"\n\n\
         [clients.zed]\nkind = \"codex\"\n",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client", "msg_selector").await;

    assert!(
        replied_texts(&env.platform).await.is_empty(),
        "bare /client posts a card, not text"
    );
    let card = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let text = card_text(&card);
    assert!(text.contains("Agent Client"), "{text}");
    assert!(!text.contains("runtime") && !text.contains("运行时"), "{text}");
    assert!(card_header(&card).contains("Agent Client"), "{text}");
    assert!(!card_has_tag(&card, ElementTag::Form), "{card}");
    assert!(card_inputs(&card).is_empty(), "{card}");
    let rows: Vec<&str> = text.lines().filter(|line| line.starts_with("- ")).collect();
    let expected_rows = ["- `default`", "- `ada`", "- `bob`", "- `zed`"];
    let positions: Vec<usize> = expected_rows
        .iter()
        .map(|row| {
            rows.iter()
                .position(|line| line.starts_with(row))
                .unwrap_or_else(|| panic!("missing row {row}: {text}"))
        })
        .collect();
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "rows follow default-then-declared deterministic order: {text}"
    );
    assert!(text.contains("（opencode）"), "{text}");
    assert!(text.contains("（codex）"), "{text}");
    let active_line = rows
        .iter()
        .find(|line| line.starts_with("- `ada`"))
        .expect("active row is rendered");
    assert!(active_line.contains("当前"), "{active_line}");
    assert_eq!(
        selector_targets(&card),
        vec!["default", "bob", "zed"],
        "the active client has no switch control"
    );
    for target in ["default", "bob", "zed"] {
        let value = selector_button_value(&card, target);
        assert_eq!(
            value["action"],
            crate::feishu::card::client_switch::CLIENT_SELECT_ACTION
        );
        assert_eq!(value["op"], crate::feishu::card::client_switch::CLIENT_SELECT_OP);
        assert_eq!(value["target_client"], target);
        assert_eq!(value["chat_id"], "chat_1");
        assert_eq!(value["thread_id"], "chat_1");
    }
    assert!(
        card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "selector card stays inside the cola card budget: {}",
        card.to_string().len()
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// Selector buttons carry the Topic's thread key so a click routes its switch
/// and successor announcement back to the Topic.
#[tokio::test]
async fn selector_card_buttons_carry_the_topic_thread_key() {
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
        "/client",
        topic,
        "om_selector_topic",
        crate::config::ConversationKind::Topic,
    )
    .await;

    let card = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let value = selector_button_value(&card, "bob");
    assert_eq!(value["chat_id"], "oc_1");
    assert_eq!(value["thread_id"], "omt_1");
    assert_eq!(restart.calls(), 0);
}

/// The selector marks the Agent Client active in the RUNNING PROCESS, not the
/// file's `bridge.default_client` when a hand edit moved the file.
#[tokio::test]
async fn selector_marks_running_active_client_not_file_default() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let disk_content = config_text(Some("bob"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &disk_content,
        Some(&app_content),
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client", "msg_selector_running").await;

    let card = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let text = card_text(&card);
    let active_line = text
        .lines()
        .find(|line| line.starts_with("- `ada`"))
        .expect("running-active row is rendered");
    assert!(active_line.contains("当前"), "{active_line}");
    let file_default_line = text
        .lines()
        .find(|line| line.starts_with("- `bob`"))
        .expect("file default row is rendered");
    assert!(
        !file_default_line.contains("当前"),
        "the file's default_client is not the running active marker: {file_default_line}"
    );
    assert_eq!(
        selector_targets(&card),
        vec!["default", "bob"],
        "only clients other than the running active client are switchable"
    );
}

/// A malformed current config file refuses with the parse error and posts no
/// selector card.
#[tokio::test]
async fn bare_client_refuses_malformed_config_naming_error_and_posts_no_card() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let disk_content = "this is not toml = [\n";
    let restart = ScriptedRestart::new();
    let env = build_env(
        disk_content,
        Some(&app_content),
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client", "msg_selector_malformed").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("无法解析配置文件"), "{}", texts[0]);
    assert!(texts[0].contains("TOML"), "{}", texts[0]);
    assert!(
        posted_card(&env.platform).await.is_none(),
        "a malformed config posts no selector card"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), disk_content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// A semantically invalid current config refuses naming the offending key and
/// posts no selector card.
#[tokio::test]
async fn bare_client_refuses_invalid_config_naming_key_and_posts_no_card() {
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

    send_command(&env.app, "/client", "msg_selector_invalid").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("clients.bob.unknown_setting"),
        "the offending key is named: {}",
        texts[0]
    );
    assert!(
        posted_card(&env.platform).await.is_none(),
        "an invalid config posts no selector card"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), disk_content);
    assert_eq!(restart.calls(), 0);
}

/// A bare `/client` selector card refuses an inactive client missing `kind`
/// naming the offending key and posts no card.
#[tokio::test]
async fn bare_client_refuses_invalid_inactive_client_missing_kind_naming_key() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let disk_content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\n",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(
        &disk_content,
        Some(&app_content),
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client", "msg_selector_invalid_kind").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("clients.bob.kind"),
        "the offending key is named: {}",
        texts[0]
    );
    assert!(
        posted_card(&env.platform).await.is_none(),
        "an invalid config posts no selector card"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), disk_content);
    assert_eq!(restart.calls(), 0);
}

/// An unreadable current config file refuses without a selector card.
#[tokio::test]
async fn bare_client_refuses_missing_config_file_without_a_card() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    std::fs::remove_file(&env.config_path).unwrap();

    send_command(&env.app, "/client", "msg_selector_missing").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].contains("不存在"), "{}", texts[0]);
    assert!(posted_card(&env.platform).await.is_none());
    assert_eq!(restart.calls(), 0);
}

/// A config whose single client id cannot fit any card is refused explicitly
/// through bare `/client` instead of propagating a rejected card post.
#[tokio::test]
async fn bare_client_refuses_an_impossible_single_id_with_explicit_text() {
    let _wd = test_work_dir();
    let huge = "z".repeat(30_000);
    let content = config_text(None, &format!("[clients.{huge}]\nkind = \"opencode\"\n\n"));
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client", "msg_selector_impossible").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("Agent Client") && texts[0].contains("超出卡片容量"),
        "the refusal is explicit: {}",
        texts[0]
    );
    assert!(posted_card(&env.platform).await.is_none());
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(restart.calls(), 0);
}

/// A selector click on a non-current client while idle performs the same
/// observable switch as `/client <id>`: only `bridge.default_client` changes,
/// Pending Sessions clear, the notice carries the target, and the restart hook
/// runs once.
#[tokio::test(start_paused = true)]
async fn selector_click_idle_switches_like_the_text_command() {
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
    send_command(&env.app, "/client", "msg_selector_idle").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");

    let result = env
        .app
        .host_action_on_message(selector_click, "om_selector_idle")
        .await
        .expect("selector click is answered");
    let ack = result.card.expect("selector click acks progress");
    let ack_text = card_text(&ack);
    assert!(
        ack_text.contains("正在切换到 Agent Client") && ack_text.contains("`bob`"),
        "{ack_text}"
    );
    assert!(
        !ack_text.contains("runtime") && !ack_text.contains("运行时"),
        "{ack_text}"
    );
    assert!(card_buttons(&ack).is_empty(), "progress is buttonless");

    wait_for_patch_text(&env.platform, "om_selector_idle", "已切换到 Agent Client `bob`").await;
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    assert_eq!(restart.calls(), 1);
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("bob"));
    assert_eq!(notify.chat_id, "chat_1");
    assert_eq!(notify.thread_id.as_deref(), Some("chat_1"));
    assert_eq!(notify.message_id.as_deref(), Some("om_selector_idle"));
    assert_eq!(env.app.active_client_id, "ada", "the test process never exits");
}

/// An idle selector click whose restart notice cannot be written patches an
/// error result naming the notice failure, does not restart, and a replay
/// surfaces the same failure instead of a success or stuck progress card.
#[tokio::test(start_paused = true)]
async fn selector_click_notice_write_failure_patches_error_and_replay_surfaces_it() {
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
    let notify_path = crate::bridge::command::restart_notify_path(&env.app.layout);
    std::fs::create_dir_all(&notify_path).unwrap();
    let selector_click = selector_payload("bob");

    env.app
        .host_action_on_message(selector_click.clone(), "om_selector_notice_fail")
        .await
        .expect("selector click is answered");
    wait_for_done(&env.app, "client_select:om_selector_notice_fail").await;
    let patches = wait_for_patch_text(&env.platform, "om_selector_notice_fail", "写入重启通知失败").await;
    assert!(patches.iter().any(|text| text.contains("未重启")), "{patches:?}");
    let parsed: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(restart.calls(), 0);
    assert!(std::fs::read_to_string(&notify_path).is_err());

    let replay = env
        .app
        .host_action_on_message(selector_click, "om_selector_notice_fail")
        .await
        .expect("replay is answered");
    let card = replay.card.expect("Done replay acks the stored failure card");
    let text = card_text(&card);
    assert!(
        text.contains("写入重启通知失败") && text.contains("未重启"),
        "the replay surfaces the notice failure: {text}"
    );
    assert_eq!(restart.calls(), 0);
}

/// A selector click on a current client (forged or replayed card) is a no-op
/// with no write, no Pending clear, and no restart.
#[tokio::test(start_paused = true)]
async fn selector_click_on_current_client_is_a_no_op() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&probe_calls);
    let service = services(restart.clone(), move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Some(opencode_attached_probe())
    });
    let env = build_env(&content, None, service).await;
    seed_two_pendings(&env.app).await;
    let payload = selector_payload("ada");

    let result = env
        .app
        .host_action_on_message(payload, "om_selector_current")
        .await
        .expect("forged current click is answered");
    assert!(result.card.is_some(), "the click is acknowledged");

    wait_for_patch_text(&env.platform, "om_selector_current", "已是当前活动项").await;
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert_eq!(probe_calls.load(Ordering::SeqCst), 0, "no target validation ran");
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A forged selector click targeting the running process's active client is
/// a no-op even when a hand edit moved `bridge.default_client` to another
/// client: no probe, no rewrite of the hand-edited bytes, no Pending clear,
/// and no restart.
#[tokio::test(start_paused = true)]
async fn selector_click_on_running_client_with_hand_edited_file_is_a_no_op() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let disk_content = config_text(Some("bob"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&probe_calls);
    let service = services(restart.clone(), move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Some(opencode_attached_probe())
    });
    let env = build_env(&disk_content, Some(&app_content), service).await;
    seed_two_pendings(&env.app).await;

    let result = env
        .app
        .host_action_on_message(selector_payload("ada"), "om_selector_hand_edited")
        .await
        .expect("forged running selector click is answered");
    assert!(result.card.is_some(), "the click is acknowledged");

    wait_for_patch_text(&env.platform, "om_selector_hand_edited", "已是当前活动项").await;
    assert_eq!(
        std::fs::read_to_string(&env.config_path).unwrap(),
        disk_content,
        "the hand-edited file bytes are not rewritten"
    );
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        0,
        "no target validation or preflight ran"
    );
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// An unknown selector target refuses cleanly, naming the available ids, with
/// no mutation.
#[tokio::test(start_paused = true)]
async fn selector_click_unknown_target_refuses_without_mutation() {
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

    let result = env
        .app
        .host_action_on_message(selector_payload("ghost"), "om_selector_ghost")
        .await
        .expect("forged unknown click is answered");
    assert!(result.card.is_some());

    let patches = wait_for_patch_text(&env.platform, "om_selector_ghost", "ghost").await;
    let text = patches.last().cloned().unwrap_or_default();
    for expected in ["ghost", "default", "ada", "bob"] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A selector click against a config file that became malformed refuses naming
/// the parse error and mutates nothing.
#[tokio::test(start_paused = true)]
async fn selector_click_malformed_config_refuses_without_mutation() {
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
    send_command(&env.app, "/client", "msg_selector_badclick").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");
    let broken = "not toml = [\n";
    std::fs::write(&env.config_path, broken).unwrap();

    let result = env
        .app
        .host_action_on_message(selector_click, "om_selector_badclick")
        .await
        .expect("selector click is answered");
    assert!(result.card.is_some());

    let patches = wait_for_patch_text(&env.platform, "om_selector_badclick", "无法解析配置文件").await;
    assert!(patches.iter().any(|text| text.contains("TOML")), "{patches:?}");
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), broken);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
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

/// An already-active text target still validates the full parsed config: an
/// inert client table missing `kind` refuses naming the offending key, before
/// the no-op notice and without probing or mutating anything.
#[tokio::test]
async fn already_active_refuses_structurally_invalid_inactive_client_naming_key() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let disk_content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\n",
    );
    let restart = ScriptedRestart::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&probe_calls);
    let env = build_env(
        &disk_content,
        Some(&app_content),
        services(restart.clone(), move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(opencode_attached_probe())
        }),
    )
    .await;
    seed_two_pendings(&env.app).await;

    send_command(&env.app, "/client ada", "msg_client_active_invalid").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("clients.bob.kind"),
        "the offending key is named: {}",
        texts[0]
    );
    assert!(
        !texts[0].contains("无需切换"),
        "an invalid config refuses instead of a no-op notice: {}",
        texts[0]
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), disk_content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert_eq!(probe_calls.load(Ordering::SeqCst), 0, "no target probe ran");
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A selector click on the running active client still validates the full
/// parsed config: an inert client table missing `kind` refuses naming the
/// offending key instead of reporting a no-op.
#[tokio::test(start_paused = true)]
async fn selector_click_already_active_refuses_structurally_invalid_inactive_client() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let disk_content = config_text(
        Some("ada"),
        "[clients.ada]\nkind = \"opencode\"\n\n[clients.bob]\n",
    );
    let restart = ScriptedRestart::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&probe_calls);
    let env = build_env(
        &disk_content,
        Some(&app_content),
        services(restart.clone(), move |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Some(opencode_attached_probe())
        }),
    )
    .await;
    seed_two_pendings(&env.app).await;

    let result = env
        .app
        .host_action_on_message(selector_payload("ada"), "om_selector_active_invalid")
        .await
        .expect("selector click is answered");
    assert!(result.card.is_some(), "the click is acknowledged");

    let patches = wait_for_patch_text(&env.platform, "om_selector_active_invalid", "clients.bob.kind").await;
    assert!(
        patches.iter().all(|text| !text.contains("无需切换")),
        "an invalid config refuses instead of a no-op: {patches:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), disk_content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert_eq!(probe_calls.load(Ordering::SeqCst), 0, "no target probe ran");
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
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
    assert!(
        texts[0].starts_with("❌"),
        "a Preflight failure is marked as failed: {}",
        texts[0]
    );
    assert!(texts[0].contains("失败项"), "{}", texts[0]);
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
    assert!(
        texts[0].contains("⚠️ 提示（不阻止切换）："),
        "the Warn hint is surfaced and distinguished from a failure: {texts:?}"
    );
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

/// A busy text `/client <old>` after a failed restart keeps its switch-back
/// recovery through the confirmation card: the card payload marks file repair,
/// and its confirm click rewrites `bridge.default_client` back to the running
/// client, clears Pending Sessions, writes the notice and restarts.
#[tokio::test(start_paused = true)]
async fn busy_text_switch_back_after_failed_restart_confirms_and_repairs_file() {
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
    send_command(&env.app, "/client bob", "msg_fail_before_busy").await;
    let parsed: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
    assert_eq!(env.app.active_client_id, "ada");
    assert_eq!(restart.calls(), 1);
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());

    send_command(&env.app, "/client ada", "msg_switch_back_busy").await;
    let card = posted_card(&env.platform)
        .await
        .expect("busy switch-back asks for confirmation");
    let confirm = click(&card, "confirm");
    assert_eq!(confirm["target_client"], "ada");
    assert_eq!(
        confirm[crate::feishu::card::client_switch::CLIENT_SWITCH_REPAIR_FILE_FIELD],
        true,
        "the busy switch-back confirmation marks file repair: {confirm}"
    );
    let cancel = click(&card, "cancel");
    assert!(
        cancel
            .get(crate::feishu::card::client_switch::CLIENT_SWITCH_REPAIR_FILE_FIELD)
            .is_none(),
        "cancel carries no repair flag: {cancel}"
    );
    let text = card_text(&card);
    assert!(
        text.contains("将中断 1 个正在进行的回合") && text.contains("`ada`"),
        "{text}"
    );

    let result = env
        .app
        .host_action_on_message(confirm, "om_switch_back_busy")
        .await
        .expect("switch-back confirm is answered");
    assert!(result.card.is_some());
    wait_for_done(&env.app, "om_switch_back_busy").await;
    let patches = wait_for_patch_text(
        &env.platform,
        "om_switch_back_busy",
        "已切换到 Agent Client `ada`",
    )
    .await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("已切换到 Agent Client `ada`")),
        "{patches:?}"
    );
    let parsed: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("ada"));
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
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

/// A restart-notice write failure is reported instead of restarting without a
/// target: the new config value stays (no rollback), the already-cleared
/// Pending Sessions stay cleared, no successor notice exists, and the restart
/// hook is not invoked. After the path is fixed, `/client <old>` switches back.
#[tokio::test]
async fn notice_write_failure_reports_and_does_not_restart_then_old_client_switches_back() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_mapped_session(&env.app, "ses_keep").await;
    seed_two_pendings(&env.app).await;
    let notify_path = crate::bridge::command::restart_notify_path(&env.app.layout);
    std::fs::create_dir_all(&notify_path).unwrap();

    send_command(&env.app, "/client bob", "msg_switch_notice_fail").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("配置已写入")
            && texts[0].contains("bridge.default_client = \"bob\"")
            && texts[0].contains("写入重启通知失败")
            && texts[0].contains("未重启"),
        "the reply states the exact outcome: {}",
        texts[0]
    );
    let parsed: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
    assert!(
        saved_pending_dirs(&env.sessions_path).is_empty(),
        "the config commit ran the documented clear with no rollback"
    );
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    assert_eq!(
        restart.calls(),
        0,
        "a switch without its successor notice must not restart"
    );
    assert!(
        std::fs::read_to_string(&notify_path).is_err(),
        "no successor notice was written"
    );
    assert_eq!(
        env.app.active_client_id, "ada",
        "the process keeps the old client"
    );

    std::fs::remove_dir(&notify_path).unwrap();
    send_command(&env.app, "/client ada", "msg_switch_back_after_notice_fail").await;

    let parsed: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("ada"));
    assert_eq!(restart.calls(), 1);
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("ada"));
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
        PlatformCall::SendCard { receive_id, card, .. } => {
            assert_eq!(receive_id, "oc_1");
            assert!(card_text(card).contains("Agent Client 已切换为 `bob`"));
        }
        other => panic!("expected the chat fallback, got {other:?}"),
    }
}

/// A successor announcement for a 30k-character actual id clips the id and
/// stays inside the one-card byte/component budgets while still reporting the
/// activated Agent Client.
#[tokio::test]
async fn client_switch_announcement_with_long_ids_stays_within_card_budget() {
    let _wd = test_work_dir();
    let actual_id = format!("client_{}", "a".repeat(30_000 - "client_".len()));
    let clients =
        format!("[clients.ada]\nkind = \"opencode\"\n\n[clients.{actual_id}]\nkind = \"opencode\"\n");
    let content = config_text(Some(&actual_id), &clients);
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
            &actual_id,
        ))
        .await;

    let calls = env.platform.calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    match &calls[0] {
        PlatformCall::SendCard { card, .. } => {
            assert!(
                card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
                "announcement card exceeds the JSON budget: {}",
                card.to_string().len()
            );
            assert!(
                crate::feishu::card::session::card_components(card)
                    <= crate::feishu::card::MAX_CARD_COMPONENTS,
                "announcement card exceeds the component budget"
            );
            let text = card_text(card);
            assert!(text.contains("Agent Client 已切换为 `client_aaa"), "{text}");
            assert!(text.contains('…'), "the long id is clipped: {text}");
            assert!(!text.contains(&actual_id), "the full id is not echoed: {text}");
            assert_eq!(card["header"]["template"], "green");
        }
        other => panic!("expected a lobby card, got {other:?}"),
    }
}

/// A mismatch announcement with long requested and actual ids clips both,
/// stays inside the card budget, and still states that the switch took no
/// effect.
#[tokio::test]
async fn client_switch_announcement_mismatch_with_long_ids_is_bounded() {
    let _wd = test_work_dir();
    let actual_id = format!("actual_{}", "a".repeat(30_000 - "actual_".len()));
    let requested = format!("requested_{}", "b".repeat(30_000 - "requested_".len()));
    let clients =
        format!("[clients.ada]\nkind = \"opencode\"\n\n[clients.{actual_id}]\nkind = \"opencode\"\n");
    let content = config_text(Some(&actual_id), &clients);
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
            &requested,
        ))
        .await;

    let calls = env.platform.calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    match &calls[0] {
        PlatformCall::SendCard { card, .. } => {
            assert!(
                card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
                "mismatch card exceeds the JSON budget: {}",
                card.to_string().len()
            );
            assert!(
                crate::feishu::card::session::card_components(card)
                    <= crate::feishu::card::MAX_CARD_COMPONENTS,
                "mismatch card exceeds the component budget"
            );
            let text = card_text(card);
            assert!(text.contains("切换未生效"), "{text}");
            assert!(
                text.contains("请求切换到 Agent Client `requested_bb")
                    && text.contains("实际激活的是 `actual_aa"),
                "{text}"
            );
            assert!(text.contains('…'), "both long ids are clipped: {text}");
            assert!(
                !text.contains(&requested) && !text.contains(&actual_id),
                "neither full id is echoed: {text}"
            );
            assert_eq!(card["header"]["template"], "orange");
        }
        other => panic!("expected a lobby card, got {other:?}"),
    }
}

/// The missing-target warning arm also clips a long actual id and fits one
/// card.
#[tokio::test]
async fn client_switch_announcement_unconfirmed_with_long_id_is_bounded() {
    let _wd = test_work_dir();
    let actual_id = format!("client_{}", "c".repeat(30_000 - "client_".len()));
    let clients =
        format!("[clients.ada]\nkind = \"opencode\"\n\n[clients.{actual_id}]\nkind = \"opencode\"\n");
    let content = config_text(Some(&actual_id), &clients);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart, |_| Some(opencode_attached_probe())),
    )
    .await;
    let mut notify = RestartNotify::new(&ThreadKey::new("oc_1".into(), "oc_1".into()), "om_cmd");
    notify.kind = RestartKind::ClientSwitch;

    env.app.announce_restart(&notify).await;

    let calls = env.platform.calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    match &calls[0] {
        PlatformCall::SendCard { card, .. } => {
            assert!(
                card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
                "unconfirmed card exceeds the JSON budget: {}",
                card.to_string().len()
            );
            assert!(
                crate::feishu::card::session::card_components(card)
                    <= crate::feishu::card::MAX_CARD_COMPONENTS,
                "unconfirmed card exceeds the component budget"
            );
            let text = card_text(card);
            assert!(text.contains("切换未确认"), "{text}");
            assert!(text.contains("重启通知未携带目标 Agent Client"), "{text}");
            assert!(text.contains("`client_ccc"), "{text}");
            assert!(text.contains('…'), "the long id is clipped: {text}");
            assert!(!text.contains(&actual_id), "the full id is not echoed: {text}");
            assert_eq!(card["header"]["template"], "orange");
        }
        other => panic!("expected a lobby card, got {other:?}"),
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

// ---- selector card and busy confirmation tests (#1556, #1557) ----

fn selector_payload(target_id: &str) -> serde_json::Value {
    serde_json::json!({
        "action": crate::feishu::card::client_switch::CLIENT_SELECT_ACTION,
        "op": crate::feishu::card::client_switch::CLIENT_SELECT_OP,
        "target_client": target_id,
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    })
}

fn selector_targets(card: &serde_json::Value) -> Vec<String> {
    card_buttons(card)
        .into_iter()
        .map(|button| {
            button["value"]["target_client"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

fn selector_button_value(card: &serde_json::Value, target_id: &str) -> serde_json::Value {
    card_buttons(card)
        .into_iter()
        .find(|button| button["value"]["target_client"].as_str() == Some(target_id))
        .unwrap_or_else(|| panic!("no selector button for `{target_id}` on {card}"))["value"]
        .clone()
}

fn selector_page_value(card: &serde_json::Value, page: u64) -> serde_json::Value {
    card_buttons(card)
        .into_iter()
        .find(|button| {
            button["value"]["op"].as_str() == Some(crate::feishu::card::client_switch::CLIENT_SELECT_PAGE_OP)
                && button["value"]["page"].as_u64() == Some(page)
        })
        .unwrap_or_else(|| panic!("no selector pager button for page {page} on {card}"))["value"]
        .clone()
}

fn selector_switch_targets(card: &serde_json::Value) -> Vec<String> {
    card_buttons(card)
        .into_iter()
        .filter(|button| {
            button["value"]["op"].as_str() == Some(crate::feishu::card::client_switch::CLIENT_SELECT_OP)
        })
        .map(|button| {
            button["value"]["target_client"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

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
            .is_some_and(|record| record.decided == crate::bridge::restart::Decided::Done)
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("card {message_id} did not reach Done");
}

async fn wait_for_selector_done(app: &Arc<App>, message_id: &str) {
    let key = format!("client_select:{message_id}");
    for _ in 0..200 {
        if app
            .restart_cards
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|record| record.decided == crate::bridge::restart::Decided::Done)
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("selector card {message_id} did not reach Done");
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
        assert!(
            value
                .get(crate::feishu::card::client_switch::CLIENT_SWITCH_REPAIR_FILE_FIELD)
                .is_none(),
            "a normal confirmation carries no file-repair flag: {value}"
        );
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

/// A busy confirmation click whose restart notice cannot be written patches an
/// error result naming the notice failure, does not restart, and a replay
/// surfaces that outcome instead of a success or stuck progress card.
#[tokio::test(start_paused = true)]
async fn confirm_click_notice_write_failure_patches_error_and_replay_surfaces_it() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client bob", "msg_busy_notice_fail").await;
    let card = posted_card(&env.platform).await.expect("busy asks first");
    let notify_path = crate::bridge::command::restart_notify_path(&env.app.layout);
    std::fs::create_dir_all(&notify_path).unwrap();

    let result = env
        .app
        .host_action_on_message(click(&card, "confirm"), "om_confirm_notice_fail")
        .await
        .expect("confirm is answered");
    assert!(result.card.is_some(), "confirm acks progress");
    wait_for_done(&env.app, "om_confirm_notice_fail").await;
    let patches = wait_for_patch_text(&env.platform, "om_confirm_notice_fail", "写入重启通知失败").await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("配置已写入") && text.contains("未重启")),
        "{patches:?}"
    );
    let parsed: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(parsed.bridge.default_client.as_deref(), Some("bob"));
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(restart.calls(), 0);
    assert!(std::fs::read_to_string(&notify_path).is_err());

    let replay = env
        .app
        .host_action_on_message(click(&card, "confirm"), "om_confirm_notice_fail")
        .await
        .expect("replay is answered");
    let replay_card = replay.card.expect("Done replay acks the result");
    let replay_text = card_text(&replay_card);
    assert!(
        replay_text.contains("写入重启通知失败") && replay_text.contains("未重启"),
        "the replay surfaces the notice failure: {replay_text}"
    );
    assert_eq!(restart.calls(), 0);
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

/// A stale confirmation for the client the process already runs is a no-op
/// even when a hand edit moved the file to another client: the old card's
/// normal (no-flag) payload keeps the running-active check, so it never
/// rewrites the hand-edited file, clears Pending Sessions, writes a notice or
/// restarts.
#[tokio::test(start_paused = true)]
async fn stale_confirmation_click_on_running_client_with_hand_edited_file_is_a_no_op() {
    let _wd = test_work_dir();
    let app_content = config_text(Some("bob"), OPENCODE_CLIENTS);
    let disk_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&probe_calls);
    let service = services(restart.clone(), move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Some(opencode_attached_probe())
    });
    let env = build_env(&disk_content, Some(&app_content), service).await;
    seed_two_pendings(&env.app).await;
    let key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let card = crate::feishu::card::client_switch::build_confirm_card(
        "bob",
        crate::config::ClientKind::Opencode,
        "将中断 1 个正在进行的回合。",
        &key,
        false,
    );
    let payload = click(&card, "confirm");
    assert!(
        payload
            .get(crate::feishu::card::client_switch::CLIENT_SWITCH_REPAIR_FILE_FIELD)
            .is_none(),
        "a normal stale confirmation carries no repair flag: {payload}"
    );

    let ack = env
        .app
        .host_action_on_message(payload, "om_stale_running_confirm")
        .await
        .expect("stale confirm is answered");
    assert!(ack.card.is_some());
    wait_for_done(&env.app, "om_stale_running_confirm").await;
    let patches = wait_for_patch_text(&env.platform, "om_stale_running_confirm", "已是当前活动项").await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("无需切换") && text.contains("`bob`")),
        "{patches:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&env.config_path).unwrap(),
        disk_content,
        "the hand-edited file bytes are not rewritten"
    );
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        0,
        "no target validation or preflight ran"
    );
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A stale confirmation card originally created by a selector-origin busy
/// click is a no-op when a later process already runs its target and a hand
/// edit moved the file to another client: its payload carries no repair flag,
/// so it neither rewrites the file, clears Pending Sessions nor restarts.
#[tokio::test(start_paused = true)]
async fn stale_selector_origin_confirmation_replay_is_a_no_op_on_running_client() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let first = build_env(&content, None, busy_services(ScriptedRestart::new())).await;
    first.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&first.app, "/client", "msg_selector_origin_card").await;
    let selector = posted_card(&first.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");
    first
        .app
        .host_action_on_message(selector_click, "om_selector_origin_card")
        .await
        .expect("selector click is answered");
    wait_for_patch_text(
        &first.platform,
        "om_selector_origin_card",
        "将中断 1 个正在进行的回合",
    )
    .await;
    let confirm_card = patches_to(&first.platform, "om_selector_origin_card")
        .await
        .last()
        .cloned()
        .expect("confirmation card was patched");
    wait_for_selector_done(&first.app, "om_selector_origin_card").await;
    let payload = click(&confirm_card, "confirm");
    assert!(
        payload
            .get(crate::feishu::card::client_switch::CLIENT_SWITCH_REPAIR_FILE_FIELD)
            .is_none(),
        "a selector-origin confirmation carries no file-repair flag: {payload}"
    );

    let app_content = config_text(Some("bob"), OPENCODE_CLIENTS);
    let disk_content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&disk_content, Some(&app_content), busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;

    let ack = env
        .app
        .host_action_on_message(payload, "om_stale_selector_confirm")
        .await
        .expect("stale selector confirmation is answered");
    assert!(ack.card.is_some());
    wait_for_done(&env.app, "om_stale_selector_confirm").await;
    let patches = wait_for_patch_text(&env.platform, "om_stale_selector_confirm", "已是当前活动项").await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("无需切换") && text.contains("`bob`")),
        "{patches:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), disk_content);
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

/// Pending-declaring commands arriving after the switch cleared Pending
/// Sessions but before its restart is requested are refused; the persisted
/// session-mapping file never regains a Pending Session.
#[tokio::test]
async fn pending_declarations_between_clear_and_restart_are_refused() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace("default_client = \"ada\"", "default_client = \"bob\"");
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;
    let dir = tempfile::tempdir().unwrap();
    let (entered, release) = env.platform.pause("reply_text", "msg_client_window");
    let app = Arc::clone(&env.app);
    let switch_task = tokio::spawn(async move {
        send_command(&app, "/client bob", "msg_client_window").await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the switch reached its progress reply after clearing pendings");
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(restart.calls(), 0, "the restart is still after the paused reply");

    for (index, text) in [
        "/new".to_string(),
        format!("/dir {}", dir.path().display()),
        format!("/topic {}", dir.path().display()),
    ]
    .iter()
    .enumerate()
    {
        send_command(&env.app, text, &format!("msg_frozen_{index}")).await;
    }

    let texts = replied_texts(&env.platform).await;
    let refusals = texts
        .iter()
        .filter(|text| text.contains("暂不能声明新的待建会话"))
        .count();
    assert_eq!(refusals, 3, "every pending declaration is refused: {texts:?}");
    assert!(
        saved_store(&env.sessions_path)["pending"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "the persisted session-mapping file contains no Pending Session"
    );
    assert!(
        !env.platform.calls.lock().await.iter().any(|call| matches!(
            call,
            PlatformCall::SendCard { .. } | PlatformCall::ReplyInThread { .. }
        )),
        "a refused fresh topic sends no cover or seed"
    );
    assert_eq!(restart.calls(), 0);

    release.notify_one();
    switch_task.await.unwrap();
    assert_eq!(restart.calls(), 1);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
}

/// A fresh `/topic` paused in its cover send holds the declaration read guard:
/// the switch claim drains it before clearing, so the topic declaration
/// completes (cover, seed, pending, cover record) and the pending is then
/// cleared in the switch's one commit — never refused after side effects with
/// an orphan topic.
#[tokio::test]
async fn fresh_topic_cover_race_completes_declaration_before_switch_clear() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace("default_client = \"ada\"", "default_client = \"bob\"");
    let restart = GatedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;
    let dir = tempfile::tempdir().unwrap();
    let (entered, release) = env.platform.pause("send", "chat_1");
    let topic_app = Arc::clone(&env.app);
    let topic_text = format!("/topic {}", dir.path().display());
    let topic_task = tokio::spawn(async move {
        send_command(&topic_app, &topic_text, "msg_topic_in_flight").await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the topic command reached its cover send before declaring the pending");

    let switch_app = Arc::clone(&env.app);
    let switch_task = tokio::spawn(async move {
        send_command(&switch_app, "/client bob", "msg_client_restart_hook").await;
    });
    // The switch claim must wait on the declaration guard, so it cannot clear
    // pendings or reach its restart hook while the fresh topic is mid-cover.
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), restart.entered.notified())
            .await
            .is_err(),
        "the switch waited for the in-flight topic declaration"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);

    release.notify_one();
    topic_task.await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), restart.entered.notified())
        .await
        .expect("the switch reached its restart hook after clearing pendings");
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(
        saved_store(&env.sessions_path)["pending"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "the persisted session-mapping file contains no Pending Session"
    );
    let calls = env.platform.calls.lock().await.clone();
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, PlatformCall::SendCard { .. })),
        "the completed topic sent its cover"
    );
    assert!(
        calls
            .iter()
            .any(|call| matches!(call, PlatformCall::ReplyInThread { .. })),
        "the completed topic sent its seed"
    );
    assert!(
        env.app
            .cover_titles
            .lock()
            .await
            .values()
            .any(|cover| cover.pending),
        "the completed topic recorded its pending cover"
    );
    let texts = replied_texts(&env.platform).await;
    assert!(
        !texts.iter().any(|text| text.contains("暂不能声明新的待建会话")),
        "the in-flight topic completed instead of refusing after side effects: {texts:?}"
    );

    restart.release.notify_one();
    switch_task.await.unwrap();
    assert_eq!(restart.calls(), 1);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
}

/// A client-switch claim that cannot drain a stalled fresh-topic declaration
/// within its bound releases the reservation and refuses explicitly; nothing
/// is frozen, written, cleared or restarted, and the topic later completes
/// normally with its pending.
#[tokio::test]
async fn client_switch_claim_declaration_timeout_refuses_and_releases_reservation() {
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
    let dir = tempfile::tempdir().unwrap();
    let expected_dir = crate::paths::canonical_or_plain(dir.path())
        .to_string_lossy()
        .into_owned();
    let (entered, release) = env.platform.pause("send", "chat_1");
    let topic_app = Arc::clone(&env.app);
    let topic_text = format!("/topic {}", dir.path().display());
    let topic_task = tokio::spawn(async move {
        send_command(&topic_app, &topic_text, "msg_topic_stalled").await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the topic reached its cover send before declaring the pending");
    tokio::time::pause();

    send_command(&env.app, "/client bob", "msg_client_stalled").await;

    let texts = replied_texts(&env.platform).await;
    assert!(
        texts.iter().any(|text| text.contains("这次切换没有执行")),
        "the switch refused explicitly after the bounded drain: {texts:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
    let flow = env.app.flow_handles();
    assert!(!flow.waits.restart_claim_reserved.load(Ordering::SeqCst));
    assert!(!flow.waits.restart_in_progress.load(Ordering::SeqCst));
    assert!(!flow.waits.declarations_frozen.load(Ordering::SeqCst));

    release.notify_one();
    topic_task.await.unwrap();
    let persisted = saved_store(&env.sessions_path);
    let pending = persisted["pending"].as_array().expect("pending array");
    assert!(
        pending
            .iter()
            .any(|entry| entry["directory"].as_str() == Some(expected_dir.as_str())),
        "the in-flight topic later persisted its pending: {pending:?}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(restart.calls(), 0);
}

/// The busy-confirmation confirm click also refuses explicitly when the
/// bounded declaration drain times out, patching a result card and releasing
/// the claim without touching config, pendings or restart.
#[tokio::test]
async fn confirm_click_declaration_timeout_patches_explicit_refusal() {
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
    let dir = tempfile::tempdir().unwrap();
    let expected_dir = crate::paths::canonical_or_plain(dir.path())
        .to_string_lossy()
        .into_owned();
    let (entered, release) = env.platform.pause("send", "chat_1");
    let topic_app = Arc::clone(&env.app);
    let topic_text = format!("/topic {}", dir.path().display());
    let topic_task = tokio::spawn(async move {
        send_command(&topic_app, &topic_text, "msg_topic_stalled_confirm").await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the topic reached its cover send before declaring the pending");
    tokio::time::pause();

    let payload = serde_json::json!({
        "action": "client_switch",
        "op": "confirm",
        "target_client": "bob",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
    });
    let ack = env
        .app
        .host_action_on_message(payload, "om_confirm_stalled")
        .await
        .expect("confirm is answered");
    assert!(card_text(&ack.card.expect("confirm acks progress")).contains("正在切换到 Agent Client"));
    // Let the spawned claim register its 5 s declaration timeout, then jump
    // past it on the paused clock.
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;

    let patches = wait_for_patch_text(&env.platform, "om_confirm_stalled", "这次切换没有执行").await;
    assert!(
        patches.iter().any(|text| text.contains("这次切换没有执行")),
        "the confirm click patches an explicit refusal card: {patches:?}"
    );
    wait_for_done(&env.app, "om_confirm_stalled").await;
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
    let flow = env.app.flow_handles();
    assert!(!flow.waits.restart_claim_reserved.load(Ordering::SeqCst));
    assert!(!flow.waits.restart_in_progress.load(Ordering::SeqCst));
    assert!(!flow.waits.declarations_frozen.load(Ordering::SeqCst));

    release.notify_one();
    topic_task.await.unwrap();
    let persisted = saved_store(&env.sessions_path);
    let pending = persisted["pending"].as_array().expect("pending array");
    assert!(
        pending
            .iter()
            .any(|entry| entry["directory"].as_str() == Some(expected_dir.as_str())),
        "the in-flight topic later persisted its pending: {pending:?}"
    );
    assert_eq!(restart.calls(), 0);
}

/// The `/dir` card's 建话题 path shares `open_topic`'s declaration gate: a
/// paused cover send completes its declaration before the switch clears it,
/// leaving no refused-after-side-effect orphan topic.
#[tokio::test]
async fn dir_card_fresh_topic_cover_race_completes_declaration_before_switch_clear() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace("default_client = \"ada\"", "default_client = \"bob\"");
    let restart = GatedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;
    seed_two_pendings(&env.app).await;
    let dir = tempfile::tempdir().unwrap();
    let (entered, release) = env.platform.pause("send", "chat_1");
    let payload = serde_json::json!({
        "action": "dir",
        "op": "topic",
        "chat_id": "chat_1",
        "thread_id": "chat_1",
        "directory": dir.path().to_string_lossy(),
        "open_message_id": "om_dir_card",
    });
    let card_app = Arc::clone(&env.app);
    let card_task =
        tokio::spawn(async move { card_app.host_action_on_message(payload, "om_dir_card").await });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("the dir card topic reached its cover send before declaring the pending");

    let switch_app = Arc::clone(&env.app);
    let switch_task = tokio::spawn(async move {
        send_command(&switch_app, "/client bob", "msg_client_card_race").await;
    });
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(80), restart.entered.notified())
            .await
            .is_err(),
        "the switch waited for the in-flight card topic declaration"
    );

    release.notify_one();
    let card_result = card_task.await.unwrap().expect("the dir card topic is answered");
    let toast = card_result.toast.unwrap_or_default();
    assert!(
        toast.contains("已建话题") && !toast.contains("暂不能声明新的待建会话"),
        "the card topic completed its declaration: {toast}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), restart.entered.notified())
        .await
        .expect("the switch reached its restart hook after clearing pendings");
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(
        saved_store(&env.sessions_path)["pending"]
            .as_array()
            .is_none_or(Vec::is_empty),
        "the persisted session-mapping file contains no Pending Session"
    );

    restart.release.notify_one();
    switch_task.await.unwrap();
    assert_eq!(restart.calls(), 1);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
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

/// A selector click on a non-current client while busy patches the shared
/// busy confirmation card after the ack budget, without writing config,
/// clearing Pending Sessions, or restarting.
#[tokio::test(start_paused = true)]
async fn selector_click_busy_posts_shared_confirmation_without_mutating() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client", "msg_selector_busy").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");

    let result = env
        .app
        .host_action_on_message(selector_click, "om_selector_busy")
        .await
        .expect("selector click is answered");
    let ack = result.card.expect("selector click acks progress");
    assert!(card_text(&ack).contains("正在切换到 Agent Client"));
    assert!(
        patches_to(&env.platform, "om_selector_busy").await.is_empty(),
        "no replacement card is patched before the ack budget"
    );

    let patches = wait_for_patch_text(&env.platform, "om_selector_busy", "将中断 1 个正在进行的回合").await;
    assert!(
        patches
            .iter()
            .all(|text| !text.contains("runtime") && !text.contains("运行时"))
    );
    let confirm_card = patches_to(&env.platform, "om_selector_busy")
        .await
        .last()
        .cloned()
        .expect("confirmation card was patched");
    let text = card_text(&confirm_card);
    assert!(text.contains("Agent Client") && text.contains("`bob`"), "{text}");
    assert!(!text.contains("runtime") && !text.contains("运行时"), "{text}");
    assert!(!card_has_tag(&confirm_card, ElementTag::Form), "{confirm_card}");
    let confirm = click(&confirm_card, "confirm");
    let cancel = click(&confirm_card, "cancel");
    for (value, op) in [(&confirm, "confirm"), (&cancel, "cancel")] {
        assert_eq!(value["action"], "client_switch");
        assert_eq!(value["op"], op);
        assert_eq!(value["target_client"], "bob");
        assert_eq!(value["chat_id"], "chat_1");
        assert_eq!(value["thread_id"], "chat_1");
        assert!(
            value
                .get(crate::feishu::card::client_switch::CLIENT_SWITCH_REPAIR_FILE_FIELD)
                .is_none(),
            "a selector-origin confirmation carries no file-repair flag: {value}"
        );
    }
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A replayed selector click arriving while the busy-confirmation PATCH is
/// in flight acknowledges with that same confirmation card, not the earlier
/// buttonless progress card, so its ack cannot overwrite the controls; it
/// also performs no second validation, write or restart.
#[tokio::test(start_paused = true)]
async fn selector_replay_during_confirmation_patch_keeps_confirmation_controls() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let probe_calls = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&probe_calls);
    let service = services(restart.clone(), move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Some(opencode_attached_probe())
    });
    let env = build_env(&content, None, service).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client", "msg_selector_patch_replay").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");
    let (entered, release) = env.platform.pause("update", "om_selector_patch_replay");

    let clicked = env
        .app
        .host_action_on_message(selector_click.clone(), "om_selector_patch_replay")
        .await
        .expect("selector click is answered");
    assert!(card_text(&clicked.card.expect("click acks progress")).contains("正在切换到 Agent Client"));

    tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
        .await
        .expect("the confirmation PATCH reached the platform and parked");

    let replay = env
        .app
        .host_action_on_message(selector_click.clone(), "om_selector_patch_replay")
        .await
        .expect("replay during the confirmation PATCH is answered");
    let replay_card = replay.card.expect("replay acks the planned surface");
    let replay_text = card_text(&replay_card);
    assert!(
        replay_text.contains("将中断 1 个正在进行的回合")
            && replay_text.contains("`bob`")
            && !replay_text.contains("正在切换到 Agent Client"),
        "the replay acknowledges the confirmation card being patched, not stale progress: {replay_text}"
    );
    assert_eq!(
        card_buttons(&replay_card).len(),
        2,
        "confirm and cancel controls survive in the replay ack"
    );
    let confirm = click(&replay_card, "confirm");
    let cancel = click(&replay_card, "cancel");
    assert_eq!(confirm["target_client"], "bob");
    assert_eq!(cancel["target_client"], "bob");
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        1,
        "the replay validates nothing"
    );

    release.notify_one();
    let patches = wait_for_patch_text(
        &env.platform,
        "om_selector_patch_replay",
        "将中断 1 个正在进行的回合",
    )
    .await;
    assert_eq!(
        patches.len(),
        1,
        "only the planned confirmation card is patched: {patches:?}"
    );
    let patched_card = patches_to(&env.platform, "om_selector_patch_replay")
        .await
        .last()
        .cloned()
        .expect("confirmation card was patched");
    assert_eq!(
        card_buttons(&patched_card).len(),
        2,
        "the patched card keeps its confirmation controls"
    );
    wait_for_selector_done(&env.app, "om_selector_patch_replay").await;

    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// Cancelling the confirmation opened by a selector click changes nothing.
#[tokio::test(start_paused = true)]
async fn selector_busy_confirmation_cancel_changes_nothing() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client", "msg_selector_cancel").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");
    env.app
        .host_action_on_message(selector_click, "om_selector_cancel")
        .await
        .expect("selector click is answered");
    wait_for_patch_text(&env.platform, "om_selector_cancel", "将中断 1 个正在进行的回合").await;
    let confirm_card = patches_to(&env.platform, "om_selector_cancel")
        .await
        .last()
        .cloned()
        .expect("confirmation card was patched");

    let cancelled = env
        .app
        .host_action_on_message(click(&confirm_card, "cancel"), "om_selector_cancel")
        .await
        .expect("cancel is answered");
    let cancelled_card = cancelled.card.expect("cancel acks");
    let cancelled_text = card_text(&cancelled_card);
    assert!(cancelled_text.contains("已取消") && cancelled_text.contains("Agent Client"));
    assert!(!cancelled_text.contains("runtime") && !cancelled_text.contains("运行时"));
    assert!(card_buttons(&cancelled_card).is_empty());
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// Confirming the confirmation opened by a selector click writes, clears
/// Pending Sessions, notifies and restarts exactly once through the shared
/// claim/revalidation path.
#[tokio::test(start_paused = true)]
async fn selector_busy_confirmation_confirm_switches_clears_and_restarts_once() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace(
        "default_client = \"ada\" # current agent client",
        "default_client = \"bob\" # current agent client",
    );
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_mapped_session(&env.app, "ses_keep").await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client", "msg_selector_confirm").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");
    env.app
        .host_action_on_message(selector_click, "om_selector_confirm")
        .await
        .expect("selector click is answered");
    wait_for_patch_text(&env.platform, "om_selector_confirm", "将中断 1 个正在进行的回合").await;
    let confirm_card = patches_to(&env.platform, "om_selector_confirm")
        .await
        .last()
        .cloned()
        .expect("confirmation card was patched");

    let result = env
        .app
        .host_action_on_message(click(&confirm_card, "confirm"), "om_selector_confirm")
        .await
        .expect("confirm is answered");
    let ack = result.card.expect("confirm acks progress");
    assert!(card_text(&ack).contains("正在切换到 Agent Client `bob`"));
    wait_for_done(&env.app, "om_selector_confirm").await;
    let patches = wait_for_patch_text(
        &env.platform,
        "om_selector_confirm",
        "已切换到 Agent Client `bob`",
    )
    .await;
    assert!(patches.iter().all(|text| !text.contains("runtime")));
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    assert_eq!(restart.calls(), 1);
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("bob"));
    assert_eq!(notify.message_id.as_deref(), Some("om_selector_confirm"));
}

/// A selector-opened confirmation revalidates against the fresh config file
/// under the claim and refuses a now-invalid target without mutation.
#[tokio::test(start_paused = true)]
async fn selector_busy_confirmation_revalidates_against_fresh_config() {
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
    send_command(&env.app, "/client", "msg_selector_stale").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");
    env.app
        .host_action_on_message(selector_click, "om_selector_stale")
        .await
        .expect("selector click is answered");
    wait_for_patch_text(&env.platform, "om_selector_stale", "将中断 1 个正在进行的回合").await;
    let confirm_card = patches_to(&env.platform, "om_selector_stale")
        .await
        .last()
        .cloned()
        .expect("confirmation card was patched");
    std::fs::write(&env.config_path, &invalid).unwrap();

    let result = env
        .app
        .host_action_on_message(click(&confirm_card, "confirm"), "om_selector_stale")
        .await
        .expect("confirm is answered");
    assert!(result.card.is_some());
    wait_for_done(&env.app, "om_selector_stale").await;
    let patches =
        wait_for_patch_text(&env.platform, "om_selector_stale", "clients.bob.unknown_setting").await;
    assert!(
        patches
            .iter()
            .any(|text| text.contains("clients.bob.unknown_setting"))
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), invalid);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
    assert!(!crate::bridge::command::restart_notify_path(&env.app.layout).exists());
}

/// A replayed selector click after the switch finished is acknowledged with no
/// second validation, write or restart.
#[tokio::test(start_paused = true)]
async fn replayed_selector_click_after_switch_is_a_no_op() {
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
    send_command(&env.app, "/client", "msg_selector_replay").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let payload = selector_button_value(&selector, "bob");

    env.app
        .host_action_on_message(payload.clone(), "om_selector_replay")
        .await
        .expect("first selector click is answered");
    wait_for_patch_text(&env.platform, "om_selector_replay", "已切换到 Agent Client `bob`").await;
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert_eq!(restart.calls(), 1);
    let probes_after_first = probe_calls.load(Ordering::SeqCst);

    let replay = env
        .app
        .host_action_on_message(payload, "om_selector_replay")
        .await
        .expect("replay is answered");
    let replay_card = replay
        .card
        .expect("a done selector replay re-acks the result card");
    let replay_text = card_text(&replay_card);
    assert!(
        replay_text.contains("已切换到 Agent Client `bob`"),
        "the replay ack carries the stored outcome: {replay_text}"
    );
    assert!(replay.toast.is_none(), "no generic toast replaces the outcome");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(restart.calls(), 1, "no second restart");
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        probes_after_first,
        "replay revalidated nothing"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
}

/// Two concurrent selector callbacks on one card have one winner: exactly one
/// writes the config, clears Pending Sessions, notifies and restarts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_selector_clicks_write_and_restart_once() {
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
    seed_mapped_session(&env.app, "ses_keep").await;
    seed_two_pendings(&env.app).await;
    send_command(&env.app, "/client", "msg_selector_race").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let payload = selector_button_value(&selector, "bob");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let app = Arc::clone(&env.app);
        let payload = payload.clone();
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            app.host_action_on_message(payload, "om_selector_race").await
        }));
    }
    let mut progress = 0;
    let mut already = 0;
    for task in tasks {
        let result = task.await.unwrap().expect("selector callback answered");
        let text = card_text(&result.card.expect("selector callback acks"));
        if text.contains("正在切换到 Agent Client") {
            progress += 1;
        }
        if text.contains("已经在处理这个 Agent Client 切换") {
            already += 1;
        }
    }
    assert_eq!(progress, 1, "exactly one selector click owns the action");
    assert_eq!(already, 1, "the concurrent duplicate acks the standing claim");

    wait_for_patch_text(&env.platform, "om_selector_race", "已切换到 Agent Client `bob`").await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(restart.calls(), 1, "only one restart hook invocation");
    assert_eq!(
        probe_calls.load(Ordering::SeqCst),
        2,
        "one plan validation and one commit revalidation ran"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert!(saved_pending_dirs(&env.sessions_path).is_empty());
    assert_eq!(saved_entry_ids(&env.sessions_path), vec!["ses_keep"]);
    let notify = read_notify(&env.app);
    assert_eq!(notify.kind, RestartKind::ClientSwitch);
    assert_eq!(notify.target_client.as_deref(), Some("bob"));
    assert_eq!(notify.message_id.as_deref(), Some("om_selector_race"));
}

/// The selector click acks progress immediately; its result replacement waits
/// for the ack budget so Feishu's pre-click card restore cannot overwrite it.
#[tokio::test(start_paused = true)]
async fn selector_click_acks_progress_and_result_patch_waits_for_ack_budget() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    send_command(&env.app, "/client", "msg_selector_timing").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let payload = selector_button_value(&selector, "bob");

    let result = env
        .app
        .host_action_on_message(payload, "om_selector_timing")
        .await
        .expect("selector click is answered");
    let ack = result.card.expect("selector click acks progress");
    assert!(card_text(&ack).contains("正在切换到 Agent Client"));
    assert!(card_buttons(&ack).is_empty());
    assert!(card_inputs(&ack).is_empty());
    assert!(patches_to(&env.platform, "om_selector_timing").await.is_empty());

    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        patches_to(&env.platform, "om_selector_timing").await.is_empty(),
        "no PATCH before the ack budget has passed"
    );
    tokio::time::sleep(std::time::Duration::from_millis(1600)).await;
    wait_for_patch_text(&env.platform, "om_selector_timing", "已切换到 Agent Client `bob`").await;
    assert_eq!(restart.calls(), 1);
}

/// Overlong client ids are clipped in visible selector copy while the callback
/// still carries the exact target id, and the card stays within the byte
/// budget.
#[tokio::test]
async fn selector_card_clips_long_ids_and_stays_within_card_budget() {
    let _wd = test_work_dir();
    let long_id = format!("client_{}", "x".repeat(180));
    let clients = format!("[clients.ada]\nkind = \"opencode\"\n\n[clients.{long_id}]\nkind = \"codex\"\n");
    let content = config_text(Some("ada"), &clients);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client", "msg_selector_long").await;

    let card = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    assert!(
        card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "selector card stays inside the cola card budget: {}",
        card.to_string().len()
    );
    let text = card_text(&card);
    assert!(
        text.contains('…'),
        "the long id is clipped in visible copy: {text}"
    );
    let value = selector_button_value(&card, &long_id);
    assert_eq!(
        value["target_client"], long_id,
        "callback carries the exact target id"
    );
}

/// A selector outcome that failed to PATCH is still recovered by a Done replay,
/// whose ack carries the result card instead of a generic toast.
#[tokio::test(start_paused = true)]
async fn selector_done_replay_recovers_outcome_when_result_patch_fails() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.platform.fail_update(UpdateFailure::Permanent, ALWAYS);

    env.app
        .host_action_on_message(selector_payload("ada"), "om_selector_lost")
        .await
        .expect("no-op selector click is answered");
    wait_for_selector_done(&env.app, "om_selector_lost").await;

    let replay = env
        .app
        .host_action_on_message(selector_payload("ada"), "om_selector_lost")
        .await
        .expect("replay is answered");
    let card = replay.card.expect("Done replay re-acks the stored outcome card");
    let text = card_text(&card);
    assert!(
        text.contains("已是当前活动项") && text.contains("Agent Client"),
        "the replay ack carries the lost outcome: {text}"
    );
    assert!(replay.toast.is_none(), "no generic toast replaces the outcome");
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// A busy selector click whose confirmation PATCH failed still re-surfaces the
/// confirmation card on a Done replay.
#[tokio::test(start_paused = true)]
async fn selector_busy_done_replay_resurfaces_confirmation_when_patch_fails() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client", "msg_selector_busy_lost").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let payload = selector_button_value(&selector, "bob");
    env.platform.fail_update(UpdateFailure::Permanent, ALWAYS);

    env.app
        .host_action_on_message(payload.clone(), "om_selector_busy_lost")
        .await
        .expect("selector click is answered");
    wait_for_selector_done(&env.app, "om_selector_busy_lost").await;

    let replay = env
        .app
        .host_action_on_message(payload, "om_selector_busy_lost")
        .await
        .expect("replay is answered");
    let card = replay.card.expect("Done replay re-acks the confirmation card");
    let text = card_text(&card);
    assert!(
        text.contains("将中断 1 个正在进行的回合") && text.contains("`bob`"),
        "the confirmation surface is restored: {text}"
    );
    assert_eq!(card_buttons(&card).len(), 2, "confirm and cancel controls return");
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// A config with ~100 clients paginates the selector card within the card
/// byte/component budgets; the command posts page 1 and its pager acks
/// immediately before rebuilding and patching page 2, so every client remains
/// reachable.
#[tokio::test(start_paused = true)]
async fn bare_client_with_many_clients_paginates_within_card_budget() {
    let _wd = test_work_dir();
    let mut clients = String::new();
    for index in 0..100 {
        clients.push_str(&format!("[clients.client_{index:03}]\nkind = \"opencode\"\n\n"));
    }
    let content = config_text(None, &clients);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client", "msg_selector_many").await;

    let first = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card even with many clients");
    assert!(
        first.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "first page exceeds the JSON budget: {}",
        first.to_string().len()
    );
    assert!(
        crate::feishu::card::session::card_components(&first) <= crate::feishu::card::MAX_CARD_COMPONENTS,
        "first page exceeds the component budget"
    );
    let text = card_text(&first);
    assert!(text.contains("第 1/"), "the page position is named: {text}");
    assert!(text.contains("共 101 个 Agent Client"), "{text}");
    let first_targets = selector_switch_targets(&first);
    assert!(!first_targets.is_empty(), "page one lists switchable clients");
    assert!(
        first_targets.len() <= crate::feishu::card::picker::MAX_PICKER_BUTTONS_PER_CARD - 2,
        "page one stays inside the switch-button budget"
    );

    let next = selector_page_value(&first, 2);
    let ack = env
        .app
        .host_action_on_message(next, "om_selector_many")
        .await
        .expect("next-page click is answered")
        .card
        .expect("pager click acks immediately");
    let ack_text = card_text(&ack);
    assert!(
        ack_text.contains("正在加载第 2 页"),
        "the pager ack does not build the page before answering: {ack_text}"
    );
    assert!(card_buttons(&ack).is_empty(), "the loading ack is buttonless");
    wait_for_patch_text(&env.platform, "om_selector_many", "第 2/").await;
    let page_two = patches_to(&env.platform, "om_selector_many")
        .await
        .last()
        .cloned()
        .expect("the rebuilt second page is patched");
    assert!(
        page_two.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "second page exceeds the JSON budget: {}",
        page_two.to_string().len()
    );
    assert!(
        crate::feishu::card::session::card_components(&page_two) <= crate::feishu::card::MAX_CARD_COMPONENTS,
        "second page exceeds the component budget"
    );
    let second_text = card_text(&page_two);
    assert!(
        second_text.contains("第 2/") && second_text.contains("`client_099`"),
        "{second_text}"
    );

    let mut entries = vec![(
        crate::config::DEFAULT_CLIENT_ID.to_string(),
        crate::config::ClientKind::Opencode,
    )];
    entries.extend((0..100).map(|index| (format!("client_{index:03}"), crate::config::ClientKind::Opencode)));
    let thread_key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let cards = crate::feishu::card::client_switch::build_selector_cards(
        &entries,
        crate::config::DEFAULT_CLIENT_ID,
        crate::config::ClientKind::Opencode,
        &thread_key,
    )
    .expect("many clients paginate");
    assert!(cards.len() >= 2, "100 clients need multiple pages");
    let mut targets = std::collections::BTreeSet::new();
    for page in &cards {
        assert!(page.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        assert!(
            crate::feishu::card::session::card_components(page) <= crate::feishu::card::MAX_CARD_COMPONENTS
        );
        for target in selector_switch_targets(page) {
            assert!(targets.insert(target), "a client appears on two pages");
        }
    }
    assert_eq!(
        targets.len(),
        100,
        "every configured non-current client is represented"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(restart.calls(), 0);
}

/// A pager callback on a config with thousands of clients acks within the
/// callback budget without reading or rendering the config; the page rebuild
/// runs off the callback and its bounded page lands.
#[tokio::test(start_paused = true)]
async fn pager_callback_with_thousands_of_clients_acks_within_budget_and_page_lands() {
    let _wd = test_work_dir();
    let mut clients = String::new();
    for index in 0..2000 {
        clients.push_str(&format!("[clients.client_{index:04}]\nkind = \"opencode\"\n\n"));
    }
    let content = config_text(None, &clients);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client", "msg_selector_thousands").await;
    let first = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    assert!(
        card_text(&first).contains("共 2001 个 Agent Client"),
        "{}",
        card_text(&first)
    );
    let next = selector_page_value(&first, 2);

    let started = std::time::Instant::now();
    let ack = env
        .app
        .host_action_on_message(next, "om_selector_thousands")
        .await
        .expect("pager click is answered")
        .card
        .expect("pager click acks immediately");
    let elapsed = started.elapsed();
    assert!(
        elapsed < crate::feishu::ws::CARD_ACK_BUDGET,
        "pager callback exceeded the ack budget: {elapsed:?}"
    );
    let ack_text = card_text(&ack);
    assert!(
        ack_text.contains("正在加载第 2 页"),
        "the ack is the cheap loading surface: {ack_text}"
    );
    assert!(
        !ack_text.contains("第 2/"),
        "the page is not rebuilt inside the callback: {ack_text}"
    );

    wait_for_patch_text(&env.platform, "om_selector_thousands", "第 2/").await;
    let page_two = patches_to(&env.platform, "om_selector_thousands")
        .await
        .last()
        .cloned()
        .expect("the rebuilt second page is patched");
    assert!(
        page_two.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "second page exceeds the JSON budget: {}",
        page_two.to_string().len()
    );
    assert!(
        crate::feishu::card::session::card_components(&page_two) <= crate::feishu::card::MAX_CARD_COMPONENTS,
        "second page exceeds the component budget"
    );
    let page_text = card_text(&page_two);
    assert!(page_text.contains("第 2/"), "{page_text}");
    assert_eq!(restart.calls(), 0);
}

/// A config with ~30 long client ids still yields bounded pages, every client
/// represented, and bare `/client` posts a card instead of failing the send.
#[tokio::test]
async fn bare_client_with_many_long_ids_posts_a_bounded_card() {
    let _wd = test_work_dir();
    let mut clients = String::new();
    let mut ids = Vec::new();
    for index in 0..30 {
        let id = format!("long_{index:02}_{}", "x".repeat(490));
        clients.push_str(&format!("[clients.{id}]\nkind = \"opencode\"\n\n"));
        ids.push(id);
    }
    let content = config_text(None, &clients);
    let restart = ScriptedRestart::new();
    let env = build_env(
        &content,
        None,
        services(restart.clone(), |_| Some(opencode_attached_probe())),
    )
    .await;

    send_command(&env.app, "/client", "msg_selector_long_many").await;

    let card = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card for long ids");
    assert!(
        card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "long-id page exceeds the JSON budget: {}",
        card.to_string().len()
    );
    assert!(
        crate::feishu::card::session::card_components(&card) <= crate::feishu::card::MAX_CARD_COMPONENTS,
        "long-id page exceeds the component budget"
    );
    assert!(card_text(&card).contains('…'), "visible copy clips the long id");
    assert_eq!(restart.calls(), 0);

    let mut entries = vec![(
        crate::config::DEFAULT_CLIENT_ID.to_string(),
        crate::config::ClientKind::Opencode,
    )];
    entries.extend(
        ids.iter()
            .cloned()
            .map(|id| (id, crate::config::ClientKind::Opencode)),
    );
    let thread_key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let cards = crate::feishu::card::client_switch::build_selector_cards(
        &entries,
        crate::config::DEFAULT_CLIENT_ID,
        crate::config::ClientKind::Opencode,
        &thread_key,
    )
    .expect("long ids paginate");
    assert!(cards.len() >= 2, "30 long ids need multiple pages");
    let mut targets = std::collections::BTreeSet::new();
    for page in &cards {
        assert!(page.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        assert!(
            crate::feishu::card::session::card_components(page) <= crate::feishu::card::MAX_CARD_COMPONENTS
        );
        for target in selector_switch_targets(page) {
            assert!(targets.insert(target), "a client appears on two pages");
        }
    }
    assert_eq!(
        targets.len(),
        30,
        "every configured non-current client has a switch"
    );
    for id in &ids {
        assert!(targets.contains(id), "missing long id {id}");
    }
}

/// The selector builder splits the row markdown into multiple elements when a
/// page's rows cross the per-element text budget, while keeping the card under
/// both card ceilings.
#[test]
fn selector_builder_exercises_multi_chunk_row_markdown() {
    let thread_key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let mut entries = vec![(
        crate::config::DEFAULT_CLIENT_ID.to_string(),
        crate::config::ClientKind::Opencode,
    )];
    for index in 0..50 {
        let id = format!("client_{index:02}_{}", "y".repeat(50));
        entries.push((id, crate::config::ClientKind::Opencode));
    }
    let cards = crate::feishu::card::client_switch::build_selector_cards(
        &entries,
        crate::config::DEFAULT_CLIENT_ID,
        crate::config::ClientKind::Opencode,
        &thread_key,
    )
    .expect("selector pages build");
    let first = &cards[0];
    assert!(
        crate::bridge::test_support::card_tags(first, ElementTag::Markdown).len() >= 3,
        "intro plus at least two row chunks exercise the multi-chunk path"
    );
    for card in &cards {
        assert!(
            card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
            "multi-chunk page exceeds the JSON budget"
        );
        assert!(
            crate::feishu::card::session::card_components(card) <= crate::feishu::card::MAX_CARD_COMPONENTS,
            "multi-chunk page exceeds the component budget"
        );
    }
}

/// A single impossible client id refuses explicitly through bare `/client`
/// instead of propagating a rejected card post.
#[test]
fn selector_builder_refuses_an_impossible_single_id_explicitly() {
    let thread_key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let entries = vec![
        (
            crate::config::DEFAULT_CLIENT_ID.to_string(),
            crate::config::ClientKind::Opencode,
        ),
        ("z".repeat(30_000), crate::config::ClientKind::Opencode),
    ];
    let error = crate::feishu::card::client_switch::build_selector_cards(
        &entries,
        crate::config::DEFAULT_CLIENT_ID,
        crate::config::ClientKind::Opencode,
        &thread_key,
    )
    .expect_err("an impossible card is refused explicitly");
    assert!(
        error.contains("Agent Client") && error.contains("超出卡片容量"),
        "{error}"
    );
}

fn selector_many_clients_config(count: usize) -> String {
    let mut clients = String::new();
    for index in 0..count {
        clients.push_str(&format!("[clients.client_{index:02}]\nkind = \"opencode\"\n\n"));
    }
    config_text(Some("default"), &clients)
}

/// After a busy selector-opened confirmation is confirmed and finishes, a
/// late replay of the original selector callback returns the result card, not
/// stale confirmation controls.
#[tokio::test(start_paused = true)]
async fn selector_replay_after_busy_confirmation_confirm_returns_result_not_controls() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let expected = content.replace("default_client = \"ada\"", "default_client = \"bob\"");
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client", "msg_selector_confirm_replay").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");
    env.app
        .host_action_on_message(selector_click.clone(), "om_selector_confirm_replay")
        .await
        .expect("selector click is answered");
    wait_for_patch_text(
        &env.platform,
        "om_selector_confirm_replay",
        "将中断 1 个正在进行的回合",
    )
    .await;
    let confirm_card = patches_to(&env.platform, "om_selector_confirm_replay")
        .await
        .last()
        .cloned()
        .expect("confirmation card was patched");
    env.app
        .host_action_on_message(click(&confirm_card, "confirm"), "om_selector_confirm_replay")
        .await
        .expect("confirm is answered");
    wait_for_done(&env.app, "om_selector_confirm_replay").await;
    wait_for_patch_text(
        &env.platform,
        "om_selector_confirm_replay",
        "已切换到 Agent Client `bob`",
    )
    .await;

    let replay = env
        .app
        .host_action_on_message(selector_click, "om_selector_confirm_replay")
        .await
        .expect("late selector replay is answered");
    let card = replay.card.expect("selector replay acks the settled surface");
    let text = card_text(&card);
    assert!(
        text.contains("已切换到 Agent Client `bob`"),
        "the result surface is returned: {text}"
    );
    assert!(
        !text.contains("确认切换") && card_buttons(&card).is_empty(),
        "confirmation controls are not resurrected: {card}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert_eq!(restart.calls(), 1);
}

/// After a busy selector-opened confirmation is cancelled, a late replay of
/// the original selector callback returns the cancelled card, not stale
/// confirmation controls.
#[tokio::test(start_paused = true)]
async fn selector_replay_after_busy_confirmation_cancel_returns_cancelled_not_controls() {
    let _wd = test_work_dir();
    let content = config_text(Some("ada"), OPENCODE_CLIENTS);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, "/client", "msg_selector_cancel_replay").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let selector_click = selector_button_value(&selector, "bob");
    env.app
        .host_action_on_message(selector_click.clone(), "om_selector_cancel_replay")
        .await
        .expect("selector click is answered");
    wait_for_patch_text(
        &env.platform,
        "om_selector_cancel_replay",
        "将中断 1 个正在进行的回合",
    )
    .await;
    let confirm_card = patches_to(&env.platform, "om_selector_cancel_replay")
        .await
        .last()
        .cloned()
        .expect("confirmation card was patched");
    env.app
        .host_action_on_message(click(&confirm_card, "cancel"), "om_selector_cancel_replay")
        .await
        .expect("cancel is answered");

    let replay = env
        .app
        .host_action_on_message(selector_click, "om_selector_cancel_replay")
        .await
        .expect("late selector replay is answered");
    let card = replay.card.expect("selector replay acks the settled surface");
    let text = card_text(&card);
    assert!(
        text.contains("已取消") && text.contains("Agent Client"),
        "the cancelled surface is returned: {text}"
    );
    assert!(
        !text.contains("确认切换") && card_buttons(&card).is_empty(),
        "confirmation controls are not resurrected: {card}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}

/// A replayed pager callback after a selector decision settled returns the
/// result surface instead of a fresh selector page with live switch buttons.
#[tokio::test(start_paused = true)]
async fn pager_replay_after_selector_done_returns_result_not_selector_page() {
    let _wd = test_work_dir();
    let content = selector_many_clients_config(60);
    let expected = content.replace("default_client = \"default\"", "default_client = \"client_00\"");
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    send_command(&env.app, "/client", "msg_selector_pager_done").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let pager = selector_page_value(&selector, 2);
    let switch = selector_button_value(&selector, "client_00");

    env.app
        .host_action_on_message(switch, "om_selector_pager_done")
        .await
        .expect("selector click is answered");
    wait_for_patch_text(
        &env.platform,
        "om_selector_pager_done",
        "已切换到 Agent Client `client_00`",
    )
    .await;

    let replay = env
        .app
        .host_action_on_message(pager, "om_selector_pager_done")
        .await
        .expect("pager replay is answered");
    let card = replay.card.expect("pager replay acks the settled surface");
    let text = card_text(&card);
    assert!(
        text.contains("已切换到 Agent Client `client_00`"),
        "the result surface is returned: {text}"
    );
    assert!(
        card_buttons(&card).is_empty(),
        "the selector page with live switch buttons is not resurrected: {card}"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert_eq!(restart.calls(), 1);
}

/// A pager callback arriving while a selector decision is Running answers with
/// the progress surface, not a fresh selector page that would overwrite it.
#[tokio::test(start_paused = true)]
async fn pager_replay_after_selector_running_does_not_overwrite_progress() {
    let _wd = test_work_dir();
    let content = selector_many_clients_config(60);
    let expected = content.replace("default_client = \"default\"", "default_client = \"client_00\"");
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    send_command(&env.app, "/client", "msg_selector_pager_running").await;
    let selector = posted_card(&env.platform)
        .await
        .expect("bare /client posts a selector card");
    let pager = selector_page_value(&selector, 2);
    let switch = selector_button_value(&selector, "client_00");

    let click = env
        .app
        .host_action_on_message(switch, "om_selector_pager_running")
        .await
        .expect("selector click is answered");
    assert!(card_text(&click.card.expect("click acks progress")).contains("正在切换到 Agent Client"));

    let replay = env
        .app
        .host_action_on_message(pager, "om_selector_pager_running")
        .await
        .expect("pager replay is answered");
    let card = replay
        .card
        .expect("pager replay acks the standing progress surface");
    let text = card_text(&card);
    assert!(
        text.contains("已经在处理这个 Agent Client 切换"),
        "the progress surface stays standing: {text}"
    );
    assert!(
        text.contains("Agent Client `client_00`") && !text.contains("`?`"),
        "the replayed progress surface keeps the running target id: {text}"
    );
    assert!(
        card_buttons(&card).is_empty(),
        "the selector page with live switch buttons is not resurrected: {card}"
    );

    wait_for_patch_text(
        &env.platform,
        "om_selector_pager_running",
        "已切换到 Agent Client `client_00`",
    )
    .await;
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    assert_eq!(restart.calls(), 1);
}

/// The confirm/progress/result/cancelled and notice builders clip long target
/// ids and split unbounded body/error text so every card fits one message.
#[test]
fn client_switch_card_builders_bound_long_ids_and_error_text() {
    use crate::config::ClientKind;
    use crate::feishu::card::client_switch::{
        TARGET_LABEL_CHARS, build_cancelled_card, build_confirm_card, build_progress_card, build_result_card,
        build_selector_notice_card,
    };
    use crate::feishu::card::{MAX_CARD_COMPONENTS, MAX_CARD_JSON_CHARS};
    let key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let long_id = format!("client_{}", "x".repeat(10_000 - "client_".len()));

    let confirm = build_confirm_card(
        &long_id,
        ClientKind::Opencode,
        "将中断 1 个正在进行的回合。",
        &key,
        false,
    );
    let progress = build_progress_card(
        &long_id,
        &format!("正在切换到 Agent Client `{long_id}` 并重启 cola，稍候…"),
    );
    let result = build_result_card(
        &long_id,
        &format!("✅ 已切换到 Agent Client `{long_id}`（opencode）并重启 cola，稍候…"),
    );
    let cancelled = build_cancelled_card(&long_id);
    let huge_error = format!("⚠️ 无法解析配置文件：{}", "e".repeat(30_000));
    let notice = build_selector_notice_card(&huge_error);
    let huge_result = build_result_card("ada", &huge_error);

    for (name, card) in [
        ("confirm", &confirm),
        ("progress", &progress),
        ("result", &result),
        ("cancelled", &cancelled),
        ("notice", &notice),
        ("huge-result", &huge_result),
    ] {
        assert!(
            card.to_string().len() <= MAX_CARD_JSON_CHARS,
            "{name}: card exceeds the JSON budget: {}",
            card.to_string().len()
        );
        assert!(
            crate::feishu::card::session::card_components(card) <= MAX_CARD_COMPONENTS,
            "{name}: card exceeds the component budget"
        );
        let text = card_text(card);
        assert!(
            !text.contains(&long_id),
            "{name}: visible copy clips the long id: {text}"
        );
    }

    let confirm_text = card_text(&confirm);
    assert!(
        confirm_text.contains('…'),
        "the long id is clipped in confirm copy: {confirm_text}"
    );
    assert_eq!(
        click(
            &confirm,
            crate::feishu::card::client_switch::CLIENT_SWITCH_CONFIRM_OP
        )["target_client"],
        long_id,
        "the confirm callback carries the exact target id"
    );
    let cancel_target = click(
        &confirm,
        crate::feishu::card::client_switch::CLIENT_SWITCH_CANCEL_OP,
    )["target_client"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        cancel_target.chars().count(),
        TARGET_LABEL_CHARS + 1,
        "cancel still names the clipped target without repeating the full id"
    );
    assert_eq!(
        confirm.to_string().matches(&long_id).count(),
        1,
        "the full target id is carried only by the confirm callback"
    );
    assert!(
        card_text(&progress).contains('…')
            && card_text(&result).contains('…')
            && card_text(&cancelled).contains('…'),
        "long ids are clipped in progress/result/cancelled titles"
    );
    assert!(
        card_text(&notice).contains('…') || card_text(&huge_result).contains('…'),
        "oversized error text is clipped to the card budget"
    );
}

/// An id whose full callback value cannot fit any card is refused explicitly
/// with a fitting buttonless card rather than an oversize confirmation.
#[test]
fn confirm_card_refuses_an_impossible_id_explicitly_with_a_fitting_card() {
    use crate::config::ClientKind;
    use crate::feishu::card::client_switch::build_confirm_card;
    use crate::feishu::card::{MAX_CARD_COMPONENTS, MAX_CARD_JSON_CHARS};
    let key = ThreadKey::new("chat_1".into(), "chat_1".into());
    let huge = "z".repeat(30_000);
    let card = build_confirm_card(
        &huge,
        ClientKind::Opencode,
        "将中断 1 个正在进行的回合。",
        &key,
        false,
    );
    assert!(
        card.to_string().len() <= MAX_CARD_JSON_CHARS,
        "refusal card stays inside the JSON budget: {}",
        card.to_string().len()
    );
    assert!(
        crate::feishu::card::session::card_components(&card) <= MAX_CARD_COMPONENTS,
        "refusal card stays inside the component budget"
    );
    let text = card_text(&card);
    assert!(
        text.contains("超出卡片容量") && text.contains("Agent Client id"),
        "the refusal is explicit: {text}"
    );
    assert!(
        card_buttons(&card).is_empty(),
        "an impossible confirmation offers no dead confirm control"
    );
    assert!(
        !card.to_string().contains(&huge),
        "the impossible id is not repeated into the refusal card"
    );
}

/// A busy `/client <long id>` posts a bounded confirmation (clipping visible
/// copies, carrying the exact id once in confirm), and confirming switches
/// end-to-end with bounded cards and the exact id written to the config.
#[tokio::test(start_paused = true)]
async fn busy_client_with_long_id_confirms_and_switches_end_to_end() {
    let _wd = test_work_dir();
    let long_id = format!("client_{}", "x".repeat(10_000 - "client_".len()));
    let clients = format!("[clients.ada]\nkind = \"opencode\"\n\n[clients.{long_id}]\nkind = \"opencode\"\n");
    let content = config_text(Some("ada"), &clients);
    let expected = content.replace(
        "default_client = \"ada\"",
        &format!("default_client = \"{long_id}\""),
    );
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    env.app.inflight.lock().await.insert("ses_busy".into());
    send_command(&env.app, &format!("/client {long_id}"), "msg_busy_long").await;

    let card = posted_card(&env.platform)
        .await
        .expect("busy long target asks for confirmation");
    assert!(
        card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "confirmation card exceeds the JSON budget: {}",
        card.to_string().len()
    );
    assert!(
        crate::feishu::card::session::card_components(&card) <= crate::feishu::card::MAX_CARD_COMPONENTS,
        "confirmation card exceeds the component budget"
    );
    let text = card_text(&card);
    assert!(text.contains("将中断 1 个正在进行的回合"), "{text}");
    assert!(text.contains('…'), "visible copy clips the long id: {text}");
    assert!(!text.contains(&long_id), "visible copy is bounded: {text}");
    let confirm_payload = click(
        &card,
        crate::feishu::card::client_switch::CLIENT_SWITCH_CONFIRM_OP,
    );
    assert_eq!(confirm_payload["target_client"], long_id);

    let ack = env
        .app
        .host_action_on_message(confirm_payload, "om_busy_long")
        .await
        .expect("confirm is answered")
        .card
        .expect("confirm acks progress");
    assert!(
        ack.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "progress card exceeds the JSON budget"
    );
    wait_for_done(&env.app, "om_busy_long").await;
    let patches = wait_for_patch_text(&env.platform, "om_busy_long", "已切换到 Agent Client").await;
    let result_card = patches_to(&env.platform, "om_busy_long")
        .await
        .last()
        .cloned()
        .expect("result card was patched");
    assert!(
        result_card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS,
        "result card exceeds the JSON budget: {}",
        result_card.to_string().len()
    );
    assert!(
        crate::feishu::card::session::card_components(&result_card)
            <= crate::feishu::card::MAX_CARD_COMPONENTS
    );
    let result_text = card_text(&result_card);
    assert!(
        result_text.contains("已切换到 Agent Client") && !result_text.contains(&long_id),
        "result copy clips the long id: {result_text}"
    );
    assert!(patches.iter().all(|text| !text.contains(&long_id)), "{patches:?}");
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), expected);
    let cfg: Config = toml::from_str(&std::fs::read_to_string(&env.config_path).unwrap()).unwrap();
    assert_eq!(cfg.bridge.default_client.as_deref(), Some(long_id.as_str()));
    assert_eq!(restart.calls(), 1);
}

/// A busy `/client <id>` whose exact id cannot fit a confirmation card
/// refuses with explicit text and leaves the config, Pending Sessions and
/// restart hook untouched.
#[tokio::test]
async fn busy_client_with_impossible_id_refuses_with_explicit_text() {
    let _wd = test_work_dir();
    let huge = format!("z{}", "z".repeat(29_999));
    let clients = format!("[clients.ada]\nkind = \"opencode\"\n\n[clients.{huge}]\nkind = \"opencode\"\n");
    let content = config_text(Some("ada"), &clients);
    let restart = ScriptedRestart::new();
    let env = build_env(&content, None, busy_services(restart.clone())).await;
    seed_two_pendings(&env.app).await;
    env.app.inflight.lock().await.insert("ses_busy".into());

    send_command(&env.app, &format!("/client {huge}"), "msg_busy_impossible").await;

    let texts = replied_texts(&env.platform).await;
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].contains("超出卡片容量") && texts[0].contains("Agent Client id"),
        "the refusal is explicit: {}",
        texts[0]
    );
    assert!(
        posted_card(&env.platform).await.is_none(),
        "no rejected card is posted"
    );
    assert_eq!(std::fs::read_to_string(&env.config_path).unwrap(), content);
    assert_eq!(saved_pending_dirs(&env.sessions_path).len(), 2);
    assert_eq!(restart.calls(), 0);
}
