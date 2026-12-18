#![cfg(test)]

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use async_trait::async_trait;
use url::Url;

mod choose;
mod cli;
mod optional;
mod preflight;

use super::config::{self, ConfigState};
use super::{
    BareDecision, HostClaimOutcome, Readiness, SetupChoice, SetupPaths, SetupPlan, SetupReadback,
    decide_bare_entry, evaluate_readiness, host_outcome_message, plan_setup_with_choice, render_readiness,
};
use crate::config::FeishuConfig;
use crate::feishu::device_flow::{
    DeviceFlow, DeviceFlowError, DeviceFlowMode, DeviceFlowTransport, FormReply, encode_addons,
};
use crate::feishu::manifest;
use crate::feishu::readback::{ApiReadError, AppInfo, AppVersionInfo, ScopeGrant};
use crate::preflight::{ConfiguredClient, PreflightReport};

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedCall {
    url: String,
    form: Vec<(String, String)>,
}

struct FakeTransport {
    calls: Mutex<Vec<RecordedCall>>,
    replies: Mutex<VecDeque<Result<FormReply, DeviceFlowError>>>,
}

impl FakeTransport {
    fn new(replies: Vec<Result<FormReply, DeviceFlowError>>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            replies: Mutex::new(VecDeque::from(replies)),
        }
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl DeviceFlowTransport for FakeTransport {
    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<FormReply, DeviceFlowError> {
        self.calls.lock().unwrap().push(RecordedCall {
            url: url.to_string(),
            form: form
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        });
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("fake transport received an unexpected request")
    }
}

fn reply(status: u16, body: impl Into<String>) -> Result<FormReply, DeviceFlowError> {
    Ok(FormReply {
        status,
        body: body.into(),
    })
}

fn begin_body(extra: &str) -> String {
    format!(
        r#"{{"device_code":"device-secret","verification_uri_complete":"https://open.feishu.cn/page/launcher?user_code=abc"{extra}}}"#
    )
}

fn success_body(client_id: &str, client_secret: &str, open_id: &str) -> String {
    format!(
        r#"{{"client_id":"{client_id}","client_secret":"{client_secret}","user_info":{{"open_id":"{open_id}","tenant_brand":"feishu"}}}}"#
    )
}

fn required_scopes() -> Vec<String> {
    manifest::required_scopes().map(str::to_string).collect()
}

fn full_app_info() -> AppInfo {
    AppInfo {
        online_version_id: Some("oav_1".to_string()),
        unaudit_version_id: None,
        scopes: required_scopes(),
        callbacks: manifest::CALLBACKS
            .iter()
            .map(|value| value.to_string())
            .collect(),
    }
}

fn version(status: i64, events: &[&str]) -> AppVersionInfo {
    version_with_bot(status, events, true)
}

fn version_without_bot(status: i64, events: &[&str]) -> AppVersionInfo {
    version_with_bot(status, events, false)
}

fn version_with_bot(status: i64, events: &[&str], bot_capability: bool) -> AppVersionInfo {
    AppVersionInfo {
        status,
        bot_capability,
        events: events.iter().map(|value| value.to_string()).collect(),
    }
}

fn all_grants() -> Vec<ScopeGrant> {
    manifest::required_scopes()
        .map(|scope| ScopeGrant {
            scope_name: scope.to_string(),
            grant_status: 1,
        })
        .collect()
}

#[derive(Clone)]
struct FakeReadback {
    info: Result<AppInfo, ApiReadError>,
    versions: HashMap<String, Result<AppVersionInfo, ApiReadError>>,
    grants: Result<Vec<ScopeGrant>, ApiReadError>,
}

impl FakeReadback {
    fn ready() -> Self {
        let mut versions = HashMap::new();
        versions.insert("oav_1".to_string(), Ok(version(1, manifest::EVENTS)));
        Self {
            info: Ok(full_app_info()),
            versions,
            grants: Ok(all_grants()),
        }
    }

    fn with_info_error(mut self, error: ApiReadError) -> Self {
        self.info = Err(error);
        self
    }
}

#[async_trait]
impl SetupReadback for FakeReadback {
    async fn app_info(&self, _creds: &FeishuConfig, _app_id: &str) -> Result<AppInfo, ApiReadError> {
        self.info.clone()
    }

    async fn app_version(
        &self,
        _creds: &FeishuConfig,
        _app_id: &str,
        version_id: &str,
    ) -> Result<AppVersionInfo, ApiReadError> {
        self.versions
            .get(version_id)
            .cloned()
            .unwrap_or_else(|| Err(ApiReadError::Parse("missing version fixture".to_string())))
    }

    async fn scope_grants(&self, _creds: &FeishuConfig) -> Result<Vec<ScopeGrant>, ApiReadError> {
        self.grants.clone()
    }
}

struct FakeProbe {
    opencode: bool,
    codex: bool,
    report: PreflightReport,
}

impl FakeProbe {
    fn ready() -> Self {
        Self {
            opencode: true,
            codex: false,
            report: PreflightReport {
                ready: true,
                active_client: Some("default".to_string()),
                clients: vec![ConfiguredClient {
                    id: "default".to_string(),
                    kind: "opencode".to_string(),
                    endpoint: "http://localhost:4096".to_string(),
                    active: true,
                }],
                checks: Vec::new(),
            },
        }
    }
}

#[async_trait]
impl super::SetupProbe for FakeProbe {
    fn command_on_path(&self, command: &str) -> bool {
        match command {
            "opencode" => self.opencode,
            "codex" => self.codex,
            _ => false,
        }
    }

    async fn run(&self, _state: &crate::status::ConfigState) -> PreflightReport {
        self.report.clone()
    }
}

async fn perform_setup(
    paths: SetupPaths,
    interactive: bool,
    transport: &dyn DeviceFlowTransport,
    readback: &dyn SetupReadback,
    confirm_host: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<crate::setup::SetupOutcome> {
    super::perform_setup(
        paths,
        interactive,
        transport,
        readback,
        confirm_host,
        &FakeProbe::ready(),
    )
    .await
}

fn query_value(url: &str, key: &str) -> Option<String> {
    Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.into_owned())
}

fn existing_config(dir: &tempfile::TempDir, app_id: &str, secret: &str) -> SetupPaths {
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config_path = dir.path().join("cola.toml");
    std::fs::write(
        &config_path,
        format!("[feishu]\napp_id = \"{app_id}\"\napp_secret = \"{secret}\"\n\n[opencode]\n"),
    )
    .unwrap();
    SetupPaths::new(config_path, home)
}

fn new_config_paths(dir: &tempfile::TempDir) -> SetupPaths {
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    SetupPaths::new(crate::state::StateLayout::for_home(&home).config_file(), home)
}

async fn plan_setup(paths: &SetupPaths, readback: &dyn SetupReadback) -> anyhow::Result<SetupPlan> {
    let mut confirm = |_prompt: &str| panic!("non-interactive planning must not prompt");
    plan_setup_with_choice(paths, readback, SetupChoice::Auto, false, false, &mut confirm).await
}

async fn plan_setup_including_optional(
    paths: &SetupPaths,
    readback: &dyn SetupReadback,
) -> anyhow::Result<SetupPlan> {
    let mut confirm = |_prompt: &str| panic!("non-interactive planning must not prompt");
    plan_setup_with_choice(paths, readback, SetupChoice::Auto, false, true, &mut confirm).await
}

fn value_list(value: &serde_json::Value, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .fold(value, |value, key| &value[*key])
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_string())
        .collect()
}

// ---- Config merge / atomic write / malformed refusal ----

