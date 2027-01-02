//! Production ACP transport/client tests against the real compiled fake agent
//! over stdio pipes.

#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

mod agent;
mod attachments;
mod auth;
mod bridge;
mod config;
mod elicitation;
mod host;
mod permissions;
mod session;
mod subagents;
mod tools;
mod usage;

use super::client::AcpClient;
use crate::backend::{AttachOutcome, EnsureAttached, RestartOutcome, RestartPlan, ServerLifecycle};
use agent::FakeAcpAgent;

pub(super) async fn wait_until<T, F, Fut>(label: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = probe().await {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {label}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn never_busy() -> impl Fn() -> bool {
    || false
}

async fn process_of(client: &AcpClient) -> std::sync::Arc<super::transport::AcpProcess> {
    let slot = client.attached.lock().await;
    std::sync::Arc::clone(&slot.as_ref().expect("attached agent").process)
}

async fn ensure(client: &AcpClient, allow_spawn: bool, boot: bool) -> AttachOutcome {
    let busy = never_busy();
    client
        .ensure_attached(EnsureAttached {
            allow_spawn,
            heal_when_busy: false,
            busy: &busy,
            boot,
        })
        .await
        .expect("ensure_attached")
}

#[tokio::test]
async fn boot_stays_serverless_and_spawns_no_process() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));

    let outcome = ensure(&client, false, true).await;

    assert_eq!(outcome, AttachOutcome::Serverless);
    assert_eq!(fake.starts().len(), 0, "boot must not spawn the agent");
}

#[tokio::test]
async fn first_demand_spawns_one_process_and_reuses_it() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));

    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(fake.starts().len(), 1);
    let first_pid = fake.starts()[0]["pid"].as_u64();

    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(fake.starts().len(), 1, "later demands reuse the live process");
    assert_eq!(fake.starts()[0]["pid"].as_u64(), first_pid);
}

#[tokio::test]
async fn initialize_sends_protocol_version_client_info_and_staged_capabilities() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&["--agent-name", "Scripted ACP", "--agent-version", "9.8.7"]));

    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);

    let params = fake.initialize_params();
    assert_eq!(params["protocolVersion"], json!(1));
    assert_eq!(params["clientInfo"]["name"], json!("cola"));
    assert_eq!(
        params["clientInfo"]["version"],
        json!(crate::version::release_version())
    );
    // ADR-0147 Update (2027-01-01, #1600): the staged declaration adds
    // subagents; auth.terminal stays unadvertised.
    let caps = &params["clientCapabilities"];
    assert_eq!(
        caps,
        &json!({
            "fs": { "readTextFile": true, "writeTextFile": true },
            "terminal": true,
            "subagents": {},
            "plan": {},
            "session": { "compaction": {}, "configOptions": { "boolean": {} } },
            "elicitation": { "form": {}, "url": {} },
            "auth": {},
        })
    );
    assert!(
        caps["auth"].get("terminal").is_none(),
        "auth.terminal must not be advertised: {caps}"
    );
    assert_eq!(
        caps.get("subagents"),
        Some(&json!({})),
        "the implemented subagents capability must be advertised: {caps}"
    );

    let starts = fake.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["marker"], json!("from-config"));
    let report = client.client_report().await.expect("report");
    assert_eq!(report.state, crate::backend::lifecycle::ClientState::Attached);
    assert_eq!(report.version.as_deref(), Some("9.8.7"));
    assert!(report.detail.contains("Scripted ACP 9.8.7"), "{}", report.detail);
    assert!(report.detail.contains("protocolVersion 1"), "{}", report.detail);
}

#[tokio::test]
async fn agent_stderr_is_captured_to_cola_log() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&["--stderr", "agent-stderr-marker"]));

    let (outcome, logs) = crate::bridge::test_support::capture_logs_until(
        async { ensure(&client, true, false).await },
        "agent-stderr-marker",
    )
    .await;

    assert_eq!(outcome, AttachOutcome::Attached);
    assert!(
        logs.contains("agent-stderr-marker"),
        "stderr must be logged: {logs}"
    );
    assert!(
        logs.contains(&fake.config(&[]).command),
        "the logged stderr line names the command: {logs}"
    );
}

#[tokio::test]
async fn near_limit_stdout_frame_parses_within_the_limit() {
    let fake = FakeAcpAgent::new();
    let frame_bytes = super::transport::MAX_FRAME_BYTES.to_string();
    let client = AcpClient::new(fake.config(&["--initialize-frame-bytes", &frame_bytes]));

    let outcome = tokio::time::timeout(Duration::from_secs(10), ensure(&client, true, false))
        .await
        .expect("a maximum-size frame must not hang");
    assert_eq!(outcome, AttachOutcome::Attached);
    let report = client.client_report().await.expect("report");
    assert_eq!(report.version.as_deref(), Some("1.2.3"));
}

#[tokio::test]
async fn oversized_newline_free_stdout_frame_fails_naming_command_and_limit() {
    let fake = FakeAcpAgent::new();
    let frame_bytes = (super::transport::MAX_FRAME_BYTES * 2).to_string();
    let settings = fake.config(&["--stdout-line-bytes", &frame_bytes]);
    let client = AcpClient::new(settings.clone());

    let error = tokio::time::timeout(Duration::from_secs(10), async {
        client
            .ensure_attached(EnsureAttached {
                allow_spawn: true,
                heal_when_busy: false,
                busy: &never_busy(),
                boot: false,
            })
            .await
    })
    .await
    .expect("an oversized stdout frame must fail promptly")
    .expect_err("an oversized stdout frame must fail");
    let message = error.to_string();
    assert!(message.contains(&settings.command), "{message}");
    assert!(
        message.contains(&format!("{}-byte limit", super::transport::MAX_FRAME_BYTES)),
        "{message}"
    );

    let pid = fake.starts()[0]["pid"].as_u64().expect("pid") as i32;
    wait_pid_gone(pid).await;
}

#[tokio::test]
async fn oversized_newline_free_stderr_line_is_truncated_and_drained() {
    let fake = FakeAcpAgent::new();
    let line_bytes = (super::transport::MAX_FRAME_BYTES * 2).to_string();
    let settings = fake.config(&["--stderr-line-bytes", &line_bytes]);
    let client = AcpClient::new(settings.clone());

    let (outcome, logs) = tokio::time::timeout(
        Duration::from_secs(10),
        crate::bridge::test_support::capture_logs_until(
            async { ensure(&client, true, false).await },
            "truncated at",
        ),
    )
    .await
    .expect("a huge stderr line must not hang");
    assert_eq!(outcome, AttachOutcome::Attached);
    assert!(logs.contains(&settings.command), "{logs}");
    assert!(logs.contains("truncated at"), "{logs}");
    let longest = logs.lines().map(str::len).max().unwrap_or(0);
    assert!(
        longest <= super::transport::MAX_STDERR_LINE_BYTES + 1024,
        "stderr logging must stay bounded: longest line {longest}"
    );
}

