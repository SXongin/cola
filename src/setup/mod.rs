//! `cola setup`: App Binding through Feishu Device Flow, config persistence,
//! read-back readiness reporting, and the optional first Host Claim (ADR-0132).
//!
//! App Binding writes only `[feishu]` credentials. The Access List changes only
//! after an explicit local-TTY confirmation of the scanner's identity, and never
//! on a non-interactive or failed flow.

mod config;
pub(crate) mod default_client;

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::bridge::access::AccessList;
use crate::config::FeishuConfig;
use crate::feishu::client::Client;
use crate::feishu::device_flow::{
    AppCredentials, DeviceFlow, DeviceFlowOptions, DeviceFlowTransport, ReqwestTransport, UserInfo,
};
use crate::feishu::manifest;
use crate::feishu::readback::{ApiReadError, AppInfo, AppVersionInfo, ScopeGrant};
use crate::preflight::{PreflightReport, render_preflight};

pub(crate) use config::{ConfigState, ScaffoldOutcome, merge_bridge_default_client};

/// The standard streams `cola setup` writes progress to and reads prompts from.
/// Cloning shares the same buffers and input cursor so async paths and the
/// prompt closure see one stream.
#[derive(Clone)]
pub(crate) struct CliIo {
    stdin: Arc<Mutex<Box<dyn BufRead + Send>>>,
    stdout: Arc<Mutex<Box<dyn Write + Send>>>,
    stderr: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl CliIo {
    pub(crate) fn stdio() -> Self {
        // One shared reader keeps buffered prompt input ordered within a setup run.
        Self::new(
            Box::new(std::io::BufReader::new(std::io::stdin())),
            Box::new(std::io::stdout()),
            Box::new(std::io::stderr()),
        )
    }

    pub(crate) fn new(
        stdin: Box<dyn BufRead + Send>,
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
    ) -> Self {
        Self {
            stdin: Arc::new(Mutex::new(stdin)),
            stdout: Arc::new(Mutex::new(stdout)),
            stderr: Arc::new(Mutex::new(stderr)),
        }
    }

    fn write_line(stream: &Mutex<Box<dyn Write + Send>>, message: &str) {
        let mut writer = stream.lock().unwrap();
        writeln!(writer, "{message}").expect("write CLI output");
    }

    fn stdout_line(&self, message: &str) {
        Self::write_line(&self.stdout, message);
    }

    fn stderr_line(&self, message: &str) {
        Self::write_line(&self.stderr, message);
    }

    /// Ask a `[y/N]` question on stderr in JSON mode (stdout otherwise) so the
    /// JSON document on stdout stays parseable.
    fn confirm(&self, prompt: &str, json: bool) -> anyhow::Result<bool> {
        let mut input = self.stdin.lock().unwrap();
        let stream = if json { &self.stderr } else { &self.stdout };
        let mut output = stream.lock().unwrap();
        crate::confirm_from(prompt, &mut **output, &mut **input)
    }
}

#[derive(Clone)]
pub(crate) struct SetupPaths {
    pub config_path: PathBuf,
    pub home: PathBuf,
    json: bool,
    io: CliIo,
}

impl std::fmt::Debug for SetupPaths {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupPaths")
            .field("config_path", &self.config_path)
            .field("home", &self.home)
            .field("json", &self.json)
            .finish()
    }
}

impl PartialEq for SetupPaths {
    /// Resolved location and output mode identify the paths; the streams are runtime I/O.
    fn eq(&self, other: &Self) -> bool {
        self.config_path == other.config_path && self.home == other.home && self.json == other.json
    }
}

impl Eq for SetupPaths {}

impl SetupPaths {
    pub(crate) fn from_env(explicit: Option<&str>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            config_path: config::resolve_write_path(explicit, &cwd, &home),
            home,
            json: false,
            io: CliIo::stdio(),
        }
    }

    pub(crate) fn new(config_path: PathBuf, home: PathBuf) -> Self {
        Self {
            config_path,
            home,
            json: false,
            io: CliIo::stdio(),
        }
    }

    pub(crate) fn with_json(mut self, json: bool) -> Self {
        self.json = json;
        self
    }

    fn out(&self, message: impl AsRef<str>) {
        if self.json {
            self.io.stderr_line(message.as_ref());
        } else {
            self.io.stdout_line(message.as_ref());
        }
    }
}

/// What a bare `cola` start should do given the config it found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BareDecision {
    Ready(PathBuf),
    EnterSetup(SetupPaths),
    RefuseMalformed { path: PathBuf, detail: String },
    FailFast,
}