#[test]
fn merge_updates_feishu_keys_preserving_tables_comments_and_formatting() {
    let original = "\
# top comment
[feishu]
app_id = \"cli_old\" # old id
app_secret = 'old-secret' # old secret

# keep this table exactly
[opencode]
model = \"opencode/x\"    # keep spacing

[bridge]
log_days = 7
";
    let merged = config::merge_credentials(Some(original), "cli_new", "new-secret");

    assert!(merged.contains("# top comment"), "{merged}");
    assert!(merged.contains("app_id = \"cli_new\" # old id"), "{merged}");
    assert!(
        merged.contains("app_secret = \"new-secret\" # old secret"),
        "{merged}"
    );
    assert!(merged.contains("# keep this table exactly"), "{merged}");
    assert!(
        merged.contains("[opencode]\nmodel = \"opencode/x\"    # keep spacing\n\n[bridge]\nlog_days = 7\n"),
        "{merged}"
    );
    assert!(!merged.contains("cli_old"), "{merged}");
    assert!(!merged.contains("old-secret"), "{merged}");
    let cfg: crate::config::Config = toml::from_str(&merged).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.feishu.app_secret, "new-secret");
    assert_eq!(cfg.bridge.log_days, 7);
}

#[test]
fn merge_inserts_missing_keys_and_appends_a_missing_feishu_table() {
    let partial = "[feishu]\napp_id = \"cli_old\"\n# keep comment\n[bridge]\nlog_days = 3\n";
    let merged = config::merge_credentials(Some(partial), "cli_new", "new-secret");
    assert!(merged.contains("app_secret = \"new-secret\""), "{merged}");
    assert!(merged.contains("# keep comment"), "{merged}");
    let cfg: crate::config::Config = toml::from_str(&merged).unwrap();
    assert_eq!(cfg.feishu.app_secret, "new-secret");
    assert_eq!(cfg.bridge.log_days, 3);

    let no_feishu = "[opencode]\nmodel = \"opencode/x\" # keep\n[bridge]\nlog_days = 2\n";
    let merged = config::merge_credentials(Some(no_feishu), "cli_new", "new-secret");
    assert!(merged.starts_with(no_feishu), "{merged}");
    assert!(
        merged.contains("[feishu]\napp_id = \"cli_new\"\napp_secret = \"new-secret\"\n"),
        "{merged}"
    );
    let cfg: crate::config::Config = toml::from_str(&merged).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.opencode.model.as_deref(), Some("opencode/x"));
}

#[cfg(unix)]
#[test]
fn write_credentials_creates_0600_via_temp_rename_and_leaves_no_temp_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);

    config::write_credentials(&paths.config_path, "cli_new", "secret-value").unwrap();

    let mode = std::fs::metadata(&paths.config_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "a new config must be 0600");
    let parent = paths.config_path.parent().unwrap();
    let names: Vec<String> = std::fs::read_dir(parent)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["cola.toml".to_string()],
        "no temp file left: {names:?}"
    );
}

#[cfg(unix)]
#[test]
fn write_credentials_updates_existing_config_atomically_with_0600_and_preserves_rest() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let path = dir.path().join("cola.toml");
    let original = "# head\n[feishu]\napp_id = \"cli_old\"\napp_secret = \"old\"\n\n[bridge]\nlog_days = 9\n";
    std::fs::write(&path, original).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    config::write_credentials(&path, "cli_new", "new-secret").unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(updated.contains("# head"), "{updated}");
    assert!(updated.contains("[bridge]\nlog_days = 9"), "{updated}");
    assert!(updated.contains("app_id = \"cli_new\""), "{updated}");
    assert!(updated.contains("app_secret = \"new-secret\""), "{updated}");
    assert!(!updated.contains("old"), "{updated}");
}

#[test]
fn malformed_config_error_never_echoes_the_app_secret() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    std::fs::write(&path, "[feishu]\napp_secret = \"super-secret-leak\"\n[bridge\n").unwrap();

    let ConfigState::Malformed(detail) = config::inspect(&path) else {
        panic!("expected a malformed diagnosis");
    };
    assert!(!detail.contains("super-secret-leak"), "{detail}");
    let error = crate::config::load(&path).unwrap_err().to_string();
    assert!(!error.contains("super-secret-leak"), "{error}");
}

#[test]
fn malformed_config_is_refused_untouched_with_a_config_validate_pointer() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let path = dir.path().join("cola.toml");
    let raw = "[feishu\napp_id = ???\n";
    std::fs::write(&path, raw).unwrap();

    assert!(matches!(config::inspect(&path), ConfigState::Malformed(_)));
    let error = config::write_credentials(&path, "cli_new", "secret").unwrap_err();
    assert!(error.to_string().contains("cola config validate"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);

    let paths = SetupPaths::new(path.clone(), home);
    let transport = FakeTransport::new(vec![]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("malformed config must not reach the host prompt");
    let error = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(perform_setup(paths, true, &transport, &readback, &mut confirm))
        .unwrap_err();
    assert!(error.to_string().contains("cola config validate"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    assert!(
        transport.calls().is_empty(),
        "no Device Flow request for malformed config"
    );
}

// ---- Auto-routing and create/update link parameters ----

#[tokio::test]
async fn setup_plans_creation_with_create_only_and_manifest_addons_for_no_valid_config() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let readback = FakeReadback::ready();

    let SetupPlan::Create(options) = plan_setup(&paths, &readback).await.unwrap() else {
        panic!("a missing config must plan creation");
    };
    assert_eq!(options.mode, DeviceFlowMode::Create);
    assert_eq!(options.addons, Some(manifest::addons_json()));
    assert!(!paths.config_path.exists(), "planning must not write config");

    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5"#))]);
    let flow = DeviceFlow::begin(&transport, options).await.unwrap();
    let url = flow.verification_url();
    assert_eq!(query_value(url, "createOnly").as_deref(), Some("true"));
    assert_eq!(query_value(url, "clientID"), None);
    assert_eq!(
        query_value(url, "addons").as_deref(),
        Some(encode_addons(&manifest::addons_json()).unwrap().as_str())
    );
}

#[tokio::test]
async fn setup_plans_update_with_client_id_and_only_the_missing_manifest_items() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "top-secret");
    let mut info = full_app_info();
    info.scopes.retain(|scope| scope != "im:chat:readonly");
    info.online_version_id = Some("oav_missing".to_string());
    info.callbacks.clear();
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_missing".to_string(), Ok(version(1, &[])))]),
        grants: Ok(all_grants()),
    };

    let SetupPlan::Update { options, .. } = plan_setup(&paths, &readback).await.unwrap() else {
        panic!("a config missing manifest items must plan an update");
    };
    assert_eq!(
        options.mode,
        DeviceFlowMode::Update {
            app_id: "cli_existing".to_string()
        }
    );
    let addons = options.addons.clone().expect("update addons");
    assert_eq!(
        value_list(&addons, &["scopes", "tenant"]),
        vec!["im:chat:readonly"],
        "optional scopes join an update only when --include-optional is passed"
    );
    assert_eq!(
        value_list(&addons, &["events", "items", "tenant"]),
        manifest::EVENTS.to_vec()
    );
    assert_eq!(
        value_list(&addons, &["callbacks", "items"]),
        manifest::CALLBACKS.to_vec()
    );

    let transport = FakeTransport::new(vec![reply(200, begin_body(r#","interval":5"#))]);
    let flow = DeviceFlow::begin(&transport, options).await.unwrap();
    let url = flow.verification_url();
    assert_eq!(query_value(url, "clientID").as_deref(), Some("cli_existing"));
    assert_eq!(query_value(url, "createOnly"), None);
    assert_eq!(
        query_value(url, "addons").as_deref(),
        Some(encode_addons(&addons).unwrap().as_str())
    );
}

#[tokio::test]
async fn setup_update_does_not_rerequest_an_event_present_only_on_the_pending_version() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "top-secret");
    let mut info = full_app_info();
    info.online_version_id = Some("oav_online".to_string());
    info.unaudit_version_id = Some("oav_pending".to_string());
    info.callbacks.clear();
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([
            ("oav_online".to_string(), Ok(version(1, &[]))),
            ("oav_pending".to_string(), Ok(version(3, manifest::EVENTS))),
        ]),
        grants: Ok(all_grants()),
    };

    let SetupPlan::Update { options, .. } = plan_setup(&paths, &readback).await.unwrap() else {
        panic!("a missing callback must plan an update");
    };
    let addons = options.addons.expect("update addons");
    assert!(
        value_list(&addons, &["events", "items", "tenant"]).is_empty(),
        "an event already present on the pending version is not re-requested"
    );
    assert_eq!(
        value_list(&addons, &["callbacks", "items"]),
        manifest::CALLBACKS.to_vec()
    );
}