#[tokio::test]
async fn repeated_large_malformed_stdout_frames_do_not_flood_logs() {
    let fake = FakeAcpAgent::new();
    let lines = "6";
    let line_bytes = super::transport::MAX_FRAME_BYTES.to_string();
    let settings = fake.config(&["--malformed-lines", lines, "--malformed-line-bytes", &line_bytes]);
    let client = AcpClient::new(settings.clone());

    let (error, logs) = tokio::time::timeout(
        Duration::from_secs(10),
        crate::bridge::test_support::capture_logs(async {
            let busy = never_busy();
            client
                .ensure_attached(EnsureAttached {
                    allow_spawn: true,
                    heal_when_busy: false,
                    busy: &busy,
                    boot: false,
                })
                .await
                .expect_err("an agent flooding malformed stdout must fail initializing")
        }),
    )
    .await
    .expect("a malformed stdout flood must not hang");
    let message = error.to_string();
    assert!(message.contains(&settings.command), "{message}");
    assert_eq!(
        logs.matches("wrote malformed stdout frame").count(),
        super::transport::MAX_MALFORMED_FRAME_WARNINGS,
        "{logs}"
    );
    assert_eq!(
        logs.matches("suppressed further malformed stdout frame warnings")
            .count(),
        1,
        "{logs}"
    );
    let longest = logs.lines().map(str::len).max().unwrap_or(0);
    assert!(
        longest <= super::transport::MAX_MALFORMED_LOG_SNIPPET_BYTES + 1024,
        "malformed stdout logging must stay bounded: longest line {longest}"
    );
    assert!(logs.len() < 32 * 1024, "logs grew to {} bytes", logs.len());
    assert!(
        !logs.contains(&"x".repeat(super::transport::MAX_MALFORMED_LOG_SNIPPET_BYTES + 1)),
        "raw malformed payload leaked into logs"
    );
}

#[tokio::test]
async fn repeated_non_object_stdout_frames_share_the_log_cap() {
    let fake = FakeAcpAgent::new();
    let lines = "20";
    let line_bytes = super::transport::MAX_FRAME_BYTES.to_string();
    let settings = fake.config(&[
        "--non-object-lines",
        lines,
        "--non-object-line-bytes",
        &line_bytes,
    ]);
    let client = AcpClient::new(settings.clone());

    let (error, logs) = tokio::time::timeout(
        Duration::from_secs(10),
        crate::bridge::test_support::capture_logs(async {
            let busy = never_busy();
            client
                .ensure_attached(EnsureAttached {
                    allow_spawn: true,
                    heal_when_busy: false,
                    busy: &busy,
                    boot: false,
                })
                .await
                .expect_err("an agent flooding non-object JSON must fail initializing")
        }),
    )
    .await
    .expect("a non-object stdout flood must not hang");
    let message = error.to_string();
    assert!(message.contains(&settings.command), "{message}");
    assert_eq!(
        logs.matches("wrote malformed stdout frame").count(),
        super::transport::MAX_MALFORMED_FRAME_WARNINGS,
        "{logs}"
    );
    assert_eq!(
        logs.matches("suppressed further malformed stdout frame warnings")
            .count(),
        1,
        "{logs}"
    );
    assert!(logs.contains("non-object JSON message"), "{logs}");
    let longest = logs.lines().map(str::len).max().unwrap_or(0);
    assert!(
        longest <= super::transport::MAX_MALFORMED_LOG_SNIPPET_BYTES + 1024,
        "non-object frame logging must stay bounded: longest line {longest}"
    );
    assert!(logs.len() < 32 * 1024, "logs grew to {} bytes", logs.len());
    assert!(
        !logs.contains(&"x".repeat(super::transport::MAX_MALFORMED_LOG_SNIPPET_BYTES + 1)),
        "raw non-object payload leaked into logs"
    );
}

#[tokio::test]
async fn huge_notification_params_debug_log_is_bounded() {
    let fake = FakeAcpAgent::new();
    let pad_bytes = (super::transport::MAX_FRAME_BYTES - 256).to_string();
    let settings = fake.config(&["--notification-pad-bytes", &pad_bytes]);
    let client = AcpClient::new(settings);

    let (outcome, logs) = tokio::time::timeout(
        Duration::from_secs(10),
        crate::bridge::test_support::capture_logs(async { ensure(&client, true, false).await }),
    )
    .await
    .expect("a huge debug notification must not hang");
    assert_eq!(outcome, AttachOutcome::Attached);
    let line = logs
        .lines()
        .find(|line| line.contains("sent notification `notifications/test`"))
        .unwrap_or_else(|| panic!("missing bounded notification debug log:\n{logs}"));
    assert_eq!(crate::bridge::test_support::line_level(line), "DEBUG", "{line}");
    assert!(
        line.len() <= super::transport::MAX_DEBUG_LOG_SNIPPET_BYTES + 1024,
        "notification debug line grew to {} bytes: {line}",
        line.len()
    );
    assert!(line.contains("bytes total"), "{line}");
    assert!(
        !logs.contains(&"x".repeat(super::transport::MAX_DEBUG_LOG_SNIPPET_BYTES + 1)),
        "huge notification params leaked into debug logs"
    );
    assert!(logs.len() < 32 * 1024, "logs grew to {} bytes", logs.len());
}

#[tokio::test]
async fn version_mismatch_fails_naming_command_and_version() {
    let fake = FakeAcpAgent::new();
    let config = fake.config(&["--protocol-version", "2"]);
    let command = config.command.clone();
    let client = AcpClient::new(config);

    let error = client
        .ensure_attached(EnsureAttached {
            allow_spawn: true,
            heal_when_busy: false,
            busy: &never_busy(),
            boot: false,
        })
        .await
        .expect_err("a protocol mismatch must fail");

    let message = error.to_string();
    assert!(
        message.contains(&command),
        "names the configured command: {message}"
    );
    assert!(message.contains('2'), "names the agent's version: {message}");
    assert!(message.contains('1'), "names the required version: {message}");
    assert_eq!(fake.starts().len(), 1);
}

#[tokio::test]
async fn initialize_error_fails_naming_command_and_version() {
    let fake = FakeAcpAgent::new();
    let config = fake.config(&["--fail-initialize", "login-required-marker"]);
    let command = config.command.clone();
    let client = AcpClient::new(config);

    let error = client
        .ensure_attached(EnsureAttached {
            allow_spawn: true,
            heal_when_busy: false,
            busy: &never_busy(),
            boot: false,
        })
        .await
        .expect_err("a failed initialize must fail");

    let message = error.to_string();
    assert!(
        message.contains(&command),
        "names the configured command: {message}"
    );
    assert!(message.contains("ACP version 1"), "names the version: {message}");
    assert!(message.contains("login-required-marker"), "{message}");
}

