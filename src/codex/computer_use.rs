//! Optional Windows Computer Use provider discovery and provisioning plan
//! (issue #1468, spec #1466, ADR-0142).
//!
//! The capability is **opt-in** (`[clients.<id>] computer_use = true`, default
//! off). Discovery is read-only and deterministic: the installed ChatGPT
//! Desktop package layout (`app/resources/cua_node`, `app/resources/codex.exe`
//! and bundled `unified-computer-use` plugin metadata) wins, and a matching
//! Desktop-launched plugin cache (`runtime + .mcp.json`) is the fallback.
//!
//! A plan is self-contained and sanitized: it uses the active `CODEX_HOME` and
//! the resolved bundle `codex.exe` as `CODEX_CLI_PATH`, never copies Desktop's
//! per-launch environment, pipes (`SKY_CUA_NATIVE_PIPE*`,
//! `BROWSER_USE_ACCESS_*`), `artifact_session`, `features.*`, `node_repl` or
//! `codex_app` overrides. When the Desktop runtime also carries the helper
//! executable, cola routes `cua_repl` through its own deterministic named pipe
//! host (`SKY_CUA_NATIVE_PIPE*` point at cola's pipe) and keeps node_repl's
//! sandbox enabled. If the helper layout is absent or changes, the plan falls
//! back to `--disable-sandbox` scoped only to the `cua_repl` server.
//! Model-facing instruction fields come from a cache entry only when its
//! plugin version matches the installed package (and both runtime versions
//! match when reported); otherwise the package-only fallback stays minimal.
//! `NODE_REPL_TOOL_OVERRIDES` is JSON-sanitized against forbidden override
//! keys at any depth and omitted when unparseable or empty.
//!
//! On a fresh `CODEX_HOME` the helper may write the standard
//! `notify = [<runtime>, "turn-ended"]` entry into `$CODEX_HOME/config.toml`;
//! cola documents that side effect and never vendors or downloads the runtime.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::codex::computer_use_host::{
    SUPPORTED_HELPER_VERSION, helper_package_version, helper_path, helper_pipe_name,
};
use crate::codex::diagnostics;
use crate::codex::discovery::Environment;
use crate::codex::installation::DesktopInstallation;
use crate::status::Check;

/// The MCP server name cola provisions for Computer Use.
pub(crate) const SERVER_NAME: &str = "cua_repl";
/// The doctor row label for the capability.
pub(crate) const CHECK_LABEL: &str = "Codex Computer Use";

const PACKAGE_RESOURCES: &str = "app/resources";
const RUNTIME_DIR: &str = "cua_node";
const RUNTIME_EXECUTABLE: &str = "bin/node_repl.exe";
const NODE_EXECUTABLE: &str = "bin/node.exe";
const ROOT_NODE_EXECUTABLE: &str = "node.exe";
const BUNDLE_EXECUTABLE: &str = "codex.exe";
const PLUGIN_TEMPLATE: &str = "plugins/openai-bundled/plugins/unified-computer-use";
const PLUGIN_MARKETPLACE: &str = "openai-bundled";
const PLUGIN_NAME: &str = "unified-computer-use";

const REQUIRED_ARG_BROWSER: &str = "--require-browser-access";
const REQUIRED_ARG_SANDBOX: &str = "--disable-sandbox";
const TRUSTED_SERVICES: &str = r#"{"sky":"@oai/sky/service"}"#;
const JS_BANNER: &str = r#"await import("@oai/cua/tinyskyAlt");"#;
const ENABLED_SURFACES: &str = "computer";
const UNTRUSTED_ALLOWLIST: &str = "CUA_REPL_ENABLED_SURFACES";
const LAZY_TRUSTED_WORKER: &str = "0";

const REMEDY: &str = "修复或重装 ChatGPT Desktop（OpenAI.Codex），确认安装包内存在 \
    `app/resources/cua_node/bin/node_repl.exe`、`app/resources/cua_node/bin/node.exe` 与 \
    `app/resources/codex.exe`；若刚升级 Desktop，请打开并重启一次以刷新其 runtime/插件缓存，\
    然后重新运行 `cola doctor`";

/// The host platform Computer Use discovery runs on. Injectable so fixtures
/// exercise the Windows layout from any host; non-Windows is unsupported
/// without an error or panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ComputerUsePlatform {
    Windows,
    Unsupported,
}

impl ComputerUsePlatform {
    pub(crate) fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Unsupported
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Unsupported => "unsupported",
        }
    }

    pub(crate) fn is_supported(self) -> bool {
        matches!(self, Self::Windows)
    }
}

/// Which discovery source selected the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderSource {
    DesktopPackage,
    DesktopCache,
}

impl ProviderSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::DesktopPackage => "desktop-package",
            Self::DesktopCache => "desktop-cache",
        }
    }
}

/// Whether model-facing instruction fields came from the cache or only the
/// validated minimal package environment exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstructionSource {
    DesktopCache,
    PackageOnlyMinimal,
}

