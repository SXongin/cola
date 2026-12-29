//! The live Codex contract suites (ticket #953).
//!
//! Two tiers, both `#[ignore]`-gated so the hermetic workspace run stays
//! credential-free and network-free:
//!
//! - **tier-1** ([`live_codex_tier1_scripted_transport`], every platform): the
//!   real pinned `codex` starts `app-server --listen unix://<short path>` at
//!   the discovered control-socket path in an isolated `CODEX_HOME`, a scripted
//!   Responses provider answers the model protocol, and the production
//!   `CodexLifecycle::ensure_attached` discovers the listener and attaches
//!   through `codex app-server proxy`. The suite
//!   asserts a `thread/start`, a completed turn carrying the scripted text, an
//!   approval asked on the first connection and answered from a second one
//!   subscribed with `thread/resume`, and a `turn/interrupt` that ends the
//!   turn as `interrupted`.
//! - **tier-2** ([`live_codex_tier2_managed_daemon`], Ubuntu and macOS): the
//!   real managed daemon started by Codex itself. The release asset is a
//!   standalone CLI, so `daemon bootstrap` first installs the managed package
//!   (then stops that daemon); the suite asserts discovery through the control
//!   socket's symlink, the `daemon version` report, `start_server = "never"`
//!   refusing a start, `auto` starting one, and the restart refusal.
//!
//! Run one tier with the pinned binary:
//!
//! ```text
//! COLA_LIVE_CODEX_BIN=/path/to/codex cargo test --locked -- --ignored live_codex_tier1
//! COLA_LIVE_CODEX_BIN=/path/to/codex cargo test --locked -- --ignored live_codex_tier2
//! ```
//!
//! `codex` on `PATH` is the fallback. Every child runs under a fresh temp
//! `CODEX_HOME` whose path fits the platform's `sun_path` limit, and each test
//! asserts its process, listener, proxy children and temp home are gone before
//! it returns. With `COLA_LIVE_CODEX_PID_FILE` set, it also writes the pids and
//! runtime paths for CI's post-process orphan check. The user's own `~/.codex`
//! is never read or written.
//!
//! tier-1 also regenerates the schema from the live binary and compares it with
//! the checked-in reference, so the pin is evidence rather than a document
//! checked against itself.

mod provider;
mod server;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio::time::sleep;

#[cfg(unix)]
use crate::backend::lifecycle::RestartOutcome;
use crate::backend::lifecycle::{AttachOutcome, EnsureAttached, ServerLifecycle};
use crate::backend::{Backend, PendingRequestRecovery};
use crate::codex::client::{CodexClient, CodexOptions};
use crate::codex::discovery::Daemon;
#[cfg(unix)]
use crate::codex::discovery::{self, DaemonState};
use crate::codex::lifecycle::{CodexLifecycle, ProbeSource};
use crate::codex::schema::{AutoProbe, PINNED_VERSION, PinnedProbe, Surface, SurfaceProbe};
use crate::codex::threads::{Adoption, ThreadCreationDefaults, ThreadModel};
use crate::codex::transport::Inbound;
use crate::config::{ApprovalPolicy, SandboxMode, ServerStartPolicy};

use provider::{
    APPROVAL_COMMAND, APPROVAL_PROMPT, APPROVAL_TEXT, INTERRUPT_PROMPT, QUESTION_PROMPT, ScriptedProvider,
    TEXT, TEXT_PROMPT,
};
use server::LiveAppServer;

