//! Test helper that compiles the scripted fake ACP agent once and records its
//! wire traffic. The production transport spawns the real binary over stdio
//! pipes; no private mock replaces it.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::AcpConfig;

const FAKE_AGENT_SOURCE: &str = include_str!("../fixtures/fake_acp_agent.rs");

static FAKE_AGENT: OnceLock<PathBuf> = OnceLock::new();

fn fake_agent_binary() -> PathBuf {
    FAKE_AGENT
        .get_or_init(|| {
            let root = tempfile::Builder::new()
                .prefix("acp-fixture")
                .tempdir()
                .expect("create fixture temp dir");
            let source = root.path().join("fake_acp_agent.rs");
            let binary = root.path().join(if cfg!(windows) {
                "fake-acp-agent.exe"
            } else {
                "fake-acp-agent"
            });
            std::fs::write(&source, FAKE_AGENT_SOURCE).expect("write fixture source");
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let output = std::process::Command::new(rustc)
                .current_dir(root.path())
                .arg("--edition=2024")
                .arg("-D")
                .arg("warnings")
                .arg("-o")
                .arg(&binary)
                .arg(&source)
                .output()
                .expect("run rustc for the ACP fixture");
            assert!(
                output.status.success(),
                "compiling the ACP fixture failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let probe = std::process::Command::new(&binary)
                .arg("--probe")
                .status()
                .expect("execute the ACP fixture probe");
            assert_eq!(probe.code(), Some(7), "the ACP fixture must be executable here");
            std::mem::forget(root);
            binary
        })
        .clone()
}

/// One scripted fake ACP agent with a per-test trace file.
pub(crate) struct FakeAcpAgent {
    pub(crate) trace: PathBuf,
    dir: tempfile::TempDir,
}

impl FakeAcpAgent {
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().expect("fake ACP agent temp dir");
        let trace = dir.path().join("trace.jsonl");
        Self { trace, dir }
    }

    /// Launch config for this fixture with extra fake-agent flags.
    pub(crate) fn config(&self, extra_args: &[&str]) -> AcpConfig {
        let binary = fake_agent_binary();
        let trace = self.trace.to_string_lossy().into_owned();
        let mut args = vec!["--trace".to_string(), trace];
        args.extend(extra_args.iter().map(|arg| (*arg).to_string()));
        AcpConfig {
            command: binary.to_string_lossy().into_owned(),
            args,
            env: std::collections::BTreeMap::from([(
                "COLA_FAKE_AGENT_MARKER".to_string(),
                "from-config".to_string(),
            )]),
        }
    }

    /// The temp directory holding the trace, for tests that also need a config
    /// file on disk.
    pub(crate) fn dir(&self) -> &std::path::Path {
        self.dir.path()
    }

    /// Trace lines as `(event, json-or-raw)` pairs.
    pub(crate) fn events(&self) -> Vec<(String, String)> {
        let Ok(raw) = std::fs::read_to_string(&self.trace) else {
            return Vec::new();
        };
        raw.lines()
            .filter_map(|line| {
                let (event, rest) = line.split_once(' ')?;
                Some((event.to_string(), rest.to_string()))
            })
            .collect()
    }

    pub(crate) fn starts(&self) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|(event, _)| event == "start")
            .map(|(_, payload)| serde_json::from_str(&payload).expect("start trace JSON"))
            .collect()
    }

    pub(crate) fn requests(&self) -> Vec<(String, Value)> {
        self.events()
            .into_iter()
            .filter(|(event, _)| event == "request")
            .map(|(_, payload)| {
                let value: Value = serde_json::from_str(&payload).expect("request trace JSON");
                let method = value
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                (method, value)
            })
            .collect()
    }

    pub(crate) fn initialize_params(&self) -> Value {
        self.requests()
            .into_iter()
            .find(|(method, _)| method == "initialize")
            .map(|(_, value)| value.get("params").cloned().expect("initialize params"))
            .expect("the agent received initialize")
    }

    /// Requests the fake agent itself sent to cola (`client_request` events).
    pub(crate) fn agent_requests(&self) -> Vec<(String, Value)> {
        self.events()
            .into_iter()
            .filter(|(event, _)| event == "client_request")
            .map(|(_, payload)| {
                let value: Value = serde_json::from_str(&payload).expect("client request trace JSON");
                let method = value
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                (method, value)
            })
            .collect()
    }

    /// Responses cola wrote back to the fake agent's own requests.
    pub(crate) fn client_responses(&self) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|(event, _)| event == "client_response")
            .map(|(_, payload)| serde_json::from_str(&payload).expect("client response trace JSON"))
            .collect()
    }

    pub(crate) async fn wait_for_client_responses(&self, count: usize) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let responses = self.client_responses();
            if responses.len() >= count {
                return responses;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {count} client response(s); trace: {:?}",
                self.events()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub(crate) async fn wait_for_requests(&self, method: &str, count: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let seen = self
                .requests()
                .into_iter()
                .filter(|(seen, _)| seen == method)
                .count();
            if seen >= count {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {count} `{method}` request(s); trace: {:?}",
                self.events()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// A JSON snapshot of the initialized fake agent's identity for assertions.
pub(crate) fn fake_agent_identity() -> Value {
    json!({
        "name": "Fake Agent",
        "version": "1.2.3",
    })
}

/// A serialized JSON `session/update` payload for `--prompt-update`.
pub(crate) fn update(value: Value) -> String {
    value.to_string()
}

/// Launch config for the fixture with extra args, keeping `--trace` first.
pub(crate) fn config_with_args(fake: &FakeAcpAgent, args: &[String]) -> AcpConfig {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    fake.config(&refs)
}