impl InstructionSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::DesktopCache => "desktop-cache-rich",
            Self::PackageOnlyMinimal => "package-only-minimal",
        }
    }
}

/// A validated Computer Use runtime and bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComputerUseProvider {
    pub(crate) source: ProviderSource,
    pub(crate) runtime_root: PathBuf,
    pub(crate) node_repl: PathBuf,
    pub(crate) node: PathBuf,
    pub(crate) codex_bundle: PathBuf,
    pub(crate) runtime_version: Option<String>,
    pub(crate) bundle_version: Option<String>,
    pub(crate) plugin_version: Option<String>,
    pub(crate) plugin_template: Option<PathBuf>,
    pub(crate) cache_entry: Option<PathBuf>,
    /// Desktop's Windows helper when the runtime contains it (#1469); `None`
    /// keeps the legacy `--disable-sandbox` plan.
    pub(crate) helper_command: Option<PathBuf>,
    pub(crate) instructions: InstructionSource,
    pub(crate) model_env: BTreeMap<String, String>,
    pub(crate) model_fields: BTreeMap<String, String>,
}

/// Named reasons a provider could not be resolved, each carrying the checked
/// path so diagnostics never send the user to a guessed location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnavailableKind {
    DesktopNotInstalled,
    DesktopQueryFailed,
    PackageLocationMissing,
    PackageRuntimeMissing,
    PackageNodeReplMissing,
    PackageNodeMissing,
    PackageBundleMissing,
    PackagePluginMissing,
    PackagePluginMetadataMissing,
    CacheEntryMissing,
    CacheEntryInvalid,
    CacheRuntimeMissing,
    CacheNodeMissing,
    CacheBundleMissing,
}

impl UnavailableKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::DesktopNotInstalled => "desktop-not-installed",
            Self::DesktopQueryFailed => "desktop-query-failed",
            Self::PackageLocationMissing => "package-location-missing",
            Self::PackageRuntimeMissing => "package-runtime-missing",
            Self::PackageNodeReplMissing => "package-node-repl-missing",
            Self::PackageNodeMissing => "package-node-missing",
            Self::PackageBundleMissing => "package-bundle-missing",
            Self::PackagePluginMissing => "package-plugin-missing",
            Self::PackagePluginMetadataMissing => "package-plugin-metadata-missing",
            Self::CacheEntryMissing => "cache-entry-missing",
            Self::CacheEntryInvalid => "cache-entry-invalid",
            Self::CacheRuntimeMissing => "cache-runtime-missing",
            Self::CacheNodeMissing => "cache-node-missing",
            Self::CacheBundleMissing => "cache-bundle-missing",
        }
    }
}

/// A named unavailable result with the path that was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProviderUnavailable {
    pub(crate) kind: UnavailableKind,
    pub(crate) path: PathBuf,
    pub(crate) detail: String,
}

impl fmt::Display for ProviderUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} (`{}`): {}",
            self.kind.as_str(),
            self.path.display(),
            self.detail
        )
    }
}

/// Result of deterministic provider discovery. Unsupported is distinct from
/// unavailable, and neither is a hard error that blocks chat startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProviderDiscovery {
    Available(Box<ComputerUseProvider>),
    Unsupported { reason: String },
    Unavailable(ProviderUnavailable),
}

/// How `cua_repl` reaches Computer Use without disabling node_repl's sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HelperMode {
    /// The cola daemon hosts the Desktop helper over a deterministic named pipe.
    HelperHost,
    /// Legacy opt-in `--disable-sandbox` fallback when the helper is absent.
    LegacyDisableSandbox,
}

impl HelperMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::HelperHost => "helper-host",
            Self::LegacyDisableSandbox => "legacy-disable-sandbox",
        }
    }
}

/// A pure provisioning plan: the sanitized `mcp_servers.cua_repl` override and
/// its provenance. Only `thread/start` for a cola-created thread carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProvisioningPlan {
    pub(crate) provider: ComputerUseProvider,
    pub(crate) instructions: InstructionSource,
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) model_fields: BTreeMap<String, String>,
    pub(crate) helper_mode: HelperMode,
    pub(crate) helper_pipe: Option<String>,
}

impl ProvisioningPlan {
    /// The sanitized `config` override merged into a cola-created
    /// `thread/start` request: `{ "mcp_servers": { "cua_repl": { ... } } }`.
    pub(crate) fn config(&self) -> Value {
        let mut server = serde_json::Map::new();
        server.insert("command".to_string(), json!(self.command));
        server.insert("args".to_string(), json!(self.args));
        server.insert("env".to_string(), json!(self.env));
        for (key, value) in &self.model_fields {
            server.insert(key.clone(), json!(value));
        }
        let mut servers = serde_json::Map::new();
        servers.insert(SERVER_NAME.to_string(), Value::Object(server));
        json!({ "mcp_servers": Value::Object(servers) })
    }
}