/// Serialise the live tiers inside one test binary. tier-2 snapshots Codex's
/// shared `/tmp/codex-daemon-*` runtime directory to remove only the entries
/// its own daemon created; a concurrent tier-1 listener would look like one of
/// those entries. CI runs each tier in its own job, so this only affects a
/// local `cargo test -- --ignored live_codex`.
static LIVE_SUITE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The binary the suite spawns: the env override first, `codex` on `PATH`
/// otherwise (mirroring the OpenCode live harness).
fn codex_binary() -> PathBuf {
    std::env::var_os("COLA_LIVE_CODEX_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("codex"))
}

/// The thread settings tier-1 pins: a read-only sandbox plus `on-request`
/// approval, which turns the scripted `exec_command` (which asks for escalated
/// sandbox permissions) into a real approval request instead of silently
/// running it.
fn live_settings() -> ThreadCreationDefaults {
    ThreadCreationDefaults {
        sandbox: Some(SandboxMode::ReadOnly),
        approval_policy: Some(ApprovalPolicy::OnRequest),
        reasoning_summary: None,
    }
}

fn options(endpoint: crate::codex::transport::Endpoint, binary: &std::path::Path) -> CodexOptions {
    CodexOptions::new(endpoint)
        .with_proxy_binary(binary.to_path_buf())
        .with_new_thread_defaults(live_settings())
}

async fn connect(endpoint: crate::codex::transport::Endpoint, binary: &Path) -> CodexClient {
    CodexClient::connect(&options(endpoint, binary), &PinnedProbe)
        .await
        .expect("attach cola through the codex proxy")
}

/// Attach with the generated-schema probe so the suite also runs against a
/// newer desktop-bundled codex binary (the detached-handoff live test is the
/// caller).
async fn connect_any(endpoint: crate::codex::transport::Endpoint, binary: &Path) -> CodexClient {
    CodexClient::connect(&options(endpoint, binary), &AutoProbe::new(binary.to_path_buf()))
        .await
        .expect("attach cola through the codex proxy with surface probing")
}

/// The tier-1 listener is a standalone `app-server --listen`, not a managed
/// daemon, so its `daemon version` report may name no binary. Probe the binary
/// the suite launched: it is the server that answers on the listener.
struct ListenerProbe(PathBuf);

impl ProbeSource for ListenerProbe {
    fn probe(&self, _daemon: &Daemon) -> Box<dyn SurfaceProbe> {
        Box::new(AutoProbe::new(self.0.clone()))
    }
}

/// The lifecycle settings the tier-1 attach must carry: `never` (it may not
/// spawn a daemon), plus the same read-only/`on-request` new-thread defaults
/// `live_settings` gives the direct client, because the lifecycle builds a
/// client's creation defaults from `CodexConfig`.
fn live_config() -> crate::config::CodexConfig {
    crate::config::CodexConfig {
        connection: crate::config::CodexConnectionOptions {
            start_server: ServerStartPolicy::Never,
        },
        new_thread: crate::config::CodexNewThreadDefaults {
            sandbox: Some(SandboxMode::ReadOnly),
            approval_policy: Some(ApprovalPolicy::OnRequest),
            reasoning_summary: Default::default(),
        },
        ..crate::config::CodexConfig::default()
    }
}

/// Regenerate the schema from the **live** binary and compare it with the
/// checked-in pinned surface. `PinnedProbe` alone would only check the document
/// against itself; this is what makes the 0.166 reference evidence.
async fn verify_live_surface(binary: &Path, home: &Path) {
    let directory = tempfile::tempdir().expect("schema tempdir");
    let mut command = tokio::process::Command::new(binary);
    command
        .args(["app-server", "generate-json-schema", "--out"])
        .arg(directory.path())
        .env("CODEX_HOME", home)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .expect("the live binary generated its schema within 60s")
        .expect("run `codex app-server generate-json-schema`");
    assert!(
        output.status.success(),
        "`codex app-server generate-json-schema` failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let generated = Surface::from_generated_dir(directory.path()).expect("parse the live generated surface");
    let pinned = Surface::pinned();
    let mut differences = Vec::new();
    for (label, got, want) in [
        (
            "client→server methods",
            &generated.client_requests,
            &pinned.client_requests,
        ),
        ("notifications", &generated.notifications, &pinned.notifications),
        (
            "server→client requests",
            &generated.server_requests,
            &pinned.server_requests,
        ),
        (
            "session-decision approvals",
            &generated.session_decisions,
            &pinned.session_decisions,
        ),
    ] {
        let added: Vec<_> = got.difference(want).cloned().collect();
        let removed: Vec<_> = want.difference(got).cloned().collect();
        if !added.is_empty() || !removed.is_empty() {
            differences.push(format!("{label}: added {added:?}, missing {removed:?}"));
        }
    }
    assert!(
        differences.is_empty(),
        "the live {PINNED_VERSION} surface differs from the checked-in reference \
         `docs/reference/codex-app-server-{PINNED_VERSION}.md`:\n{}",
        differences.join("\n")
    );
}

/// Write the pids and paths the cleanup assertions proved gone, so a CI step
/// can re-check them after the test process exits. Opt-in: no path is written
/// when the env var is unset.
fn record_cleanup_marker(pids: &[u32], paths: &[PathBuf]) {
    let Some(file) = std::env::var_os("COLA_LIVE_CODEX_PID_FILE") else {
        return;
    };
    let mut text = String::new();
    for pid in pids.iter().collect::<std::collections::BTreeSet<_>>() {
        text.push_str(&format!("pid:{pid}\n"));
    }
    for path in paths.iter().collect::<std::collections::BTreeSet<_>>() {
        text.push_str(&format!("path:{}\n", path.display()));
    }
    std::fs::write(&file, text).expect("write the live cleanup marker");
}

async fn start_turn(client: &CodexClient, thread_id: &str, text: &str) -> String {
    let result = client
        .connection()
        .request(
            "turn/start",
            json!({
                "threadId": thread_id,
                "input": [{ "type": "text", "text": text, "text_elements": [] }],
            }),
        )
        .await
        .expect("turn/start");
    result["turn"]["id"]
        .as_str()
        .expect("turn/start names the turn")
        .to_string()
}

/// Wait for the exact turn's completion on this connection's inbound stream.
async fn wait_for_turn(events: &mut broadcast::Receiver<Inbound>, turn_id: &str) -> (Value, Vec<Value>) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut items = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "turn {turn_id} did not complete within 30s");
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(Inbound::Notification { method, params, .. }))
                if method == "turn/completed" && params["turn"]["id"].as_str() == Some(turn_id) =>
            {
                return (params, items);
            }
            Ok(Ok(Inbound::Notification { method, params, .. }))
                if method == "item/completed" && params["turnId"].as_str() == Some(turn_id) =>
            {
                items.push(params["item"].clone());
            }
            Ok(Ok(Inbound::Notification { .. })) => {}
            Ok(Ok(Inbound::Closed)) => panic!("the connection closed before turn {turn_id} completed"),
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                eprintln!("live tier-1 inbound stream lagged by {skipped}");
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                panic!("the inbound stream closed before turn {turn_id} completed")
            }
            Err(_) => panic!("turn {turn_id} did not complete within 30s"),
        }
    }
}