#[tokio::test]
async fn setup_does_not_re_add_an_optional_scope_the_app_already_has() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "top-secret");
    let mut info = full_app_info();
    info.scopes.push(manifest::INSTANT_REMINDER_SCOPE.to_string());
    info.scopes.retain(|scope| scope != "im:chat:readonly");
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_1".to_string(), Ok(version(1, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    };

    let SetupPlan::Update { options, .. } = plan_setup(&paths, &readback).await.unwrap() else {
        panic!("a config missing a required scope must plan an update");
    };
    let addons = options.addons.expect("update addons");
    assert_eq!(
        value_list(&addons, &["scopes", "tenant"]),
        vec!["im:chat:readonly"],
        "an already-present optional scope is not re-added"
    );
}

#[tokio::test]
async fn setup_reports_ready_without_device_flow_when_required_items_are_present() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_ready", "secret");
    let readback = FakeReadback::ready();

    let SetupPlan::Ready {
        app_id,
        readiness,
        optional_missing,
    } = plan_setup(&paths, &readback).await.unwrap()
    else {
        panic!("a complete app must report ready");
    };
    assert_eq!(app_id, "cli_ready");
    assert_eq!(readiness, Readiness::Ready);
    assert_eq!(
        optional_missing,
        vec![manifest::INSTANT_REMINDER_SCOPE],
        "the optional-only gap is surfaced without blocking readiness"
    );
}

#[tokio::test]
async fn setup_reports_incomplete_with_console_guidance_when_version_lacks_bot_capability() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_no_bot", "secret");
    let readback = FakeReadback {
        info: Ok(full_app_info()),
        versions: HashMap::from([("oav_1".to_string(), Ok(version_without_bot(1, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    };

    let SetupPlan::Ready { readiness, .. } = plan_setup(&paths, &readback).await.unwrap() else {
        panic!("all manifest items are present; readiness is reported, not re-created");
    };
    assert!(matches!(readiness, Readiness::Incomplete { .. }), "{readiness:?}");
    assert!(readiness.is_failure(), "missing bot capability is a failure");
    let text = render_readiness(&readiness, "cli_no_bot");
    assert!(!text.contains("已就绪"), "{text}");
    assert!(text.contains("机器人"), "{text}");
    assert!(text.contains("开发者后台"), "console guidance: {text}");
    assert!(
        text.contains("https://open.feishu.cn/app/cli_no_bot/auth"),
        "console deep link: {text}"
    );
}

#[tokio::test]
async fn setup_reports_pending_admin_approval_as_pending_not_failure() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_pending", "secret");
    let mut info = full_app_info();
    info.online_version_id = None;
    info.unaudit_version_id = Some("oav_review".to_string());
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_review".to_string(), Ok(version(3, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    };

    let SetupPlan::Ready { readiness, .. } = plan_setup(&paths, &readback).await.unwrap() else {
        panic!("configured items are present; readiness is reported, not re-created");
    };
    assert!(
        matches!(readiness, Readiness::PendingApproval { .. }),
        "{readiness:?}"
    );
    assert!(!readiness.is_failure(), "pending approval must not be a failure");
    let text = render_readiness(&readiness, "cli_pending");
    assert!(text.contains("待审批"), "{text}");
    assert!(!text.contains("❌"), "{text}");
}

#[tokio::test]
async fn setup_requests_only_the_known_missing_self_manage_scope_without_readback() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "secret");
    let readback = FakeReadback::ready().with_info_error(ApiReadError::MissingSelfManage {
        code: 99991672,
        message: "no permission".to_string(),
    });

    let SetupPlan::Update { options, .. } = plan_setup(&paths, &readback).await.unwrap() else {
        panic!("a missing self-read permission still needs an update link");
    };
    let addons = options.addons.as_ref().expect("update addons");
    assert_eq!(
        value_list(addons, &["scopes", "tenant"]),
        vec![manifest::SELF_MANAGE_SCOPE]
    );
    assert!(value_list(addons, &["events", "items", "tenant"]).is_empty());
    assert!(value_list(addons, &["callbacks", "items"]).is_empty());
    assert_ne!(
        options.addons,
        Some(manifest::addons_json()),
        "unreadable state must not request the full manifest"
    );
}

#[tokio::test]
async fn setup_refuses_update_when_app_readback_is_unavailable_for_other_reasons() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "secret");
    let readback = FakeReadback::ready().with_info_error(ApiReadError::Transport("boom".to_string()));

    let error = plan_setup(&paths, &readback).await.unwrap_err();

    assert!(error.to_string().contains("cli_old"), "{error}");
    assert!(error.to_string().contains("cola doctor"), "{error}");
}

#[tokio::test]
async fn setup_does_not_fabricate_events_when_version_readback_fails() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "secret");
    let mut info = full_app_info();
    info.scopes.retain(|scope| scope != "im:chat:readonly");
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([(
            "oav_1".to_string(),
            Err(ApiReadError::MissingSelfManage {
                code: 99991672,
                message: "no permission".to_string(),
            }),
        )]),
        grants: Ok(all_grants()),
    };

    let SetupPlan::Update { options, .. } = plan_setup(&paths, &readback).await.unwrap() else {
        panic!("known missing scopes still produce an incremental update");
    };
    let addons = options.addons.as_ref().expect("update addons");
    assert!(
        value_list(addons, &["scopes", "tenant"]).contains(&"im:chat:readonly".to_string()),
        "{addons}"
    );
    assert!(
        value_list(addons, &["events", "items", "tenant"]).is_empty(),
        "an unreadable version must not fabricate missing events: {addons}"
    );
    assert!(value_list(addons, &["callbacks", "items"]).is_empty(), "{addons}");
}

#[tokio::test]
async fn setup_refuses_ready_when_version_readback_fails_with_nothing_else_missing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "secret");
    let readback = FakeReadback {
        info: Ok(full_app_info()),
        versions: HashMap::from([(
            "oav_1".to_string(),
            Err(ApiReadError::Transport("boom".to_string())),
        )]),
        grants: Ok(all_grants()),
    };

    let error = plan_setup(&paths, &readback).await.unwrap_err();

    assert!(error.to_string().contains("事件订阅"), "{error}");
    assert!(error.to_string().contains("cola doctor"), "{error}");
}

// ---- TTY / non-TTY entry and setup behavior ----

#[test]
fn terminal_qr_renders_a_block_image_for_a_verification_url() {
    let url = "https://open.feishu.cn/page/launcher?user_code=abc&addons=xyz";
    let qr = super::render_terminal_qr(url).unwrap();
    assert!(qr.lines().count() > 4, "a QR block spans many rows: {qr}");
    assert!(
        qr.contains(['█', '▀', '▄']),
        "the terminal renderer draws block pixels: {qr}"
    );
}

#[test]
fn verification_display_shows_the_qr_only_on_an_interactive_terminal() {
    let url = "https://open.feishu.cn/page/launcher?user_code=abc";

    let interactive = super::verification_display(url, true);
    assert!(interactive.contains(url), "{interactive}");
    assert!(
        interactive.contains(['█', '▀', '▄']),
        "a TTY display draws the QR block: {interactive}"
    );

    let piped = super::verification_display(url, false);
    assert!(piped.contains(url), "{piped}");
    assert!(
        !piped.contains(['█', '▀', '▄']),
        "a non-TTY display must not draw a QR block: {piped}"
    );
}

#[test]
fn an_unrenderable_verification_url_still_prints_the_link() {
    let url = format!("https://open.feishu.cn/page/launcher?addons={}", "a".repeat(4000));
    let display = super::verification_display(&url, true);
    assert!(display.contains(&url), "the link remains: {display}");
    assert!(
        display.contains("无法生成二维码"),
        "the QR failure is a warning, not a setup failure: {display}"
    );
}

#[test]
fn bare_entry_fails_fast_without_a_tty_and_enters_setup_on_a_tty() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    assert_eq!(
        decide_bare_entry(None, &cwd, &home, false),
        BareDecision::FailFast
    );
    let expected_path = crate::state::StateLayout::for_home(&home).config_file();
    assert_eq!(
        decide_bare_entry(None, &cwd, &home, true),
        BareDecision::EnterSetup(SetupPaths::new(expected_path, home.clone()))
    );
}