/// Discover the provider for an environment on an explicit platform.
pub(crate) fn discover_environment(
    environment: &Environment,
    platform: ComputerUsePlatform,
) -> ProviderDiscovery {
    discover(platform, &environment.home, &environment.desktop)
}

/// Resolve the start-only provisioning plan when the capability is enabled and
/// a provider is available; disabled, unsupported and unavailable all return
/// `None` so a new thread starts normally without `cua_repl`.
pub(crate) fn provisioning_plan_for_environment(
    enabled: bool,
    environment: &Environment,
    platform: ComputerUsePlatform,
) -> Option<ProvisioningPlan> {
    if !enabled {
        return None;
    }
    match discover_environment(environment, platform) {
        ProviderDiscovery::Available(provider) => Some(build_plan(&provider, &environment.home)),
        ProviderDiscovery::Unsupported { .. } | ProviderDiscovery::Unavailable(_) => None,
    }
}

/// Discover the provider from an active `CODEX_HOME`, detected Desktop
/// installation and platform. Reads only metadata/config files; never spawns
/// or downloads anything.
pub(crate) fn discover(
    platform: ComputerUsePlatform,
    codex_home: &Path,
    desktop: &DesktopInstallation,
) -> ProviderDiscovery {
    if !platform.is_supported() {
        return ProviderDiscovery::Unsupported {
            reason: format!(
                "Computer Use runtime is Windows-only; this host is `{}`",
                platform.as_str()
            ),
        };
    }
    match package_provider(desktop) {
        Ok(mut provider) => {
            if let Ok(cache) = cache_provider(codex_home, desktop)
                && cache_matches_package(&provider, &cache)
            {
                provider.merge_cache_model_facing(cache);
            }
            ProviderDiscovery::Available(Box::new(provider))
        }
        Err(package_error) => match cache_provider(codex_home, desktop) {
            Ok(provider) => ProviderDiscovery::Available(Box::new(provider)),
            Err(cache_error) => {
                let prefer_cache = !desktop.installed
                    && desktop.query_error.is_none()
                    && cache_error.kind != UnavailableKind::CacheEntryMissing;
                ProviderDiscovery::Unavailable(if prefer_cache { cache_error } else { package_error })
            }
        },
    }
}

impl ComputerUseProvider {
    /// Keep the package's runtime, command, bundle and plugin metadata, but
    /// borrow the matching cache entry's sanitized model-facing fields.
    fn merge_cache_model_facing(&mut self, cache: ComputerUseProvider) {
        self.cache_entry = cache.cache_entry;
        self.instructions = InstructionSource::DesktopCache;
        self.model_env = cache.model_env;
        self.model_fields = cache.model_fields;
    }
}

/// A cache entry may lend model-facing fields only when its plugin version
/// equals the installed package's plugin version, and when both report a
/// runtime version those must agree too. Otherwise the package provider stays
/// untouched and marked minimal.
fn cache_matches_package(package: &ComputerUseProvider, cache: &ComputerUseProvider) -> bool {
    let plugin_matches = matches!(
        (&package.plugin_version, &cache.plugin_version),
        (Some(package), Some(cache)) if package == cache
    );
    let runtime_matches = match (&package.runtime_version, &cache.runtime_version) {
        (Some(package), Some(cache)) => package == cache,
        _ => true,
    };
    plugin_matches && runtime_matches
}

/// Build the pure sanitized plan. Required values are derived from the
/// validated provider and active home; cache-provided model-facing fields are
/// added only after forbidden keys are stripped, and never overwrite required
/// keys.
pub(crate) fn build_plan(provider: &ComputerUseProvider, codex_home: &Path) -> ProvisioningPlan {
    build_plan_with_helper_pipe(provider, codex_home, helper_pipe_name())
}

