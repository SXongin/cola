#![cfg(test)]

use super::*;

fn not_ready_probe() -> FakeProbe {
    let mut probe = FakeProbe::ready();
    probe.report.ready = false;
    probe.report.checks = vec![crate::status::Check {
        label: "Agent 客户端".to_string(),
        status: crate::status::CheckStatus::Fail,
        detail: "active client cannot start".to_string(),
    }];
    probe
}

#[test]
fn minimal_scaffold_writes_opencode_for_both_neither_or_only_opencode_and_is_idempotent() {
    for (opencode, codex) in [(true, true), (false, false), (true, false)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        let original = "# keep head\n[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n";
        std::fs::write(&path, original).unwrap();

        let outcome = config::ensure_minimal_client_scaffold(&path, opencode, codex).unwrap();

        assert!(outcome.written, "{opencode}/{codex}: {outcome:?}");
        assert_eq!(outcome.client.as_deref(), Some("opencode"));
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with(original), "rest preserved: {written}");
        assert!(written.contains("# Agent Client"), "brief comment: {written}");
        assert!(written.contains("[opencode]"), "{written}");
        let cfg: crate::config::Config = toml::from_str(&written).unwrap();
        assert_eq!(cfg.feishu.app_id, "cli_1");
        assert_eq!(
            cfg.active_client().unwrap().kind,
            crate::config::ClientKind::Opencode
        );

        let again = config::ensure_minimal_client_scaffold(&path, opencode, codex).unwrap();
        assert!(!again.written, "idempotent second run must not write");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
    }
}

#[test]
fn minimal_scaffold_writes_codex_when_only_codex_is_on_path_and_merges_bridge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original =
        "# head\n[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n\n[bridge]\nlog_days = 5 # keep\n";
    std::fs::write(&path, original).unwrap();

    let outcome = config::ensure_minimal_client_scaffold(&path, false, true).unwrap();

    assert!(outcome.written, "{outcome:?}");
    assert_eq!(outcome.client.as_deref(), Some("codex"));
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("# head"), "{written}");
    assert!(written.contains("log_days = 5 # keep"), "{written}");
    assert!(written.contains("[clients.codex]"), "{written}");
    assert!(written.contains("kind = \"codex\""), "{written}");
    assert_eq!(
        written.matches("[bridge]").count(),
        1,
        "one bridge table: {written}"
    );
    let cfg: crate::config::Config = toml::from_str(&written).unwrap();
    assert_eq!(cfg.bridge.default_client.as_deref(), Some("codex"));
    assert_eq!(cfg.bridge.log_days, 5);
    assert_eq!(cfg.active_client().unwrap().id, "codex");

    let inline_dir = tempfile::tempdir().unwrap();
    let inline_path = inline_dir.path().join("cola.toml");
    std::fs::write(
        &inline_path,
        "bridge = { log_days = 4 } # keep\n[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n",
    )
    .unwrap();
    let outcome = config::ensure_minimal_client_scaffold(&inline_path, false, true).unwrap();
    assert!(outcome.written, "{outcome:?}");
    let cfg: crate::config::Config = toml::from_str(&std::fs::read_to_string(&inline_path).unwrap()).unwrap();
    assert_eq!(cfg.bridge.default_client.as_deref(), Some("codex"));
    assert_eq!(cfg.bridge.log_days, 4);
    assert_eq!(cfg.active_client().unwrap().id, "codex");

    let dotted_dir = tempfile::tempdir().unwrap();
    let dotted_path = dotted_dir.path().join("cola.toml");
    std::fs::write(
        &dotted_path,
        "bridge.log_days = 6\n[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n",
    )
    .unwrap();
    let outcome = config::ensure_minimal_client_scaffold(&dotted_path, false, true).unwrap();
    assert!(outcome.written, "{outcome:?}");
    let cfg: crate::config::Config = toml::from_str(&std::fs::read_to_string(&dotted_path).unwrap()).unwrap();
    assert_eq!(cfg.bridge.default_client.as_deref(), Some("codex"));
    assert_eq!(cfg.bridge.log_days, 6);
    assert_eq!(cfg.active_client().unwrap().id, "codex");
}

#[test]
fn minimal_scaffold_overwrites_an_implicit_default_client_when_only_codex_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = "[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n[bridge]\ndefault_client = \"default\" # keep\nlog_days = 5\n";
    std::fs::write(&path, original).unwrap();

    let outcome = config::ensure_minimal_client_scaffold(&path, false, true).unwrap();

    assert!(outcome.written, "{outcome:?}");
    let written = std::fs::read_to_string(&path).unwrap();
    assert!(written.contains("default_client = \"codex\" # keep"), "{written}");
    assert!(written.contains("log_days = 5"), "{written}");
    let cfg: crate::config::Config = toml::from_str(&written).unwrap();
    assert_eq!(cfg.bridge.default_client.as_deref(), Some("codex"));
    assert_eq!(cfg.active_client().unwrap().id, "codex");

    let inline = dir.path().join("inline.toml");
    std::fs::write(
        &inline,
        "bridge = { default_client = \"default\", log_days = 4 } # keep\n[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n",
    )
    .unwrap();
    let outcome = config::ensure_minimal_client_scaffold(&inline, false, true).unwrap();
    assert!(outcome.written, "{outcome:?}");
    let cfg: crate::config::Config = toml::from_str(&std::fs::read_to_string(&inline).unwrap()).unwrap();
    assert_eq!(cfg.bridge.default_client.as_deref(), Some("codex"));
    assert_eq!(cfg.bridge.log_days, 4);
    assert_eq!(cfg.active_client().unwrap().id, "codex");
}