#[tokio::test]
async fn process_death_fails_in_flight_requests_and_next_demand_respawns() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&["--die-on-method", "session/list"]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let first_pid = fake.starts()[0]["pid"].as_u64();

    let process = process_of(&client).await;
    let failure = tokio::time::timeout(Duration::from_secs(2), process.request("session/list", json!({})))
        .await
        .expect("the in-flight request must fail rather than hang")
        .expect_err("process death is an error");
    assert!(failure.to_string().contains("ACP agent"), "{failure}");

    let closed = tokio::time::timeout(Duration::from_secs(2), process.request("session/list", json!({})))
        .await
        .expect("a request after process death must fail rather than hang")
        .expect_err("the dead process cannot answer");
    assert!(closed.to_string().contains("ACP agent"), "{closed}");

    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let second_pid = fake.starts()[1]["pid"].as_u64();
    assert_ne!(second_pid, first_pid);
    assert_eq!(fake.starts().len(), 2);
}

#[tokio::test]
async fn restart_stops_and_respawns_the_owned_process() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let old_pid = fake.starts()[0]["pid"].as_u64().expect("old pid") as i32;

    assert_eq!(client.restart_plan().await.unwrap(), RestartPlan::Restartable);
    assert_eq!(client.restart_server().await.unwrap(), RestartOutcome::Restarted);

    let starts = fake.starts();
    assert_eq!(starts.len(), 2, "a restart spawns exactly one replacement");
    let new_pid = starts[1]["pid"].as_u64().expect("new pid");
    assert_ne!(new_pid as i32, old_pid);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while crate::process::alive(old_pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the old ACP process must be stopped"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn restart_without_a_running_process_reports_no_process_and_spawns_nothing() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));

    assert_eq!(
        client.restart_plan().await.unwrap(),
        RestartPlan::NoServer { may_start: true }
    );
    assert_eq!(client.restart_server().await.unwrap(), RestartOutcome::NoServer);
    assert_eq!(fake.starts().len(), 0);
}

fn toml_string(value: &str) -> String {
    serde_json::to_string(value).expect("quote TOML string")
}

fn write_acp_config(fake: &FakeAcpAgent, settings: &crate::config::AcpConfig) -> std::path::PathBuf {
    let path = fake.dir().join("cola.toml");
    let mut text = format!(
        "[feishu]\napp_id = \"cli_test\"\napp_secret = \"secret\"\n\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"acp\"\ncommand = {}\nargs = {}\n",
        toml_string(&settings.command),
        serde_json::to_string(&settings.args).expect("serialize args")
    );
    if !settings.env.is_empty() {
        text.push_str("\n[clients.ada.env]\n");
        for (key, value) in &settings.env {
            text.push_str(&format!("{key} = {}\n", toml_string(value)));
        }
    }
    std::fs::write(&path, text).expect("write acp config");
    path
}

#[tokio::test]
async fn concurrent_requests_share_the_one_process() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let process = process_of(&client).await;

    let (first, second) = tokio::join!(
        process.request("session/list", json!({})),
        process.request("session/list", json!({})),
    );

    first.expect("first request");
    second.expect("second request");
    fake.wait_for_requests("session/list", 2).await;
    assert_eq!(fake.starts().len(), 1, "one process serves both requests");
}

#[tokio::test]
async fn setup_preflight_checks_acp_command_without_spawning() {
    let fake = FakeAcpAgent::new();
    let settings = fake.config(&[]);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings.clone());

    let report = crate::preflight::local_preflight(&state, Some(&client), false, false).await;

    assert!(report.ready, "{:?}", report.checks);
    let configured = report
        .clients
        .iter()
        .find(|client| client.id == "ada")
        .expect("configured acp client listed");
    assert_eq!(configured.kind, "acp");
    assert!(
        configured.endpoint.contains(&settings.command),
        "{}",
        configured.endpoint
    );
    let command = report
        .checks
        .iter()
        .find(|check| check.label == "ACP 命令")
        .expect("command row");
    assert_eq!(command.status, crate::status::CheckStatus::Pass);
    assert!(command.detail.contains(&settings.command), "{}", command.detail);
    assert!(
        !report.checks.iter().any(|check| check.label == "ACP 初始化"),
        "setup preflight never runs the initialize probe"
    );
    assert_eq!(fake.starts().len(), 0, "setup preflight must not spawn");
}

#[tokio::test]
async fn target_preflight_for_client_switch_recognizes_acp_without_spawning() {
    let fake = FakeAcpAgent::new();
    let settings = fake.config(&[]);
    let path = write_acp_config(&fake, &settings);
    let mut cfg: crate::config::Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    cfg.resolve_active_client().unwrap();
    let client = AcpClient::new(settings);

    let report = crate::preflight::preflight_for_target(&cfg, "ada", Some(&client), false, false).await;

    assert!(report.ready, "{:?}", report.checks);
    assert_eq!(report.active_client.as_deref(), Some("ada"));
    assert_eq!(fake.starts().len(), 0);
}

#[tokio::test]
async fn doctor_preflight_spawns_one_process_and_reports_identity() {
    let fake = FakeAcpAgent::new();
    let settings = fake.config(&["--agent-name", "Fake Agent", "--agent-version", "1.2.3"]);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings);

    let report = crate::preflight::local_preflight(&state, Some(&client), false, true).await;

    assert!(report.ready, "{:?}", report.checks);
    let identity = agent::fake_agent_identity();
    let name = identity["name"].as_str().unwrap();
    let version = identity["version"].as_str().unwrap();
    let initialize = report
        .checks
        .iter()
        .find(|check| check.label == "ACP 初始化")
        .expect("initialize row");
    assert_eq!(initialize.status, crate::status::CheckStatus::Pass);
    for expected in [name, version, "protocolVersion 1"] {
        assert!(
            initialize.detail.contains(expected),
            "initialize row should name {expected}: {}",
            initialize.detail
        );
    }
    assert_eq!(fake.starts().len(), 1, "doctor probe spawns exactly one process");

    let again = crate::preflight::local_preflight(&state, Some(&client), false, true).await;
    assert!(again.ready, "{:?}", again.checks);
    assert_eq!(fake.starts().len(), 1, "a repeated probe reuses the process");
}

#[tokio::test]
async fn doctor_preflight_reports_version_mismatch_naming_command_and_version() {
    let fake = FakeAcpAgent::new();
    let settings = fake.config(&["--protocol-version", "2"]);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings.clone());

    let report = crate::preflight::local_preflight(&state, Some(&client), false, true).await;

    assert!(!report.ready);
    let initialize = report
        .checks
        .iter()
        .find(|check| check.label == "ACP 初始化")
        .expect("initialize row");
    assert_eq!(initialize.status, crate::status::CheckStatus::Fail);
    assert!(
        initialize.detail.contains(&settings.command),
        "{}",
        initialize.detail
    );
    assert!(initialize.detail.contains('2'), "{}", initialize.detail);
    assert!(initialize.detail.contains('1'), "{}", initialize.detail);
}