/// Wait for one pending permission on this connection.
async fn await_permission(client: &CodexClient) -> crate::backend::types::PermissionRequest {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let permissions = client
            .list_permissions(None)
            .await
            .expect("list pending permissions");
        if let Some(permission) = permissions.into_iter().next() {
            return permission;
        }
        assert!(
            Instant::now() < deadline,
            "no approval request reached this client within 30s"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

/// Wait for one pending user-input question on this connection.
async fn await_question(client: &CodexClient) -> crate::backend::types::QuestionRequest {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let questions = client.list_questions(None).await.expect("list pending questions");
        if let Some(question) = questions.into_iter().next() {
            return question;
        }
        assert!(
            Instant::now() < deadline,
            "no user-input question reached this client within 30s"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

/// Subscribe a second client, waiting out the rollout persistence that
/// `thread/resume` requires after the first turn (the spike's `NoHistoryYet`
/// answer can lag `turn/completed` by a scheduling tick).
async fn adopt_with_history(
    client: &CodexClient,
    thread_id: &str,
) -> crate::codex::threads::ThreadSubscription {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match client
            .threads()
            .adopt(thread_id)
            .await
            .expect("thread/resume on the second client")
        {
            Adoption::Subscribed(subscription) => return *subscription,
            Adoption::NoHistoryYet if Instant::now() < deadline => {
                sleep(Duration::from_millis(50)).await;
            }
            Adoption::NoHistoryYet => {
                panic!("the thread never gained the rollout thread/resume needs")
            }
        }
    }
}

async fn wait_until_no_permissions(client: &CodexClient) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let permissions = client
            .list_permissions(None)
            .await
            .expect("list pending permissions");
        if permissions.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the answered approval stayed pending: {permissions:?}"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_until_dead(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while server::process_alive(pid) {
        assert!(
            Instant::now() < deadline,
            "the codex proxy child {pid} outlived the test"
        );
        sleep(Duration::from_millis(20)).await;
    }
}

async fn assert_path_gone(path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "the live Codex temp path {} was left behind",
            path.display()
        );
        sleep(Duration::from_millis(20)).await;
    }
}