fn build_plan_with_helper_pipe(
    provider: &ComputerUseProvider,
    codex_home: &Path,
    helper_pipe: String,
) -> ProvisioningPlan {
    let mut env = required_env(provider, codex_home);
    let helper_mode = if provider.helper_command.is_some() {
        env.insert("SKY_CUA_NATIVE_PIPE".to_string(), "1".to_string());
        env.insert("SKY_CUA_NATIVE_PIPE_DIRECTORY".to_string(), helper_pipe.clone());
        HelperMode::HelperHost
    } else {
        HelperMode::LegacyDisableSandbox
    };
    for (key, value) in &provider.model_env {
        if is_forbidden_env_key(key) {
            continue;
        }
        let already_present = env.keys().any(|existing| existing.eq_ignore_ascii_case(key));
        if already_present {
            continue;
        }
        if is_tool_overrides_env_key(key) {
            if let Some(safe) = sanitize_tool_overrides(value) {
                env.insert(key.clone(), safe);
            }
        } else {
            env.insert(key.clone(), value.clone());
        }
    }
    let model_fields = provider
        .model_fields
        .iter()
        .filter(|(key, _)| !is_forbidden_config_key(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let args = match helper_mode {
        HelperMode::HelperHost => vec![REQUIRED_ARG_BROWSER.to_string()],
        HelperMode::LegacyDisableSandbox => {
            vec![REQUIRED_ARG_BROWSER.to_string(), REQUIRED_ARG_SANDBOX.to_string()]
        }
    };
    let helper_pipe = matches!(helper_mode, HelperMode::HelperHost).then_some(helper_pipe);
    ProvisioningPlan {
        provider: provider.clone(),
        instructions: provider.instructions,
        command: provider
            .runtime_root
            .join(RUNTIME_EXECUTABLE)
            .display()
            .to_string(),
        args,
        env,
        model_fields,
        helper_mode,
        helper_pipe,
    }
}

fn required_env(provider: &ComputerUseProvider, codex_home: &Path) -> BTreeMap<String, String> {
    // node_repl resolves its bundled @oai packages from `<runtime>/bin/node_modules`
    // and only imports them when that directory is trusted (#1467 Windows acceptance).
    let module_dir = provider
        .runtime_root
        .join("bin")
        .join("node_modules")
        .display()
        .to_string();
    let mut env = BTreeMap::new();
    env.insert(
        "NODE_REPL_NODE_PATH".to_string(),
        provider.node.display().to_string(),
    );
    env.insert("NODE_REPL_NODE_MODULE_DIRS".to_string(), module_dir.clone());
    env.insert("NODE_REPL_TRUSTED_CODE_PATHS".to_string(), module_dir);
    env.insert(
        "NODE_REPL_TRUSTED_SERVICES".to_string(),
        TRUSTED_SERVICES.to_string(),
    );
    env.insert("NODE_REPL_JS_BANNER".to_string(), JS_BANNER.to_string());
    env.insert(
        "CUA_REPL_ENABLED_SURFACES".to_string(),
        ENABLED_SURFACES.to_string(),
    );
    env.insert(
        "NODE_REPL_UNTRUSTED_ENV_ALLOWLIST".to_string(),
        UNTRUSTED_ALLOWLIST.to_string(),
    );
    env.insert(
        "NODE_REPL_LAZY_TRUSTED_WORKER".to_string(),
        LAZY_TRUSTED_WORKER.to_string(),
    );
    env.insert("CODEX_HOME".to_string(), codex_home.display().to_string());
    env.insert(
        "CODEX_CLI_PATH".to_string(),
        provider.codex_bundle.display().to_string(),
    );
    env
}

fn package_provider(desktop: &DesktopInstallation) -> Result<ComputerUseProvider, ProviderUnavailable> {
    if let Some(error) = &desktop.query_error {
        return Err(unavailable(
            UnavailableKind::DesktopQueryFailed,
            PathBuf::from(PACKAGE_RESOURCES),
            format!("无法查询 ChatGPT Desktop 安装：{error}"),
        ));
    }
    if !desktop.installed {
        return Err(unavailable(
            UnavailableKind::DesktopNotInstalled,
            PathBuf::from(PACKAGE_RESOURCES),
            "未检测到 ChatGPT Desktop（OpenAI.Codex）安装包".to_string(),
        ));
    }
    let Some(location) = &desktop.install_location else {
        return Err(unavailable(
            UnavailableKind::PackageLocationMissing,
            PathBuf::from(PACKAGE_RESOURCES),
            "ChatGPT Desktop 已安装，但无法定位 Appx 安装目录".to_string(),
        ));
    };
    let resources = location.join(PACKAGE_RESOURCES);
    let runtime_root = resources.join(RUNTIME_DIR);
    if !runtime_root.is_dir() {
        return Err(unavailable(
            UnavailableKind::PackageRuntimeMissing,
            runtime_root,
            "Desktop 安装包缺少 resources/cua_node".to_string(),
        ));
    }
    let node_repl = runtime_root.join(RUNTIME_EXECUTABLE);
    if !node_repl.is_file() {
        return Err(unavailable(
            UnavailableKind::PackageNodeReplMissing,
            node_repl,
            "Desktop 安装包的 cua_node 缺少 bin/node_repl.exe".to_string(),
        ));
    }
    let node = resolve_node(&runtime_root).ok_or_else(|| {
        unavailable(
            UnavailableKind::PackageNodeMissing,
            runtime_root.join(NODE_EXECUTABLE),
            "Desktop 安装包的 cua_node 缺少 bin/node.exe（或 node.exe）".to_string(),
        )
    })?;
    let codex_bundle = resources.join(BUNDLE_EXECUTABLE);
    if !codex_bundle.is_file() {
        return Err(unavailable(
            UnavailableKind::PackageBundleMissing,
            codex_bundle,
            "Desktop 安装包缺少 resources/codex.exe".to_string(),
        ));
    }
    let plugin_template = resources.join(PLUGIN_TEMPLATE);
    if !plugin_template.is_dir() {
        return Err(unavailable(
            UnavailableKind::PackagePluginMissing,
            plugin_template,
            "Desktop 安装包缺少内置 unified-computer-use 插件模板".to_string(),
        ));
    }
    let plugin_version = plugin_metadata_version(&plugin_template).ok_or_else(|| {
        unavailable(
            UnavailableKind::PackagePluginMetadataMissing,
            plugin_template.clone(),
            "Desktop 安装包的 unified-computer-use 插件模板缺少版本元数据".to_string(),
        )
    })?;
    let helper_command = crate::codex::computer_use_host::existing_helper(&runtime_root);
    Ok(ComputerUseProvider {
        source: ProviderSource::DesktopPackage,
        runtime_version: manifest_version(&runtime_root.join("manifest.json")),
        bundle_version: desktop.bundled_version.clone(),
        plugin_version: Some(plugin_version),
        runtime_root,
        node_repl,
        node,
        codex_bundle,
        plugin_template: Some(plugin_template),
        cache_entry: None,
        helper_command,
        instructions: InstructionSource::PackageOnlyMinimal,
        model_env: BTreeMap::new(),
        model_fields: BTreeMap::new(),
    })
}

fn cache_provider(
    codex_home: &Path,
    desktop: &DesktopInstallation,
) -> Result<ComputerUseProvider, ProviderUnavailable> {
    let plugin_base = codex_home
        .join("plugins")
        .join("cache")
        .join(PLUGIN_MARKETPLACE)
        .join(PLUGIN_NAME);
    let mut unusable = Vec::new();
    let Some(version) = diagnostics::active_plugin_version(&plugin_base, &mut unusable) else {
        return Err(unavailable(
            UnavailableKind::CacheEntryMissing,
            plugin_base.join("<version>").join(".mcp.json"),
            "未找到 Desktop 启动缓存中的 unified-computer-use 插件".to_string(),
        ));
    };
    let entry_dir = plugin_base.join(&version);
    let mcp_path = entry_dir.join(".mcp.json");
    let raw = std::fs::read_to_string(&mcp_path).map_err(|error| {
        unavailable(
            UnavailableKind::CacheEntryMissing,
            mcp_path.clone(),
            format!("无法读取插件缓存 `.mcp.json`：{error}"),
        )
    })?;
    let parsed: Value = serde_json::from_str(&raw).map_err(|error| {
        unavailable(
            UnavailableKind::CacheEntryInvalid,
            mcp_path.clone(),
            format!("无法解析插件缓存 `.mcp.json`：{error}"),
        )
    })?;
    let server = parsed
        .get("mcpServers")
        .and_then(|servers| servers.get(SERVER_NAME))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            unavailable(
                UnavailableKind::CacheEntryInvalid,
                mcp_path.clone(),
                format!("插件缓存缺少 `mcpServers.{SERVER_NAME}` 对象"),
            )
        })?;
    let command = server
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.is_empty())
        .ok_or_else(|| {
            unavailable(
                UnavailableKind::CacheEntryInvalid,
                mcp_path.clone(),
                format!("插件缓存缺少 `mcpServers.{SERVER_NAME}.command`"),
            )
        })?;
    let (runtime_root, node_repl) = cache_command_runtime(command)?;
    let env = string_env(server.get("env"));
    let node = cache_node(&runtime_root, &env)?;
    let codex_bundle = resolve_cache_bundle(desktop).ok_or_else(|| {
        unavailable(
            UnavailableKind::CacheBundleMissing,
            expected_cache_bundle(desktop),
            "找不到与 Desktop 插件缓存匹配的 resources/codex.exe".to_string(),
        )
    })?;
    let (model_env, model_fields) = model_facing(&env, server);
    Ok(ComputerUseProvider {
        source: ProviderSource::DesktopCache,
        runtime_version: manifest_version(&runtime_root.join("manifest.json")),
        bundle_version: desktop.bundled_version.clone(),
        plugin_version: Some(version),
        plugin_template: None,
        cache_entry: Some(mcp_path),
        helper_command: crate::codex::computer_use_host::existing_helper(&runtime_root),
        instructions: InstructionSource::DesktopCache,
        runtime_root,
        node_repl,
        node,
        codex_bundle,
        model_env,
        model_fields,
    })
}

