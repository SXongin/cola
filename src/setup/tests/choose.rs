use super::{FakeProbe, FakeTransport, begin_body, existing_config, new_config_paths, reply, success_body};
use crate::feishu::device_flow::DeviceFlowMode;
use crate::feishu::manifest;
use crate::setup::{
    HostClaimOutcome, SetupChoice, SetupPaths, SetupPlan, perform_setup_with_choice, plan_setup_with_choice,
};

async fn perform_choose(
    paths: &SetupPaths,
    interactive: bool,
    transport: &FakeTransport,
    readback: &super::FakeReadback,
    confirm: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<crate::setup::SetupOutcome> {
    let probe = FakeProbe::ready();
    let runtime = crate::setup::SetupRuntime {
        transport,
        readback,
        probe: &probe,
    };
    perform_setup_with_choice(
        paths.clone(),
        interactive,
        SetupChoice::Choose,
        false,
        &runtime,
        confirm,
    )
    .await
}

#[tokio::test]
async fn choose_app_plans_choice_mode_without_forced_mode_params_for_missing_config() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);

    let mut confirm = |_prompt: &str| panic!("an explicit choose mode must not ask about overwriting");
    let SetupPlan::Choose { options, previous } = plan_setup_with_choice(
        &paths,
        &super::FakeReadback::ready(),
        SetupChoice::Choose,
        false,
        false,
        &mut confirm,
    )
    .await
    .unwrap() else {
        panic!("the choose mode must not read back or route automatically");
    };
    assert_eq!(previous, None);
    assert_eq!(options.mode, DeviceFlowMode::Choose);
    assert_eq!(options.addons, Some(manifest::addons_json()));
}

#[tokio::test]
async fn interactive_first_run_offers_choose_mode_without_the_flag() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let mut confirm = |_prompt: &str| panic!("a first run has nothing to overwrite");

    let SetupPlan::Choose { options, previous } = plan_setup_with_choice(
        &paths,
        &super::FakeReadback::ready(),
        SetupChoice::Auto,
        true,
        false,
        &mut confirm,
    )
    .await
    .unwrap() else {
        panic!("an interactive first run should let the landing page choose");
    };
    assert_eq!(previous, None);
    assert_eq!(options.mode, DeviceFlowMode::Choose);
}

#[tokio::test]
async fn interactive_existing_config_keeps_the_automatic_update_route_when_overwrite_is_declined() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "top-secret");
    let readback = super::update_readback();
    let mut prompts = Vec::new();
    let mut confirm = |prompt: &str| {
        prompts.push(prompt.to_string());
        Ok(false)
    };

    let SetupPlan::Update { options, .. } =
        plan_setup_with_choice(&paths, &readback, SetupChoice::Auto, true, false, &mut confirm)
            .await
            .unwrap()
    else {
        panic!("declining overwrite should keep routing to the configured app");
    };
    assert_eq!(
        options.mode,
        DeviceFlowMode::Update {
            app_id: "cli_existing".to_string()
        }
    );
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("cli_existing"), "{prompts:?}");
}

#[tokio::test]
async fn interactive_existing_config_offers_choose_mode_when_overwrite_is_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "top-secret");
    let mut confirm = |_prompt: &str| Ok(true);

    let SetupPlan::Choose { options, previous } = plan_setup_with_choice(
        &paths,
        &super::FakeReadback::ready(),
        SetupChoice::Auto,
        true,
        false,
        &mut confirm,
    )
    .await
    .unwrap() else {
        panic!("confirming overwrite should open the landing-page choice");
    };
    assert_eq!(
        previous,
        Some(crate::config::FeishuConfig {
            app_id: "cli_existing".to_string(),
            app_secret: "top-secret".to_string(),
        })
    );
    assert_eq!(options.mode, DeviceFlowMode::Choose);
}