pub(crate) fn decide_bare_entry(
    explicit: Option<&str>,
    cwd: &Path,
    home: &Path,
    interactive: bool,
) -> BareDecision {
    let resolved = crate::config::resolve_config_path(explicit, cwd, home);
    let Some(path) = resolved else {
        if !interactive {
            return BareDecision::FailFast;
        }
        return BareDecision::EnterSetup(SetupPaths::new(
            crate::state::StateLayout::for_home(home).config_file(),
            home.to_path_buf(),
        ));
    };
    match config::inspect(&path) {
        ConfigState::Existing(_) => BareDecision::Ready(path),
        ConfigState::Malformed(detail) => BareDecision::RefuseMalformed { path, detail },
        ConfigState::Missing | ConfigState::NoCredentials => {
            if interactive {
                BareDecision::EnterSetup(SetupPaths::new(path, home.to_path_buf()))
            } else {
                BareDecision::FailFast
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HostClaimOutcome {
    Claimed(String),
    Declined,
    NonInteractive,
    AlreadyClaimed,
    NoIdentity,
    UnsupportedVersion,
}

enum HostClaimPlan {
    Claim(String),
    Leave(HostClaimOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Readiness {
    Ready,
    PendingApproval { detail: String },
    Rejected { detail: String },
    Incomplete { detail: String },
}

impl Readiness {
    pub(crate) fn is_failure(&self) -> bool {
        matches!(self, Self::Rejected { .. } | Self::Incomplete { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SetupOutcome {
    pub config_path: PathBuf,
    pub readiness: Option<Readiness>,
    pub host: HostClaimOutcome,
    pub local_agent: Option<PreflightReport>,
    pub scaffold: Option<ScaffoldOutcome>,
}

#[derive(Debug)]
struct SetupRefusal {
    error: anyhow::Error,
    config_path: PathBuf,
    readiness: Option<Readiness>,
    host: Option<HostClaimOutcome>,
    local_agent: Option<PreflightReport>,
    scaffold: Option<ScaffoldOutcome>,
}

impl std::fmt::Display for SetupRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for SetupRefusal {}

#[async_trait]
pub(crate) trait SetupProbe: Send + Sync {
    fn command_on_path(&self, command: &str) -> bool;
    async fn run(&self, state: &crate::status::ConfigState) -> PreflightReport;
}

#[derive(Debug, Clone)]
pub(crate) struct AppSnapshot {
    pub info: AppInfo,
    pub online_version: Option<AppVersionInfo>,
    pub unaudit_version: Option<AppVersionInfo>,
    pub grants: Vec<ScopeGrant>,
}

#[async_trait]
pub(crate) trait SetupReadback: Send + Sync {
    async fn app_info(&self, creds: &FeishuConfig, app_id: &str) -> Result<AppInfo, ApiReadError>;
    async fn app_version(
        &self,
        creds: &FeishuConfig,
        app_id: &str,
        version_id: &str,
    ) -> Result<AppVersionInfo, ApiReadError>;
    async fn scope_grants(&self, creds: &FeishuConfig) -> Result<Vec<ScopeGrant>, ApiReadError>;
}

struct LiveReadback;

#[async_trait]
impl SetupReadback for LiveReadback {
    async fn app_info(&self, creds: &FeishuConfig, app_id: &str) -> Result<AppInfo, ApiReadError> {
        Client::new(creds.clone()).app_info(app_id).await
    }

    async fn app_version(
        &self,
        creds: &FeishuConfig,
        app_id: &str,
        version_id: &str,
    ) -> Result<AppVersionInfo, ApiReadError> {
        Client::new(creds.clone())
            .app_version_info(app_id, version_id)
            .await
    }

    async fn scope_grants(&self, creds: &FeishuConfig) -> Result<Vec<ScopeGrant>, ApiReadError> {
        Client::new(creds.clone()).tenant_scope_grants().await
    }
}

/// How setup picks the app to bind. `Auto` routes from local config, except an
/// interactive first run with no valid credentials, which offers both choices
/// on the Feishu landing page; `Choose` forces that page choice everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupChoice {
    Auto,
    Choose,
}

impl SetupChoice {
    pub(crate) fn from_flag(choose_app: bool) -> Self {
        if choose_app { Self::Choose } else { Self::Auto }
    }
}

pub(crate) async fn run_cli_from_env(
    explicit: Option<&str>,
    choice: SetupChoice,
    include_optional: bool,
    json: bool,
    probe: &dyn SetupProbe,
) -> anyhow::Result<()> {
    run_cli(
        explicit,
        interactive_terminal(json),
        choice,
        include_optional,
        json,
        probe,
    )
    .await
}

pub(crate) async fn ensure_startup_config_from_env(
    explicit: Option<&str>,
    probe: &dyn SetupProbe,
) -> anyhow::Result<PathBuf> {
    ensure_startup_config(explicit, interactive_terminal(false), probe).await
}

fn interactive_terminal(json: bool) -> bool {
    interactive_streams(
        std::io::stdin().is_terminal(),
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal(),
        json,
    )
}

fn interactive_streams(stdin: bool, stdout: bool, stderr: bool, json: bool) -> bool {
    stdin && if json { stderr } else { stdout }
}

pub(crate) struct SetupRuntime<'a> {
    pub transport: &'a dyn DeviceFlowTransport,
    pub readback: &'a dyn SetupReadback,
    pub probe: &'a dyn SetupProbe,
}

pub(crate) async fn run_cli(
    explicit: Option<&str>,
    interactive: bool,
    choice: SetupChoice,
    include_optional: bool,
    json: bool,
    probe: &dyn SetupProbe,
) -> anyhow::Result<()> {
    let paths = SetupPaths::from_env(explicit).with_json(json);
    let transport = ReqwestTransport::new()?;
    let readback = LiveReadback;
    let runtime = SetupRuntime {
        transport: &transport,
        readback: &readback,
        probe,
    };
    run_cli_with(paths, interactive, choice, include_optional, &runtime).await
}

/// The CLI entry seam: drive one setup run over the injected runtime, writing
/// the JSON document to stdout while progress and prompts go to stderr.
pub(crate) async fn run_cli_with(
    paths: SetupPaths,
    interactive: bool,
    choice: SetupChoice,
    include_optional: bool,
    runtime: &SetupRuntime<'_>,
) -> anyhow::Result<()> {
    let json = paths.json;
    let config_path = paths.config_path.clone();
    let io = paths.io.clone();
    let mut confirm_host = |prompt: &str| io.confirm(prompt, json);
    let outcome = perform_setup_with_choice(
        paths,
        interactive,
        choice,
        include_optional,
        runtime,
        &mut confirm_host,
    )
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            if json {
                let refusal = error.downcast_ref::<SetupRefusal>();
                let envelope = serde_json::to_string_pretty(&setup_error_json(
                    &error.to_string(),
                    &config_path,
                    refusal,
                ))?;
                io.stdout_line(&envelope);
            }
            return Err(error);
        }
    };
    if json {
        io.stdout_line(&serde_json::to_string_pretty(&setup_json(&outcome))?);
    }
    require_ready_or_report(outcome).map(|_| ())
}

/// Bare `cola` startup: use a valid config, or enter setup on an interactive
/// terminal and continue startup with the newly written config.
pub(crate) async fn ensure_startup_config(
    explicit: Option<&str>,
    interactive: bool,
    probe: &dyn SetupProbe,
) -> anyhow::Result<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    match decide_bare_entry(explicit, &cwd, &home, interactive) {
        BareDecision::Ready(path) => Ok(path),
        BareDecision::RefuseMalformed { path, detail } => {
            anyhow::bail!("{}", config::malformed_message(&path, &detail))
        }
        BareDecision::FailFast => anyhow::bail!(
            "未找到有效的飞书配置：非交互环境不会等待扫码。\n请运行 `cola setup` 绑定飞书应用并写入配置。"
        ),
        BareDecision::EnterSetup(paths) => {
            let transport = ReqwestTransport::new()?;
            let readback = LiveReadback;
            let mut confirm_host = |prompt: &str| crate::confirm(prompt);
            let outcome = perform_setup(
                paths,
                interactive,
                &transport,
                &readback,
                &mut confirm_host,
                probe,
            )
            .await?;
            let outcome = require_ready_or_report(outcome)?;
            Ok(outcome.config_path)
        }
    }
}

fn require_ready_or_report(outcome: SetupOutcome) -> anyhow::Result<SetupOutcome> {
    if outcome.readiness.as_ref().is_some_and(Readiness::is_failure) {
        anyhow::bail!(
            "应用凭证已写入 {}，但应用尚未就绪；请运行 `cola doctor` 查看详情。",
            outcome.config_path.display()
        );
    }
    if outcome.local_agent.as_ref().is_some_and(|report| !report.ready) {
        anyhow::bail!(
            "飞书应用凭证已保留在 {}，但本地 Agent 客户端尚未就绪；请根据上方预检修复，并运行 `cola doctor` 查看详情。",
            outcome.config_path.display()
        );
    }
    Ok(outcome)
}

fn readiness_json(readiness: &Readiness) -> serde_json::Value {
    let (status, detail) = match readiness {
        Readiness::Ready => ("ready", None),
        Readiness::PendingApproval { detail } => ("pending_approval", Some(detail.as_str())),
        Readiness::Rejected { detail } => ("rejected", Some(detail.as_str())),
        Readiness::Incomplete { detail } => ("incomplete", Some(detail.as_str())),
    };
    serde_json::json!({
        "ready": matches!(readiness, Readiness::Ready),
        "blocking": readiness.is_failure(),
        "status": status,
        "detail": detail,
    })
}

fn setup_json(outcome: &SetupOutcome) -> serde_json::Value {
    let feishu_app = match &outcome.readiness {
        Some(readiness) => readiness_json(readiness),
        None => serde_json::json!({
            "ready": false,
            "blocking": false,
            "status": "unknown",
            "detail": null,
        }),
    };
    serde_json::json!({
        "config_path": outcome.config_path.display().to_string(),
        "feishu_app": feishu_app,
        "local_agent": outcome.local_agent,
        "scaffold": outcome.scaffold.as_ref().map(|scaffold| serde_json::json!({
            "path": scaffold.path.display().to_string(),
            "written": scaffold.written,
            "client": scaffold.client,
        })),
        "host": host_outcome_json(&outcome.host),
    })
}

fn setup_error_json(
    error: &str,
    config_path: &std::path::Path,
    refusal: Option<&SetupRefusal>,
) -> serde_json::Value {
    let config_path = refusal
        .map(|refusal| refusal.config_path.as_path())
        .unwrap_or(config_path);
    let feishu_app = match refusal.and_then(|refusal| refusal.readiness.as_ref()) {
        Some(readiness) => readiness_json(readiness),
        None => serde_json::json!({
            "ready": false,
            "blocking": true,
            "status": "error",
            "detail": error,
        }),
    };
    serde_json::json!({
        "config_path": config_path.display().to_string(),
        "error": error,
        "feishu_app": feishu_app,
        "local_agent": refusal.and_then(|refusal| refusal.local_agent.as_ref()),
        "scaffold": refusal.and_then(|refusal| refusal.scaffold.as_ref()).map(|scaffold| serde_json::json!({
            "path": scaffold.path.display().to_string(),
            "written": scaffold.written,
            "client": scaffold.client,
        })),
        "host": refusal
            .and_then(|refusal| refusal.host.as_ref())
            .map(host_outcome_json),
    })
}

fn host_outcome_json(outcome: &HostClaimOutcome) -> serde_json::Value {
    match outcome {
        HostClaimOutcome::Claimed(open_id) => serde_json::json!({"outcome": "claimed", "open_id": open_id}),
        HostClaimOutcome::Declined => serde_json::json!({"outcome": "declined"}),
        HostClaimOutcome::NonInteractive => serde_json::json!({"outcome": "non_interactive"}),
        HostClaimOutcome::AlreadyClaimed => serde_json::json!({"outcome": "already_claimed"}),
        HostClaimOutcome::NoIdentity => serde_json::json!({"outcome": "no_identity"}),
        HostClaimOutcome::UnsupportedVersion => serde_json::json!({"outcome": "unsupported_version"}),
    }
}

async fn configure_and_preflight(
    paths: &SetupPaths,
    probe: &dyn SetupProbe,
) -> (Option<ScaffoldOutcome>, PreflightReport) {
    let mut scaffold_checks = Vec::new();
    let scaffold = match config::ensure_minimal_client_scaffold(
        &paths.config_path,
        probe.command_on_path("opencode"),
        probe.command_on_path("codex"),
    ) {
        Ok(scaffold) => Some(scaffold),
        Err(error) => {
            scaffold_checks.push(crate::status::Check::fail(
                "Agent 客户端配置",
                format!("无法写入最小 Agent 客户端配置：{error}"),
            ));
            None
        }
    };
    if let Some(scaffold) = &scaffold
        && scaffold.written
    {
        let client = scaffold.client.as_deref().unwrap_or("unknown");
        paths.out(format!(
            "已写入最小 Agent 客户端配置（{client}）：{}",
            scaffold.path.display()
        ));
    }
    let state = crate::status::ConfigState::from_path(&paths.config_path);
    let mut report = probe.run(&state).await;
    if !scaffold_checks.is_empty() {
        scaffold_checks.extend(report.checks);
        report.checks = scaffold_checks;
        report.ready = false;
    }
    paths.out(render_preflight(&report));
    (scaffold, report)
}

#[derive(Debug, Clone)]
enum SetupPlan {
    Create(DeviceFlowOptions),
    Update {
        options: DeviceFlowOptions,
        configured: FeishuConfig,
    },
    Choose {
        options: DeviceFlowOptions,
        previous: Option<FeishuConfig>,
    },
    Ready {
        app_id: String,
        readiness: Readiness,
        optional_missing: Vec<&'static str>,
    },
}

fn with_optional_addons(options: DeviceFlowOptions, include_optional: bool) -> DeviceFlowOptions {
    if include_optional {
        options.with_addons(Some(manifest::addons_json_with_optional()))
    } else {
        options
    }
}

fn overwrite_prompt(app_id: &str) -> String {
    format!("检测到已配置飞书应用 {app_id}。是否重新在飞书页面选择或新建应用并覆盖当前配置？[y/N] ")
}

async fn plan_setup_with_choice(
    paths: &SetupPaths,
    readback: &dyn SetupReadback,
    choice: SetupChoice,
    interactive: bool,
    include_optional: bool,
    confirm: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<SetupPlan> {
    let existing = match config::inspect(&paths.config_path) {
        ConfigState::Malformed(detail) => {
            anyhow::bail!("{}", config::malformed_message(&paths.config_path, &detail));
        }
        ConfigState::Existing(creds) => Some(creds),
        ConfigState::Missing | ConfigState::NoCredentials => None,
    };
    if choice == SetupChoice::Choose {
        return Ok(SetupPlan::Choose {
            options: with_optional_addons(DeviceFlowOptions::choose(), include_optional),
            previous: existing,
        });
    }
    if let Some(creds) = existing {
        if interactive && confirm(&overwrite_prompt(&creds.app_id))? {
            return Ok(SetupPlan::Choose {
                options: with_optional_addons(DeviceFlowOptions::choose(), include_optional),
                previous: Some(creds),
            });
        }
        return match plan_existing(paths, readback, &creds, include_optional).await? {
            ExistingPlan::Update(options) => Ok(SetupPlan::Update {
                options,
                configured: creds,
            }),
            ExistingPlan::Ready {
                readiness,
                optional_missing,
            } => Ok(SetupPlan::Ready {
                app_id: creds.app_id,
                readiness,
                optional_missing,
            }),
        };
    }
    if interactive {
        return Ok(SetupPlan::Choose {
            options: with_optional_addons(DeviceFlowOptions::choose(), include_optional),
            previous: None,
        });
    }
    Ok(SetupPlan::Create(with_optional_addons(
        DeviceFlowOptions::create(),
        include_optional,
    )))
}

pub(crate) async fn perform_setup(
    paths: SetupPaths,
    interactive: bool,
    transport: &dyn DeviceFlowTransport,
    readback: &dyn SetupReadback,
    confirm_host: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
    probe: &dyn SetupProbe,
) -> anyhow::Result<SetupOutcome> {
    let runtime = SetupRuntime {
        transport,
        readback,
        probe,
    };
    perform_setup_with_choice(
        paths,
        interactive,
        SetupChoice::Auto,
        false,
        &runtime,
        confirm_host,
    )
    .await
}

pub(crate) async fn perform_setup_with_choice(
    paths: SetupPaths,
    interactive: bool,
    choice: SetupChoice,
    include_optional: bool,
    runtime: &SetupRuntime<'_>,
    confirm_host: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<SetupOutcome> {
    let config_baseline = config::backup(&paths.config_path)
        .map_err(|error| anyhow::anyhow!("读取配置基线 {} 失败：{error}", paths.config_path.display()))?;
    match plan_setup_with_choice(
        &paths,
        runtime.readback,
        choice,
        interactive,
        include_optional,
        confirm_host,
    )
    .await?
    {
        SetupPlan::Create(options) => {
            bind_and_persist(
                BindRequest {
                    paths,
                    options,
                    flow: BindFlow::Create,
                    config_baseline,
                    interactive,
                },
                runtime.transport,
                runtime.readback,
                confirm_host,
                runtime.probe,
            )
            .await
        }
        SetupPlan::Update { options, configured } => {
            bind_and_persist(
                BindRequest {
                    paths,
                    options,
                    flow: BindFlow::Update(configured),
                    config_baseline,
                    interactive,
                },
                runtime.transport,
                runtime.readback,
                confirm_host,
                runtime.probe,
            )
            .await
        }
        SetupPlan::Choose { options, previous } => {
            bind_and_persist(
                BindRequest {
                    paths,
                    options,
                    flow: BindFlow::Choose(previous),
                    config_baseline,
                    interactive,
                },
                runtime.transport,
                runtime.readback,
                confirm_host,
                runtime.probe,
            )
            .await
        }
        SetupPlan::Ready {
            app_id,
            readiness,
            optional_missing,
        } => {
            let ready = ReadySetup {
                app_id,
                readiness,
                optional_missing,
            };
            complete_ready_setup(paths, ready, interactive, include_optional, runtime, confirm_host).await
        }
    }
}

struct ReadySetup {
    app_id: String,
    readiness: Readiness,
    optional_missing: Vec<&'static str>,
}

async fn complete_ready_setup(
    paths: SetupPaths,
    ready: ReadySetup,
    interactive: bool,
    include_optional: bool,
    runtime: &SetupRuntime<'_>,
    confirm_host: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<SetupOutcome> {
    let ReadySetup {
        app_id,
        readiness,
        optional_missing,
    } = ready;
    paths.out(render_readiness(&readiness, &app_id));
    if interactive
        && !include_optional
        && let Some(notice) = optional_missing_notice(&app_id, &optional_missing)
    {
        paths.out(notice);
    }
    let access_path = config::access_file_path(&paths.config_path, &paths.home);
    let host = match plan_host_claim(&paths, &access_path, None, interactive, confirm_host)
        .and_then(|plan| apply_host_claim(&access_path, plan))
    {
        Ok(host) => host,
        Err(error) => {
            return Err(SetupRefusal {
                error,
                config_path: paths.config_path.clone(),
                readiness: Some(readiness),
                host: None,
                local_agent: None,
                scaffold: None,
            }
            .into());
        }
    };
    print_host_outcome(&host, &paths);
    let (scaffold, local_agent) = configure_and_preflight(&paths, runtime.probe).await;
    Ok(SetupOutcome {
        config_path: paths.config_path,
        readiness: Some(readiness),
        host,
        local_agent: Some(local_agent),
        scaffold,
    })
}

enum ExistingPlan {
    Update(DeviceFlowOptions),
    Ready {
        readiness: Readiness,
        optional_missing: Vec<&'static str>,
    },
}

fn optional_missing_notice(app_id: &str, missing: &[&str]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    let names = missing
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join("、");
    Some(format!(
        "提示：可选权限未授予：{names}（不影响其余功能）——如需补全运行 `cola setup --include-optional`，或在飞书开发者后台添加（{}）。",
        manifest::console_app_url(app_id)
    ))
}

async fn plan_existing(
    paths: &SetupPaths,
    readback: &dyn SetupReadback,
    creds: &FeishuConfig,
    include_optional: bool,
) -> anyhow::Result<ExistingPlan> {
    let app_id = creds.app_id.clone();
    let info = match readback.app_info(creds, &app_id).await {
        Ok(info) => info,
        Err(ApiReadError::MissingSelfManage { code, .. }) => {
            paths.out(format!(
                "⚠️ 应用 {app_id} 缺少 `{}`（code={code}），无法读回其余现状；本次更新只请求这项已知缺失的权限，不发送其他 scope/事件/回调。授权后请再次运行 `cola setup` 补全其余项。",
                manifest::SELF_MANAGE_SCOPE
            ));
            let addons = manifest::addons_for(&[manifest::SELF_MANAGE_SCOPE], &[], &[]);
            let options = DeviceFlowOptions::update(app_id).with_addons(Some(addons));
            return Ok(ExistingPlan::Update(options));
        }
        Err(error) => {
            anyhow::bail!(
                "无法读回应用 {app_id} 的现状（{error}）；为避免请求无关权限，未生成更新链接。请运行 `cola doctor` 检查应用安装、凭证与自检权限，修复后重试 `cola setup`。"
            )
        }
    };
    let version_read = read_version_events(readback, creds, &info).await;
    let version_events = version_read
        .as_ref()
        .ok()
        .and_then(Option::as_ref)
        .map(Vec::as_slice);
    let version_unreadable = version_read.is_err();
    if let Err(error) = &version_read {
        paths.out(format!(
            "⚠️ 无法读取应用版本信息（{error}），本次更新不会请求任何事件订阅；运行 `cola doctor` 检查版本信息读取权限。"
        ));
    }
    let mut missing = missing_items(&info, version_events);
    if version_unreadable {
        missing.events.clear();
    }
    if !missing.is_empty() {
        let options = DeviceFlowOptions::update(app_id).with_addons(Some(update_addons(
            &info,
            &missing,
            include_optional,
        )));
        return Ok(ExistingPlan::Update(options));
    }
    if version_unreadable {
        anyhow::bail!(
            "无法确认应用 {app_id} 的事件订阅（应用版本信息不可读）；为避免误报已就绪，请运行 `cola doctor` 检查后重试 `cola setup`。"
        )
    }
    let readiness = match fetch_snapshot(readback, creds, &app_id).await {
        Ok(snapshot) => evaluate_readiness(&snapshot, &app_id),
        Err(error) => anyhow::bail!(
            "无法读回应用 {app_id} 的完整状态（{error}）；为避免误报已就绪，未修改配置或机主记录。请运行 `cola doctor` 检查应用授权与安装状态后重试 `cola setup`。"
        ),
    };
    let optional_missing = missing_optional_scopes(&info);
    if include_optional && !optional_missing.is_empty() && matches!(readiness, Readiness::Ready) {
        let options = DeviceFlowOptions::update(app_id).with_addons(Some(update_addons(
            &info,
            &missing,
            include_optional,
        )));
        return Ok(ExistingPlan::Update(options));
    }
    Ok(ExistingPlan::Ready {
        readiness,
        optional_missing,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MissingItems {
    scopes: Vec<&'static str>,
    events: Vec<&'static str>,
    callbacks: Vec<&'static str>,
}

impl MissingItems {
    fn is_empty(&self) -> bool {
        self.scopes.is_empty() && self.events.is_empty() && self.callbacks.is_empty()
    }
}

/// Update-mode `addons`: the required items the app lacks, plus any optional
/// scope it lacks only when `cola setup --include-optional` asked for them.
/// Optional scopes never join an update by default, and an app missing only
/// optional scopes still reports ready.
fn update_addons(app: &AppInfo, missing: &MissingItems, include_optional: bool) -> serde_json::Value {
    let mut scopes = missing.scopes.clone();
    if include_optional {
        scopes.extend(missing_optional_scopes(app));
    }
    manifest::addons_for(&scopes, &missing.events, &missing.callbacks)
}

fn missing_optional_scopes(app: &AppInfo) -> Vec<&'static str> {
    manifest::optional_scopes()
        .filter(|scope| !app.scopes.iter().any(|actual| actual == scope))
        .collect()
}

fn missing_items(app: &AppInfo, version_events: Option<&[String]>) -> MissingItems {
    let scopes = manifest::required_scopes()
        .filter(|scope| !app.scopes.iter().any(|actual| actual == scope))
        .collect();
    let events = manifest::EVENTS
        .iter()
        .copied()
        .filter(|event| !version_events.is_some_and(|events| events.iter().any(|actual| actual == event)))
        .collect();
    let callbacks = manifest::CALLBACKS
        .iter()
        .copied()
        .filter(|callback| !app.callbacks.iter().any(|actual| actual == callback))
        .collect();
    MissingItems {
        scopes,
        events,
        callbacks,
    }
}

/// Read the events already present on every known app version (online and
/// pending), so update mode does not re-request an event that a newer version
/// already contains when the older online version predates it.
async fn read_version_events(
    readback: &dyn SetupReadback,
    creds: &FeishuConfig,
    app: &AppInfo,
) -> Result<Option<Vec<String>>, ApiReadError> {
    let mut version_ids = Vec::new();
    for version_id in [
        app.online_version_id.as_deref(),
        app.unaudit_version_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if !version_ids.contains(&version_id) {
            version_ids.push(version_id);
        }
    }
    if version_ids.is_empty() {
        return Ok(None);
    }
    let mut events = Vec::new();
    for version_id in version_ids {
        let version = readback.app_version(creds, &creds.app_id, version_id).await?;
        for event in version.events {
            if !events.contains(&event) {
                events.push(event);
            }
        }
    }
    Ok(Some(events))
}

async fn fetch_snapshot(
    readback: &dyn SetupReadback,
    creds: &FeishuConfig,
    app_id: &str,
) -> Result<AppSnapshot, ApiReadError> {
    let info = readback.app_info(creds, app_id).await?;
    let online_version = match info.online_version_id.as_deref() {
        Some(version_id) => Some(readback.app_version(creds, app_id, version_id).await?),
        None => None,
    };
    let unaudit_version = match info.unaudit_version_id.as_deref() {
        Some(version_id) if Some(version_id) == info.online_version_id.as_deref() => online_version.clone(),
        Some(version_id) => Some(readback.app_version(creds, app_id, version_id).await?),
        None => None,
    };
    let grants = readback.scope_grants(creds).await?;
    Ok(AppSnapshot {
        info,
        online_version,
        unaudit_version,
        grants,
    })
}

fn evaluate_readiness(snapshot: &AppSnapshot, app_id: &str) -> Readiness {
    let app = &snapshot.info;
    if let Some((version_id, _)) = snapshot
        .unaudit_version
        .as_ref()
        .filter(|version| version.status == 2)
        .map(|version| (app.unaudit_version_id.clone(), version))
    {
        let id = version_id.unwrap_or_else(|| "?".to_string());
        return Readiness::Rejected {
            detail: format!("版本 {id} 审核被拒绝，请在开发者后台修改后重新提交"),
        };
    }
    if let Some(version) = snapshot.online_version.as_ref()
        && version.status == 2
    {
        let id = app.online_version_id.clone().unwrap_or_else(|| "?".to_string());
        return Readiness::Rejected {
            detail: format!("版本 {id} 审核被拒绝，请在开发者后台修改后重新提交"),
        };
    }
    if app.unaudit_version_id.is_some()
        || snapshot
            .online_version
            .as_ref()
            .is_some_and(|version| version.status == 3)
    {
        let id = app
            .unaudit_version_id
            .clone()
            .or_else(|| app.online_version_id.clone())
            .unwrap_or_else(|| "?".to_string());
        return Readiness::PendingApproval {
            detail: format!("版本 {id} 等待企业管理员审批；通过后生效"),
        };
    }
    let active_version = snapshot
        .online_version
        .as_ref()
        .or(snapshot.unaudit_version.as_ref());
    let missing = missing_items(app, active_version.map(|version| version.events.as_slice()));
    let bot_missing = active_version.is_some_and(|version| !version.bot_capability);
    let console = manifest::console_app_url(app_id);
    if !missing.is_empty() || bot_missing {
        let mut parts = Vec::new();
        if !missing.scopes.is_empty() {
            parts.push(format!("缺少权限 {}", missing.scopes.join("、")));
        }
        if !missing.events.is_empty() {
            parts.push(format!("缺少事件订阅 {}", missing.events.join("、")));
        }
        if !missing.callbacks.is_empty() {
            parts.push(format!("缺少卡片回调 {}", missing.callbacks.join("、")));
        }
        if bot_missing {
            parts.push(format!(
                "缺少机器人能力（ability.bot）：请在飞书开发者后台开启「机器人」能力后重新发布（{console}）"
            ));
        }
        return Readiness::Incomplete {
            detail: format!("{}；控制台：{console}", parts.join("；")),
        };
    }
    let ungranted: Vec<&str> = manifest::required_scopes()
        .filter(|scope| {
            !snapshot
                .grants
                .iter()
                .any(|grant| grant.scope_name == *scope && grant.grant_status == 1)
        })
        .collect();
    if !ungranted.is_empty() {
        return Readiness::Incomplete {
            detail: format!(
                "必需权限未获租户授权（grant_status != 1）：{}；请在开发者后台完成授权并重新发布（{console}）",
                ungranted.join("、")
            ),
        };
    }
    let published = app.online_version_id.is_some()
        && snapshot
            .online_version
            .as_ref()
            .is_some_and(|version| version.status == 1);
    if !published {
        return Readiness::Incomplete {
            detail: format!(
                "应用尚未发布（online_version_id 为空或版本 status != 1）；请在开发者后台发布（{console}）"
            ),
        };
    }
    Readiness::Ready
}

pub(crate) fn render_readiness(readiness: &Readiness, app_id: &str) -> String {
    match readiness {
        Readiness::Ready => format!("✅ 应用 {app_id} 已就绪"),
        Readiness::PendingApproval { detail } => format!("⚠️ 应用 {app_id} 待审批：{detail}"),
        Readiness::Rejected { detail } => format!("❌ 应用 {app_id} 审核被拒绝：{detail}"),
        Readiness::Incomplete { detail } => format!("❌ 应用 {app_id} 尚未就绪：{detail}"),
    }
}

const INTERACTIVE_VERIFICATION_PROMPT: &str = "请在浏览器打开以下链接，并在飞书中确认应用配置：";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TerminalSize {
    columns: usize,
    rows: usize,
}

fn detect_terminal_size() -> Option<TerminalSize> {
    terminal_size::terminal_size().map(|(width, height)| TerminalSize {
        columns: usize::from(width.0),
        rows: usize::from(height.0),
    })
}

fn wrapped_rows(text: &str, columns: usize) -> usize {
    text.split('\n')
        .map(|line| {
            let width: usize = line.chars().map(|ch| if ch.is_ascii() { 1 } else { 2 }).sum();
            width.max(1).div_ceil(columns)
        })
        .sum()
}

/// Render `url` as a terminal QR symbol. A construction failure stays the
/// caller's to report: the link remains the authoritative instruction.
fn render_terminal_qr(url: &str) -> Result<String, qrcode::types::QrError> {
    use qrcode::render::unicode;
    use qrcode::{EcLevel, QrCode};

    // A terminal is a clean display; low error correction keeps the symbol
    // compact enough to fit common window sizes.
    let code = QrCode::with_error_correction_level(url.as_bytes(), EcLevel::L)?;
    Ok(code
        .render::<unicode::Dense1x2>()
        .dark_color(unicode::Dense1x2::Light)
        .light_color(unicode::Dense1x2::Dark)
        .build())
}

/// The verification prompt: an interactive terminal gets a scannable QR block
/// only when the whole link-plus-QR block fits its reported size, while a
/// non-interactive or undersized terminal gets the link alone.
fn verification_display(url: &str, interactive: bool, terminal: Option<TerminalSize>) -> String {
    if !interactive {
        return format!("请在浏览器打开以下验证链接，并在飞书中确认：\n{url}");
    }
    let link = format!("{INTERACTIVE_VERIFICATION_PROMPT}\n{url}");
    let qr = match render_terminal_qr(url) {
        Ok(qr) => qr,
        Err(error) => return format!("{link}\n⚠️ 无法生成二维码（{error}），请直接使用上方链接。"),
    };
    let Some(terminal) = terminal else {
        return format!("⚠️ 无法获取终端尺寸，已省略二维码；请直接使用下方链接。\n{link}");
    };
    let qr_columns = qr.lines().map(|line| line.chars().count()).max().unwrap_or(0);
    let qr_rows = qr.lines().count();
    let block_rows = wrapped_rows(INTERACTIVE_VERIFICATION_PROMPT, terminal.columns)
        + wrapped_rows(url, terminal.columns)
        + 1
        + qr_rows;
    // `CliIo::write_line` adds a trailing newline; keep one spare row so it
    // cannot scroll the QR's top row off screen.
    if qr_columns > terminal.columns || block_rows >= terminal.rows {
        return format!(
            "⚠️ 当前终端 {}×{} 放不下完整二维码，已省略；请直接使用下方链接，或放大终端后重试。\n{link}",
            terminal.columns, terminal.rows
        );
    }
    format!("{link}\n\n{qr}")
}

enum BindFlow {
    Create,
    Update(FeishuConfig),
    Choose(Option<FeishuConfig>),
}

impl BindFlow {
    fn announce(&self, paths: &SetupPaths) {
        match self {
            Self::Create => {}
            Self::Update(_) => paths.out(
                "⚠️ 更新现有应用：只有飞书应用的所有者（Owner）或应用管理员（Admin）可以扫码；开发者/运营身份权限不足。",
            ),
            Self::Choose(None) => paths.out(
                "⚠️ 在飞书页面新建应用，或选择一个现有应用（仅应用所有者/管理员可确认；现有应用只补齐缺失的权限、事件与回调）。",
            ),
            Self::Choose(Some(_)) => paths.out(
                "⚠️ 在飞书页面新建应用，或选择一个现有应用（仅应用所有者/管理员可确认；现有应用只补齐缺失项）。选择不同于当前配置的应用会替换本地凭证；若本机已认领机主，切换后需运行 `cola claim reset` 重新认领（open_id 按应用区分）。",
            ),
        }
    }

    fn prior(&self) -> Option<&FeishuConfig> {
        match self {
            Self::Create => None,
            Self::Update(prior) => Some(prior),
            Self::Choose(previous) => previous.as_ref(),
        }
    }

    fn rejects(&self, creds: &AppCredentials) -> bool {
        let Some(prior) = self.prior() else {
            return false;
        };
        let same_app = match self {
            Self::Update(_) => true,
            Self::Choose(_) => creds.client_id.trim() == prior.app_id.trim(),
            Self::Create => false,
        };
        same_app && creds.client_secret != prior.app_secret
    }

    fn switched_from<'a>(&'a self, creds: &AppCredentials) -> Option<&'a str> {
        match self {
            Self::Choose(Some(previous)) if previous.app_id.trim() != creds.client_id.trim() => {
                Some(previous.app_id.as_str())
            }
            _ => None,
        }
    }
}

struct BindRequest {
    paths: SetupPaths,
    options: DeviceFlowOptions,
    flow: BindFlow,
    config_baseline: config::ConfigBackup,
    interactive: bool,
}

async fn bind_and_persist(
    request: BindRequest,
    transport: &dyn DeviceFlowTransport,
    readback: &dyn SetupReadback,
    confirm_host: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
    probe: &dyn SetupProbe,
) -> anyhow::Result<SetupOutcome> {
    let BindRequest {
        paths,
        options,
        flow,
        config_baseline,
        interactive,
    } = request;
    flow.announce(&paths);
    let access_path = config::access_file_path(&paths.config_path, &paths.home);
    let mut flow_state = DeviceFlow::begin(transport, options).await?;
    let terminal = if interactive { detect_terminal_size() } else { None };
    paths.out(verification_display(
        flow_state.verification_url(),
        interactive,
        terminal,
    ));
    let creds = flow_state.wait(transport).await?;
    if flow.rejects(&creds) {
        anyhow::bail!(
            "⚠️ 飞书返回的 client_secret 与现有配置中的 app_secret 不一致（所选应用与当前配置相同，应用密钥可能已轮换）。为避免静默覆盖，未改写配置文件与机主记录；请核对开发者后台后手动更新 `[feishu] app_secret` 并运行 `cola config validate`。"
        );
    }

    let _setup_lock = config::SetupLock::acquire(&paths.config_path)?;
    if !config_baseline
        .unchanged()
        .map_err(|error| anyhow::anyhow!("检查配置文件 {} 状态失败：{error}", paths.config_path.display()))?
    {
        anyhow::bail!(
            "检测到配置文件 {} 已被另一个 `cola setup` 修改；为避免覆盖，本次未改写配置或机主记录。请重新运行 `cola setup`。",
            paths.config_path.display()
        );
    }
    let host_plan = plan_host_claim(
        &paths,
        &access_path,
        creds.user_info.as_ref(),
        interactive,
        confirm_host,
    )?;
    let written = config::write_credentials(&paths.config_path, &creds.client_id, &creds.client_secret)?;
    let host = match apply_host_claim(&access_path, host_plan) {
        Ok(host) => host,
        Err(error) => {
            let context = format!("未能持久化机主认领（{error}）");
            return Err(restore_config_after_failure(
                &config_baseline,
                &paths.config_path,
                &written,
                &context,
            ));
        }
    };
    paths.out(format!("已写入飞书应用凭证：{}", paths.config_path.display()));
    print_host_outcome(&host, &paths);
    if let Some(previous) = flow.switched_from(&creds)
        && matches!(&host, HostClaimOutcome::AlreadyClaimed)
    {
        paths.out(format!(
            "⚠️ 已将绑定的飞书应用从 {previous} 切换为 {}；当前机主 open_id 属于旧应用，请运行 `cola claim reset` 重新认领。",
            creds.client_id
        ));
    }

    let new_creds = FeishuConfig {
        app_id: creds.client_id.clone(),
        app_secret: creds.client_secret,
    };
    let readiness = match fetch_snapshot(readback, &new_creds, &new_creds.app_id).await {
        Ok(snapshot) => {
            let readiness = evaluate_readiness(&snapshot, &new_creds.app_id);
            paths.out(render_readiness(&readiness, &new_creds.app_id));
            Some(readiness)
        }
        Err(error) => {
            paths.out(format!(
                "⚠️ 无法读回应用状态（{error}）；可运行 `cola doctor` 稍后检查。"
            ));
            None
        }
    };
    let (scaffold, local_agent) = configure_and_preflight(&paths, probe).await;
    Ok(SetupOutcome {
        config_path: paths.config_path,
        readiness,
        host,
        local_agent: Some(local_agent),
        scaffold,
    })
}

fn restore_config_after_failure(
    backup: &config::ConfigBackup,
    path: &Path,
    written: &str,
    context: &str,
) -> anyhow::Error {
    match backup.restore_if_matches(written.as_bytes()) {
        Ok(true) => anyhow::anyhow!("{context}；已回滚配置改动，未更改机主记录。"),
        Ok(false) => anyhow::anyhow!(
            "{context}；检测到配置 {} 已被其他进程修改，未回滚该文件，请手动检查。",
            path.display()
        ),
        Err(error) => anyhow::anyhow!(
            "{context}；回滚配置 {} 失败（{error}），请手动检查该文件。",
            path.display()
        ),
    }
}

fn plan_host_claim(
    paths: &SetupPaths,
    access_path: &Path,
    scanner: Option<&UserInfo>,
    interactive: bool,
    confirm_host: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<HostClaimPlan> {
    let list = AccessList::load_read_only(access_path);
    if list.unsupported_version().is_some() {
        return Ok(HostClaimPlan::Leave(HostClaimOutcome::UnsupportedVersion));
    }
    if list.is_claimed() {
        return Ok(HostClaimPlan::Leave(HostClaimOutcome::AlreadyClaimed));
    }
    let Some(open_id) = scanner
        .and_then(|info| info.open_id.as_deref())
        .filter(|open_id| !open_id.trim().is_empty())
    else {
        return Ok(HostClaimPlan::Leave(HostClaimOutcome::NoIdentity));
    };
    if !interactive {
        return Ok(HostClaimPlan::Leave(HostClaimOutcome::NonInteractive));
    }
    paths.out(format!("扫码用户：{open_id}"));
    let prompt = format!("是否将扫码用户 {open_id} 设为这台机器的机主（Host）？[y/N] ");
    if confirm_host(&prompt)? {
        Ok(HostClaimPlan::Claim(open_id.to_string()))
    } else {
        Ok(HostClaimPlan::Leave(HostClaimOutcome::Declined))
    }
}

fn apply_host_claim(access_path: &Path, plan: HostClaimPlan) -> anyhow::Result<HostClaimOutcome> {
    match plan {
        HostClaimPlan::Claim(open_id) => {
            let mut list = AccessList::load(access_path);
            if list.claim(&open_id)? {
                Ok(HostClaimOutcome::Claimed(open_id))
            } else {
                Ok(HostClaimOutcome::AlreadyClaimed)
            }
        }
        HostClaimPlan::Leave(outcome) => Ok(outcome),
    }
}

fn host_outcome_message(outcome: &HostClaimOutcome) -> String {
    match outcome {
        HostClaimOutcome::Claimed(open_id) => format!("✅ 已将 {open_id} 设为机主（Host）。"),
        HostClaimOutcome::AlreadyClaimed => "机主已认领，保持原机主不变。".to_string(),
        HostClaimOutcome::Declined => claim_guidance("未设置机主。"),
        HostClaimOutcome::NonInteractive => claim_guidance("非交互环境不会自动认领机主。"),
        HostClaimOutcome::NoIdentity => claim_guidance("飞书未返回扫码用户身份，未设置机主。"),
        HostClaimOutcome::UnsupportedVersion => {
            "⚠️ Access List 声明了不支持的格式版本，未改写机主记录。".to_string()
        }
    }
}

fn print_host_outcome(outcome: &HostClaimOutcome, paths: &SetupPaths) {
    paths.out(host_outcome_message(outcome));
}

fn claim_guidance(prefix: &str) -> String {
    format!(
        "{prefix}cola 仍未认领：启动 cola 后从日志查看一次性认领码，并在飞书私聊中发送 `/claim <code>` 成为机主。"
    )
}

mod tests;