fn resolve_cache_bundle(desktop: &DesktopInstallation) -> Option<PathBuf> {
    let from_desktop = desktop.bundled_path.clone().filter(|path| path.is_file());
    from_desktop.or_else(|| {
        desktop
            .install_location
            .as_ref()
            .map(|location| location.join(PACKAGE_RESOURCES).join(BUNDLE_EXECUTABLE))
            .filter(|path| path.is_file())
    })
}

fn expected_cache_bundle(desktop: &DesktopInstallation) -> PathBuf {
    desktop
        .bundled_path
        .clone()
        .or_else(|| {
            desktop
                .install_location
                .as_ref()
                .map(|location| location.join(PACKAGE_RESOURCES).join(BUNDLE_EXECUTABLE))
        })
        .unwrap_or_else(|| PathBuf::from(PACKAGE_RESOURCES).join(BUNDLE_EXECUTABLE))
}

fn resolve_node(runtime_root: &Path) -> Option<PathBuf> {
    [
        runtime_root.join(NODE_EXECUTABLE),
        runtime_root.join(ROOT_NODE_EXECUTABLE),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

/// Validate the cache entry's optional `NODE_REPL_NODE_PATH` strictly against
/// the runtime's own node executable, rather than accepting any existing file.
fn cache_node(runtime_root: &Path, env: &BTreeMap<String, String>) -> Result<PathBuf, ProviderUnavailable> {
    let Some(raw) = env.get("NODE_REPL_NODE_PATH") else {
        return resolve_node(runtime_root).ok_or_else(|| {
            unavailable(
                UnavailableKind::CacheNodeMissing,
                runtime_root.join(NODE_EXECUTABLE),
                "插件缓存引用的 cua_node 缺少 node.exe".to_string(),
            )
        });
    };
    let provided = normalize_path(Path::new(raw));
    let matched = [NODE_EXECUTABLE, ROOT_NODE_EXECUTABLE]
        .into_iter()
        .map(|relative| normalize_path(&runtime_root.join(relative)))
        .find(|candidate| paths_eq_ignore_ascii_case(&provided, candidate));
    let Some(matched) = matched else {
        return Err(unavailable(
            UnavailableKind::CacheEntryInvalid,
            provided,
            format!("插件缓存 `NODE_REPL_NODE_PATH` 必须指向 runtime 内的 node.exe，实际为 `{raw}`"),
        ));
    };
    if !matched.is_file() {
        return Err(unavailable(
            UnavailableKind::CacheNodeMissing,
            matched,
            "插件缓存引用的 cua_node 缺少 node.exe".to_string(),
        ));
    }
    Ok(matched)
}

fn paths_eq_ignore_ascii_case(left: &Path, right: &Path) -> bool {
    let mut left = left.components();
    let mut right = right.components();
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(left), Some(right)) => {
                let left = left.as_os_str().to_string_lossy();
                let right = right.as_os_str().to_string_lossy();
                if !left.eq_ignore_ascii_case(&right) {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

fn cache_command_runtime(command: &str) -> Result<(PathBuf, PathBuf), ProviderUnavailable> {
    let command = PathBuf::from(command);
    let Some(runtime_root) = cache_runtime_root(&command) else {
        return Err(unavailable(
            UnavailableKind::CacheEntryInvalid,
            command,
            "插件缓存 `mcpServers.cua_repl.command` 必须为 `<runtime>/bin/node_repl.exe`".to_string(),
        ));
    };
    let node_repl = runtime_root.join(RUNTIME_EXECUTABLE);
    if !node_repl.is_file() {
        return Err(unavailable(
            UnavailableKind::CacheRuntimeMissing,
            node_repl,
            "Desktop 插件缓存引用的 cua_repl runtime 不存在".to_string(),
        ));
    }
    Ok((runtime_root, node_repl))
}

/// A cache command must literally be `<runtime>/bin/node_repl.exe`.
/// Normalize `.`/`..` components and compare Windows-path names
/// case-insensitively, so an existing-but-wrong executable is never
/// accepted as the runtime.
fn cache_runtime_root(command: &Path) -> Option<PathBuf> {
    let normalized = normalize_path(command);
    let parent = normalized.parent()?;
    let expected_name = Path::new(RUNTIME_EXECUTABLE);
    let expected_file = expected_name.file_name()?;
    let expected_bin = expected_name.parent()?.file_name()?;
    let file_name = normalized.file_name()?;
    let parent_name = parent.file_name()?;
    if !file_name.eq_ignore_ascii_case(expected_file) || !parent_name.eq_ignore_ascii_case(expected_bin) {
        return None;
    }
    let runtime_root = parent.parent()?;
    (!runtime_root.as_os_str().is_empty()).then(|| runtime_root.to_path_buf())
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if has_normal {
                    normalized.pop();
                    has_normal = matches!(normalized.components().next_back(), Some(Component::Normal(_)));
                } else if !matches!(
                    normalized.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    normalized.push(component.as_os_str());
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                normalized.push(component.as_os_str());
                has_normal = false;
            }
            Component::Normal(_) => {
                normalized.push(component.as_os_str());
                has_normal = true;
            }
        }
    }
    normalized
}

fn string_env(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if let Some(object) = value.and_then(Value::as_object) {
        for (key, value) in object {
            if let Some(text) = value.as_str() {
                env.insert(key.clone(), text.to_string());
            }
        }
    }
    env
}

fn manifest_version(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    ["version", "runtimeVersion", "buildId"]
        .into_iter()
        .find_map(|key| value.get(key).and_then(Value::as_str))
        .map(str::to_string)
}

fn plugin_metadata_version(plugin_dir: &Path) -> Option<String> {
    [
        plugin_dir.join("manifest.json"),
        plugin_dir.join(".codex-plugin").join("plugin.json"),
        plugin_dir.join("plugin.json"),
    ]
    .into_iter()
    .find_map(|path| manifest_version(&path))
}

fn model_facing(
    env: &BTreeMap<String, String>,
    server: &serde_json::Map<String, Value>,
) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut model_env = BTreeMap::new();
    for (key, value) in env {
        if is_forbidden_env_key(key) || !is_model_facing_env_key(key) {
            continue;
        }
        if is_tool_overrides_env_key(key) {
            if let Some(safe) = sanitize_tool_overrides(value) {
                model_env.insert(key.clone(), safe);
            }
        } else {
            model_env.insert(key.clone(), value.clone());
        }
    }
    let model_fields = server
        .iter()
        .filter(|(key, _)| {
            !matches!(key.as_str(), "command" | "args" | "env")
                && !is_forbidden_config_key(key)
                && is_model_facing_field(key)
        })
        .filter_map(|(key, value)| value.as_str().map(|text| (key.clone(), text.to_string())))
        .collect();
    (model_env, model_fields)
}

fn is_model_facing_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("INSTRUCTION") || upper.contains("CONFIRMATION") || is_tool_overrides_env_key(key)
}