/// tier-1: the real pinned binary's listener, the scripted model protocol and
/// cola's proxy transport, on every platform.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live codex: set COLA_LIVE_CODEX_BIN (or put codex on PATH)"]
async fn live_codex_tier1_scripted_transport() {
    let _serial = LIVE_SUITE_LOCK.lock().await;
    let binary = codex_binary();
    let provider = ScriptedProvider::start().await;
    let mut server = LiveAppServer::start(&binary, &provider.base_url()).await;
    // Record the listener immediately, before the schema run or any dial can
    // fail: a panic after this point would otherwise leave CI no pid to check.
    record_cleanup_marker(
        &server.pid().into_iter().collect::<Vec<_>>(),
        &server.runtime_paths(),
    );
    let work = server.work().to_path_buf();
    let home = server.home().to_path_buf();
    let socket_path = server.socket().to_path_buf();
    let work_text = work.to_string_lossy().to_string();

    // The reference is checked against the *live* binary, not against itself.
    verify_live_surface(&binary, &home).await;

    // Drive the production attach path, not a hand-built endpoint:
    // `ensure_attached` discovers the listener at `Environment::socket()` and
    // dials it through the proxy, exactly as production does on this platform.
    let never_busy = || false;
    let lifecycle = CodexLifecycle::new(
        live_config(),
        server.environment(),
        Box::new(ListenerProbe(binary.clone())),
    );
    assert_eq!(
        lifecycle
            .ensure_attached(EnsureAttached {
                allow_spawn: false,
                heal_when_busy: false,
                busy: &never_busy,
                boot: false,
            })
            .await
            .expect("attach through the lifecycle"),
        AttachOutcome::Attached,
        "the lifecycle attaches to the tier-1 listener"
    );
    let client_a = lifecycle
        .attached_client()
        .await
        .expect("the lifecycle installed an attached client");
    let client_b = connect(server.endpoint(), &binary).await;
    let pinned = Surface::pinned();
    assert_eq!(client_a.server_info().version.to_string(), PINNED_VERSION);
    assert_eq!(client_a.server_info().surface_counts, pinned.counts());

    // Extend the cleanup evidence now that both proxies exist.
    let proxy_pids: Vec<u32> = [&client_a, &client_b]
        .into_iter()
        .filter_map(|client| client.connection().proxy_pid())
        .collect();
    assert_eq!(proxy_pids.len(), 2, "each client dialled through its own proxy");
    let cleanup_pids: Vec<u32> = server
        .pid()
        .into_iter()
        .chain(proxy_pids.iter().copied())
        .collect();
    let cleanup_paths = server.runtime_paths();
    record_cleanup_marker(&cleanup_pids, &cleanup_paths);

    // One thread, created by the production thread surface.
    let thread = client_a
        .threads()
        .start(Some(&work_text), ThreadModel::default())
        .await
        .expect("thread/start");
    assert!(
        thread.id.starts_with("01"),
        "the server named the thread: {}",
        thread.id
    );

    // A scripted turn: model text -> agentMessage -> turn/completed.
    let mut events = client_a.connection().inbound();
    let turn = start_turn(&client_a, &thread.id, TEXT_PROMPT).await;
    let (completed, _) = wait_for_turn(&mut events, &turn).await;
    assert_eq!(completed["turn"]["status"], "completed");
    assert!(
        completed["turn"]["items"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["type"] == "agentMessage" && item["text"] == TEXT)),
        "the scripted text reached turn/completed: {completed}"
    );
    assert!(
        provider
            .requests()
            .iter()
            .any(|request| request.body.contains("cola-live-scripted")),
        "the model call used the isolated config's provider"
    );

    // A second cola client subscribes to the thread, then answers the approval
    // the first turn raises. The subscription needs history, so it is taken
    // after the first turn completed (the spike's `thread/resume` rule).
    let _adoption = adopt_with_history(&client_b, &thread.id).await;

    let mut events = client_a.connection().inbound();
    let turn = start_turn(&client_a, &thread.id, APPROVAL_PROMPT).await;
    let permission_b = await_permission(&client_b).await;
    let permission_a = await_permission(&client_a).await;
    assert_eq!(
        permission_a.permission.as_deref(),
        Some("command"),
        "the approval names the command it gates: {permission_a:?}"
    );
    assert!(
        permission_a.always_supported(),
        "the 0.166 response schemas advertise the session decision"
    );
    assert_ne!(
        permission_a.request_id, permission_b.request_id,
        "the neutral id is per connection, never the bare server id"
    );
    client_b
        .reply_permission("", &permission_b.request_id, "once", None)
        .await
        .expect("the second client answers the approval");
    let (completed, items) = wait_for_turn(&mut events, &turn).await;
    assert_eq!(completed["turn"]["status"], "completed");
    assert!(
        completed["turn"]["items"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["type"] == "agentMessage" && item["text"] == APPROVAL_TEXT)),
        "the approved turn completed with its closing text: {completed}"
    );
    assert!(
        items.iter().any(|item| item["type"] == "commandExecution"
            && item["command"]
                .as_str()
                .is_some_and(|cmd| cmd.contains(APPROVAL_COMMAND))),
        "the approved command completed on the turn: {items:?}"
    );
    wait_until_no_permissions(&client_a).await;

    // Interrupt a live model call: the provider parks until the test releases
    // it, so the interrupt always lands mid-turn.
    let mut events = client_a.connection().inbound();
    let turn = start_turn(&client_a, &thread.id, INTERRUPT_PROMPT).await;
    tokio::time::timeout(Duration::from_secs(30), provider.blocked())
        .await
        .expect("the scripted model call reached the provider");
    client_a
        .connection()
        .request("turn/interrupt", json!({ "threadId": thread.id, "turnId": turn }))
        .await
        .expect("turn/interrupt");
    provider.release();
    let (completed, _) = wait_for_turn(&mut events, &turn).await;
    assert_eq!(
        completed["turn"]["status"], "interrupted",
        "turn/interrupt ends the turn as interrupted: {completed}"
    );

    // The subscription holds a connection clone; release it before the
    // cleanup proof, or the proxy child would outlive the client handles.
    drop(_adoption);

    // Cleanup is part of the contract: the server, the proxy children, the
    // listener and the temp home must all be gone before the test returns. The
    // lifecycle holds its own clone of the first client's connection.
    drop(client_b);
    drop(client_a);
    drop(lifecycle);
    // Closing the listener is what makes each proxy child see EOF and exit;
    // the transport then reaps them as their connections drop.
    server.shutdown().await;
    for pid in cleanup_pids {
        wait_until_dead(pid).await;
    }
    drop(server);
    for path in &cleanup_paths {
        assert_path_gone(path).await;
    }
    assert_path_gone(&home).await;
    // Windows can keep the work directory's handle with a descendant longer
    // than the home. `shutdown` kills what it can find there and removes it
    // with a longer budget; if a lock survives, log it rather than weaken the
    // home and socket assertions (and the CI cleanup marker, which does not
    // record `work`).
    #[cfg(not(windows))]
    assert_path_gone(&work).await;
    #[cfg(windows)]
    if work.exists() {
        eprintln!(
            "the live Codex work directory {} remained locked after shutdown",
            work.display()
        );
    }
    assert_path_gone(&socket_path).await;
}

