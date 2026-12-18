use std::io::{Cursor, Write};
use std::sync::{Arc, Mutex};

use super::{
    FakeProbe, FakeReadback, FakeTransport, begin_body, existing_config, new_config_paths, reply,
    success_body,
};
use crate::setup::{CliIo, SetupChoice, SetupPaths, SetupRuntime, run_cli_with};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

fn captured_io(input: &str) -> (CliIo, Captured, Captured) {
    let stdout = Captured::default();
    let stderr = Captured::default();
    let io = CliIo::new(
        Box::new(Cursor::new(input.as_bytes().to_vec())),
        Box::new(stdout.clone()),
        Box::new(stderr.clone()),
    );
    (io, stdout, stderr)
}

fn not_ready_probe() -> FakeProbe {
    let mut probe = FakeProbe::ready();
    probe.report.ready = false;
    probe.report.checks = vec![crate::status::Check::fail(
        "Agent 客户端",
        "active client cannot start",
    )];
    probe
}

fn json_paths(paths: SetupPaths, io: CliIo) -> SetupPaths {
    let mut paths = paths.with_json(true);
    paths.io = io;
    paths
}

fn runtime_for<'a>(
    transport: &'a FakeTransport,
    readback: &'a FakeReadback,
    probe: &'a FakeProbe,
) -> SetupRuntime<'a> {
    SetupRuntime {
        transport,
        readback,
        probe,
    }
}

fn parse_single_json(stdout: &Captured) -> serde_json::Value {
    let text = stdout.text();
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("stdout must be one JSON document: {error}\n{text}"))
}

#[tokio::test]
async fn setup_json_writes_one_document_to_stdout_and_progress_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let probe = FakeProbe::ready();
    let (io, stdout, stderr) = captured_io("");
    let paths = json_paths(paths, io);
    let runtime = runtime_for(&transport, &readback, &probe);

    run_cli_with(paths, false, SetupChoice::Auto, false, &runtime)
        .await
        .unwrap();

    let value = parse_single_json(&stdout);
    assert_eq!(value["feishu_app"]["ready"], true, "{value}");
    assert_eq!(value["local_agent"]["ready"], true, "{value}");
    let progress = stderr.text();
    assert!(progress.contains("本地 Agent 客户端预检"), "{progress}");
}

#[tokio::test]
async fn setup_json_sends_the_interactive_prompt_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "top-secret");
    let transport = FakeTransport::new(vec![]);
    let readback = FakeReadback::ready();
    let probe = FakeProbe::ready();
    let (io, stdout, stderr) = captured_io("n\n");
    let paths = json_paths(paths, io);
    let runtime = runtime_for(&transport, &readback, &probe);

    run_cli_with(paths, true, SetupChoice::Auto, false, &runtime)
        .await
        .unwrap();

    let value = parse_single_json(&stdout);
    assert_eq!(value["feishu_app"]["ready"], true, "{value}");
    let progress = stderr.text();
    assert!(progress.contains("覆盖当前配置"), "{progress}");
}

#[tokio::test]
async fn setup_json_keeps_one_document_when_the_local_agent_preflight_fails() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let probe = not_ready_probe();
    let (io, stdout, stderr) = captured_io("");
    let paths = json_paths(paths, io);
    let runtime = runtime_for(&transport, &readback, &probe);

    let error = run_cli_with(paths, false, SetupChoice::Auto, false, &runtime)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("本地 Agent 客户端尚未就绪"), "{error}");
    let value = parse_single_json(&stdout);
    assert_eq!(value["feishu_app"]["ready"], true, "{value}");
    assert_eq!(value["local_agent"]["ready"], false, "{value}");
    let progress = stderr.text();
    assert!(progress.contains("本地 Agent 客户端预检"), "{progress}");
}