fn is_tool_overrides_env_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("NODE_REPL_TOOL_OVERRIDES")
}

/// Parse the cache's `NODE_REPL_TOOL_OVERRIDES` JSON (object or array) and
/// recursively strip every forbidden override key, re-serializing canonical
/// compact JSON. Unparseable, non-container or empty sanitized results fail
/// closed as `None` so raw unknown content is never copied.
fn sanitize_tool_overrides(raw: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    if !matches!(parsed, Value::Object(_) | Value::Array(_)) {
        return None;
    }
    let sanitized = sanitize_override_value(parsed)?;
    serde_json::to_string(&sanitized).ok()
}

fn sanitize_override_value(value: Value) -> Option<Value> {
    match value {
        Value::Object(object) => {
            let mut retained = Vec::new();
            for (key, value) in object {
                if is_forbidden_config_key(&key) {
                    continue;
                }
                if let Some(value) = sanitize_override_value(value) {
                    retained.push((key, value));
                }
            }
            if retained.is_empty() {
                return None;
            }
            retained.sort_by(|(left, _), (right, _)| left.cmp(right));
            let mut sanitized = serde_json::Map::new();
            for (key, value) in retained {
                sanitized.insert(key, value);
            }
            Some(Value::Object(sanitized))
        }
        Value::Array(items) => {
            let mut sanitized = Vec::new();
            for item in items {
                if let Some(item) = sanitize_override_value(item) {
                    sanitized.push(item);
                }
            }
            (!sanitized.is_empty()).then_some(Value::Array(sanitized))
        }
        scalar => Some(scalar),
    }
}