#[test]
fn minimal_scaffold_treats_an_empty_clients_table_as_missing() {
    for raw in [
        "# head\n[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n[clients]\n",
        "# head\nclients = {} # keep-inline\n[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(&path, raw).unwrap();

        let outcome = config::ensure_minimal_client_scaffold(&path, false, true).unwrap();

        assert!(outcome.written, "{raw:?} -> {outcome:?}");
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.contains("# head"), "{written}");
        assert!(written.contains("[clients.codex]"), "{written}");
        let cfg: crate::config::Config = toml::from_str(&written).unwrap();
        assert_eq!(cfg.active_client().unwrap().id, "codex");
    }
}

#[test]
fn minimal_scaffold_ignores_bridge_lookalikes_inside_multiline_strings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original =
        "[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n[notes]\nexample = \"\"\"\n[bridge]\n\"\"\"\n";
    std::fs::write(&path, original).unwrap();

    let outcome = config::ensure_minimal_client_scaffold(&path, false, true).unwrap();

    assert!(outcome.written, "{outcome:?}");
    let written = std::fs::read_to_string(&path).unwrap();
    let raw: toml::Value = toml::from_str(&written).unwrap();
    assert_eq!(
        raw["notes"]["example"].as_str(),
        Some("[bridge]\n"),
        "multiline string content stays byte-for-byte: {written}"
    );
    let cfg: crate::config::Config = toml::from_str(&written).unwrap();
    assert_eq!(cfg.bridge.default_client.as_deref(), Some("codex"));
    assert_eq!(cfg.active_client().unwrap().id, "codex");
}

#[test]
fn minimal_scaffold_leaves_explicit_or_broken_client_config_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let explicit = dir.path().join("explicit.toml");
    let original = "[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n\n[clients.foo]\nkind = \"opencode\"\n";
    std::fs::write(&explicit, original).unwrap();
    let outcome = config::ensure_minimal_client_scaffold(&explicit, false, true).unwrap();
    assert!(!outcome.written, "{outcome:?}");
    assert_eq!(std::fs::read_to_string(&explicit).unwrap(), original);

    let broken = dir.path().join("broken.toml");
    let raw = "[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n\n[clients.foo]\nmodel = \"x/y\"\n";
    std::fs::write(&broken, raw).unwrap();
    let outcome = config::ensure_minimal_client_scaffold(&broken, true, false).unwrap();
    assert!(
        !outcome.written,
        "broken client config is not silently repaired: {outcome:?}"
    );
    assert_eq!(std::fs::read_to_string(&broken).unwrap(), raw);

    let ghost = dir.path().join("ghost.toml");
    let raw = "[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n\n[bridge]\ndefault_client = \"ghost\"\n";
    std::fs::write(&ghost, raw).unwrap();
    let outcome = config::ensure_minimal_client_scaffold(&ghost, false, true).unwrap();
    assert!(!outcome.written, "{outcome:?}");
    assert_eq!(std::fs::read_to_string(&ghost).unwrap(), raw);

    let malformed = dir.path().join("malformed.toml");
    let raw = "[feishu\napp_id = ???\n";
    std::fs::write(&malformed, raw).unwrap();
    let error = config::ensure_minimal_client_scaffold(&malformed, true, false).unwrap_err();
    assert!(error.to_string().contains("cola config validate"), "{error}");
    assert_eq!(std::fs::read_to_string(&malformed).unwrap(), raw);
}

#[test]
fn setup_error_json_keeps_the_actionable_refusal_without_secrets() {
    let value = super::super::setup_error_json(
        "配置文件 /tmp/cola.toml 无效：TOML 解析失败；请运行 `cola config validate`",
        std::path::Path::new("/tmp/cola.toml"),
        None,
    );
    assert_eq!(value["config_path"], "/tmp/cola.toml");
    assert_eq!(value["feishu_app"]["ready"], false);
    assert_eq!(value["feishu_app"]["status"], "error");
    assert!(value["error"].as_str().unwrap().contains("cola config validate"));
    assert!(value["local_agent"].is_null());
}