#[test]
fn bare_entry_refuses_malformed_and_accepts_a_valid_config() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("cwd");
    let home = dir.path().join("home");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let path = cwd.join("cola.toml");
    std::fs::write(&path, "[feishu]\napp_id = \"cli_1\"\napp_secret = \"s\"\n").unwrap();
    assert_eq!(
        decide_bare_entry(None, &cwd, &home, false),
        BareDecision::Ready(path.clone())
    );

    let malformed = "[feishu\n";
    std::fs::write(&path, malformed).unwrap();
    assert!(matches!(
        decide_bare_entry(None, &cwd, &home, true),
        BareDecision::RefuseMalformed { .. }
    ));

    std::fs::write(cwd.join("cola.toml"), "[opencode]\nmodel = \"opencode/x\"\n").unwrap();
    assert_eq!(
        decide_bare_entry(None, &cwd, &home, false),
        BareDecision::FailFast
    );
    assert!(matches!(
        decide_bare_entry(None, &cwd, &home, true),
        BareDecision::EnterSetup(_)
    ));
}

#[tokio::test]
async fn non_interactive_setup_writes_config_without_asking_or_claiming_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("non-interactive setup must never prompt");

    let outcome = perform_setup(paths.clone(), false, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    assert_eq!(outcome.host, HostClaimOutcome::NonInteractive);
    assert_eq!(outcome.readiness, Some(Readiness::Ready));
    let content = std::fs::read_to_string(&paths.config_path).unwrap();
    let cfg: crate::config::Config = toml::from_str(&content).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.feishu.app_secret, "secret-new");
    let access = crate::bridge::access::AccessList::load_read_only(
        &crate::state::StateLayout::for_home(&paths.home).access_file(),
    );
    assert!(
        !access.is_claimed(),
        "non-interactive setup must not claim a host"
    );
    assert!(host_outcome_message(&outcome.host).contains("/claim"));
    let calls = transport.calls();
    assert_eq!(calls.len(), 2, "begin then poll");
    assert_eq!(
        calls[1].form[1],
        ("device_code".to_string(), "device-secret".to_string())
    );
}

#[tokio::test]
async fn interactive_setup_claims_the_scanner_only_on_explicit_yes() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let prompts = std::cell::RefCell::new(Vec::new());
    let mut confirm = |prompt: &str| {
        prompts.borrow_mut().push(prompt.to_string());
        Ok(true)
    };

    let outcome = perform_setup(paths.clone(), true, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    assert_eq!(outcome.host, HostClaimOutcome::Claimed("ou_scan".to_string()));
    let prompts = prompts.into_inner();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("ou_scan"), "{prompts:?}");
    let access = crate::bridge::access::AccessList::load_read_only(
        &crate::state::StateLayout::for_home(&paths.home).access_file(),
    );
    assert_eq!(access.host(), Some("ou_scan"));
}

#[tokio::test]
async fn interactive_setup_retires_a_running_daemons_claim_code() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let access_path = crate::state::StateLayout::for_home(&paths.home).access_file();
    let mut running_daemon = crate::bridge::access::Access::new(access_path.clone());
    let stale_code = running_daemon
        .claim_code()
        .expect("an unclaimed daemon has a claim code")
        .to_string();
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| Ok(true);

    let outcome = perform_setup(paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    assert_eq!(outcome.host, HostClaimOutcome::Claimed("ou_scan".to_string()));
    let claim_text = format!("/claim {stale_code}");
    assert_eq!(
        running_daemon.decide(Some("ou_intruder"), true, &claim_text),
        crate::bridge::access::Decision::AlreadyClaimed,
        "the old claim code must not be accepted after setup claimed a Host"
    );
    assert!(
        !running_daemon.claim("ou_intruder").unwrap(),
        "a stale daemon must not overwrite the confirmed Host"
    );
    assert_eq!(
        running_daemon.decide(Some("ou_scan"), true, "hi"),
        crate::bridge::access::Decision::Allow,
        "the running daemon must immediately honor the confirmed Host"
    );
    assert_eq!(
        crate::bridge::access::AccessList::load_read_only(&access_path).host(),
        Some("ou_scan")
    );
}

#[tokio::test]
async fn interactive_setup_decline_leaves_host_unchanged_and_shows_claim_guidance() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| Ok(false);

    let outcome = perform_setup(paths.clone(), true, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    assert_eq!(outcome.host, HostClaimOutcome::Declined);
    let access_path = crate::state::StateLayout::for_home(&paths.home).access_file();
    assert!(!access_path.exists(), "declining writes no Access List");
    let guidance = host_outcome_message(&outcome.host);
    assert!(guidance.contains("/claim"), "{guidance}");
}

#[tokio::test]
async fn already_claimed_bot_keeps_its_existing_host_without_prompting() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let access_path = crate::state::StateLayout::for_home(&paths.home).access_file();
    let mut existing = crate::bridge::access::AccessList::load(&access_path);
    assert!(existing.claim("ou_old").unwrap());
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("a claimed bot must not ask about the Host");

    let outcome = perform_setup(paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    assert_eq!(outcome.host, HostClaimOutcome::AlreadyClaimed);
    let access = crate::bridge::access::AccessList::load_read_only(&access_path);
    assert_eq!(access.host(), Some("ou_old"));
}

#[tokio::test]
async fn failed_setup_writes_neither_config_nor_host() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "original-secret");
    let original = std::fs::read_to_string(&paths.config_path).unwrap();
    let mut info = full_app_info();
    info.scopes.retain(|scope| scope != "im:chat:readonly");
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_1".to_string(), Ok(version(1, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    };
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(400, r#"{"error":"access_denied","error_description":"denied"}"#),
    ]);
    let mut confirm = |prompt: &str| {
        assert!(prompt.contains("cli_existing"), "{prompt}");
        Ok(false)
    };

    let error = perform_setup(paths.clone(), true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    assert!(matches!(
        error.downcast_ref::<DeviceFlowError>(),
        Some(DeviceFlowError::AccessDenied { .. })
    ));
    assert_eq!(std::fs::read_to_string(&paths.config_path).unwrap(), original);
    let access_path = crate::state::StateLayout::for_home(&paths.home).access_file();
    assert!(
        !access_path.exists(),
        "a failed binding never writes the Access List"
    );
}

#[tokio::test]
async fn post_bind_readback_reports_pending_approval_as_pending_not_failure() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let mut info = full_app_info();
    info.online_version_id = None;
    info.unaudit_version_id = Some("oav_review".to_string());
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_review".to_string(), Ok(version(3, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    };
    let mut confirm = |_prompt: &str| Ok(false);

    let outcome = perform_setup(paths.clone(), true, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    let readiness = outcome.readiness.expect("readback readiness");
    assert!(
        matches!(readiness, Readiness::PendingApproval { .. }),
        "{readiness:?}"
    );
    assert!(!readiness.is_failure());
    let text = render_readiness(&readiness, "cli_new");
    assert!(text.contains("待审批"), "{text}");
    assert!(paths.config_path.exists(), "credentials stay persisted");
    assert!(!text.contains("secret-new"), "{text}");
}

#[tokio::test]
async fn setup_output_and_outcome_never_carry_the_app_secret() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "super-secret-value", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| Ok(false);

    let outcome = perform_setup(paths, false, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    let debug = format!("{outcome:?}");
    assert!(!debug.contains("super-secret-value"), "{debug}");
    assert!(!render_readiness(&outcome.readiness.unwrap(), "cli_new").contains("super-secret-value"));
}