fn is_model_facing_field(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("instruction") || lower.contains("confirmation") || lower.contains("tool_overrides")
}

/// Never copy Desktop's per-launch pipes, browser-access override env or
/// artifact session overrides into cola's plan. Windows env names are
/// case-insensitive, so the comparison must be too.
pub(crate) fn is_forbidden_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("SKY_CUA_NATIVE_PIPE")
        || upper.starts_with("BROWSER_USE_ACCESS_")
        || upper.starts_with("BROWSER_USE_")
        || upper.starts_with("ARTIFACT_SESSION")
}

fn is_forbidden_config_key(key: &str) -> bool {
    key.split('.').any(|segment| {
        matches!(
            segment.to_ascii_lowercase().as_str(),
            "artifact_session" | "node_repl" | "codex_app" | "features"
        )
    })
}

fn unavailable(kind: UnavailableKind, path: PathBuf, detail: String) -> ProviderUnavailable {
    ProviderUnavailable { kind, path, detail }
}

fn helper_mode_detail(plan: &ProvisioningPlan) -> String {
    let mode = plan.helper_mode.as_str();
    match plan.helper_mode {
        HelperMode::HelperHost => format!(
            "Computer Use 传输模式 {mode}（named pipe `{}` 由 cola 托管，helper `{}`，node_repl 沙箱保持启用）",
            plan.helper_pipe.as_deref().unwrap_or(""),
            plan.provider
                .helper_command
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        ),
        HelperMode::LegacyDisableSandbox => {
            let helper = helper_path(&plan.provider.runtime_root);
            let reason = if helper.is_file() {
                let version =
                    helper_package_version(&plan.provider.runtime_root).unwrap_or_else(|| "未知".to_string());
                format!(
                    "helper `{}` 的 `@oai/sky` 版本 {version} 未经探针验证（需要 {SUPPORTED_HELPER_VERSION}）",
                    helper.display()
                )
            } else {
                format!("未找到 helper `{}`", helper.display())
            };
            format!("Computer Use 传输模式 {mode}（{reason}，回退 `--disable-sandbox`，仅作用于 `cua_repl`）")
        }
    }
}