#[test]
fn setup_error_json_preserves_a_known_feishu_verdict() {
    let refusal = super::super::SetupRefusal {
        error: anyhow::anyhow!("未能写入配置"),
        config_path: std::path::PathBuf::from("/tmp/cola.toml"),
        readiness: Some(Readiness::Ready),
        host: None,
        local_agent: None,
        scaffold: None,
    };
    let value = super::super::setup_error_json(
        &refusal.to_string(),
        std::path::Path::new("/unused"),
        Some(&refusal),
    );
    assert_eq!(value["config_path"], "/tmp/cola.toml");
    assert_eq!(value["feishu_app"]["ready"], true);
    assert_eq!(value["feishu_app"]["status"], "ready");
    assert!(value["error"].as_str().unwrap().contains("未能写入配置"));
}

#[tokio::test]
async fn scaffold_write_failure_becomes_a_local_preflight_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    std::fs::write(&path, "[feishu\n").unwrap();
    let paths = SetupPaths::new(path, dir.path().to_path_buf());
    let probe = FakeProbe::ready();

    let (scaffold, report) = super::super::configure_and_preflight(&paths, &probe).await;

    assert!(scaffold.is_none(), "{scaffold:?}");
    assert!(!report.ready, "{report:?}");
    assert!(
        report.checks.iter().any(
            |check| check.label == "Agent 客户端配置" && check.status == crate::status::CheckStatus::Fail
        ),
        "{report:?}"
    );
}

#[test]
fn json_mode_interactivity_follows_stderr_not_redirected_stdout() {
    assert!(super::super::interactive_streams(true, false, true, true));
    assert!(!super::super::interactive_streams(true, true, false, true));
    assert!(super::super::interactive_streams(true, true, false, false));
    assert!(!super::super::interactive_streams(true, false, true, false));
    assert!(!super::super::interactive_streams(false, true, true, true));
}

#[tokio::test]
async fn setup_keeps_the_binding_when_the_local_agent_preflight_is_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("non-interactive setup must never prompt");

    let outcome = super::super::perform_setup(
        paths.clone(),
        false,
        &transport,
        &readback,
        &mut confirm,
        &not_ready_probe(),
    )
    .await
    .unwrap();

    assert_eq!(outcome.readiness, Some(Readiness::Ready));
    let local = outcome.local_agent.as_ref().expect("setup ran the preflight");
    assert!(!local.ready);
    let content = std::fs::read_to_string(&paths.config_path).unwrap();
    let cfg: crate::config::Config = toml::from_str(&content).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new", "binding stays committed");
    assert!(content.contains("[opencode]"), "minimal scaffold stays committed");
    let error = super::super::require_ready_or_report(outcome).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("本地 Agent 客户端尚未就绪"), "{message}");
    assert!(message.contains("cola doctor"), "{message}");
}

#[tokio::test]
async fn setup_json_reports_feishu_and_local_agent_verdicts_separately() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "super-secret-value", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("non-interactive setup must never prompt");

    let outcome = super::super::perform_setup(
        paths,
        false,
        &transport,
        &readback,
        &mut confirm,
        &FakeProbe::ready(),
    )
    .await
    .unwrap();
    let value = super::super::setup_json(&outcome);

    assert_eq!(value["feishu_app"]["ready"], true);
    assert_eq!(value["feishu_app"]["status"], "ready");
    assert_eq!(value["local_agent"]["ready"], true);
    assert_eq!(value["local_agent"]["active_client"], "default");
    assert_eq!(value["local_agent"]["clients"][0]["id"], "default");
    assert_eq!(
        value["local_agent"]["clients"][0]["endpoint"],
        "http://localhost:4096"
    );
    assert_eq!(value["local_agent"]["clients"][0]["active"], true);
    assert_eq!(value["scaffold"]["written"], true);
    assert_eq!(value["scaffold"]["client"], "opencode");
    assert_eq!(value["host"]["outcome"], "non_interactive");
    assert!(!value.to_string().contains("super-secret-value"), "{value}");

    let mut failed = outcome;
    failed.local_agent = Some(not_ready_probe().report);
    let value = super::super::setup_json(&failed);
    assert_eq!(
        value["feishu_app"]["ready"], true,
        "binding conclusion stays separate"
    );
    assert_eq!(value["local_agent"]["ready"], false);
    assert_eq!(value["local_agent"]["checks"][0]["label"], "Agent 客户端");
    assert_eq!(value["local_agent"]["checks"][0]["status"], "fail");
}

#[test]
fn setup_validation_accepts_an_acp_client_config_and_keeps_it_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = "# keep head\n[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n\n\
                    [clients.ada]\nkind = \"acp\"\ncommand = \"/usr/local/bin/acp-agent\"\n\
                    args = [\"--stdio\"]\n\n[clients.ada.env]\nACP_TOKEN = \"secret\"\n";
    std::fs::write(&path, original).unwrap();

    let state = config::inspect(&path);
    assert!(
        matches!(state, ConfigState::Existing(_)),
        "a valid acp client must pass setup inspection: {state:?}"
    );
    let outcome = config::ensure_minimal_client_scaffold(&path, true, true).unwrap();
    assert!(!outcome.written, "explicit acp client config is left alone");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}