#[test]
fn readiness_fails_ungranted_scopes_without_a_pending_review_version() {
    let mut info = full_app_info();
    info.scopes.retain(|scope| scope != "im:chat:readonly");
    let snapshot = super::AppSnapshot {
        info,
        online_version: Some(version(1, manifest::EVENTS)),
        unaudit_version: None,
        grants: all_grants(),
    };
    let readiness = evaluate_readiness(&snapshot, "cli_test");
    assert!(matches!(readiness, Readiness::Incomplete { .. }), "{readiness:?}");
    let text = render_readiness(&readiness, "cli_test");
    assert!(text.contains("im:chat:readonly"), "{text}");

    let mut ungranted = all_grants();
    for grant in &mut ungranted {
        if grant.scope_name == "im:chat:readonly" {
            grant.grant_status = 2;
        }
    }
    let snapshot = super::AppSnapshot {
        info: full_app_info(),
        online_version: Some(version(1, manifest::EVENTS)),
        unaudit_version: None,
        grants: ungranted,
    };
    let readiness = evaluate_readiness(&snapshot, "cli_test");
    assert!(matches!(readiness, Readiness::Incomplete { .. }), "{readiness:?}");
    assert!(readiness.is_failure(), "{readiness:?}");
    let text = render_readiness(&readiness, "cli_test");
    assert!(text.contains("im:chat:readonly"), "{text}");
    assert!(text.contains("grant_status != 1"), "{text}");
    assert!(
        text.contains("https://open.feishu.cn/app/cli_test/auth"),
        "ungranted scope row carries the console deep link: {text}"
    );
    assert!(!text.contains("待审批"), "{text}");
}

#[test]
fn readiness_keeps_ungranted_scopes_pending_when_a_review_version_is_pending() {
    let mut grants = all_grants();
    for grant in &mut grants {
        if grant.scope_name == "im:chat:readonly" {
            grant.grant_status = 2;
        }
    }
    let mut info = full_app_info();
    info.online_version_id = Some("oav_online".to_string());
    info.unaudit_version_id = Some("oav_review".to_string());
    let snapshot = super::AppSnapshot {
        info,
        online_version: Some(version(1, manifest::EVENTS)),
        unaudit_version: Some(version(3, manifest::EVENTS)),
        grants,
    };
    let readiness = evaluate_readiness(&snapshot, "cli_test");
    assert!(
        matches!(readiness, Readiness::PendingApproval { .. }),
        "{readiness:?}"
    );
    assert!(!readiness.is_failure());
    let text = render_readiness(&readiness, "cli_test");
    assert!(text.contains("待审批"), "{text}");
}

#[tokio::test]
async fn setup_refuses_no_review_ungranted_scopes_at_exit() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_ready", "secret");
    let original = std::fs::read_to_string(&paths.config_path).unwrap();
    let mut grants = all_grants();
    for grant in &mut grants {
        if grant.scope_name == "im:chat:readonly" {
            grant.grant_status = 2;
        }
    }
    let readback = FakeReadback {
        info: Ok(full_app_info()),
        versions: HashMap::from([("oav_1".to_string(), Ok(version(1, manifest::EVENTS)))]),
        grants: Ok(grants),
    };
    let transport = FakeTransport::new(vec![]);
    let mut confirm = |_prompt: &str| panic!("ungranted readiness refusal must not prompt");

    let outcome = perform_setup(paths.clone(), false, &transport, &readback, &mut confirm)
        .await
        .unwrap();
    let readiness = outcome.readiness.clone().expect("readiness");
    assert!(matches!(readiness, Readiness::Incomplete { .. }), "{readiness:?}");
    assert!(readiness.is_failure());
    let text = render_readiness(&readiness, "cli_ready");
    assert!(text.contains("im:chat:readonly"), "{text}");
    assert!(
        text.contains("https://open.feishu.cn/app/cli_ready/auth"),
        "setup output names the console deep link: {text}"
    );
    let error = super::require_ready_or_report(outcome).unwrap_err();
    assert!(error.to_string().contains("cola doctor"), "{error}");
    assert_eq!(std::fs::read_to_string(&paths.config_path).unwrap(), original);
}

#[test]
fn setup_paths_keep_the_home_layout_for_new_configs() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    assert_eq!(paths.config_path, dir.path().join("home").join(".cola/cola.toml"));
}

#[test]
fn write_credentials_updates_a_quoted_feishu_section_header_without_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original =
        "# keep\n[\"feishu\"]\napp_id = \"cli_old\"\napp_secret = \"old-secret\"\n\n[bridge]\nlog_days = 4\n";
    std::fs::write(&path, original).unwrap();

    config::write_credentials(&path, "cli_new", "new-secret").unwrap();

    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(updated.contains("[\"feishu\"]"), "{updated}");
    assert!(
        !updated.contains("\n[feishu]\n"),
        "no second table was added: {updated}"
    );
    assert!(updated.contains("# keep"), "{updated}");
    assert!(updated.contains("[bridge]\nlog_days = 4"), "{updated}");
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.feishu.app_secret, "new-secret");
}

#[test]
fn write_credentials_updates_an_escaped_quoted_feishu_section_header_without_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = "# keep\n[\"fe\\u0069shu\"]\napp_id = \"cli_old\"\napp_secret = \"old-secret\"\n";
    std::fs::write(&path, original).unwrap();

    config::write_credentials(&path, "cli_new", "new-secret").unwrap();

    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(updated.contains("# keep"), "{updated}");
    assert!(
        !updated.contains("\n[feishu]\n"),
        "no duplicate table was added: {updated}"
    );
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.feishu.app_secret, "new-secret");
}

#[test]
fn write_credentials_updates_and_completes_top_level_dotted_feishu_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = "feishu.app_id = \"cli_old\"\nfeishu.app_secret = \"old-secret\"\n# keep\n[opencode]\nmodel = \"opencode/x\"\n";
    std::fs::write(&path, original).unwrap();

    config::write_credentials(&path, "cli_new", "new-secret").unwrap();
    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(
        !updated.contains("[feishu]"),
        "no duplicate [feishu] table: {updated}"
    );
    assert!(updated.contains("feishu.app_id = \"cli_new\""), "{updated}");
    assert!(
        updated.contains("feishu.app_secret = \"new-secret\""),
        "{updated}"
    );
    assert!(updated.contains("# keep"), "{updated}");
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.feishu.app_secret, "new-secret");
    assert_eq!(cfg.opencode.model.as_deref(), Some("opencode/x"));

    let partial = dir.path().join("partial.toml");
    std::fs::write(&partial, "feishu.app_id = \"cli_old\"\n[bridge]\nlog_days = 6\n").unwrap();
    config::write_credentials(&partial, "cli_new", "new-secret").unwrap();
    let updated = std::fs::read_to_string(&partial).unwrap();
    assert!(!updated.contains("[feishu]"), "{updated}");
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.feishu.app_secret, "new-secret");
    assert_eq!(cfg.bridge.log_days, 6);
}

#[test]
fn write_credentials_replaces_multiline_string_values_without_orphaning_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = "[feishu]\napp_id = \"\"\"\ncli_old\"\"\" # keep id\napp_secret = '''\nold-secret'''\n\n# keep\n[bridge]\nlog_days = 5\n";
    std::fs::write(&path, original).unwrap();

    config::write_credentials(&path, "cli_new", "new-secret").unwrap();

    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(updated.contains("# keep id"), "{updated}");
    assert!(updated.contains("# keep"), "{updated}");
    assert!(updated.contains("[bridge]\nlog_days = 5"), "{updated}");
    assert!(!updated.contains("cli_old"), "{updated}");
    assert!(!updated.contains("old-secret"), "{updated}");
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.feishu.app_secret, "new-secret");
}

#[test]
fn write_credentials_updates_complete_inline_feishu_table_preserving_other_fields_and_comments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let original = "# head\nfeishu = { app_id = \"cli_old\", app_secret = \"old-secret\", note = \"keep me\" } # inline\n\n[bridge]\nlog_days = 7\n";
    std::fs::write(&path, original).unwrap();

    config::write_credentials(&path, "cli_new", "new-secret").unwrap();

    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(updated.contains("# head"), "{updated}");
    assert!(updated.contains("# inline"), "{updated}");
    assert!(updated.contains("note = \"keep me\""), "{updated}");
    assert!(updated.contains("[bridge]\nlog_days = 7"), "{updated}");
    assert!(!updated.contains("cli_old"), "{updated}");
    assert!(!updated.contains("old-secret"), "{updated}");
    assert!(!updated.contains("\n[feishu]\n"), "{updated}");
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_new");
    assert_eq!(cfg.feishu.app_secret, "new-secret");
    assert_eq!(cfg.bridge.log_days, 7);
}