#[tokio::test]
async fn doctor_preflight_reports_a_missing_command() {
    let fake = FakeAcpAgent::new();
    let settings = crate::config::AcpConfig {
        command: fake.dir().join("missing-acp-agent").display().to_string(),
        args: Vec::new(),
        env: Default::default(),
    };
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings.clone());

    let report = crate::preflight::local_preflight(&state, Some(&client), false, true).await;

    assert!(!report.ready);
    let command = report
        .checks
        .iter()
        .find(|check| check.label == "ACP 命令")
        .expect("command row");
    assert_eq!(command.status, crate::status::CheckStatus::Fail);
    assert!(command.detail.contains(&settings.command), "{}", command.detail);
}

#[tokio::test]
async fn status_reports_acp_absent_without_spawning_and_attached_after_initialize() {
    let fake = FakeAcpAgent::new();
    let settings = fake.config(&[]);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings.clone());
    let log = fake.dir().join("cola.log");

    let before = crate::status::gather(&state, &log, Some(&client)).await;
    let row = before.client.as_ref().expect("client row");
    assert_eq!(row.id, "ada");
    assert_eq!(row.kind, "acp");
    assert_eq!(row.state, "absent");
    assert!(row.endpoint.starts_with("stdio://"), "{}", row.endpoint);
    assert_eq!(fake.starts().len(), 0, "status must not spawn the agent");

    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let after = crate::status::gather(&state, &log, Some(&client)).await;
    let row = after.client.as_ref().expect("client row");
    assert_eq!(row.state, "attached");
    assert_eq!(row.version.as_deref(), Some("1.2.3"));
    assert!(row.detail.contains("Fake Agent"), "{}", row.detail);
    assert_eq!(fake.starts().len(), 1);
}

#[tokio::test]
async fn an_agent_exiting_during_initialize_fails_promptly_naming_command() {
    let fake = FakeAcpAgent::new();
    let settings = fake.config(&["--exit-before-initialize"]);
    let client = AcpClient::new(settings.clone());

    let error = tokio::time::timeout(Duration::from_secs(2), async {
        client
            .ensure_attached(EnsureAttached {
                allow_spawn: true,
                heal_when_busy: false,
                busy: &never_busy(),
                boot: false,
            })
            .await
    })
    .await
    .expect("an early exit must not hang initialize")
    .expect_err("an agent that exits before initialize fails");
    let message = error.to_string();
    assert!(message.contains(&settings.command), "{message}");
    assert!(message.contains("ACP version 1"), "{message}");
}

fn env_path_agent(fake: &FakeAcpAgent) -> (crate::config::AcpConfig, std::path::PathBuf) {
    let mut settings = fake.config(&[]);
    let source = std::path::PathBuf::from(&settings.command);
    let bin_dir = fake.dir().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let name = if cfg!(windows) {
        "fake-acp-env.exe"
    } else {
        "fake-acp-env"
    };
    std::fs::copy(&source, bin_dir.join(name)).expect("copy fake agent into configured PATH");
    settings.command = name.to_string();
    settings
        .env
        .insert("PATH".to_string(), bin_dir.to_string_lossy().into_owned());
    (settings, bin_dir)
}

#[tokio::test]
async fn command_resolution_uses_configured_env_path_for_spawn() {
    let fake = FakeAcpAgent::new();
    let (settings, bin_dir) = env_path_agent(&fake);
    let name = settings.command.clone();

    assert_eq!(
        super::client::resolve_command(&name, &std::collections::BTreeMap::new()),
        None,
        "the ambient PATH must not contain the fixture copy"
    );
    assert_eq!(
        super::client::resolve_command(&name, &settings.env),
        Some(bin_dir.join(&name))
    );
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings.clone());

    let report = crate::preflight::local_preflight(&state, Some(&client), false, false).await;
    assert!(report.ready, "{:?}", report.checks);
    let command = report
        .checks
        .iter()
        .find(|check| check.label == "ACP 命令")
        .expect("command row");
    assert_eq!(command.status, crate::status::CheckStatus::Pass);
    assert!(
        command.detail.contains(&bin_dir.display().to_string()),
        "resolved against the configured env PATH: {}",
        command.detail
    );

    let report = client.client_report().await.expect("client report");
    assert!(
        report
            .client_binary
            .as_deref()
            .is_some_and(|binary| binary.contains(&bin_dir.display().to_string())),
        "{:?}",
        report.client_binary
    );
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(fake.starts().len(), 1);
    assert!(
        fake.requests().iter().any(|(method, _)| method == "initialize"),
        "the spawned agent must complete the initialize exchange"
    );
    let report = client.client_report().await.expect("attached report");
    assert_eq!(report.state, crate::backend::lifecycle::ClientState::Attached);
    assert_eq!(report.version.as_deref(), Some("1.2.3"));
}

#[tokio::test]
async fn doctor_preflight_spawns_agent_found_only_on_configured_env_path() {
    let fake = FakeAcpAgent::new();
    let (settings, bin_dir) = env_path_agent(&fake);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings.clone());

    let report = crate::preflight::local_preflight(&state, Some(&client), false, true).await;

    assert!(report.ready, "{:?}", report.checks);
    let evidence = report
        .checks
        .iter()
        .find(|check| check.label == "ACP 初始化")
        .expect("initialize row");
    assert_eq!(evidence.status, crate::status::CheckStatus::Pass);
    for expected in ["Fake Agent", "1.2.3", "protocolVersion 1"] {
        assert!(
            evidence.detail.contains(expected),
            "initialize detail should name {expected}: {}",
            evidence.detail
        );
    }
    assert_eq!(fake.starts().len(), 1);
    assert!(
        fake.requests().iter().any(|(method, _)| method == "initialize"),
        "doctor's probe must initialize the configured-PATH agent"
    );
    assert!(
        bin_dir
            .join(if cfg!(windows) {
                "fake-acp-env.exe"
            } else {
                "fake-acp-env"
            })
            .is_file(),
        "fixture copy stays in the configured PATH directory"
    );
}

#[tokio::test]
async fn spawn_fails_cleanly_when_configured_path_hides_ambient_executable() {
    let fake = FakeAcpAgent::new();
    let ambient = if cfg!(windows) { "cmd" } else { "sh" };
    assert!(
        super::client::resolve_command(ambient, &std::collections::BTreeMap::new()).is_some(),
        "test host needs an ambient `{ambient}`"
    );
    let empty_path = fake.dir().join("empty-path");
    std::fs::create_dir_all(&empty_path).expect("empty path dir");
    let settings = crate::config::AcpConfig {
        command: ambient.to_string(),
        args: Vec::new(),
        env: std::collections::BTreeMap::from([(
            "PATH".to_string(),
            empty_path.to_string_lossy().into_owned(),
        )]),
    };
    let client = AcpClient::new(settings.clone());

    let error = client
        .ensure_attached(EnsureAttached {
            allow_spawn: true,
            heal_when_busy: false,
            busy: &never_busy(),
            boot: false,
        })
        .await
        .expect_err("the configured PATH hides the ambient executable");

    let message = error.to_string();
    assert!(message.contains("acp error"), "{message}");
    assert!(message.contains(ambient), "names the command: {message}");
    assert!(
        message.contains("PATH"),
        "names the resolution failure: {message}"
    );
    let report = client.client_report().await.expect("report");
    assert_eq!(report.state, crate::backend::lifecycle::ClientState::Absent);
}