#[tokio::test]
async fn choose_app_binds_the_selected_existing_app_without_prior_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_chosen", "chosen-secret", "ou_scan")),
    ]);
    let readback = super::FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("non-interactive setup must never prompt");

    let outcome = perform_choose(&paths, false, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    assert_eq!(outcome.host, HostClaimOutcome::NonInteractive);
    let cfg: crate::config::Config =
        toml::from_str(&std::fs::read_to_string(&paths.config_path).unwrap()).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_chosen");
    assert_eq!(cfg.feishu.app_secret, "chosen-secret");
}

#[tokio::test]
async fn choose_app_can_switch_a_configured_binding_to_another_app() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "old-secret");
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_other", "other-secret", "ou_scan")),
    ]);
    let readback = super::FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("non-interactive setup must never prompt");

    perform_choose(&paths, false, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    let cfg: crate::config::Config =
        toml::from_str(&std::fs::read_to_string(&paths.config_path).unwrap()).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_other");
    assert_eq!(cfg.feishu.app_secret, "other-secret");
}

#[tokio::test]
async fn choose_app_refuses_a_rotated_secret_for_the_same_configured_app() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "old-secret");
    let original = std::fs::read_to_string(&paths.config_path).unwrap();
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_old", "rotated-secret", "ou_scan")),
    ]);
    let readback = super::FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("a rotated secret must be refused before the host prompt");

    let error = perform_choose(&paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("轮换"), "{message}");
    assert!(!message.contains("更新模式"), "{message}");
    assert_eq!(std::fs::read_to_string(&paths.config_path).unwrap(), original);
}

#[tokio::test]
async fn choose_app_refuses_a_rotated_secret_for_a_whitespace_padded_configured_app_id() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, " cli_old ", "old-secret");
    let original = std::fs::read_to_string(&paths.config_path).unwrap();
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_old", "rotated-secret", "ou_scan")),
    ]);
    let readback = super::FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("a rotated secret must be refused before the host prompt");

    let error = perform_choose(&paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("轮换"), "{error}");
    assert_eq!(std::fs::read_to_string(&paths.config_path).unwrap(), original);
}

#[tokio::test]
async fn choose_app_keeps_the_same_configured_app_with_an_unchanged_secret() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "old-secret");
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_old", "old-secret", "ou_scan")),
    ]);
    let readback = super::FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("non-interactive setup must never prompt");

    perform_choose(&paths, false, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    let cfg: crate::config::Config =
        toml::from_str(&std::fs::read_to_string(&paths.config_path).unwrap()).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_old");
    assert_eq!(cfg.feishu.app_secret, "old-secret");
}

#[tokio::test]
async fn choose_app_refuses_a_malformed_config_before_device_flow() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let path = dir.path().join("cola.toml");
    let raw = "[feishu\napp_id = ???\n";
    std::fs::write(&path, raw).unwrap();
    let paths = SetupPaths::new(path.clone(), home);
    let transport = FakeTransport::new(vec![]);
    let readback = super::FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("a malformed config must not reach the host prompt");

    let error = perform_choose(&paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("cola config validate"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    assert!(transport.calls().is_empty());
}

#[tokio::test]
async fn choose_app_switching_apps_leaves_an_existing_host_for_claim_reset() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "old-secret");
    let access_path = crate::state::StateLayout::for_home(&paths.home).access_file();
    let mut access = crate::bridge::access::AccessList::load(&access_path);
    assert!(access.claim("ou_old").unwrap());
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_other", "other-secret", "ou_scan")),
    ]);
    let readback = super::FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("a claimed bot must not ask about the Host");

    let outcome = perform_choose(&paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    assert_eq!(outcome.host, HostClaimOutcome::AlreadyClaimed);
    let cfg: crate::config::Config =
        toml::from_str(&std::fs::read_to_string(&paths.config_path).unwrap()).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_other");
    assert_eq!(
        crate::bridge::access::AccessList::load_read_only(&access_path).host(),
        Some("ou_old"),
        "setup must not silently rewrite the Host; the user re-claims with `cola claim reset`"
    );
}