#[test]
fn write_credentials_adds_missing_keys_to_inline_feishu_table() {
    let dir = tempfile::tempdir().unwrap();
    let cases = [
        (
            "missing-secret.toml",
            "feishu = { app_id = \"cli_old\" } # keep\n\n[bridge]\nlog_days = 3\n",
        ),
        (
            "missing-id.toml",
            "# keep\nfeishu = { app_secret = \"old-secret\", extra = true }\n",
        ),
        ("empty.toml", "feishu = {}\n"),
    ];
    for (name, original) in cases {
        let path = dir.path().join(name);
        std::fs::write(&path, original).unwrap();
        config::write_credentials(&path, "cli_new", "new-secret").unwrap();
        let updated = std::fs::read_to_string(&path).unwrap();
        let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
        assert_eq!(cfg.feishu.app_id, "cli_new", "{name}: {updated}");
        assert_eq!(cfg.feishu.app_secret, "new-secret", "{name}: {updated}");
    }
    let missing_secret = std::fs::read_to_string(dir.path().join("missing-secret.toml")).unwrap();
    assert!(missing_secret.contains("# keep"), "{missing_secret}");
    assert!(
        missing_secret.contains("[bridge]\nlog_days = 3"),
        "{missing_secret}"
    );
    let missing_id = std::fs::read_to_string(dir.path().join("missing-id.toml")).unwrap();
    assert!(missing_id.contains("# keep"), "{missing_id}");
    assert!(missing_id.contains("extra = true"), "{missing_id}");
}

#[tokio::test]
async fn setup_refuses_a_parseable_invalid_config_without_calling_device_flow() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let path = dir.path().join("cola.toml");
    let raw = "[feishu]\napp_id = 123\napp_secret = \"s\"\n";
    std::fs::write(&path, raw).unwrap();

    let paths = SetupPaths::new(path.clone(), home);
    let transport = FakeTransport::new(vec![]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("an invalid config must not reach the host prompt");
    let error = perform_setup(paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();
    let message = error.to_string();
    assert!(!message.contains("无法解析"), "{message}");
    assert!(message.contains("无效"), "{message}");
    assert!(message.contains("cola config validate"), "{message}");
    assert!(message.contains("未改写该文件"), "{message}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
    assert!(transport.calls().is_empty());
}

#[tokio::test]
async fn setup_update_with_inline_table_config_persists_credentials_without_dead_end() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let path = dir.path().join("cola.toml");
    let original = "# head\nfeishu = { app_id = \"cli_existing\", app_secret = \"stable-secret\", note = \"keep\" }\n\n[bridge]\nlog_days = 5\n";
    std::fs::write(&path, original).unwrap();
    let mut info = full_app_info();
    info.scopes.retain(|scope| scope != "im:chat:readonly");
    info.online_version_id = Some("oav_missing".to_string());
    let readback = FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_missing".to_string(), Ok(version(1, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    };
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_existing", "stable-secret", "ou_scan")),
    ]);
    let mut confirm = |_prompt: &str| panic!("non-interactive setup must never prompt");

    let outcome = perform_setup(
        SetupPaths::new(path.clone(), home),
        false,
        &transport,
        &readback,
        &mut confirm,
    )
    .await
    .unwrap();

    assert_eq!(outcome.config_path, path);
    assert_eq!(transport.calls().len(), 2, "begin then poll");
    let updated = std::fs::read_to_string(&path).unwrap();
    assert!(updated.contains("# head"), "{updated}");
    assert!(updated.contains("note = \"keep\""), "{updated}");
    assert!(updated.contains("[bridge]\nlog_days = 5"), "{updated}");
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_existing");
    assert_eq!(cfg.feishu.app_secret, "stable-secret");
}

#[tokio::test]
async fn setup_refuses_ready_when_snapshot_readback_fails_and_leaves_config_and_host_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_old", "secret");
    let original_config = std::fs::read_to_string(&paths.config_path).unwrap();
    let access_path = crate::state::StateLayout::for_home(&paths.home).access_file();
    let mut access = crate::bridge::access::AccessList::load(&access_path);
    assert!(access.claim("ou_old").unwrap());
    let mut readback = FakeReadback::ready();
    readback.grants = Err(ApiReadError::Transport("grants timeout".to_string()));
    let transport = FakeTransport::new(vec![]);
    let mut prompts = Vec::new();
    let mut confirm = |prompt: &str| {
        prompts.push(prompt.to_string());
        Ok(false)
    };

    let error = perform_setup(paths.clone(), true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    assert!(error.to_string().contains("cola doctor"), "{error}");
    assert!(error.to_string().contains("完整状态"), "{error}");
    assert!(
        transport.calls().is_empty(),
        "no Device Flow request on snapshot refusal"
    );
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(prompts[0].contains("cli_old"), "{prompts:?}");
    assert_eq!(
        std::fs::read_to_string(&paths.config_path).unwrap(),
        original_config,
        "config must be untouched"
    );
    let access = crate::bridge::access::AccessList::load_read_only(&access_path);
    assert_eq!(access.host(), Some("ou_old"), "host must be untouched");
}

fn update_readback() -> FakeReadback {
    let mut info = full_app_info();
    info.scopes.retain(|scope| scope != "im:chat:readonly");
    info.online_version_id = Some("oav_missing".to_string());
    FakeReadback {
        info: Ok(info),
        versions: HashMap::from([("oav_missing".to_string(), Ok(version(1, manifest::EVENTS)))]),
        grants: Ok(all_grants()),
    }
}

#[tokio::test]
async fn setup_update_accepts_an_unchanged_secret_and_writes_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "stable-secret");
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_existing", "stable-secret", "ou_scan")),
    ]);
    let readback = update_readback();
    let mut confirm = |_prompt: &str| panic!("non-interactive update must not prompt");

    let outcome = perform_setup(paths.clone(), false, &transport, &readback, &mut confirm)
        .await
        .unwrap();

    assert_eq!(outcome.config_path, paths.config_path);
    assert_eq!(transport.calls().len(), 2, "begin then poll");
    let updated = std::fs::read_to_string(&paths.config_path).unwrap();
    let cfg: crate::config::Config = toml::from_str(&updated).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_existing");
    assert_eq!(cfg.feishu.app_secret, "stable-secret");
}

#[tokio::test]
async fn setup_update_refuses_a_rotated_secret_without_mutating_config_or_host() {
    let dir = tempfile::tempdir().unwrap();
    let paths = existing_config(&dir, "cli_existing", "original-secret");
    let original = std::fs::read_to_string(&paths.config_path).unwrap();
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_existing", "rotated-secret", "ou_scan")),
    ]);
    let readback = update_readback();
    let mut confirm = |prompt: &str| {
        assert!(prompt.contains("cli_existing"), "{prompt}");
        Ok(false)
    };

    let error = perform_setup(paths.clone(), true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("轮换"), "{message}");
    assert!(message.contains("client_secret"), "{message}");
    assert!(message.contains("未改写"), "{message}");
    assert!(!message.contains("original-secret"), "{message}");
    assert!(!message.contains("rotated-secret"), "{message}");
    assert_eq!(transport.calls().len(), 2, "begin then poll");
    assert_eq!(
        std::fs::read_to_string(&paths.config_path).unwrap(),
        original,
        "a rotated secret must leave the config byte-identical"
    );
    let access_path = crate::state::StateLayout::for_home(&paths.home).access_file();
    assert!(
        !access_path.exists(),
        "a rotated secret must not write a Host Claim"
    );
}