#[cfg(unix)]
#[test]
fn command_resolution_honours_an_env_path_that_hides_the_ambient_path() {
    let env = std::collections::BTreeMap::from([(
        "PATH".to_string(),
        "/definitely-not-a-real-path-for-cola-tests".to_string(),
    )]);
    assert_eq!(super::client::resolve_command("sh", &env), None);
}

#[test]
fn windows_batch_invocation_uses_comspec_and_quotes_path_and_arguments() {
    use std::collections::BTreeMap;
    let env = BTreeMap::from([
        (
            "COMSPEC".to_string(),
            "\"C:\\Windows\\System32\\cmd.exe\"".to_string(),
        ),
        ("PATH".to_string(), "C:\\ignored".to_string()),
    ]);
    let script = std::path::Path::new(r"C:\Program Files\ACP Agent\agent.cmd");
    let args = vec![
        "--stdio".to_string(),
        "hello world".to_string(),
        "a&b".to_string(),
        "100%".to_string(),
    ];
    let invocation = super::client::batch_invocation(script, &args, &env).expect("batch invocation");
    assert_eq!(
        invocation.program,
        std::ffi::OsString::from(r"C:\Windows\System32\cmd.exe")
    );
    assert_eq!(invocation.flags, vec!["/e:ON", "/v:OFF", "/d", "/c"]);
    assert_eq!(
        invocation.command_line,
        "\"\"C:\\Program Files\\ACP Agent\\agent.cmd\" --stdio \"hello world\" \"a&b\" \"100%%cd:~,%\"\""
    );

    let fallback_env = BTreeMap::from([("COMSPEC".to_string(), String::new())]);
    let fallback = super::client::batch_invocation(std::path::Path::new(r"C:\agent.bat"), &[], &fallback_env)
        .expect("fallback invocation");
    assert_eq!(fallback.program, std::ffi::OsString::from("cmd.exe"));
    assert_eq!(fallback.command_line, "\"\"C:\\agent.bat\"\"");
}

#[test]
fn windows_batch_invocation_rejects_unsafe_paths_and_arguments() {
    use std::collections::BTreeMap;
    let env = BTreeMap::new();
    for script in [r#"C:\agent"name.cmd"#, r"C:\dir\"] {
        assert!(
            super::client::batch_invocation(std::path::Path::new(script), &[], &env).is_err(),
            "unsafe script path must fail: {script}"
        );
    }
    for arg in ["line\nbreak", "carriage\rreturn", "nul\0byte"] {
        assert!(
            super::client::batch_invocation(std::path::Path::new(r"C:\agent.cmd"), &[arg.to_string()], &env)
                .is_err(),
            "unsafe argument must fail: {arg:?}"
        );
    }
}

#[test]
fn windows_batch_invocation_quotes_embedded_quote_trailing_slash_and_specials() {
    use std::collections::BTreeMap;
    let env = BTreeMap::from([("COMSPEC".to_string(), "cmd.exe".to_string())]);
    let args = vec![
        r#"say "hi""#.to_string(),
        r"ends\".to_string(),
        "naïve-arg".to_string(),
        "bang!".to_string(),
        "caret^value".to_string(),
    ];
    let invocation = super::client::batch_invocation(std::path::Path::new(r"C:\agents\a.cmd"), &args, &env)
        .expect("batch invocation");

    assert!(
        invocation.command_line.starts_with(r#"""C:\agents\a.cmd" "#),
        "{}",
        invocation.command_line
    );
    for expected in [
        "\"say \"\"hi\"",
        "\"ends\\\\\"",
        " naïve-arg",
        " \"bang!\"",
        " \"caret^value\"",
    ] {
        assert!(
            invocation.command_line.contains(expected),
            "expected {expected:?} in {}",
            invocation.command_line
        );
    }
}

#[test]
fn windows_descendant_cleanup_builds_a_guarded_powershell_walk() {
    let script = super::transport::descendant_kill_powershell_script(4321, true);
    assert!(script.contains("$root = 4321"), "{script}");
    assert!(script.contains("$rootExited = $true"), "{script}");
    assert!(script.contains("Get-CimInstance Win32_Process"), "{script}");
    assert!(script.contains("ParentProcessId"), "{script}");
    assert!(script.contains("Stop-Process -Id $target -Force"), "{script}");
    assert!(script.contains("ProcessId -eq $root"), "{script}");
    assert!(
        !script.to_ascii_lowercase().contains("$pid ="),
        "must not overwrite PowerShell's read-only $PID: {script}"
    );

    let live_script = super::transport::descendant_kill_powershell_script(987, false);
    assert!(live_script.contains("$rootExited = $false"), "{live_script}");
    assert!(live_script.contains("$targets.Add($root)"), "{live_script}");

    let args = super::transport::powershell_command_args(&script);
    assert_eq!(
        args,
        vec![
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script.as_str()
        ]
    );
}

#[tokio::test]
async fn spawn_failure_does_not_echo_acp_args() {
    let fake = FakeAcpAgent::new();
    let settings = crate::config::AcpConfig {
        command: fake
            .dir()
            .join("missing-agent-with-secret-args")
            .display()
            .to_string(),
        args: vec!["--token".to_string(), "super-secret-arg-value".to_string()],
        env: Default::default(),
    };
    let client = AcpClient::new(settings.clone());

    let message = client
        .ensure_attached(EnsureAttached {
            allow_spawn: true,
            heal_when_busy: false,
            busy: &never_busy(),
            boot: false,
        })
        .await
        .expect_err("missing executable fails")
        .to_string();
    assert!(message.contains(&settings.command), "{message}");
    assert!(!message.contains("super-secret-arg-value"), "{message}");
    assert!(!message.contains("--token"), "{message}");

    let report = client.client_report().await.expect("report");
    assert!(report.endpoint.contains(&settings.command), "{}", report.endpoint);
    assert!(
        !report.endpoint.contains("super-secret-arg-value"),
        "{}",
        report.endpoint
    );
    assert!(!report.endpoint.contains("--token"), "{}", report.endpoint);

    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let preflight = crate::preflight::local_preflight(&state, Some(&client), false, false).await;
    let rendered = crate::preflight::render_preflight(&preflight);
    assert!(!rendered.contains("super-secret-arg-value"), "{rendered}");
    assert!(!rendered.contains("--token"), "{rendered}");
    assert!(rendered.contains(&settings.command), "{rendered}");
}

#[tokio::test]
async fn initialize_version_mismatch_does_not_echo_acp_args() {
    let fake = FakeAcpAgent::new();
    let settings = fake.config(&["--protocol-version", "2", "--token", "super-secret-init"]);
    let client = AcpClient::new(settings.clone());

    let message = client
        .ensure_attached(EnsureAttached {
            allow_spawn: true,
            heal_when_busy: false,
            busy: &never_busy(),
            boot: false,
        })
        .await
        .expect_err("version mismatch fails")
        .to_string();
    assert!(message.contains(&settings.command), "{message}");
    assert!(!message.contains("super-secret-init"), "{message}");
    assert!(!message.contains("--token"), "{message}");

    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let preflight = crate::preflight::local_preflight(&state, Some(&client), false, true).await;
    let rendered = crate::preflight::render_preflight(&preflight);
    assert!(!rendered.contains("super-secret-init"), "{rendered}");
    assert!(!rendered.contains("--token"), "{rendered}");
    assert!(rendered.contains(&settings.command), "{rendered}");
}

#[tokio::test]
async fn status_and_doctor_diagnostics_omit_acp_args_after_initialize() {
    let fake = FakeAcpAgent::new();
    let settings = fake.config(&["--token", "super-secret-status"]);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings.clone());

    let status_before = crate::status::gather(&state, &fake.dir().join("cola.log"), Some(&client)).await;
    let rendered_before = crate::status::render(&status_before);
    assert!(rendered_before.contains(&settings.command), "{rendered_before}");
    assert!(
        !rendered_before.contains("super-secret-status"),
        "{rendered_before}"
    );
    assert!(!rendered_before.contains("--token"), "{rendered_before}");

    let preflight = crate::preflight::local_preflight(&state, Some(&client), false, true).await;
    assert!(preflight.ready, "{:?}", preflight.checks);
    let rendered_preflight = crate::preflight::render_preflight(&preflight);
    assert!(
        !rendered_preflight.contains("super-secret-status"),
        "{rendered_preflight}"
    );
    assert!(!rendered_preflight.contains("--token"), "{rendered_preflight}");

    let status_after = crate::status::gather(&state, &fake.dir().join("cola.log"), Some(&client)).await;
    let rendered_after = crate::status::render(&status_after);
    assert!(
        !rendered_after.contains("super-secret-status"),
        "{rendered_after}"
    );
    assert!(!rendered_after.contains("--token"), "{rendered_after}");
    let json = crate::status::render_json(&status_after).to_string();
    assert!(!json.contains("super-secret-status"), "{json}");
    assert!(!json.contains("--token"), "{json}");
}