/// Issue #1298 live: a fresh attachment sees no pending request just by
/// connecting, but `thread/resume` replays an unanswered
/// `item/tool/requestUserInput` to the new connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live codex: set COLA_LIVE_CODEX_BIN (or put codex on PATH)"]
async fn live_codex_tier1_pending_request_is_replayed_on_reattach() {
    let _serial = LIVE_SUITE_LOCK.lock().await;
    let binary = codex_binary();
    let provider = ScriptedProvider::start().await;
    let mut server = LiveAppServer::start(&binary, &provider.base_url()).await;
    record_cleanup_marker(
        &server.pid().into_iter().collect::<Vec<_>>(),
        &server.runtime_paths(),
    );
    let work_text = server.work().to_string_lossy().to_string();
    let home = server.home().to_path_buf();
    let work = server.work().to_path_buf();
    let socket_path = server.socket().to_path_buf();
    let endpoint = server.endpoint();
    let cleanup_paths = server.runtime_paths();

    let client_a = connect(endpoint.clone(), &binary).await;
    let proxy_a = client_a
        .connection()
        .proxy_pid()
        .expect("the first client dialled through a proxy child");
    let thread = client_a
        .threads()
        .start(Some(&work_text), ThreadModel::default())
        .await
        .expect("thread/start");
    let mut events = client_a.connection().inbound();
    let first_turn = start_turn(&client_a, &thread.id, TEXT_PROMPT).await;
    let (completed, _) = wait_for_turn(&mut events, &first_turn).await;
    assert_eq!(completed["turn"]["status"], "completed");

    let _pending_turn = start_turn(&client_a, &thread.id, QUESTION_PROMPT).await;
    let pending = await_question(&client_a).await;
    assert_eq!(
        pending
            .questions
            .first()
            .map(|question| question.question.as_str()),
        Some("Pick one"),
        "the user-input question the pending turn waits on: {pending:?}"
    );

    drop(client_a);
    wait_until_dead(proxy_a).await;
    sleep(Duration::from_millis(200)).await;

    let client_b = connect(endpoint, &binary).await;
    let proxy_b = client_b
        .connection()
        .proxy_pid()
        .expect("the second client dialled through a proxy child");
    let cleanup_pids: Vec<u32> = server.pid().into_iter().chain([proxy_b]).collect();
    record_cleanup_marker(&cleanup_pids, &cleanup_paths);

    sleep(Duration::from_millis(200)).await;
    let before_resume = client_b
        .list_questions(None)
        .await
        .expect("list pending questions before resume");
    assert!(
        before_resume.is_empty(),
        "a new connection alone received the pending question: {before_resume:?}"
    );
    assert_eq!(
        Backend::pending_request_recovery(&client_b),
        PendingRequestRecovery::Reattach
    );
    Backend::recover_pending_requests(&client_b, &thread.id, None)
        .await
        .expect("recover pending requests through the Backend seam");
    let replayed = client_b
        .list_questions(None)
        .await
        .expect("list pending questions right after recovery returns");
    assert_eq!(
        replayed
            .first()
            .and_then(|request| request.questions.first())
            .map(|question| question.question.as_str()),
        Some("Pick one"),
        "thread/resume replayed the pending question before recovery returned: {replayed:?}"
    );

    drop(client_b);
    server.shutdown().await;
    for pid in cleanup_pids {
        wait_until_dead(pid).await;
    }
    drop(server);
    for path in &cleanup_paths {
        assert_path_gone(path).await;
    }
    assert_path_gone(&home).await;
    assert_path_gone(&work).await;
    assert_path_gone(&socket_path).await;
}