#[test]
fn setup_claim_anchors_a_relative_access_file_at_the_config_dir() {
    use crate::feishu::device_flow::UserInfo;

    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir.path().join("config");
    let daemon_cwd = dir.path().join("daemon");
    let cli_cwd = dir.path().join("cli");
    for cwd in [&config_dir, &daemon_cwd, &cli_cwd] {
        std::fs::create_dir_all(cwd.join("state")).unwrap();
    }
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let config_path = config_dir.join("shared-cola.toml");
    std::fs::write(
        &config_path,
        "[feishu]\napp_id = \"cli_existing\"\napp_secret = \"s\"\n[bridge]\naccess_file = \"state/access.json\"\n",
    )
    .unwrap();
    let paths = SetupPaths::new(config_path, home);
    let configured = config::access_file_path(&paths.config_path, &paths.home);
    let config_access = std::fs::canonicalize(&config_dir)
        .unwrap()
        .join("state/access.json");
    assert_eq!(configured, config_access);
    assert!(configured.is_absolute());

    let daemon_access = daemon_cwd.join("state/access.json");
    let cli_access = cli_cwd.join("state/access.json");
    let mut daemon_list = crate::bridge::access::AccessList::load(&daemon_access);
    assert!(daemon_list.claim("ou_daemon").unwrap());
    let mut cli_list = crate::bridge::access::AccessList::load(&cli_access);
    assert!(cli_list.claim("ou_cli").unwrap());

    let scanner = UserInfo {
        open_id: Some("ou_scan".to_string()),
        tenant_brand: Some("feishu".to_string()),
    };
    let mut confirm = |_prompt: &str| Ok(true);
    let plan = super::plan_host_claim(&paths, &configured, Some(&scanner), true, &mut confirm).unwrap();
    let outcome = super::apply_host_claim(&configured, plan).unwrap();

    assert_eq!(outcome, HostClaimOutcome::Claimed("ou_scan".to_string()));
    let config_list = crate::bridge::access::AccessList::load_read_only(&configured);
    assert_eq!(config_list.host(), Some("ou_scan"));
    let daemon_list = crate::bridge::access::AccessList::load_read_only(&daemon_access);
    assert_eq!(
        daemon_list.host(),
        Some("ou_daemon"),
        "the daemon-cwd Access List must stay untouched"
    );
    let cli_list = crate::bridge::access::AccessList::load_read_only(&cli_access);
    assert_eq!(
        cli_list.host(),
        Some("ou_cli"),
        "the CLI-cwd Access List must stay untouched"
    );
}

#[tokio::test]
async fn failed_host_persist_restores_the_existing_config_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let blocker = dir.path().join("not-a-dir");
    std::fs::write(&blocker, "x").unwrap();
    let access_file = blocker.join("access.json");
    let access_file_toml = access_file.to_string_lossy().replace('\\', "\\\\");
    let config_path = dir.path().join("cola.toml");
    let original = format!(
        "# keep\n[feishu]\napp_id = \"cli_existing\"\napp_secret = \"stable-secret\"\n\n[bridge]\naccess_file = \"{access_file_toml}\"\nlog_days = 5\n"
    );
    std::fs::write(&config_path, &original).unwrap();
    let paths = SetupPaths::new(config_path.clone(), home);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_existing", "stable-secret", "ou_scan")),
    ]);
    let readback = update_readback();
    let mut confirm = |prompt: &str| {
        if prompt.contains("cli_existing") {
            return Ok(false);
        }
        assert!(prompt.contains("ou_scan"), "{prompt}");
        Ok(true)
    };

    let error = perform_setup(paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("未能持久化机主认领"), "{message}");
    assert!(message.contains("已回滚配置改动"), "{message}");
    assert!(!message.contains("stable-secret"), "{message}");
    assert_eq!(
        std::fs::read_to_string(&config_path).unwrap(),
        original,
        "config must be restored byte-for-byte"
    );
    assert!(!access_file.exists(), "no Host file was created");
    assert_eq!(std::fs::read_to_string(&blocker).unwrap(), "x");
}

#[tokio::test]
async fn failed_host_persist_removes_a_newly_created_config() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let access_path = crate::state::StateLayout::for_home(&home).access_file();
    std::fs::create_dir_all(&access_path).unwrap();
    let config_path = dir.path().join("cola.toml");
    let paths = SetupPaths::new(config_path.clone(), home);
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| Ok(true);

    let error = perform_setup(paths, true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("未能持久化机主认领"), "{message}");
    assert!(message.contains("已回滚配置改动"), "{message}");
    assert!(!config_path.exists(), "a newly created config must be removed");
    assert!(access_path.is_dir(), "the Host path stays untouched");
}

#[test]
fn write_if_source_unchanged_refuses_a_concurrently_edited_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let source = "[feishu]\napp_id = \"cli_old\"\napp_secret = \"old-secret\"\n";
    std::fs::write(&path, source).unwrap();
    let external = "[feishu]\napp_id = \"cli_old\"\napp_secret = \"old-secret\"\n# external edit\n";
    std::fs::write(&path, external).unwrap();

    let wrote = config::write_if_source_unchanged(
        &path,
        Some(source),
        b"[feishu]\napp_id = \"cli_new\"\napp_secret = \"new-secret\"\n",
    )
    .unwrap();

    assert!(!wrote, "a changed source must not be overwritten");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), external);
}

#[test]
fn failed_restore_keeps_the_displaced_config() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("cola.toml");
    std::fs::create_dir(&target).unwrap();
    let mut displaced_file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    displaced_file.write_all(b"concurrent edit").unwrap();
    let mut displaced = displaced_file.into_temp_path();

    let error = config::restore_displaced(&mut displaced, &target).unwrap_err();

    assert!(error.to_string().contains("暂存"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&displaced).unwrap(),
        "concurrent edit",
        "a failed restore must preserve the moved config bytes"
    );
}

#[test]
fn rollback_leaves_an_externally_replaced_config_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cola.toml");
    let backup = config::backup(&path).unwrap();
    let written = config::write_credentials(&path, "cli_new", "secret-new").unwrap();
    let external = "[feishu]\napp_id = \"cli_external\"\napp_secret = \"external-secret\"\n";
    std::fs::write(&path, external).unwrap();

    let error =
        super::restore_config_after_failure(&backup, &path, &written, "未能持久化机主认领（模拟失败）");

    assert!(error.to_string().contains("已被其他进程修改"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), external);
}

fn setup_lock_path(config_path: &std::path::Path) -> std::path::PathBuf {
    let mut path = config_path.as_os_str().to_os_string();
    path.push(".setup.lock");
    std::path::PathBuf::from(path)
}

fn setup_lock_owner_path(config_path: &std::path::Path) -> std::path::PathBuf {
    let mut path = config_path.as_os_str().to_os_string();
    path.push(".setup.lock.owner");
    std::path::PathBuf::from(path)
}

#[test]
fn setup_lock_aliases_dotdot_and_absolute_config_paths_to_one_lock() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("cola.toml");
    std::fs::write(&config_path, "[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n").unwrap();
    let absolute = std::fs::canonicalize(&config_path).unwrap();
    let nested = absolute.parent().unwrap().join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    let dotdot_alias = nested.join("..").join("cola.toml");

    let first = config::SetupLock::acquire(&absolute).unwrap();
    let error = config::SetupLock::acquire(&dotdot_alias)
        .expect_err("a `..` alias must contend with the absolute lock");
    let message = error.to_string();
    assert!(
        message.contains("另一个 `cola setup` 正在写入配置文件"),
        "{message}"
    );
    assert!(
        message.contains(&format!("PID {}", std::process::id())),
        "{message}"
    );
    let lock_path = setup_lock_path(&absolute);
    let owner_path = setup_lock_owner_path(&absolute);
    assert!(lock_path.exists(), "the lock lives at the canonical identity");
    assert_eq!(
        std::fs::read_to_string(&owner_path).unwrap().trim(),
        std::process::id().to_string()
    );
    drop(first);
    let released =
        config::SetupLock::acquire(&dotdot_alias).expect("the canonical identity releases through any alias");
    drop(released);
}