#[test]
fn windows_taskkill_tree_arguments_force_kill_the_pid_tree() {
    assert_eq!(
        super::transport::taskkill_tree_args(4321),
        vec!["/F", "/T", "/PID", "4321"]
    );
}

#[test]
fn watcher_keeps_background_batch_agent_alive_after_wrapper_exits() {
    use super::transport::{ChildWaitState, WatchAction, child_watch_action};

    assert_eq!(
        child_watch_action(false, true, true, ChildWaitState::Running),
        WatchAction::Wait
    );
    assert_eq!(
        child_watch_action(false, true, false, ChildWaitState::Exited),
        WatchAction::RecordWrapperExitAndWait
    );
    assert_eq!(
        child_watch_action(false, false, false, ChildWaitState::Exited),
        WatchAction::Exit
    );
}

#[test]
fn watcher_cleans_up_background_tree_when_pipes_close_after_wrapper_exit() {
    use super::transport::{ChildWaitState, WatchAction, child_watch_action};

    assert_eq!(
        child_watch_action(true, true, true, ChildWaitState::Exited),
        WatchAction::CleanupExitedTreeAndExit
    );
    assert_eq!(
        child_watch_action(true, true, false, ChildWaitState::Exited),
        WatchAction::CleanupExitedTreeAndExit
    );
    assert_eq!(
        child_watch_action(true, true, true, ChildWaitState::PollError),
        WatchAction::CleanupExitedTreeAndExit
    );
    assert_eq!(
        child_watch_action(true, true, false, ChildWaitState::Running),
        WatchAction::KillTreeThenRoot
    );
    assert_eq!(
        child_watch_action(true, true, false, ChildWaitState::PollError),
        WatchAction::KillTreeThenExit
    );
    assert_eq!(
        child_watch_action(true, false, false, ChildWaitState::Exited),
        WatchAction::Exit
    );
}

#[cfg(unix)]
fn posix_background_agent_settings(
    fake: &FakeAcpAgent,
    extra_args: &[&str],
) -> (crate::config::AcpConfig, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let mut settings = fake.config(extra_args);
    let executable = settings.command.clone();
    let script_path = fake.dir().join("fake-acp-background.sh");
    let wrapper_pid_path = fake.dir().join("wrapper.pid");
    let quoted_executable = format!("'{}'", executable.replace('\'', "'\\''"));
    let quoted_pid = format!("'{}'", wrapper_pid_path.to_string_lossy().replace('\'', "'\\''"));
    let script =
        format!("#!/bin/sh\necho $$ > {quoted_pid}\nexec 3<&0\n{quoted_executable} \"$@\" <&3 3<&- &\n");
    std::fs::write(&script_path, script).expect("write background wrapper script");
    let mut permissions = std::fs::metadata(&script_path)
        .expect("wrapper metadata")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script_path, permissions).expect("chmod wrapper script");
    settings.command = script_path.to_string_lossy().into_owned();
    (settings, wrapper_pid_path)
}

#[cfg(unix)]
async fn wait_wrapper_exited(pid_path: &std::path::Path) -> i32 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let pid = loop {
        if let Ok(text) = std::fs::read_to_string(pid_path)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            break pid;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "wrapper never recorded its pid"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    wait_pid_gone(pid).await;
    pid
}

#[cfg(unix)]
#[tokio::test]
async fn posix_background_wrapper_agent_stays_owned_through_status_and_restart() {
    let fake = FakeAcpAgent::new();
    let (settings, wrapper_pid_path) = posix_background_agent_settings(&fake, &["--ignore-stdin-eof"]);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings);

    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let first_pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    wait_wrapper_exited(&wrapper_pid_path).await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    assert_eq!(fake.starts().len(), 1);
    let report = client.client_report().await.expect("report");
    assert_eq!(
        report.state,
        crate::backend::lifecycle::ClientState::Attached,
        "{}",
        report.detail
    );
    assert_eq!(client.restart_plan().await.unwrap(), RestartPlan::Restartable);

    let status = crate::status::gather(&state, &fake.dir().join("cola.log"), Some(&client)).await;
    let row = status.client.expect("client row");
    assert_eq!(row.state, "attached");
    let doctor = crate::preflight::local_preflight(&state, Some(&client), false, true).await;
    assert!(doctor.ready, "{:?}", doctor.checks);
    assert_eq!(fake.starts().len(), 1, "doctor reuses the live background agent");

    assert_eq!(client.restart_server().await.unwrap(), RestartOutcome::Restarted);
    let starts = fake.starts();
    assert_eq!(starts.len(), 2, "restart spawns one replacement");
    let second_pid = starts[1]["pid"].as_u64().expect("second pid") as i32;
    assert_ne!(first_pid, second_pid);
    wait_pid_gone(first_pid).await;

    client.detach(Duration::from_secs(2)).await;
    wait_pid_gone(second_pid).await;
}