/// Issue #1442 live: an idle subscribed thread detaches at zero subscribers,
/// detached reads still return history, another client resumes it at zero
/// subscribers, and its active turn broadcast re-attaches cola on demand.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live codex: set COLA_LIVE_CODEX_BIN (or put codex on PATH)"]
async fn live_codex_idle_detach_and_active_reattach() {
    let _serial = LIVE_SUITE_LOCK.lock().await;
    let binary = codex_binary();
    let provider = ScriptedProvider::start().await;
    let mut server = LiveAppServer::start(&binary, &provider.base_url()).await;
    record_cleanup_marker(
        &server.pid().into_iter().collect::<Vec<_>>(),
        &server.runtime_paths(),
    );
    let work_text = server.work().to_string_lossy().to_string();
    let home = server.home().to_path_buf();
    let work = server.work().to_path_buf();
    let socket = server.socket().to_path_buf();
    let endpoint = server.endpoint();
    let client_a = connect_any(endpoint.clone(), &binary).await;
    let client_b = connect_any(endpoint, &binary).await;
    let proxy_pids: Vec<u32> = [&client_a, &client_b]
        .into_iter()
        .filter_map(|client| client.connection().proxy_pid())
        .collect();
    let cleanup_pids: Vec<u32> = server
        .pid()
        .into_iter()
        .chain(proxy_pids.iter().copied())
        .collect();
    let cleanup_paths = server.runtime_paths();
    record_cleanup_marker(&cleanup_pids, &cleanup_paths);

    let thread = client_a
        .threads()
        .start(Some(&work_text), ThreadModel::default())
        .await
        .expect("thread/start");
    let mut events = client_a.connection().inbound();
    let turn = start_turn(&client_a, &thread.id, TEXT_PROMPT).await;
    let (completed, _) = wait_for_turn(&mut events, &turn).await;
    assert_eq!(completed["turn"]["status"], "completed");

    client_a
        .ensure_subscription(&thread.id)
        .await
        .expect("subscribe the thread");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client_a.projections.is_seeded(&thread.id) {
        assert!(Instant::now() < deadline, "the thread never seeded");
        sleep(Duration::from_millis(20)).await;
    }
    assert!(
        client_a
            .release_idle_session(&thread.id)
            .await
            .expect("idle detach"),
        "the idle subscribed thread detached"
    );
    assert!(client_a.projections.is_detached(&thread.id));
    let detached = client_a.transcript(&thread.id).await.expect("detached read");
    assert!(
        detached
            .messages
            .iter()
            .any(|message| message.text().contains(TEXT)),
        "the detached read still sees the persisted history"
    );

    let adoption = adopt_with_history(&client_b, &thread.id).await;
    let mut events_b = client_b.connection().inbound();
    let active_turn = start_turn(&client_b, &thread.id, INTERRUPT_PROMPT).await;
    tokio::time::timeout(Duration::from_secs(30), provider.blocked())
        .await
        .expect("the external model call reached the provider");
    let deadline = Instant::now() + Duration::from_secs(10);
    while client_a.projections.observed_status(&thread.id)
        != Some(crate::codex::read_model::ThreadStatus::Active)
    {
        assert!(
            Instant::now() < deadline,
            "the detached client never observed the active status broadcast"
        );
        sleep(Duration::from_millis(20)).await;
    }
    let _ = client_a.transcript(&thread.id).await.expect("reattach read");
    assert!(
        !client_a.projections.is_detached(&thread.id),
        "an active external turn re-attached the detached client"
    );

    provider.release();
    let (completed, _) = wait_for_turn(&mut events_b, &active_turn).await;
    assert_eq!(completed["turn"]["status"], "completed");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let transcript = client_a.transcript(&thread.id).await.expect("history");
        if transcript
            .messages
            .iter()
            .any(|message| message.text().contains("interrupted"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the re-attached client never received the external turn result"
        );
        sleep(Duration::from_millis(20)).await;
    }

    drop(adoption);
    drop(client_b);
    drop(client_a);
    server.shutdown().await;
    for pid in cleanup_pids {
        wait_until_dead(pid).await;
    }
    drop(server);
    for path in &cleanup_paths {
        assert_path_gone(path).await;
    }
    assert_path_gone(&home).await;
    assert_path_gone(&work).await;
    assert_path_gone(&socket).await;
}