#[test]
fn setup_lock_aliases_missing_config_paths_through_their_parent() {
    let dir = tempfile::tempdir().unwrap();
    let canonical_dir = std::fs::canonicalize(dir.path()).unwrap();
    let absolute = canonical_dir.join("cola.toml");
    let alias = canonical_dir.join(".").join("cola.toml");

    let first = config::SetupLock::acquire(&absolute).unwrap();
    let error = config::SetupLock::acquire(&alias)
        .expect_err("a not-yet-existing config alias must contend through its parent");
    assert!(
        error.to_string().contains("另一个 `cola setup` 正在写入配置文件"),
        "{error}"
    );
    assert!(
        setup_lock_path(&absolute).exists(),
        "the new config's lock sits beside its canonical parent identity"
    );
    drop(first);
}

#[cfg(unix)]
#[test]
fn setup_lock_aliases_symlinked_config_paths_to_one_lock() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let real_path = dir.path().join("real.toml");
    std::fs::write(&real_path, "[feishu]\napp_id = \"a\"\napp_secret = \"b\"\n").unwrap();
    let link_path = dir.path().join("link.toml");
    symlink(&real_path, &link_path).unwrap();

    let first = config::SetupLock::acquire(&real_path).unwrap();
    let error = config::SetupLock::acquire(&link_path)
        .expect_err("a symlink alias must contend with the real config's lock");
    let message = error.to_string();
    assert!(
        message.contains("另一个 `cola setup` 正在写入配置文件"),
        "{message}"
    );
    let identity = std::fs::canonicalize(&real_path).unwrap();
    assert!(setup_lock_path(&identity).exists());
    assert!(
        !setup_lock_path(&link_path).exists(),
        "no separate lock is created beside the symlink"
    );
    drop(first);
    let released =
        config::SetupLock::acquire(&link_path).expect("the symlink alias releases the canonical lock");
    drop(released);
}

#[tokio::test]
async fn interleaved_setup_from_missing_refuses_the_loser_without_overwriting() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);

    // The second flow plans from the same Missing state before the first commits.
    let baseline_second = config::backup(&paths.config_path).unwrap();
    let SetupPlan::Create(options_second) = plan_setup(&paths, &FakeReadback::ready()).await.unwrap() else {
        panic!("the second flow must plan creation from the missing config");
    };

    let transport_first = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_first", "secret-first", "ou_first")),
    ]);
    let readback_first = FakeReadback::ready();
    let mut confirm_first = |_prompt: &str| Ok(true);
    let outcome_first = perform_setup(
        paths.clone(),
        true,
        &transport_first,
        &readback_first,
        &mut confirm_first,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome_first.host,
        HostClaimOutcome::Claimed("ou_first".to_string())
    );
    let committed = std::fs::read_to_string(&paths.config_path).unwrap();
    let cfg: crate::config::Config = toml::from_str(&committed).unwrap();
    assert_eq!(cfg.feishu.app_id, "cli_first");
    assert_eq!(cfg.feishu.app_secret, "secret-first");
    let access_path = crate::state::StateLayout::for_home(&paths.home).access_file();
    assert_eq!(
        crate::bridge::access::AccessList::load_read_only(&access_path).host(),
        Some("ou_first")
    );

    let transport_second = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_second", "secret-second", "ou_second")),
    ]);
    let readback_second = FakeReadback::ready();
    let mut confirm_second = |_prompt: &str| panic!("the losing flow must refuse before the Host prompt");

    let error = super::bind_and_persist(
        super::BindRequest {
            paths: paths.clone(),
            options: options_second,
            flow: super::BindFlow::Create,
            config_baseline: baseline_second,
            interactive: true,
        },
        &transport_second,
        &readback_second,
        &mut confirm_second,
        &FakeProbe::ready(),
    )
    .await
    .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("已被另一个 `cola setup` 修改"), "{message}");
    assert!(message.contains("未改写配置或机主记录"), "{message}");
    assert_eq!(transport_second.calls().len(), 2, "begin then poll before commit");
    assert_eq!(
        std::fs::read_to_string(&paths.config_path).unwrap(),
        committed,
        "the first app's credentials must remain on disk"
    );
    assert!(
        !committed.contains("cli_second") && !committed.contains("secret-second"),
        "{committed}"
    );
    assert_eq!(
        crate::bridge::access::AccessList::load_read_only(&access_path).host(),
        Some("ou_first"),
        "the loser must leave the Host unchanged"
    );
    assert!(
        setup_lock_path(&paths.config_path).exists(),
        "the setup lock file is persistent"
    );
}

#[tokio::test]
async fn setup_refuses_when_another_setup_holds_the_commit_lock() {
    let dir = tempfile::tempdir().unwrap();
    let paths = new_config_paths(&dir);
    let held_lock = config::SetupLock::acquire(&paths.config_path).unwrap();
    let transport = FakeTransport::new(vec![
        reply(200, begin_body(r#","interval":5"#)),
        reply(200, success_body("cli_new", "secret-new", "ou_scan")),
    ]);
    let readback = FakeReadback::ready();
    let mut confirm = |_prompt: &str| panic!("a locked-out setup must not reach the Host prompt");

    let error = perform_setup(paths.clone(), true, &transport, &readback, &mut confirm)
        .await
        .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("另一个 `cola setup` 正在写入配置文件"),
        "{message}"
    );
    assert!(
        message.contains(&format!("PID {}", std::process::id())),
        "the live holder PID is shown when readable: {message}"
    );
    assert!(
        !paths.config_path.exists(),
        "no config is written while locked out"
    );
    assert!(
        setup_lock_path(&paths.config_path).exists(),
        "the holder's lock stays"
    );
    drop(held_lock);
    assert!(
        setup_lock_path(&paths.config_path).exists(),
        "the lock file is persistent"
    );
    let next =
        config::SetupLock::acquire(&paths.config_path).expect("dropping the lock releases the OS lock");
    drop(next);
}

#[test]
fn setup_lock_treats_stale_pid_bytes_as_unlocked_and_excludes_a_second_taker() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("cola.toml");
    let lock_path = setup_lock_path(&config_path);
    let owner_path = setup_lock_owner_path(&config_path);
    std::fs::write(&owner_path, format!("{}\n", i32::MAX - 1)).unwrap();

    let first =
        config::SetupLock::acquire(&config_path).expect("unlocked stale PID bytes do not hold the lock");
    assert_eq!(
        std::fs::read_to_string(&owner_path).unwrap().trim(),
        std::process::id().to_string()
    );
    let error = config::SetupLock::acquire(&config_path).expect_err("only one taker can hold the OS lock");
    let message = error.to_string();
    assert!(
        message.contains("另一个 `cola setup` 正在写入配置文件"),
        "{message}"
    );
    assert!(
        message.contains(&format!("PID {}", std::process::id())),
        "{message}"
    );
    assert!(lock_path.exists(), "a refused taker must not remove the lock");
    assert!(
        owner_path.exists(),
        "the owner companion is not removed by a refused taker"
    );
    drop(first);
    let released = config::SetupLock::acquire(&config_path).expect("the holder's drop releases the OS lock");
    drop(released);
    assert!(lock_path.exists(), "the lock file stays persistent");
}

#[test]
fn setup_lock_pid_write_failure_does_not_strand_or_block_later_runs() {
    use std::io::Write as _;

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("cola.toml");
    let lock_path = setup_lock_path(&config_path);
    let owner_path = setup_lock_owner_path(&config_path);
    let lock = config::SetupLock::acquire_with_writer(&config_path, |file| {
        file.write_all(b"partial-not-a-pid")?;
        Err(std::io::Error::other("simulated PID write failure"))
    })
    .expect("a diagnostic PID write failure must not fail setup acquisition");
    assert_eq!(
        std::fs::read_to_string(&owner_path).unwrap(),
        "",
        "partial unparseable bytes are cleaned instead of stranded"
    );
    let blocked = config::SetupLock::acquire(&config_path).unwrap_err();
    let blocked = blocked.to_string();
    assert!(
        blocked.contains("另一个 `cola setup` 正在写入配置文件"),
        "{blocked}"
    );
    assert!(!blocked.contains("无法解析"), "{blocked}");
    drop(lock);
    let next = config::SetupLock::acquire(&config_path)
        .expect("an earlier PID write failure must not block later acquisition");
    assert_eq!(
        std::fs::read_to_string(&owner_path).unwrap().trim(),
        std::process::id().to_string()
    );
    drop(next);
    assert!(lock_path.exists());
}