#[cfg(unix)]
#[tokio::test]
async fn posix_background_wrapper_overflow_kills_descendant_after_wrapper_exit() {
    let fake = FakeAcpAgent::new();
    let frame_bytes = (super::transport::MAX_FRAME_BYTES * 2).to_string();
    let (settings, wrapper_pid_path) = posix_background_agent_settings(
        &fake,
        &[
            "--ignore-stdin-eof",
            "--stdout-line-bytes",
            &frame_bytes,
            "--stdout-line-bytes-method",
            "session/list",
        ],
    );
    let command = settings.command.clone();
    let client = AcpClient::new(settings);
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    wait_wrapper_exited(&wrapper_pid_path).await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    let process = process_of(&client).await;
    let error = tokio::time::timeout(Duration::from_secs(5), process.request("session/list", json!({})))
        .await
        .expect("an oversized background frame must not hang")
        .expect_err("an oversized background frame must fail");
    let message = error.to_string();
    assert!(message.contains(&command), "{message}");
    assert!(
        message.contains(&format!("{}-byte limit", super::transport::MAX_FRAME_BYTES)),
        "{message}"
    );
    wait_pid_gone(pid).await;
    client.detach(Duration::from_secs(2)).await;
}

#[cfg(unix)]
#[tokio::test]
async fn posix_background_wrapper_drop_kills_descendant() {
    let fake = FakeAcpAgent::new();
    let (settings, wrapper_pid_path) = posix_background_agent_settings(&fake, &["--ignore-stdin-eof"]);
    let client = AcpClient::new(settings);
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    wait_wrapper_exited(&wrapper_pid_path).await;
    tokio::time::sleep(Duration::from_millis(80)).await;

    drop(client);
    wait_pid_gone(pid).await;
}

#[cfg(windows)]
fn batch_agent_settings(fake: &FakeAcpAgent, extra_args: &[&str]) -> crate::config::AcpConfig {
    let mut settings = fake.config(extra_args);
    let executable = settings.command.clone();
    let bin_dir = fake.dir().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let script = format!("@echo off\r\n\"{executable}\" %*\r\n");
    std::fs::write(bin_dir.join("fake-acp-batch.cmd"), script).expect("write batch agent");
    settings.command = "fake-acp-batch".to_string();
    settings
        .env
        .insert("PATH".to_string(), bin_dir.to_string_lossy().into_owned());
    settings
        .env
        .insert("PATHEXT".to_string(), ".CMD;.EXE;.BAT;.COM".to_string());
    settings
}

#[cfg(windows)]
fn background_batch_agent_settings(fake: &FakeAcpAgent, extra_args: &[&str]) -> crate::config::AcpConfig {
    let mut settings = fake.config(extra_args);
    let executable = settings.command.clone();
    let bin_dir = fake.dir().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let script = format!("@echo off\r\nstart \"\" /b \"{executable}\" %*\r\n");
    std::fs::write(bin_dir.join("fake-acp-background.cmd"), script).expect("write background batch agent");
    settings.command = "fake-acp-background".to_string();
    settings
        .env
        .insert("PATH".to_string(), bin_dir.to_string_lossy().into_owned());
    settings
        .env
        .insert("PATHEXT".to_string(), ".CMD;.EXE;.BAT;.COM".to_string());
    settings
}