fn provider_summary(provider: &ComputerUseProvider) -> String {
    let runtime_version = provider.runtime_version.as_deref().unwrap_or("版本未知");
    let bundle_version = provider.bundle_version.as_deref().unwrap_or("版本未知");
    let plugin = provider
        .plugin_version
        .as_deref()
        .map(|version| format!("；插件版本 {version}"))
        .unwrap_or_default();
    let instructions = format!(
        "配置来源 {}（{}）",
        provider.instructions.as_str(),
        match provider.instructions {
            InstructionSource::DesktopCache => "模型说明来自 Desktop 插件缓存",
            InstructionSource::PackageOnlyMinimal => "未找到匹配缓存，使用安装包最小环境",
        }
    );
    format!(
        "来源 {}；runtime `{}`（版本 {runtime_version}）；bundle `{}`（版本 {bundle_version}）{plugin}；{instructions}",
        provider.source.as_str(),
        provider.runtime_root.display(),
        provider.codex_bundle.display()
    )
}

/// The Codex-only doctor row: reports the resolved paths/version and
/// enabled/disabled/unsupported state, with a named failure and remedy when
/// enabled but unavailable.
pub(crate) fn doctor_check_for_platform(
    enabled: bool,
    environment: &Environment,
    platform: ComputerUsePlatform,
) -> Check {
    let discovery = discover_environment(environment, platform);
    match discovery {
        ProviderDiscovery::Unsupported { reason } => {
            if enabled {
                Check::warn(
                    CHECK_LABEL,
                    format!(
                        "已启用（computer_use = true），但不受支持：{reason}；不会注入 `mcp_servers.cua_repl`，也可关闭 `computer_use` 消除此警告"
                    ),
                )
            } else {
                Check::pass(
                    CHECK_LABEL,
                    format!("未启用（computer_use = false）；不受支持：{reason}"),
                )
            }
        }
        ProviderDiscovery::Available(provider) => {
            let plan = build_plan(&provider, &environment.home);
            let summary = provider_summary(&plan.provider);
            let transport = helper_mode_detail(&plan);
            if enabled {
                Check::pass(
                    CHECK_LABEL,
                    format!(
                        "已启用（computer_use = true）；{summary}；{transport}；`cua_repl` 计划已解析，将只在新建的 cola 线程的 `thread/start` 上注入（adopted 线程与 `thread/resume` 从不携带）；首次在全新 CODEX_HOME 上使用时 helper 可能写入 `notify = [<runtime>, \"turn-ended\"]`"
                    ),
                )
            } else {
                Check::pass(
                    CHECK_LABEL,
                    format!("未启用（computer_use = false，信息项）；{summary}；{transport}"),
                )
            }
        }
        ProviderDiscovery::Unavailable(error) => {
            if enabled {
                Check::fail(
                    CHECK_LABEL,
                    format!(
                        "已启用（computer_use = true），但 Computer Use runtime 不可用：{error}；修复建议：{REMEDY}"
                    ),
                )
            } else {
                Check::pass(
                    CHECK_LABEL,
                    format!("未启用（computer_use = false）；{error}；启用前需先修复：{REMEDY}"),
                )
            }
        }
    }
}

/// The Codex Computer Use doctor row when the shared Codex environment cannot
/// be resolved (for example a relative `CODEX_HOME`). Mirrors
/// [`doctor_check_for_platform`]'s enabled/disabled and unsupported wording
/// without guessing a path.
pub(crate) fn doctor_check_for_environment_error(
    enabled: bool,
    error: &str,
    platform: ComputerUsePlatform,
) -> Check {
    if !platform.is_supported() {
        return if enabled {
            Check::warn(
                CHECK_LABEL,
                format!(
                    "已启用（computer_use = true），但不受支持：Computer Use runtime is Windows-only；同时无法解析 Codex 环境：{error}；不会注入 `mcp_servers.cua_repl`，也可关闭 `computer_use` 消除此警告"
                ),
            )
        } else {
            Check::pass(
                CHECK_LABEL,
                format!(
                    "未启用（computer_use = false）；不受支持：Computer Use runtime is Windows-only；无法解析 Codex 环境：{error}"
                ),
            )
        };
    }
    let remedy = "请将 CODEX_HOME 设置为绝对路径（或取消该变量以使用 ~/.codex），然后重新运行 `cola doctor`";
    if enabled {
        Check::fail(
            CHECK_LABEL,
            format!("已启用（computer_use = true），但无法解析 Codex 环境：{error}；修复建议：{remedy}"),
        )
    } else {
        Check::pass(
            CHECK_LABEL,
            format!("未启用（computer_use = false）；无法解析 Codex 环境：{error}；启用前需先修复：{remedy}"),
        )
    }
}