/// tier-2: the real managed daemon. The `never` refusal is asserted as a
/// behaviour, not a config read: if `start_server = "never"` were ignored, the
/// attach would start a daemon and return `Attached`, and this test fails here
/// before the `auto` leg runs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "live codex daemon: set COLA_LIVE_CODEX_BIN (or put codex on PATH)"]
async fn live_codex_tier2_managed_daemon() {
    use crate::codex::lifecycle::{CodexLifecycle, ManagedProbe};

    let _serial = LIVE_SUITE_LOCK.lock().await;
    let binary = codex_binary();
    let daemon = server::LiveDaemon::new(binary);
    let environment = daemon.environment();

    // The pinned release asset is a standalone CLI, not a packaged daemon.
    // `daemon start` alone fails ("no complete local package" on macOS, or a
    // `/tmp` helper refusal on Linux); `daemon bootstrap` installs the managed
    // package from the CLI version. Bootstrap starts a daemon, so stop it again
    // and prove no socket remains before the `never` assertion.
    daemon.bootstrap().await;
    assert!(
        daemon.package_binary().is_file(),
        "the managed package is installed at {}",
        daemon.package_binary().display()
    );
    assert!(
        !environment.socket().exists(),
        "the bootstrap daemon was not stopped"
    );

    let never_busy = || false;
    let request = || EnsureAttached {
        allow_spawn: true,
        heal_when_busy: false,
        busy: &never_busy,
        boot: false,
    };

    // Nothing starts under `never`, even when the request would allow a spawn
    // (the bridge's demand path). This is the assertion that fails if the
    // policy is ignored. The same older-than-pin rule also refuses 0.164.0 and
    // 0.165.0: every version below `PINNED_VERSION` is older.
    let never = CodexLifecycle::new(
        crate::config::CodexConfig {
            connection: crate::config::CodexConnectionOptions {
                start_server: ServerStartPolicy::Never,
            },
            ..crate::config::CodexConfig::default()
        },
        environment.clone(),
        Box::new(ManagedProbe),
    );
    assert_eq!(
        never
            .ensure_attached(request())
            .await
            .expect("a read-only attach pass"),
        AttachOutcome::Serverless,
        "start_server = never must not start a daemon"
    );
    assert!(
        !environment.socket().exists(),
        "start_server = never left a control socket at {}",
        environment.socket().display()
    );

    // `auto` starts the real managed daemon and attaches to it.
    let auto = CodexLifecycle::new(
        crate::config::CodexConfig {
            connection: crate::config::CodexConnectionOptions {
                start_server: ServerStartPolicy::Auto,
            },
            ..crate::config::CodexConfig::default()
        },
        environment.clone(),
        Box::new(ManagedProbe),
    );
    assert_eq!(
        auto.ensure_attached(request())
            .await
            .expect("auto starts the managed daemon"),
        AttachOutcome::Attached
    );

    // Record the daemon pids immediately after `Attached`, before any later
    // assertion can fail: the daemon's argv does not carry the temp prefix, so
    // pids are the CI-visible proof. The proxy pid follows, then the paths once
    // discovery has named them.
    let daemon_pids = daemon.process_ids();
    assert!(
        !daemon_pids.is_empty(),
        "the running daemon's processes were not found under {}",
        daemon.home().display()
    );
    let mut cleanup_pids = daemon_pids.clone();
    record_cleanup_marker(&cleanup_pids, &[]);

    let attached = auto.attached_client().await.expect("an attached client");
    let proxy_pid = attached
        .connection()
        .proxy_pid()
        .expect("the managed daemon was dialled through a proxy child");
    drop(attached);
    cleanup_pids.push(proxy_pid);
    record_cleanup_marker(&cleanup_pids, &[]);

    // Discovery through the control socket: the published path is a symlink
    // into the daemon's short runtime directory on Unix, and the report names
    // the binary the daemon actually runs.
    let discovered = discovery::discover(&environment)
        .await
        .expect("discover the running daemon");
    let DaemonState::Running(found) = &discovered.daemon else {
        panic!("auto started the daemon but discovery reports no running daemon");
    };
    let link = std::fs::symlink_metadata(&found.socket).expect("the control socket path");
    assert!(
        link.file_type().is_symlink(),
        "the control socket is discovered through its symlink: {}",
        found.socket.display()
    );
    assert!(
        found.managed_binary.is_file(),
        "the daemon's own binary is resolved: {}",
        found.managed_binary.display()
    );

    // The management CLI's real report, not only the decoded discovery fields.
    let report = server::daemon_version(&daemon).await;
    assert_eq!(report["status"], "running");
    assert_eq!(report["cliVersion"], PINNED_VERSION);
    assert_eq!(report["appServerVersion"], PINNED_VERSION);
    assert_eq!(report["managedCodexVersion"], PINNED_VERSION);
    // Compare the canonical forms: the daemon's report resolves macOS's
    // `/tmp` to `/private/tmp`, while discovery keeps the published spelling.
    // Both name the same control socket, so a literal comparison fails there.
    let reported_socket = report["socketPath"]
        .as_str()
        .expect("the daemon report names its control socket");
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    assert_eq!(
        canonical(Path::new(reported_socket)),
        canonical(&found.socket),
        "the report names the discovered control socket (canonicalised, since macOS `/tmp` is `/private/tmp`)"
    );
    let info = found.info.as_ref().expect("discovery kept the version report");
    assert_eq!(info.app_server_version.as_deref(), Some(PINNED_VERSION));
    assert_eq!(info.cli_version.as_deref(), Some(PINNED_VERSION));

    // Now that discovery named the published path and its runtime target, add
    // the paths to the pids already recorded.
    let cleanup_paths = daemon.runtime_paths();
    record_cleanup_marker(&cleanup_pids, &cleanup_paths);

    // A second attach is the cached steady state, not a new daemon.
    assert_eq!(
        auto.ensure_attached(request())
            .await
            .expect("the cached attachment answers"),
        AttachOutcome::Attached
    );

    // Restarting is never cola's call.
    assert_eq!(
        auto.restart_server().await.expect("restart policy"),
        RestartOutcome::NotOwned
    );

    // Dropping the lifecycle closes the proxy connection; the daemon remains
    // until the explicit stop below.
    drop(auto);
    let home = daemon.home().to_path_buf();
    daemon.shutdown().await;
    assert!(
        daemon.process_ids().is_empty(),
        "the managed daemon's processes outlived shutdown: {:?}",
        daemon.process_ids()
    );
    for pid in &cleanup_pids {
        assert!(
            !server::process_alive(*pid),
            "the tier-2 process {pid} outlived shutdown"
        );
    }
    wait_until_dead(proxy_pid).await;
    assert!(!environment.socket().exists());
    for path in &cleanup_paths {
        assert_path_gone(path).await;
    }
    drop(daemon);
    assert_path_gone(&home).await;
}