#[cfg(windows)]
async fn wait_background_wrapper_gone(script_name: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mut system = sysinfo::System::new().expect("a process table");
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            sysinfo::ProcessRefreshKind::nothing()
                .with_cmd(sysinfo::UpdateKind::Always)
                .with_exe(sysinfo::UpdateKind::Always),
        );
        let alive = system.processes().values().any(|process| {
            process
                .cmd()
                .iter()
                .any(|arg| arg.to_string_lossy().contains(script_name))
                && process
                    .exe()
                    .is_some_and(|exe| exe.to_string_lossy().to_ascii_lowercase().contains("cmd"))
        });
        if !alive {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background batch wrapper stayed alive"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_background_batch_agent_first_demand_and_detach_kills_descendant() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(background_batch_agent_settings(&fake, &["--ignore-stdin-eof"]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(fake.starts().len(), 1);
    let pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    wait_background_wrapper_gone("fake-acp-background.cmd").await;
    assert!(fake.requests().iter().any(|(method, _)| method == "initialize"));
    let report = client.client_report().await.expect("report");
    assert_eq!(report.state, crate::backend::lifecycle::ClientState::Attached);

    client.detach(Duration::from_secs(2)).await;
    wait_pid_gone(pid).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_background_batch_agent_stays_attached_and_restartable_after_wrapper_exits() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(background_batch_agent_settings(&fake, &["--ignore-stdin-eof"]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    wait_background_wrapper_gone("fake-acp-background.cmd").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(fake.starts().len(), 1);
    let report = client.client_report().await.expect("report");
    assert_eq!(
        report.state,
        crate::backend::lifecycle::ClientState::Attached,
        "{}",
        report.detail
    );
    assert_eq!(client.restart_plan().await.unwrap(), RestartPlan::Restartable);
    let process = process_of(&client).await;
    let response = tokio::time::timeout(Duration::from_secs(2), process.request("session/list", json!({})))
        .await
        .expect("background agent must answer after wrapper exit");
    response.expect("background agent answers after wrapper exit");

    client.detach(Duration::from_secs(2)).await;
    wait_pid_gone(pid).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_background_batch_agent_overflow_after_wrapper_exit_kills_descendant() {
    let fake = FakeAcpAgent::new();
    let frame_bytes = (super::transport::MAX_FRAME_BYTES * 2).to_string();
    let settings = background_batch_agent_settings(
        &fake,
        &[
            "--ignore-stdin-eof",
            "--stdout-line-bytes",
            &frame_bytes,
            "--stdout-line-bytes-method",
            "session/list",
        ],
    );
    let command = settings.command.clone();
    let client = AcpClient::new(settings);
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    wait_background_wrapper_gone("fake-acp-background.cmd").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let process = process_of(&client).await;
    let error = tokio::time::timeout(Duration::from_secs(5), process.request("session/list", json!({})))
        .await
        .expect("an oversized background frame must not hang")
        .expect_err("an oversized background frame must fail");
    let message = error.to_string();
    assert!(message.contains(&command), "{message}");
    assert!(
        message.contains(&format!("{}-byte limit", super::transport::MAX_FRAME_BYTES)),
        "{message}"
    );
    wait_pid_gone(pid).await;
    client.detach(Duration::from_secs(2)).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_background_batch_agent_doctor_probe_and_restart_kill_descendants() {
    let fake = FakeAcpAgent::new();
    let settings = background_batch_agent_settings(&fake, &["--ignore-stdin-eof"]);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings);

    let report = crate::preflight::local_preflight(&state, Some(&client), false, true).await;
    assert!(report.ready, "{:?}", report.checks);
    assert_eq!(fake.starts().len(), 1);
    let first_pid = fake.starts()[0]["pid"].as_u64().expect("first pid") as i32;
    wait_background_wrapper_gone("fake-acp-background.cmd").await;

    assert_eq!(client.restart_plan().await.unwrap(), RestartPlan::Restartable);
    assert_eq!(client.restart_server().await.unwrap(), RestartOutcome::Restarted);
    let starts = fake.starts();
    assert_eq!(starts.len(), 2, "restart spawns a replacement");
    let second_pid = starts[1]["pid"].as_u64().expect("second pid") as i32;
    assert_ne!(first_pid, second_pid);
    wait_pid_gone(first_pid).await;

    client.detach(Duration::from_secs(2)).await;
    wait_pid_gone(second_pid).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_batch_agent_first_demand_initializes_through_configured_path() {
    let fake = FakeAcpAgent::new();
    let settings = batch_agent_settings(&fake, &[]);
    let name = settings.command.clone();
    assert!(
        super::client::resolve_command(&name, &settings.env).is_some_and(|path| path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd")))
    );
    let client = AcpClient::new(settings);

    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(fake.starts().len(), 1);
    let pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    assert!(fake.requests().iter().any(|(method, _)| method == "initialize"));
    let report = client.client_report().await.expect("report");
    assert_eq!(report.state, crate::backend::lifecycle::ClientState::Attached);
    assert_eq!(report.version.as_deref(), Some("1.2.3"));
    client.detach(Duration::from_secs(2)).await;
    wait_pid_gone(pid).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_batch_agent_doctor_probe_initializes_through_configured_path() {
    let fake = FakeAcpAgent::new();
    let settings = batch_agent_settings(&fake, &["--ignore-stdin-eof"]);
    let path = write_acp_config(&fake, &settings);
    let state = crate::status::ConfigState::from_path(&path);
    let client = AcpClient::new(settings);

    let report = crate::preflight::local_preflight(&state, Some(&client), false, true).await;

    assert!(report.ready, "{:?}", report.checks);
    let initialize = report
        .checks
        .iter()
        .find(|check| check.label == "ACP 初始化")
        .expect("initialize row");
    assert_eq!(initialize.status, crate::status::CheckStatus::Pass);
    for expected in ["Fake Agent", "1.2.3", "protocolVersion 1"] {
        assert!(
            initialize.detail.contains(expected),
            "initialize detail should name {expected}: {}",
            initialize.detail
        );
    }
    assert_eq!(fake.starts().len(), 1);
    let pid = fake.starts()[0]["pid"].as_u64().expect("agent pid") as i32;
    assert!(fake.requests().iter().any(|(method, _)| method == "initialize"));
    client.detach(Duration::from_secs(2)).await;
    wait_pid_gone(pid).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_batch_agent_restart_kills_the_descendant_process() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(batch_agent_settings(&fake, &["--ignore-stdin-eof"]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let old_pid = fake.starts()[0]["pid"].as_u64().expect("old pid") as i32;

    assert_eq!(client.restart_server().await.unwrap(), RestartOutcome::Restarted);

    let starts = fake.starts();
    assert_eq!(starts.len(), 2, "one replacement process");
    let new_pid = starts[1]["pid"].as_u64().expect("new pid") as i32;
    assert_ne!(old_pid, new_pid);
    wait_pid_gone(old_pid).await;
    client.detach(Duration::from_secs(2)).await;
    wait_pid_gone(new_pid).await;
}

#[cfg(windows)]
#[tokio::test]
async fn windows_batch_agent_doctor_cleanup_kills_the_descendant_process() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(batch_agent_settings(&fake, &["--ignore-stdin-eof"]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let pid = fake.starts()[0]["pid"].as_u64().expect("pid") as i32;
    let state = crate::status::ConfigState::from_env(Some(
        fake.dir().join("missing-doctor-config.toml").to_str().unwrap(),
    ));

    let ready = crate::status::run_doctor(&state, &fake.dir().join("doctor.log"), Some(&client), false, true)
        .await
        .expect("doctor runs");

    assert!(!ready, "the missing config fails doctor");
    wait_pid_gone(pid).await;
}

#[tokio::test]
async fn detach_stops_the_owned_process_and_prevents_a_later_spawn() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let pid = fake.starts()[0]["pid"].as_u64().expect("pid") as i32;

    client.detach(Duration::from_secs(2)).await;

    wait_pid_gone(pid).await;
    assert_eq!(
        ensure(&client, true, false).await,
        AttachOutcome::Serverless,
        "a detached client must not store a fresh spawn"
    );
    assert_eq!(fake.starts().len(), 1);
}

#[tokio::test]
async fn detach_serializes_with_an_in_flight_attach_and_kills_the_spawn() {
    let fake = FakeAcpAgent::new();
    let client = Arc::new(AcpClient::new(fake.config(&["--initialize-delay-ms", "120"])));
    let attach_client = Arc::clone(&client);
    let attach = tokio::spawn(async move {
        let busy = never_busy();
        attach_client
            .ensure_attached(EnsureAttached {
                allow_spawn: true,
                heal_when_busy: false,
                busy: &busy,
                boot: false,
            })
            .await
    });
    wait_for_starts(&fake, 1).await;
    let pid = fake.starts()[0]["pid"].as_u64().expect("pid") as i32;

    client.detach(Duration::from_secs(2)).await;
    let outcome = attach.await.expect("attach task").expect("attach result");

    assert_eq!(outcome, AttachOutcome::Serverless);
    wait_pid_gone(pid).await;
    assert_eq!(fake.starts().len(), 1);
}

#[tokio::test]
async fn doctor_detaches_a_probed_client_before_returning() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    let pid = fake.starts()[0]["pid"].as_u64().expect("pid") as i32;
    let state = crate::status::ConfigState::from_env(Some(
        fake.dir().join("missing-doctor-config.toml").to_str().unwrap(),
    ));

    let ready = crate::status::run_doctor(&state, &fake.dir().join("doctor.log"), Some(&client), false, true)
        .await
        .expect("doctor runs");

    assert!(!ready, "the missing config fails doctor");
    wait_pid_gone(pid).await;
}

async fn wait_for_starts(fake: &FakeAcpAgent, count: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if fake.starts().len() >= count {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for spawn"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn wait_pid_gone(pid: i32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while crate::process::alive(pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "process {pid} must be stopped"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
