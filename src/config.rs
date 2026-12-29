use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

mod acp;
mod codex;
use acp::ACP_CLIENT_KEYS;
#[allow(unused_imports)]
pub use acp::AcpConfig;
use codex::{CODEX_CLIENT_KEYS, RETIRED_APPLY_ON_ADOPT, RETIRED_APPLY_ON_ADOPT_REPLACEMENT};
#[allow(unused_imports)]
pub use codex::{CodexCapabilityOptions, CodexConfig, CodexConnectionOptions, CodexNewThreadDefaults};

pub fn load(path: &Path) -> anyhow::Result<Config> {
    let home = dirs::home_dir();
    load_with_home(path, home.as_deref())
}

/// Load `path` resolving a `~` Access List path against an explicit home, so
/// a daemon's own environment can be matched to what it actually loaded.
pub(crate) fn load_with_home(path: &Path, home: Option<&Path>) -> anyhow::Result<Config> {
    let content = std::fs::read_to_string(path)?;
    // Report only the parser's message, never its source-line snippet: a
    // malformed line may contain `app_secret`, and an error message must not
    // echo it.
    let mut cfg = toml::from_str::<Config>(&content)
        .map_err(|error| anyhow::anyhow!("TOML 解析失败：{}", error.message()))?;
    let has_explicit_access_file = toml::from_str::<toml::Value>(&content)
        .ok()
        .and_then(|value| value.get("bridge")?.get("access_file").map(|_| ()))
        .is_some();
    if !has_explicit_access_file && let Some(home) = home {
        cfg.bridge.access_file = crate::state::StateLayout::for_home(home).access_file();
    }
    cfg.bridge.access_file = resolve_access_file_path(path, &cfg.bridge.access_file, home);
    Ok(cfg)
}

/// Anchor a relative `[bridge] access_file` at the directory containing its
/// config file (made absolute against the current directory when the config
/// path's parent is relative), so the daemon, `claim reset`, `setup` and
/// `status` all target the same file from any process cwd. Absolute paths pass
/// through, and a leading `~` expands against the home directory.
pub(crate) fn resolve_access_file_path(
    config_path: &Path,
    configured: &Path,
    home: Option<&Path>,
) -> PathBuf {
    if let Ok(rest) = configured.strip_prefix("~")
        && let Some(home) = home
    {
        return if rest.as_os_str().is_empty() {
            home.to_path_buf()
        } else {
            home.join(rest)
        };
    }
    if configured.is_absolute() {
        return configured.to_path_buf();
    }
    let parent = match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let absolute = if parent.is_absolute() {
        parent.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(parent)
    };
    let directory = crate::paths::canonical_or_plain(&absolute);
    directory.join(configured)
}

/// Resolve the config file path using the fallback lookup.
///
/// Order (first existing wins):
/// 1. `explicit` — the user's `--config` flag, used verbatim (missing explicit
///    file is a hard error, never silently ignored).
/// 2. `./cola.toml` in the current directory.
/// 3. `~/.cola/cola.toml` — the same cross-platform dir as logs, session
///    mapping, lock and pid files, so launcher shortcuts without a notion of
///    "current directory" still find it.
///
/// Returns `None` when no fallback file exists.
pub fn resolve_config_path(explicit: Option<&str>, cwd: &Path, home: &Path) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(PathBuf::from(path));
    }
    let cwd_config = cwd.join("cola.toml");
    if cwd_config.exists() {
        return Some(cwd_config);
    }
    let home_config = crate::state::StateLayout::for_home(home).config_file();
    if home_config.exists() {
        return Some(home_config);
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// The default OpenCode client's options (ADR-0090 decision 5). This table
    /// is also the implicit `[clients.default] kind = "opencode"`: it is never
    /// renamed, and [`Config::active_client`] resolves it when
    /// `[bridge] default_client` names no other client.
    #[serde(default)]
    pub opencode: OpenCodeConfig,
    pub feishu: FeishuConfig,
    #[serde(default)]
    pub bridge: BridgeConfig,
    #[serde(default)]
    pub review: ReviewConfig,
    #[serde(default)]
    pub worktree: WorktreeConfig,
    /// Every declared agent client by id (ADR-0090 decision 5). The map does
    /// not contain the implicit `default` client — that one is `[opencode]` —
    /// so seeing `default` here is a duplicate and fails to resolve.
    ///
    /// `BTreeMap` rather than a hash map: the configured ids are reported in a
    /// resolution error, and that report must be deterministic.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub clients: BTreeMap<String, ClientEntry>,
}

/// Repository review settings (spec #803, ticket #804): what `/diff` compares
/// the working tree against.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReviewConfig {
    /// The base ref `/diff` uses when the command names none. `None` leaves the
    /// producer's own resolution (`origin/main`, then `main`). `--base` on the
    /// command always wins over this.
    #[serde(default)]
    pub base: Option<String>,
}

/// Worktree settings (ADR-0088, ADR-0095): where and from what new worktrees
/// are created.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeConfig {
    /// The parent directory for new worktrees. A relative value resolves
    /// against the project's primary checkout (never the session's own
    /// directory, which may itself be a linked worktree); an absolute path is
    /// used as given. Defaults to `.worktrees`, the repository's own
    /// convention.
    #[serde(default = "default_worktree_root")]
    pub root: PathBuf,
    /// The integration ref a new worktree starts from. `None` runs the ladder
    /// `origin/HEAD` → `origin/main` → `origin/master` → `main` → `master`;
    /// a configured value that does not resolve is a refusal, never a silent
    /// fall-through (ADR-0095).
    #[serde(default)]
    pub base: Option<String>,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            root: default_worktree_root(),
            base: None,
        }
    }
}

fn default_worktree_root() -> PathBuf {
    PathBuf::from(".worktrees")
}

/// When cola starts an `opencode serve` of its own (ADR-0013).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ServerStartPolicy {
    /// Lazy: attach at boot, spawn an Owned Server only at the moment a prompt
    /// actually needs one and discovery finds no server. The default.
    #[default]
    Auto,
    /// Attach-only: cola never spawns an Owned Server. If no server exists the
    /// bot replies that OpenCode is unavailable.
    Never,
    /// The old behavior: spawn an Owned Server at boot when none is running.
    Eager,
}

impl ServerStartPolicy {
    /// Whether a demand-time lazy spawn is allowed (`Never` forbids it).
    pub fn spawns_when_needed(self) -> bool {
        !matches!(self, Self::Never)
    }
}

/// The sandbox a Codex thread cola creates runs under (issue #898):
/// `thread/start`'s `sandbox`, a new-thread default only (ADR-0142). The three
/// values are the
/// protocol's `SandboxMode`, which is also what the desktop app's presets map
/// onto — `danger-full-access` is its “完全放行”.
///
/// `:workspace` (the profile the project's own Codex threads use) is **not** a
/// value here: named permission profiles are not in the released client schema,
/// and they protect `.git`, `.agents`, `.codex` and `.aws` even inside a
/// writable workspace, so cola could not offer them as a mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    /// Read anything, write nothing.
    ReadOnly,
    /// Write inside the workspace (plus configured extra roots); command
    /// network stays restricted unless the daemon's config widens it.
    WorkspaceWrite,
    /// No sandbox: the thread may write anywhere the daemon's user can, and its
    /// commands reach the network. No sandbox approvals are raised, so
    /// permission cards stop arriving for the session.
    DangerFullAccess,
}

impl SandboxMode {
    /// The config value and the wire value are the same string, so the parse
    /// table is also the source of the accepted set in an error message.
    const CHOICES: &'static [(&'static str, Self)] = &[
        ("read-only", Self::ReadOnly),
        ("workspace-write", Self::WorkspaceWrite),
        ("danger-full-access", Self::DangerFullAccess),
    ];

    pub fn as_str(self) -> &'static str {
        // An exhaustive match, so a new variant fails to compile here instead of
        // panicking at a lookup. `CHOICES` governs **parsing** only: a variant
        // missing from it is simply not configurable, never mis-serialised.
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }
}

impl std::fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for SandboxMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// Written by hand, not derived, so an unknown value fails with the key and the
/// accepted values in the message: the parser sees a `toml::Value` table and
/// has no span or key path left to name.
impl<'de> Deserialize<'de> for SandboxMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        parse_choice(deserializer, "sandbox", Self::CHOICES)
    }
}

/// The one parser behind both config choices: it returns the table's variant and
/// names the key, the accepted set and the offending value when no row matches.
fn parse_choice<'de, D, T>(deserializer: D, key: &str, choices: &[(&str, T)]) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Copy,
{
    use serde::de::Error as _;

    let raw = String::deserialize(deserializer)?;
    if let Some((_, value)) = choices.iter().find(|(name, _)| *name == raw.as_str()) {
        return Ok(*value);
    }
    let accepted: Vec<String> = choices.iter().map(|(name, _)| format!("`{name}`")).collect();
    Err(D::Error::custom(format!(
        "`{key}` must be one of {}, got `{raw}`",
        accepted.join(", ")
    )))
}

/// When a new Codex thread asks for approval (issue #898): `thread/start`'s
/// `approvalPolicy`, a new-thread default only (ADR-0142).
///
/// The schema's fourth shape — the free-form `{ granular = … }` object — is not
/// offered: cola's cards answer a whole request, and a per-category policy would
/// silently decide some categories without a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalPolicy {
    /// Ask before every command the model wants to run unsandboxed.
    Untrusted,
    /// The model decides when to ask (the daemon's common default).
    OnRequest,
    /// Never ask: failures are returned to the model instead.
    Never,
}

impl ApprovalPolicy {
    /// See [`SandboxMode::CHOICES`]: the parse table is the accepted set.
    const CHOICES: &'static [(&'static str, Self)] = &[
        ("untrusted", Self::Untrusted),
        ("on-request", Self::OnRequest),
        ("never", Self::Never),
    ];

    pub fn as_str(self) -> &'static str {
        // See `SandboxMode::as_str`: exhaustive by construction, so a new
        // variant cannot reach a runtime panic.
        match self {
            Self::Untrusted => "untrusted",
            Self::OnRequest => "on-request",
            Self::Never => "never",
        }
    }
}

impl std::fmt::Display for ApprovalPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ApprovalPolicy {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// See [`SandboxMode`]'s manual `Deserialize`: the message names the key.
impl<'de> Deserialize<'de> for ApprovalPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        parse_choice(deserializer, "approval_policy", Self::CHOICES)
    }
}

/// Whether — and with what depth — a Codex thread's reasoning is summarised
/// back to the client (issue #900): `thread/start`'s
/// `config.model_reasoning_summary`.
///
/// Codex keeps the model's reasoning in an encrypted payload and only renders
/// what the model summarises. The daemon's own default on the pinned build is
/// **no summary at all**, so every reasoning item reaches cola empty and the
/// card shows no thinking at all. `Auto` requests the protocol's normal
/// summary (the wire value `auto`); `None` restores the silent behaviour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReasoningSummary {
    /// The model chooses the summary's depth (the wire value `auto`).
    #[default]
    Auto,
    /// A short summary (the wire value `concise`).
    Concise,
    /// The model's fuller summary (the wire value `detailed`).
    Detailed,
    /// No summary: the reasoning stays invisible (the wire value `none`).
    None,
}

impl ReasoningSummary {
    /// See [`SandboxMode::CHOICES`]: the parse table is the accepted set.
    const CHOICES: &'static [(&'static str, Self)] = &[
        ("auto", Self::Auto),
        ("concise", Self::Concise),
        ("detailed", Self::Detailed),
        ("none", Self::None),
    ];

    pub fn as_str(self) -> &'static str {
        // See `SandboxMode::as_str`: exhaustive by construction.
        match self {
            Self::Auto => "auto",
            Self::Concise => "concise",
            Self::Detailed => "detailed",
            Self::None => "none",
        }
    }
}

impl std::fmt::Display for ReasoningSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ReasoningSummary {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

/// See [`SandboxMode`]'s manual `Deserialize`: the message names the key.
impl<'de> Deserialize<'de> for ReasoningSummary {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        parse_choice(deserializer, "reasoning_summary", Self::CHOICES)
    }
}

/// How cola picks the attached server's protocol generation (spec #364 §2,
/// ADR-0055). The glossary calls this the **Generation Override**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GenerationOverride {
    /// Probe `GET /api/info` on every attach/reconnect and trust the result.
    /// An inconclusive probe leaves cola serverless (never guessed). The
    /// default.
    #[default]
    Auto,
    /// Force the V1 strategy even when the probe disagrees; the contradicting
    /// probe is logged at WARN with its evidence.
    V1,
    /// Force the V2 strategy even when the probe disagrees; the contradicting
    /// probe is logged at WARN with its evidence.
    V2,
}

impl std::fmt::Display for GenerationOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::V1 => "v1",
            Self::V2 => "v2",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenCodeConfig {
    /// Preferred/fallback port. Optional: discovery rewrites the effective
    /// endpoint to whatever server it finds on the shared store, so an absent
    /// `url` just means "use the default `http://localhost:4096`". In a
    /// coexistence setup it is only a tiebreaker among servers of the same
    /// class (ADR-0013).
    #[serde(default)]
    pub url: Option<String>,
    /// Default model for new sessions, "provider/model". When unset, cola does
    /// NOT pin a model — the OpenCode server uses its own default model (the
    /// server falls back to `provider.defaultModel()`), so "不写 model" just
    /// means "用 opencode 的默认模型".
    #[serde(default)]
    pub model: Option<String>,
    /// When cola may start its own `opencode serve` (ADR-0013): `auto` (lazy,
    /// the default), `never` (attach-only), `eager` (spawn at boot).
    #[serde(default)]
    pub start_server: ServerStartPolicy,
    /// How the attached server's protocol generation is chosen (spec #364 §2):
    /// `auto` probes `GET /api/info` (default), `v1`/`v2` force the strategy.
    #[serde(default)]
    pub generation: GenerationOverride,
}

impl Default for OpenCodeConfig {
    fn default() -> Self {
        Self {
            url: None,
            model: None,
            start_server: ServerStartPolicy::Auto,
            generation: GenerationOverride::Auto,
        }
    }
}

impl OpenCodeConfig {
    /// The preferred port from `[opencode] url`, if parseable. A tiebreaker in
    /// `pick_server` among servers of the same class (ADR-0013), never an
    /// absolute pin.
    pub fn preferred_port(&self) -> Option<u16> {
        self.url.as_deref().and_then(port_from_url)
    }
}

/// The explicit port of an endpoint URL (`http://localhost:4096`,
/// `http://127.0.0.1:49374/`), `None` when it carries none. The one parser for
/// the config's `[opencode] url` tiebreaker, the V2 registration URL discovery
/// reads, and the attached server URL the ownership/yield check parses — an
/// endpoint port is never parsed twice differently.
pub(crate) fn port_from_url(url: &str) -> Option<u16> {
    url.rsplit(':').next()?.trim_end_matches('/').parse().ok()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeishuConfig {
    pub app_id: String,
    pub app_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeConfig {
    #[serde(default = "default_session_file")]
    pub session_file: PathBuf,
    /// The Access List file (ADR-0035). A missing or unreadable file means the
    /// bot is unclaimed: only the Claim is served until a Host is recorded.
    #[serde(default = "default_access_file")]
    pub access_file: PathBuf,
    /// Default directory for new sessions. When unset, falls back to the
    /// process working directory. `/dir` overrides per session.
    #[serde(default)]
    pub work_dir: Option<PathBuf>,
    /// New sessions start with Auto-Accept on (`/autoaccept`): cola answers
    /// their pending permission requests automatically instead of showing a
    /// Feishu card. OFF by default — an upgrade must never change permission
    /// behavior without consent. Sessions cola merely ADOPTS keep their own
    /// state; `/autoaccept off` remains the per-session escape hatch.
    #[serde(default)]
    pub default_auto_accept: bool,
    /// In group chats, reply to the requester's message with a short
    /// completion notice (the streaming card is patched in place and so does
    /// not push a new notification). p2p chats don't need it.
    #[serde(default = "default_group_completion_notice")]
    pub group_completion_notice: bool,
    /// In p2p, reply to the requester's message with a completion notice when
    /// a Turn ran past the long-task threshold (5 minutes) — the card patch
    /// pushes no notification and does not bump the conversation, so a long
    /// task's end is otherwise invisible. OFF by default: an upgrade must
    /// never change notification behavior without consent.
    #[serde(default)]
    pub long_task_notice: bool,
    /// Opt-in: pin the Chat or Topic with Feishu's Instant Reminder while a
    /// Permission/Question is pending (ADR-0043). OFF by default — an upgrade
    /// must never change notification behavior without consent.
    #[serde(default)]
    pub instant_reminder: bool,
    /// How many days of rotated daily logs to keep (default 14). Older
    /// `cola-YYYY-MM-DD.log` files are swept on startup and at each rotation.
    #[serde(default = "default_log_days")]
    pub log_days: u32,
    /// The id of the active agent client (ADR-0090 decision 5). Unset means
    /// [`DEFAULT_CLIENT_ID`], the implicit `[opencode]` client. Exactly one
    /// client is active per cola process; switching is this key plus a restart.
    #[serde(default)]
    pub default_client: Option<String>,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            session_file: default_session_file(),
            access_file: default_access_file(),
            work_dir: None,
            default_auto_accept: false,
            group_completion_notice: default_group_completion_notice(),
            long_task_notice: false,
            instant_reminder: false,
            log_days: default_log_days(),
            default_client: None,
        }
    }
}

fn default_group_completion_notice() -> bool {
    true
}

fn default_log_days() -> u32 {
    14
}

fn default_session_file() -> PathBuf {
    crate::state::StateLayout::default().session_file().to_path_buf()
}

fn default_access_file() -> PathBuf {
    crate::state::StateLayout::default().access_file()
}

/// The id of the implicit client `[opencode]` declares (ADR-0090 decision 5).
///
/// This spelling is **durable contract**, not display text: the state ticket
/// records the active client's id beside every Session, so `default` is what a
/// legacy file upgrades to. [`Config::active_client`] falls back to it whenever
/// `[bridge] default_client` is unset.
pub const DEFAULT_CLIENT_ID: &str = "default";

/// The serde default for a record written before ADR-0091: a version-0 file is
/// read as the default client's.
fn default_client_id() -> String {
    DEFAULT_CLIENT_ID.to_string()
}

/// The adapter a configured agent client selects (ADR-0090 decision 1/2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    /// The peer OpenCode adapter.
    Opencode,
    /// Codex over `app-server` (ADR-0090 decision 2): discovery, attach, the
    /// `start_server` policy (spec #860 ticket #877) and the [`Backend`] that
    /// serves its Sessions (ticket #879) all landed, so an active `codex`
    /// client boots and serves a chat like an `opencode` one.
    ///
    /// [`Backend`]: crate::backend::Backend
    Codex,
    /// A cola-spawned ACP v1 agent process over stdio (ADR-0147).
    Acp,
}

impl ClientKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opencode => "opencode",
            Self::Codex => "codex",
            Self::Acp => "acp",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "opencode" => Some(Self::Opencode),
            "codex" => Some(Self::Codex),
            "acp" => Some(Self::Acp),
            _ => None,
        }
    }
}

impl std::fmt::Display for ClientKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The option keys an `opencode` Agent Client accepts: letter for letter what
/// `[opencode]` accepts.
///
/// Kept as an explicit list, not derived from the struct, because the parser
/// must tell a known option from a nested table (`[clients.ada.opencode]`) or a
/// typo — `serde(flatten)` would swallow both silently.
/// `the_option_key_list_matches_the_opencode_config` keeps the list in step
/// with `OpenCodeConfig`'s fields.
const OPENCODE_CLIENT_KEYS: &[&str] = &["url", "model", "start_server", "generation"];

/// Every option key any kind accepts, derived rather than repeated: the table
/// is parsed before `kind` is validated, so this union is what must be kept out
/// of `unknown`; resolution then rejects a key the selected kind does not own.
/// A shared key appears twice, which the parser tolerates (the second
/// `remove` simply finds nothing).
fn client_option_keys() -> impl Iterator<Item = &'static str> {
    OPENCODE_CLIENT_KEYS
        .iter()
        .chain(CODEX_CLIENT_KEYS)
        .chain(ACP_CLIENT_KEYS)
        .copied()
}

/// One `[clients.<id>]` table: a `kind` plus that kind's options (ADR-0090
/// decision 5).
///
/// Deserialised by hand from the raw table so every key is accounted for:
/// `kind`, the `opencode` option keys above, and — instead of being silently
/// dropped by a `flatten` — whatever is left, which [`Config::active_client`]
/// then rejects naming the table (`clients.<id>.<key>`). `kind` stays raw text
/// so a missing or misspelled value is reported with that same path.
#[derive(Debug, Clone, Default)]
pub struct ClientEntry {
    /// The adapter selector, `opencode` or `codex`. Required; validated on
    /// resolution.
    pub kind: Option<String>,
    /// This Agent Client's OpenCode options — the keys `[opencode]` accepts.
    /// Read only for `kind = "opencode"`; a named Agent Client never inherits
    /// `[opencode]`.
    pub opencode: OpenCodeConfig,
    /// This Agent Client's Codex options. Read only for `kind = "codex"`; the
    /// same rule as `opencode` — a named Agent Client inherits nothing.
    pub codex: CodexConfig,
    /// Raw ACP launch options. Validated and turned into [`AcpConfig`] during
    /// resolution so wrong types and blank values can name
    /// `clients.<id>.<key>`.
    raw_acp: std::collections::BTreeMap<String, toml::Value>,
    /// Which option keys the table actually spelled. The parsed settings
    /// cannot answer that (`start_server`/`generation` carry defaults), but a
    /// key written on the wrong kind must be named, so presence is recorded
    /// while the raw table is still in hand.
    present: std::collections::BTreeSet<String>,
    /// Keys no option list defines (a nested `[clients.<id>.opencode]` table, a
    /// typo such as `model_typo`, a future setting this build predates). Kept
    /// so resolution can fail loudly instead of running different settings
    /// than the file spells.
    unknown: std::collections::BTreeMap<String, toml::Value>,
}

impl<'de> Deserialize<'de> for ClientEntry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;

        let mut table = toml::Table::deserialize(deserializer)?;
        let kind = match table.remove("kind") {
            None => None,
            Some(toml::Value::String(kind)) => Some(kind),
            Some(other) => {
                return Err(D::Error::custom(format!(
                    "`kind` must be a string (`opencode`, `codex` or `acp`), got {}",
                    other.type_str()
                )));
            }
        };
        let mut options = toml::Table::new();
        let mut present = std::collections::BTreeSet::new();
        for key in client_option_keys() {
            if let Some(value) = table.remove(key) {
                present.insert((*key).to_string());
                options.insert((*key).to_string(), value);
            }
        }
        let raw_acp = ACP_CLIENT_KEYS
            .iter()
            .filter_map(|key| options.get(*key).map(|value| ((*key).to_string(), value.clone())))
            .collect();
        let opencode =
            OpenCodeConfig::deserialize(toml::Value::Table(options.clone())).map_err(D::Error::custom)?;
        let codex = CodexConfig::deserialize(toml::Value::Table(options)).map_err(D::Error::custom)?;
        Ok(Self {
            kind,
            opencode,
            codex,
            raw_acp,
            present,
            unknown: table.into_iter().collect(),
        })
    }
}

/// `[clients.<id>]` is one table: `kind` plus that kind's options. An
/// `opencode` Agent Client prints its keys; any other kind prints them only
/// when the file actually spelled one, so an option that resolution rejects
/// stays visible in `config show` until the error is read.
impl Serialize for ClientEntry {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        let mut map = serializer.serialize_map(None)?;
        if let Some(kind) = &self.kind {
            map.serialize_entry("kind", kind)?;
        }
        let is_opencode = self.kind.as_deref() == Some(ClientKind::Opencode.as_str());
        if is_opencode || !self.present.is_empty() {
            // An `opencode` client prints its whole option set (like
            // `[opencode]` itself); any other kind prints only the keys the
            // file actually spelled, so `config show` neither invents options
            // nor hides a rejected one. Both kinds' tables are merged for the
            // selection: a `codex` client's own key prints, and so does an
            // `opencode` key it misspelled — resolution rejects that key, but
            // the file must stay visible.
            let mut options = toml::Table::new();
            for table in [
                toml::Value::try_from(&self.opencode),
                toml::Value::try_from(&self.codex),
            ] {
                let table = table.map_err(|error| serde::ser::Error::custom(error.to_string()))?;
                if let toml::Value::Table(table) = table {
                    options.extend(table);
                }
            }
            options.extend(self.raw_acp.clone());
            for (key, value) in options {
                let always_shown = is_opencode && OPENCODE_CLIENT_KEYS.contains(&key.as_str());
                if always_shown || self.present.contains(&key) {
                    map.serialize_entry(&key, &value)?;
                }
            }
        }
        for (key, value) in &self.unknown {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl ClientEntry {
    fn kind_for(&self, id: &str) -> Result<ClientKind, ClientConfigError> {
        let raw = self
            .kind
            .as_deref()
            .ok_or_else(|| ClientConfigError::MissingKind { id: id.to_string() })?;
        ClientKind::parse(raw).ok_or_else(|| ClientConfigError::UnknownKind {
            id: id.to_string(),
            kind: raw.to_string(),
        })
    }

    /// Reject any key the table carried that no option list claims, naming the
    /// client and the setting (`clients.ada.opencode` for a nested table).
    /// Retired settings get their own error naming the replacement contract
    /// rather than the generic unknown-setting report. `BTreeMap` order makes
    /// the reported key deterministic.
    fn unknown_setting(&self, id: &str) -> Result<(), ClientConfigError> {
        if self.unknown.contains_key(RETIRED_APPLY_ON_ADOPT) {
            return Err(ClientConfigError::RetiredSetting {
                id: id.to_string(),
                key: RETIRED_APPLY_ON_ADOPT.to_string(),
                replacement: RETIRED_APPLY_ON_ADOPT_REPLACEMENT.to_string(),
            });
        }
        match self.unknown.iter().next() {
            Some((key, _)) => Err(ClientConfigError::UnknownSetting {
                id: id.to_string(),
                key: key.clone(),
            }),
            None => Ok(()),
        }
    }

    /// Reject an option written on a client of another kind: the running
    /// client would ignore it, which is the same silent-settings-change class
    /// as an unknown key. A key both kinds accept (`start_server`) is legal on
    /// either. `BTreeSet` order makes the reported key deterministic.
    fn options_for_kind(&self, id: &str, kind: ClientKind) -> Result<(), ClientConfigError> {
        let accepted = match kind {
            ClientKind::Opencode => OPENCODE_CLIENT_KEYS,
            ClientKind::Codex => CODEX_CLIENT_KEYS,
            ClientKind::Acp => ACP_CLIENT_KEYS,
        };
        match self.present.iter().find(|key| !accepted.contains(&key.as_str())) {
            Some(key) => Err(ClientConfigError::OptionForAnotherKind {
                id: id.to_string(),
                key: key.clone(),
                kind: kind.as_str().to_string(),
            }),
            None => Ok(()),
        }
    }

    /// Resolve this `kind = "acp"` table's raw options into typed launch
    /// settings, naming `clients.<id>.<key>` on every invalid value.
    fn acp_settings(&self, id: &str) -> Result<AcpConfig, ClientConfigError> {
        let command = match self.raw_acp.get("command") {
            None => return Err(ClientConfigError::InvalidAcpCommand { id: id.to_string() }),
            Some(toml::Value::String(command)) if !command.trim().is_empty() => command.clone(),
            Some(toml::Value::String(_)) => {
                return Err(ClientConfigError::InvalidAcpCommand { id: id.to_string() });
            }
            Some(other) => {
                return Err(ClientConfigError::InvalidAcpOption {
                    id: id.to_string(),
                    key: "command".to_string(),
                    expected: "a string",
                    got: other.type_str().to_string(),
                });
            }
        };
        let args = match self.raw_acp.get("args") {
            None => Vec::new(),
            Some(toml::Value::Array(items)) => items
                .iter()
                .map(|item| match item {
                    toml::Value::String(value) => Ok(value.clone()),
                    other => Err(ClientConfigError::InvalidAcpOption {
                        id: id.to_string(),
                        key: "args".to_string(),
                        expected: "an array of strings",
                        got: format!("array containing {}", other.type_str()),
                    }),
                })
                .collect::<Result<Vec<_>, _>>()?,
            Some(other) => {
                return Err(ClientConfigError::InvalidAcpOption {
                    id: id.to_string(),
                    key: "args".to_string(),
                    expected: "an array of strings",
                    got: other.type_str().to_string(),
                });
            }
        };
        let env = match self.raw_acp.get("env") {
            None => BTreeMap::new(),
            Some(toml::Value::Table(table)) => table
                .iter()
                .map(|(key, value)| match value {
                    toml::Value::String(text) => Ok((key.clone(), text.clone())),
                    other => Err(ClientConfigError::InvalidAcpOption {
                        id: id.to_string(),
                        key: "env".to_string(),
                        expected: "a table of strings",
                        got: format!("entry `{key}` is {}", other.type_str()),
                    }),
                })
                .collect::<Result<BTreeMap<_, _>, _>>()?,
            Some(other) => {
                return Err(ClientConfigError::InvalidAcpOption {
                    id: id.to_string(),
                    key: "env".to_string(),
                    expected: "a table of strings",
                    got: other.type_str().to_string(),
                });
            }
        };
        Ok(AcpConfig { command, args, env })
    }

    /// Mask every string value in an ACP `env` table for `config show`,
    /// keeping the variable names visible.
    fn mask_acp_env(&mut self) {
        let Some(env) = self.raw_acp.get_mut("env") else {
            return;
        };
        let toml::Value::Table(table) = env else {
            let rendered = env.to_string();
            *env = toml::Value::String(mask_secret(&rendered));
            return;
        };
        for (_, value) in table.iter_mut() {
            *value = match &*value {
                toml::Value::String(secret) => toml::Value::String(mask_secret(secret)),
                other => toml::Value::String(mask_secret(&other.to_string())),
            };
        }
    }

    /// The configured ACP executable for preflight's configured-client row,
    /// without echoing raw arguments or validating the rest of the table.
    pub(crate) fn acp_endpoint_hint(&self) -> String {
        let Some(command) = self.raw_acp.get("command").and_then(toml::Value::as_str) else {
            return "unknown".to_string();
        };
        format!("stdio://{command}")
    }

    /// Mask credential-looking ACP argument values for `config show` while
    /// keeping ordinary flags and non-secret arguments visible/editable.
    fn mask_acp_args(&mut self) {
        let Some(args) = self.raw_acp.get_mut("args") else {
            return;
        };
        let toml::Value::Array(items) = args else {
            let rendered = args.to_string();
            *args = toml::Value::String(mask_secret(&rendered));
            return;
        };
        let mut mask_next = false;
        for item in items.iter_mut() {
            let toml::Value::String(value) = item else {
                if mask_next {
                    let rendered = item.to_string();
                    *item = toml::Value::String(mask_secret(&rendered));
                    mask_next = false;
                }
                continue;
            };
            if mask_next {
                *value = mask_secret(value);
                mask_next = false;
                continue;
            }
            if credential_flag(value) {
                if let Some((flag, separator, secret)) = split_inline_flag_value(value) {
                    *value = format!("{flag}{separator}{}", mask_secret(secret));
                } else {
                    mask_next = true;
                }
            }
        }
    }
}

/// The one active agent client, resolved from config (ADR-0090 decision 5).
///
/// Produced exactly once per process by [`Config::active_client`] /
/// [`Config::resolve_active_client`]; the `id` is the value durable state
/// records, so renaming it is a state migration, not a config edit.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveClient {
    /// The configured id: [`DEFAULT_CLIENT_ID`] for the implicit `[opencode]`
    /// client, otherwise the `[clients.<id>]` table's key.
    pub id: String,
    /// The adapter this client selects.
    pub kind: ClientKind,
    /// That kind's settings. `settings` always matches `kind`.
    pub settings: ClientSettings,
}

impl ActiveClient {
    /// This client's OpenCode options when it is an `opencode` client.
    pub fn opencode(&self) -> Option<&OpenCodeConfig> {
        match &self.settings {
            ClientSettings::Opencode(settings) => Some(settings),
            ClientSettings::Codex(_) | ClientSettings::Acp(_) => None,
        }
    }

    /// This client's Codex options when it is a `codex` client (spec #860
    /// ticket #877: daemon discovery and the `start_server` policy).
    pub fn codex(&self) -> Option<&CodexConfig> {
        match &self.settings {
            ClientSettings::Opencode(_) => None,
            ClientSettings::Codex(settings) => Some(settings),
            ClientSettings::Acp(_) => None,
        }
    }

    /// This client's ACP launch options when it is an `acp` client.
    pub fn acp(&self) -> Option<&AcpConfig> {
        match &self.settings {
            ClientSettings::Acp(settings) => Some(settings),
            ClientSettings::Opencode(_) | ClientSettings::Codex(_) => None,
        }
    }
}

/// A resolved client's kind-specific options.
#[derive(Debug, Clone, PartialEq)]
pub enum ClientSettings {
    Opencode(OpenCodeConfig),
    /// Codex's options (spec #860 ticket #877): the daemon is discovered under
    /// `$CODEX_HOME`, and `start_server` decides whether cola may start it.
    Codex(CodexConfig),
    /// ACP's explicit launch configuration (ADR-0147).
    Acp(AcpConfig),
}

/// Why a config cannot resolve its active client. Every message names the
/// exact key to fix, because a client id is durable state and may not be
/// guessed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientConfigError {
    /// `[opencode]` already declares the implicit `default` client, so an
    /// explicit table under that id would be a second one.
    #[error(
        "`[clients.default]` duplicates the implicit client `[opencode]` declares (ADR-0090); \
         give the table another id, or move its options into `[opencode]`"
    )]
    DuplicateDefaultClient,
    /// `[clients.<id>]` exists but carries no `kind`.
    #[error("`clients.{id}.kind` is required; set it to `opencode`, `codex` or `acp`")]
    MissingKind { id: String },
    /// `[clients.<id>] kind = "<unknown>"`.
    #[error(
        "`clients.{id}.kind = \"{kind}\"` is not a known client kind; expected `opencode`, `codex` or `acp`"
    )]
    UnknownKind { id: String, kind: String },
    /// `[clients.<id>] kind = "acp"` needs a non-empty command.
    #[error("`clients.{id}.command` is required for `kind = \"acp\"` and must be a non-empty string")]
    InvalidAcpCommand { id: String },
    /// An ACP option carried a value of the wrong type.
    #[error("`clients.{id}.{key}` must be {expected}, got {got}")]
    InvalidAcpOption {
        id: String,
        key: String,
        expected: &'static str,
        got: String,
    },
    /// `[clients.<id>]` carries a key no option list defines.
    #[error(
        "`clients.{id}.{key}` is not a recognised Agent Client setting; `[clients.{id}]` takes `kind` \
         plus that kind's option keys (`url`, `model`, `start_server`, `generation` for `opencode`; \
         `start_server`, `sandbox`, `approval_policy`, \
         `reasoning_summary`, `computer_use` for `codex`; `command`, `args`, `env` for `acp`), \
         never a nested table"
    )]
    UnknownSetting { id: String, key: String },
    /// `[clients.<id>]` still spells a retired key; name what replaced it.
    #[error("`clients.{id}.{key}` is retired and no longer accepted: {replacement}; remove `{key}`")]
    RetiredSetting {
        id: String,
        key: String,
        replacement: String,
    },
    /// `[clients.<id>]` carries an option another kind owns.
    #[error(
        "`clients.{id}.{key}` is not an option of `clients.{id}.kind = \"{kind}\"`; a setting that \
         kind ignores is rejected rather than accepted and dropped"
    )]
    OptionForAnotherKind { id: String, key: String, kind: String },
    /// `[bridge] default_client` names no configured table.
    #[error("`bridge.default_client = \"{id}\"` names no configured client (configured: {available})")]
    UnknownDefaultClient { id: String, available: String },
}

impl Config {
    /// Resolve the one active agent client — pure, no I/O and no duplicated
    /// meaning (ADR-0090 decision 5).
    ///
    /// The implicit `default`/`opencode` client is always available:
    /// `[opencode]`'s options, all defaults when the table is absent. A
    /// `[clients.default]` table is rejected because that id is already taken.
    /// An unset `[bridge] default_client` means [`DEFAULT_CLIENT_ID`]; a set one
    /// must name a declared table, whose `kind` must be present and known.
    pub fn active_client(&self) -> Result<ActiveClient, ClientConfigError> {
        // `[opencode]` IS `clients.default`, whether or not the table is
        // written. A second table under that id is a collision, never a
        // precedence question.
        if self.clients.contains_key(DEFAULT_CLIENT_ID) {
            return Err(ClientConfigError::DuplicateDefaultClient);
        }
        // Every declared table is read the same way, active or not: a missing
        // or misspelled `kind`, or a key no option list claims, is a config
        // error — reporting it while the table is inert would leave it to break
        // a later switch. `BTreeMap` order makes which one is reported first
        // deterministic.
        for (entry_id, entry) in &self.clients {
            let kind = entry.kind_for(entry_id)?;
            entry.unknown_setting(entry_id)?;
            entry.options_for_kind(entry_id, kind)?;
            if kind == ClientKind::Acp {
                entry.acp_settings(entry_id)?;
            }
        }
        let id = self.bridge.default_client.as_deref().unwrap_or(DEFAULT_CLIENT_ID);
        if id == DEFAULT_CLIENT_ID {
            return Ok(ActiveClient {
                id: DEFAULT_CLIENT_ID.to_string(),
                kind: ClientKind::Opencode,
                settings: ClientSettings::Opencode(self.opencode.clone()),
            });
        }
        let entry = self
            .clients
            .get(id)
            .ok_or_else(|| ClientConfigError::UnknownDefaultClient {
                id: id.to_string(),
                available: std::iter::once(DEFAULT_CLIENT_ID)
                    .chain(self.clients.keys().map(String::as_str))
                    .collect::<Vec<_>>()
                    .join(", "),
            })?;
        let kind = entry.kind_for(id)?;
        let settings = match kind {
            ClientKind::Opencode => ClientSettings::Opencode(entry.opencode.clone()),
            ClientKind::Codex => ClientSettings::Codex(entry.codex.clone()),
            ClientKind::Acp => ClientSettings::Acp(entry.acp_settings(id)?),
        };
        Ok(ActiveClient {
            id: id.to_string(),
            kind,
            settings,
        })
    }

    /// Every configured Agent Client in display order: the implicit `default`
    /// first, then declared ids in `BTreeMap` order, each with its kind.
    /// Validates the whole config (including `bridge.default_client`) first.
    pub(crate) fn configured_clients(&self) -> Result<Vec<(String, ClientKind)>, ClientConfigError> {
        self.active_client()?;
        let mut clients = vec![(DEFAULT_CLIENT_ID.to_string(), ClientKind::Opencode)];
        for (id, entry) in &self.clients {
            let kind = entry.kind_for(id)?;
            clients.push((id.clone(), kind));
        }
        Ok(clients)
    }

    /// Resolve the active client and fold its OpenCode options into
    /// [`Config::opencode`], the field every existing call site already reads.
    ///
    /// This is a process-local **effective view**, never a write to the user's
    /// file: a named `kind = "opencode"` client's `url`/`model`/`start_server`/
    /// `generation` take effect without every caller learning about
    /// `[clients.*]`. The resolved id is returned for the state layer, which
    /// records it (spec #860 phase 1, ticket #874).
    pub fn resolve_active_client(&mut self) -> Result<ActiveClient, ClientConfigError> {
        let active = self.active_client()?;
        if let ClientSettings::Opencode(settings) = &active.settings {
            self.opencode = settings.clone();
        }
        Ok(active)
    }
}

/// A key that uniquely identifies a session context on the Feishu side.
///
/// `thread_id` is the authoritative topic identifier (`omt_...`): present on
/// topic messages (in groups or p2p). For non-topic messages (a group-root or
/// a p2p top-level message) it falls back to the `chat_id`, which makes the
/// whole chat a single "lobby" conversation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ThreadKey {
    pub chat_id: String,
    #[serde(alias = "root_id")]
    pub thread_id: String,
}

impl ThreadKey {
    pub fn new(chat_id: String, thread_id: String) -> Self {
        Self { chat_id, thread_id }
    }

    /// Derive the conversation key for an incoming message.
    ///
    /// A message that carries a `thread_id` is a topic message → its own key.
    /// Anything else (no `thread_id`) is the chat's top level: a single
    /// "lobby" conversation keyed by `chat_id` itself.
    pub fn from_message(chat_id: &str, thread_id: Option<&str>) -> Self {
        match thread_id {
            Some(tid) if !tid.is_empty() => Self::new(chat_id.to_string(), tid.to_string()),
            _ => Self::new(chat_id.to_string(), chat_id.to_string()),
        }
    }
}

/// How an incoming message maps to a conversation. Encapsulates the
/// group-root/lobby policy: p2p top-level messages are normal conversations;
/// group-root messages are a lobby (with guidance); topic messages (any chat
/// type) are isolated conversations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationKind {
    /// A message inside a topic (group or p2p) → topic-isolated session.
    Topic,
    /// A top-level message in a group → the group's lobby session.
    GroupLobby,
    /// A top-level p2p message → the p2p conversation.
    P2p,
}

impl ConversationKind {
    /// Classify an incoming message. `thread_id` is `Some` iff the message is
    /// inside a topic (findings: a message is a topic message IFF it has one).
    pub fn classify(chat_type: &str, thread_id: Option<&str>) -> Self {
        let has_thread = thread_id.map(|t| !t.is_empty()).unwrap_or(false);
        if has_thread {
            ConversationKind::Topic
        } else if chat_type == "p2p" {
            ConversationKind::P2p
        } else {
            ConversationKind::GroupLobby
        }
    }

    /// The thread key routing a message of this kind.
    pub fn thread_key(&self, chat_id: &str, thread_id: Option<&str>) -> ThreadKey {
        match self {
            ConversationKind::Topic => ThreadKey::from_message(chat_id, thread_id),
            // Non-topic kinds are always the chat's top level: the key is the
            // chat itself, regardless of any stray thread_id.
            _ => ThreadKey::new(chat_id.to_string(), chat_id.to_string()),
        }
    }
}

/// Durable Thread Origin of a mapped Session (ADR-0142, #1474): whether the
/// thread was created by cola, adopted from another client, or inherited from
/// a legacy mapping whose provenance is unknown. Legacy entries are never
/// guessed as `ColaCreated`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadOrigin {
    /// cola created the thread (`thread/start` from a Pending Session).
    ColaCreated,
    /// cola mapped an existing thread without creating it.
    Adopted,
    /// A legacy mapping written before Thread Origin was recorded.
    #[default]
    Unknown,
}

/// Read `origin` fail-soft: a missing value defaults to [`ThreadOrigin::Unknown`]
/// and an unrecognized or non-string value (a mapping written by a newer build,
/// or a hand-edited legacy file) also resolves to `Unknown`, never `ColaCreated`.
/// The rest of [`SessionEntry`] stays strictly parsed, so a corrupt field still
/// fails open instead of being guessed.
fn deserialize_thread_origin<'de, D>(deserializer: D) -> Result<ThreadOrigin, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEntry {
    /// The Agent Client this Session belongs to (ADR-0091). Defaults to
    /// [`DEFAULT_CLIENT_ID`] so a mapping written before the field existed
    /// reads as the implicit client's.
    #[serde(default = "default_client_id")]
    pub client_id: String,
    pub thread_key: ThreadKey,
    pub session_id: String,
    pub directory: String,
    /// Durable Thread Origin (ADR-0142, #1474); a mapping written before the
    /// field existed reads as [`ThreadOrigin::Unknown`], never `ColaCreated`.
    #[serde(default, deserialize_with = "deserialize_thread_origin")]
    pub origin: ThreadOrigin,
    /// Per-session agent override set by `/agent`, sent as a per-prompt
    /// `PromptInput.agent` on the next message. Persisted so it survives a cola
    /// restart; when `None` the server's default agent applies.
    #[serde(default)]
    pub agent: Option<String>,
    /// Per-session model override ("provider/model") set by `/model`, sent as a
    /// per-prompt `PromptInput.model` on the next message. Persisted so it
    /// survives a cola restart; when `None` the configured default (or the
    /// server's own default) applies.
    #[serde(default)]
    pub model: Option<String>,
    /// Per-session thinking level ("variant", e.g. "high") set by `/think`,
    /// sent as a per-prompt `PromptInput.variant` on the next message. A model
    /// declares its own variant set — there is no universal scale (ADR-0020);
    /// `None` means the server's default for whatever model runs this turn.
    /// Persisted; cleared automatically when `/model` switches to a model that
    /// doesn't declare the current variant.
    #[serde(default)]
    pub variant: Option<String>,
    /// When true, pending permission requests for this session are answered
    /// automatically (`/autoaccept`) instead of showing a Feishu card.
    #[serde(default)]
    pub auto_accept: bool,
    /// For topic-backed sessions: the `message_id` of a message INSIDE the
    /// topic (recorded when the topic was created via `/topic`). Permission /
    /// question / external cards that must be *sent* (no in-flight card to
    /// reply to) reply to this anchor, which keeps them inside the topic — the
    /// create API rejects `receive_id_type=thread_id`.
    #[serde(default)]
    pub topic_anchor: Option<String>,
    /// For cola-created topics (`/topic`, `/topic --adopt`): the `message_id`
    /// of the command message the Feishu topic was created around — the thread
    /// root (ADR-0023). Together with `topic_anchor` it identifies the topic's
    /// own creation messages, which are never injected as Quoted Context.
    /// Manually-created topics leave it `None`.
    #[serde(default)]
    pub topic_root: Option<String>,
    /// Who sent the Session's last prompt (a Feishu open_id), persisted so a
    /// Continue click after a restart can still address the group Completion
    /// Notice: the button keeps its four keys (AC4), so a fresh process has no
    /// other source. `None` for a prompt with no requester or a mapping written
    /// before the field existed.
    #[serde(default)]
    pub requester_open_id: Option<String>,
    /// Whether the Session's last prompt came from a group chat (the
    /// Completion Notice is group-only), persisted beside
    /// [`Self::requester_open_id`] for the same cross-restart Continue
    /// fallback.
    #[serde(default)]
    pub is_group: bool,
}

impl SessionEntry {
    /// A mapping entry with every optional field at its default; the flow that
    /// creates the mapping sets exactly the extras it carries.
    pub fn new(thread_key: ThreadKey, session_id: impl Into<String>, directory: impl Into<String>) -> Self {
        Self {
            client_id: default_client_id(),
            thread_key,
            session_id: session_id.into(),
            directory: directory.into(),
            origin: ThreadOrigin::Unknown,
            agent: None,
            model: None,
            variant: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            requester_open_id: None,
            is_group: false,
        }
    }
}

/// The subcommands of `cola config` (ADR-0081): print where the config came
/// from, print the effective values with secrets masked, or parse-check it.
#[derive(Debug, Clone, Copy, clap::Subcommand)]
pub enum ConfigAction {
    /// Print the resolved config file path (the fallback lookup order).
    Path,
    /// Print the effective config with secrets masked.
    Show,
    /// Parse the config and report whether it is valid.
    Validate,
}

/// Resolve the config path from the ambient environment — the current
/// directory and home — with the documented fallback chain. The lenient
/// counterpart of `main::resolve_config_or_exit`: `None` when no file is found,
/// never an exit. Shared by `cola config` and `cola status`/`doctor`.
pub fn resolve_path_from_env(explicit: Option<&str>) -> Option<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    resolve_config_path(explicit, &cwd, &home)
}

pub fn run(action: ConfigAction, explicit: Option<&str>) -> anyhow::Result<()> {
    let path = resolve_path_from_env(explicit);
    match action {
        ConfigAction::Path => {
            match path {
                Some(p) => println!("{}", p.display()),
                None => println!("未找到配置文件（依次查找 ./cola.toml、~/.cola/cola.toml）"),
            }
            Ok(())
        }
        ConfigAction::Show => {
            let path = path.ok_or_else(|| anyhow::anyhow!("未找到配置文件"))?;
            print!("{}", masked_config_toml(&load(&path)?)?);
            Ok(())
        }
        ConfigAction::Validate => {
            let path = path.ok_or_else(|| anyhow::anyhow!("未找到配置文件"))?;
            // `load` is the same parser the daemon uses, and the active Agent
            // Client must resolve — but this command answers "is the config
            // resolvable", not "can this build attach to it": an active
            // `codex` client is valid config whether or not its daemon is
            // running today, and `cola doctor` is what diagnoses that.
            let cfg = load(&path)?;
            cfg.active_client()?;
            println!("配置有效: {}", path.display());
            Ok(())
        }
    }
}

/// The effective config as TOML with the Feishu app secret and every ACP
/// client `env` value masked — what `cola config show` prints. Secrets never
/// leave this function.
pub fn masked_config_toml(cfg: &Config) -> anyhow::Result<String> {
    let mut masked = cfg.clone();
    masked.feishu.app_secret = mask_secret(&masked.feishu.app_secret);
    for client in masked.clients.values_mut() {
        client.mask_acp_env();
        client.mask_acp_args();
    }
    Ok(toml::to_string_pretty(&masked)?)
}

fn credential_flag(value: &str) -> bool {
    let trimmed = value.trim();
    if !trimmed.starts_with('-') {
        return false;
    }
    let name = split_inline_flag_value(trimmed)
        .map(|(flag, _, _)| flag)
        .unwrap_or(trimmed)
        .trim_start_matches('-')
        .to_ascii_lowercase()
        .replace('_', "-");
    matches!(
        name.as_str(),
        "token"
            | "secret"
            | "password"
            | "passwd"
            | "api-key"
            | "apikey"
            | "access-key"
            | "accesskey"
            | "client-secret"
            | "private-key"
            | "auth"
            | "authorization"
            | "bearer"
            | "credential"
            | "credentials"
            | "key"
            | "pat"
    ) || name.ends_with("-token")
        || name.ends_with("-secret")
        || name.ends_with("-password")
        || name.ends_with("-passwd")
        || name.ends_with("-apikey")
        || name.ends_with("-api-key")
        || name.ends_with("-key")
}

fn split_inline_flag_value(value: &str) -> Option<(&str, char, &str)> {
    let equals = value.find('=');
    let colon = value.find(':');
    let (index, separator) = match (equals, colon) {
        (Some(left), Some(right)) if left <= right => (left, '='),
        (Some(_), Some(right)) => (right, ':'),
        (Some(index), None) => (index, '='),
        (None, Some(index)) => (index, ':'),
        (None, None) => return None,
    };
    Some((&value[..index], separator, &value[index + 1..]))
}

/// Mask a secret for display: never print it, but say whether one is set and
/// how long it is, which is what a config-support question actually needs.
pub fn mask_secret(secret: &str) -> String {
    if secret.is_empty() {
        return "(未设置)".to_string();
    }
    format!("***（{} 个字符）", secret.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_secret_hides_the_value() {
        assert_eq!(mask_secret(""), "(未设置)");
        let masked = mask_secret("super-secret-value");
        assert!(!masked.contains("super"), "the value must not leak: {masked}");
        assert!(masked.contains("18"), "the length is reported: {masked}");
    }

    #[test]
    fn load_anchors_a_relative_access_file_at_the_config_directory() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let path = config_dir.join("cola.toml");
        std::fs::write(
            &path,
            "[feishu]\napp_id = \"cli_abc\"\napp_secret = \"s3cr3t\"\n[bridge]\naccess_file = \"state/access.json\"\n",
        )
        .unwrap();

        let cfg = load(&path).unwrap();

        let expected = crate::paths::canonical_or_plain(&config_dir).join("state/access.json");
        assert_eq!(cfg.bridge.access_file, expected);
        assert!(cfg.bridge.access_file.is_absolute());
    }

    #[test]
    fn load_with_home_uses_that_homes_default_access_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        let home = dir.path().join("other-home");
        std::fs::write(&path, "[feishu]\napp_id = \"cli_abc\"\napp_secret = \"s3cr3t\"\n").unwrap();

        let cfg = load_with_home(&path, Some(&home)).unwrap();

        assert_eq!(
            cfg.bridge.access_file,
            crate::state::StateLayout::for_home(&home).access_file()
        );
    }

    #[test]
    fn access_file_keeps_absolute_expands_tilde_and_keeps_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("cola.toml");
        let home = dir.path().join("home");
        let absolute = dir.path().join("access.json");

        assert_eq!(
            resolve_access_file_path(&config_path, &absolute, Some(&home)),
            absolute,
        );
        assert_eq!(
            resolve_access_file_path(&config_path, Path::new("~/.cola/access.json"), Some(&home)),
            home.join(".cola/access.json"),
        );
        let default = crate::state::StateLayout::for_home(&home).access_file();
        assert_eq!(
            resolve_access_file_path(&config_path, &default, Some(&home)),
            default,
        );
    }

    #[test]
    fn config_run_handles_every_action_for_a_valid_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(&path, "[feishu]\napp_id = \"cli_abc\"\napp_secret = \"s3cr3t\"\n").unwrap();
        let explicit = path.to_str();
        run(ConfigAction::Path, explicit).unwrap();
        run(ConfigAction::Show, explicit).unwrap();
        run(ConfigAction::Validate, explicit).unwrap();
    }

    #[test]
    fn config_run_validate_rejects_a_broken_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(&path, "not = valid = toml").unwrap();
        assert!(run(ConfigAction::Validate, path.to_str()).is_err());
    }

    #[test]
    fn config_run_show_without_a_file_is_an_error() {
        // An explicit path that does not exist: `load` fails.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.toml");
        assert!(run(ConfigAction::Show, missing.to_str()).is_err());
    }

    #[test]
    fn masked_config_toml_hides_the_app_secret() {
        // The production renderer `cola config show` prints: the secret must not
        // survive it. Asserted against `masked_config_toml` (not a re-derived
        // transformation) so removing the masking would fail this test.
        let cfg = Config {
            opencode: OpenCodeConfig::default(),
            feishu: FeishuConfig {
                app_id: "cli_abc".into(),
                app_secret: "s3cr3t".into(),
            },
            bridge: BridgeConfig::default(),
            review: ReviewConfig::default(),
            worktree: WorktreeConfig::default(),
            clients: Default::default(),
        };
        let dumped = masked_config_toml(&cfg).unwrap();
        assert!(dumped.contains("cli_abc"), "the app id is shown: {dumped}");
        assert!(!dumped.contains("s3cr3t"), "secret leaked: {dumped}");
    }

    #[test]
    fn review_base_is_optional_and_parsed() {
        let minimal: Config =
            toml::from_str("[feishu]\napp_id = \"cli_abc\"\napp_secret = \"s3cr3t\"\n").unwrap();
        assert_eq!(minimal.review.base, None, "the whole [review] table is optional");

        let configured: Config = toml::from_str(
            "[feishu]\napp_id = \"cli_abc\"\napp_secret = \"s3cr3t\"\n[review]\nbase = \"upstream/dev\"\n",
        )
        .unwrap();
        assert_eq!(configured.review.base.as_deref(), Some("upstream/dev"));
    }

    /// ADR-0088/0095: the root is optional and defaults to the repository's
    /// own `.worktrees`; an absolute path is kept verbatim. The base ref is
    /// optional and absent by default (the ladder runs at command time).
    #[test]
    fn worktree_root_defaults_and_parses() {
        let minimal: Config =
            toml::from_str("[feishu]\napp_id = \"cli_abc\"\napp_secret = \"s3cr3t\"\n").unwrap();
        assert_eq!(minimal.worktree.root, PathBuf::from(".worktrees"));
        assert_eq!(minimal.worktree.base, None);

        let configured: Config = toml::from_str(
            "[feishu]\napp_id = \"cli_abc\"\napp_secret = \"s3cr3t\"\n[worktree]\nroot = \"/tmp/wt\"\nbase = \"origin/main\"\n",
        )
        .unwrap();
        assert_eq!(configured.worktree.root, PathBuf::from("/tmp/wt"));
        assert_eq!(configured.worktree.base.as_deref(), Some("origin/main"));
    }

    #[test]
    fn from_message_uses_thread_id_when_present() {
        let key = ThreadKey::from_message("oc_group_1", Some("omt_topic_1"));
        assert_eq!(key.chat_id, "oc_group_1");
        assert_eq!(key.thread_id, "omt_topic_1");
        assert_ne!(key.thread_id, key.chat_id);
    }

    #[test]
    fn from_message_falls_back_to_chat_id_for_non_topic() {
        let key = ThreadKey::from_message("oc_group_1", None);
        assert_eq!(key.thread_id, "oc_group_1");

        let empty = ThreadKey::from_message("oc_p2p_1", Some(""));
        assert_eq!(empty.thread_id, "oc_p2p_1");
    }

    #[test]
    fn classify_topic_messages_in_group_and_p2p() {
        assert_eq!(
            ConversationKind::classify("group", Some("omt_t_1")),
            ConversationKind::Topic
        );
        assert_eq!(
            ConversationKind::classify("p2p", Some("omt_t_1")),
            ConversationKind::Topic
        );
    }

    #[test]
    fn classify_group_root_is_lobby_p2p_top_is_conversation() {
        assert_eq!(
            ConversationKind::classify("group", None),
            ConversationKind::GroupLobby
        );
        assert_eq!(ConversationKind::classify("p2p", None), ConversationKind::P2p);
    }

    #[test]
    fn classify_topic_key_keeps_thread_id_others_use_chat() {
        let topic = ConversationKind::Topic.thread_key("oc_g1", Some("omt_t_1"));
        assert_eq!(topic.thread_id, "omt_t_1");

        let lobby = ConversationKind::GroupLobby.thread_key("oc_g1", Some("omt_t_1"));
        assert_eq!(lobby.thread_id, "oc_g1");

        let p2p = ConversationKind::P2p.thread_key("oc_p1", None);
        assert_eq!(p2p.thread_id, "oc_p1");
    }

    #[test]
    fn deserializes_legacy_root_id_field() {
        // Old sessions.json entries used `root_id`; the serde alias keeps them loadable.
        let key: ThreadKey = serde_json::from_str(r#"{"chat_id":"oc_1","root_id":"omt_old"}"#).unwrap();
        assert_eq!(key.thread_id, "omt_old");
    }

    #[test]
    fn start_server_policy_deserializes_three_states() {
        let parse = |s: &str| toml::from_str::<OpenCodeConfig>(s).unwrap().start_server;
        assert_eq!(parse(r#"start_server = "auto""#), ServerStartPolicy::Auto);
        assert_eq!(parse(r#"start_server = "never""#), ServerStartPolicy::Never);
        assert_eq!(parse(r#"start_server = "eager""#), ServerStartPolicy::Eager);
    }

    #[test]
    fn start_server_defaults_to_auto() {
        let cfg: OpenCodeConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.start_server, ServerStartPolicy::Auto);
        assert!(cfg.start_server.spawns_when_needed());
        assert!(!ServerStartPolicy::Never.spawns_when_needed());
        assert!(ServerStartPolicy::Eager.spawns_when_needed());
    }

    #[test]
    fn port_from_url_requires_an_explicit_port() {
        assert_eq!(port_from_url("http://localhost:4096"), Some(4096));
        assert_eq!(port_from_url("http://127.0.0.1:49374/"), Some(49374));
        assert_eq!(port_from_url("http://localhost"), None);
        assert_eq!(port_from_url("nonsense"), None);
    }

    #[test]
    fn preferred_port_parses_the_configured_url() {
        let url = |u: &str| {
            toml::from_str::<OpenCodeConfig>(&format!("url = \"{u}\""))
                .unwrap()
                .preferred_port()
        };
        assert_eq!(url("http://localhost:4096"), Some(4096));
        assert_eq!(url("http://localhost:4096/"), Some(4096));
        assert_eq!(url("http://localhost"), None);
    }

    #[test]
    fn generation_override_deserializes_three_states() {
        let parse = |s: &str| toml::from_str::<OpenCodeConfig>(s).unwrap().generation;
        assert_eq!(parse(r#"generation = "auto""#), GenerationOverride::Auto);
        assert_eq!(parse(r#"generation = "v1""#), GenerationOverride::V1);
        assert_eq!(parse(r#"generation = "v2""#), GenerationOverride::V2);
    }

    #[test]
    fn generation_override_defaults_to_auto_and_rejects_unknown() {
        let cfg: OpenCodeConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.generation, GenerationOverride::Auto);
        assert_eq!(cfg.generation.to_string(), "auto");
        // A typo must be a loud config error, never a silent fallback to auto.
        assert!(toml::from_str::<OpenCodeConfig>(r#"generation = "v3""#).is_err());
    }

    /// Instant Reminder is opt-in (ADR-0043): absent or explicit `false` must
    /// mean off, so an upgrade never changes notification behavior; only an
    /// explicit `true` enables the pin lifecycle.
    #[test]
    fn instant_reminder_defaults_to_off_and_requires_an_explicit_true() {
        let absent: BridgeConfig = toml::from_str("").unwrap();
        assert!(
            !absent.instant_reminder,
            "an absent instant_reminder key means off"
        );

        let off: BridgeConfig = toml::from_str("instant_reminder = false").unwrap();
        assert!(!off.instant_reminder);

        let on: BridgeConfig = toml::from_str("instant_reminder = true").unwrap();
        assert!(on.instant_reminder);
    }

    /// Auto-Accept's create-time default is opt-in (#513): absent or explicit
    /// `false` must mean off, so an upgrade never changes permission behavior;
    /// only an explicit `true` marks new sessions.
    #[test]
    fn default_auto_accept_defaults_to_off_and_requires_an_explicit_true() {
        let absent: BridgeConfig = toml::from_str("").unwrap();
        assert!(
            !absent.default_auto_accept,
            "an absent default_auto_accept key means off"
        );

        let off: BridgeConfig = toml::from_str("default_auto_accept = false").unwrap();
        assert!(!off.default_auto_accept);

        let on: BridgeConfig = toml::from_str("default_auto_accept = true").unwrap();
        assert!(on.default_auto_accept);
    }

    #[test]
    fn feishu_only_config_loads() {
        // README's minimal config: only the Feishu credentials. `opencode` must
        // default rather than fail with "missing field".
        let toml_str = r#"
            [feishu]
            app_id = "cli_test"
            app_secret = "secret"
        "#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.opencode.start_server, ServerStartPolicy::Auto);
        assert!(cfg.opencode.url.is_none());
        assert!(cfg.opencode.model.is_none());
        assert_eq!(cfg.feishu.app_id, "cli_test");
        assert_eq!(cfg.feishu.app_secret, "secret");
    }

    #[test]
    fn feishu_plus_opencode_model_config_loads() {
        // The historical issue #02 criterion: `[feishu]` + an `[opencode]` table
        // holding only `model` — the other `[opencode]` fields must default.
        let toml_str = r#"
            [feishu]
            app_id = "cli_test"
            app_secret = "secret"

            [opencode]
            model = "opencode/deepseek-v4-flash"
        "#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.opencode.model.as_deref(), Some("opencode/deepseek-v4-flash"));
        assert!(cfg.opencode.url.is_none());
        assert_eq!(cfg.opencode.start_server, ServerStartPolicy::Auto);
        assert_eq!(cfg.feishu.app_id, "cli_test");
    }

    #[test]
    fn resolve_config_explicit_wins_even_if_missing() {
        // An explicit --config is used verbatim; existence is not checked here
        // (a missing explicit file is a hard error upstream, never a fallback).
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("cola.toml"), "").unwrap();
        let p = resolve_config_path(Some("/custom/cola.toml"), cwd.path(), home.path());
        assert_eq!(p.unwrap(), PathBuf::from("/custom/cola.toml"));
    }

    #[test]
    fn resolve_config_prefers_cwd_over_home() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("cola.toml"), "").unwrap();
        let home_config = crate::state::StateLayout::for_home(home.path()).config_file();
        std::fs::create_dir_all(home_config.parent().unwrap()).unwrap();
        std::fs::write(home_config, "").unwrap();
        let p = resolve_config_path(None, cwd.path(), home.path());
        assert_eq!(p.unwrap(), cwd.path().join("cola.toml"));
    }

    #[test]
    fn resolve_config_falls_back_to_home_when_cwd_missing() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let home_config = crate::state::StateLayout::for_home(home.path()).config_file();
        std::fs::create_dir_all(home_config.parent().unwrap()).unwrap();
        std::fs::write(&home_config, "").unwrap();
        let p = resolve_config_path(None, cwd.path(), home.path());
        assert_eq!(p.unwrap(), home_config);
    }

    #[test]
    fn resolve_config_none_when_nothing_exists() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        assert_eq!(resolve_config_path(None, cwd.path(), home.path()), None);
    }

    // ---- Agent clients (ADR-0090 decision 5) ----

    fn minimal() -> &'static str {
        "[feishu]\napp_id = \"cli_test\"\napp_secret = \"secret\"\n"
    }

    /// The additive rule: `[opencode]` alone is one client named `default`,
    /// kind `opencode`, carrying exactly today's settings.
    #[test]
    fn opencode_only_resolves_to_the_default_opencode_client() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[opencode]\nurl = \"http://localhost:4111\"\nmodel = \"opencode/x\"\n\
             start_server = \"never\"\ngeneration = \"v2\"\n",
            minimal()
        ))
        .unwrap();
        let active = cfg.active_client().unwrap();
        assert_eq!(active.id, DEFAULT_CLIENT_ID);
        assert_eq!(active.id, "default");
        assert_eq!(active.kind, ClientKind::Opencode);
        assert_eq!(active.settings, ClientSettings::Opencode(cfg.opencode.clone()));
        assert_eq!(active.opencode(), Some(&cfg.opencode));
        assert_eq!(active.opencode().unwrap().preferred_port(), Some(4111));
    }

    /// No `[opencode]` table at all: the implicit client still exists, with the
    /// default settings — exactly what cola does today.
    #[test]
    fn a_config_without_opencode_still_has_the_default_client() {
        let cfg: Config = toml::from_str(minimal()).unwrap();
        let active = cfg.active_client().unwrap();
        assert_eq!(active.id, "default");
        assert_eq!(active.kind, ClientKind::Opencode);
        assert_eq!(active.opencode(), Some(&OpenCodeConfig::default()));
    }

    #[test]
    fn an_explicit_default_client_resolves_to_the_implicit_client() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"default\"\n",
            minimal()
        ))
        .unwrap();
        let active = cfg.active_client().unwrap();
        assert_eq!(active.id, DEFAULT_CLIENT_ID);
        assert_eq!(active.kind, ClientKind::Opencode);
    }

    #[test]
    fn default_client_selects_a_named_codex_client() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n",
            minimal()
        ))
        .unwrap();
        let active = cfg.active_client().unwrap();
        assert_eq!(active.id, "ada");
        assert_eq!(active.kind, ClientKind::Codex);
        assert_eq!(active.settings, ClientSettings::Codex(CodexConfig::default()));
        assert_eq!(active.codex(), Some(&CodexConfig::default()));
        assert_eq!(
            active.opencode(),
            None,
            "a codex client carries no opencode settings"
        );
    }

    /// A named `opencode` client has its own options; it never inherits
    /// `[opencode]`. Resolving folds them into the process's effective view.
    #[test]
    fn a_named_opencode_client_carries_its_own_options() {
        let mut cfg: Config = toml::from_str(&format!(
            "{}\n[opencode]\nmodel = \"opencode/default\"\n\n[bridge]\n\
             default_client = \"work\"\n\n[clients.work]\nkind = \"opencode\"\n\
             model = \"opencode/work\"\nstart_server = \"never\"\n",
            minimal()
        ))
        .unwrap();
        let active = cfg.active_client().unwrap();
        assert_eq!(active.id, "work");
        assert_eq!(active.kind, ClientKind::Opencode);
        let settings = active.opencode().unwrap();
        assert_eq!(settings.model.as_deref(), Some("opencode/work"));
        assert_eq!(settings.start_server, ServerStartPolicy::Never);

        let resolved = cfg.resolve_active_client().unwrap();
        assert_eq!(resolved, active);
        assert_eq!(
            cfg.opencode.model.as_deref(),
            Some("opencode/work"),
            "the effective view follows the active client"
        );
    }

    /// `[opencode]` is the implicit `default`, so an explicit table under that
    /// id is a duplicate — deterministically an error, never precedence.
    #[test]
    fn clients_default_is_a_duplicate_of_the_implicit_client() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[opencode]\nmodel = \"opencode/x\"\n\n[clients.default]\nkind = \"opencode\"\n",
            minimal()
        ))
        .unwrap();
        let err = cfg.active_client().unwrap_err();
        assert_eq!(err, ClientConfigError::DuplicateDefaultClient);
        let message = err.to_string();
        assert!(message.contains("clients.default"), "{message}");
        assert!(message.contains("[opencode]"), "{message}");

        // The collision is about the id namespace, not about which client is
        // active: naming another client does not make it resolvable.
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.default]\nkind = \"opencode\"\n\
             \n[clients.ada]\nkind = \"codex\"\n",
            minimal()
        ))
        .unwrap();
        assert_eq!(
            cfg.active_client().unwrap_err(),
            ClientConfigError::DuplicateDefaultClient
        );
    }

    #[test]
    fn an_unknown_default_client_names_the_key() {
        let cfg: Config =
            toml::from_str(&format!("{}\n[bridge]\ndefault_client = \"ada\"\n", minimal())).unwrap();
        let err = cfg.active_client().unwrap_err();
        assert_eq!(
            err,
            ClientConfigError::UnknownDefaultClient {
                id: "ada".into(),
                available: "default".into(),
            }
        );
        let message = err.to_string();
        assert!(message.contains("bridge.default_client"), "{message}");
        assert!(message.contains("ada"), "{message}");
    }

    #[test]
    fn a_client_without_a_kind_names_the_key() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nmodel = \"opencode/x\"\n",
            minimal()
        ))
        .unwrap();
        let err = cfg.active_client().unwrap_err();
        assert_eq!(err, ClientConfigError::MissingKind { id: "ada".into() });
        assert!(
            err.to_string().contains("clients.ada.kind"),
            "the error names the key: {err}"
        );
    }

    /// A table the active client does not name is still validated: an invalid
    /// client would otherwise only fail on the day it is switched to.
    #[test]
    fn an_inert_client_table_is_still_validated() {
        let missing: Config =
            toml::from_str(&format!("{}\n[clients.ada]\nmodel = \"opencode/x\"\n", minimal())).unwrap();
        assert_eq!(
            missing.active_client().unwrap_err(),
            ClientConfigError::MissingKind { id: "ada".into() }
        );

        let unknown: Config =
            toml::from_str(&format!("{}\n[clients.ada]\nkind = \"other\"\n", minimal())).unwrap();
        assert_eq!(
            unknown.active_client().unwrap_err(),
            ClientConfigError::UnknownKind {
                id: "ada".into(),
                kind: "other".into(),
            }
        );
    }

    #[test]
    fn an_unknown_client_kind_names_the_key() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"other\"\n",
            minimal()
        ))
        .unwrap();
        let err = cfg.active_client().unwrap_err();
        assert_eq!(
            err,
            ClientConfigError::UnknownKind {
                id: "ada".into(),
                kind: "other".into(),
            }
        );
        let message = err.to_string();
        assert!(message.contains("clients.ada.kind"), "{message}");
        assert!(message.contains("other"), "{message}");
    }

    /// `[clients.ada.opencode]` is a nested table, not an option: it must fail
    /// naming the key rather than being swallowed by a flatten and leaving
    /// resolution on defaults (review finding on #872).
    #[test]
    fn a_nested_client_options_table_is_rejected() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"opencode\"\n\
             \n[clients.ada.opencode]\nmodel = \"provider/model\"\n",
            minimal()
        ))
        .unwrap();
        let err = cfg.active_client().unwrap_err();
        assert_eq!(
            err,
            ClientConfigError::UnknownSetting {
                id: "ada".into(),
                key: "opencode".into(),
            }
        );
        let message = err.to_string();
        assert!(message.contains("clients.ada.opencode"), "{message}");
    }

    /// An unknown scalar is rejected too, naming the setting and the client.
    #[test]
    fn an_unknown_client_setting_is_rejected() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"opencode\"\n\
             model_typo = \"x\"\n",
            minimal()
        ))
        .unwrap();
        let err = cfg.active_client().unwrap_err();
        assert_eq!(
            err,
            ClientConfigError::UnknownSetting {
                id: "ada".into(),
                key: "model_typo".into(),
            }
        );
        assert!(err.to_string().contains("clients.ada.model_typo"), "{err}");
    }

    /// An `opencode` option on a `codex` Agent Client would be ignored by the
    /// running client, so it is rejected — not accepted and dropped.
    #[test]
    fn an_opencode_option_on_a_codex_client_is_rejected() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             model = \"provider/model\"\n",
            minimal()
        ))
        .unwrap();
        let err = cfg.active_client().unwrap_err();
        assert_eq!(
            err,
            ClientConfigError::OptionForAnotherKind {
                id: "ada".into(),
                key: "model".into(),
                kind: "codex".into(),
            }
        );
        let message = err.to_string();
        assert!(message.contains("clients.ada.model"), "{message}");
        assert!(message.contains("codex"), "{message}");
    }

    /// Every `[opencode]` option key is accepted inside a client table, and
    /// lands in that Agent Client's settings.
    #[test]
    fn every_opencode_option_key_is_accepted_in_a_client_table() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"opencode\"\n\
             url = \"http://localhost:4222\"\nmodel = \"provider/model\"\n\
             start_server = \"never\"\ngeneration = \"v2\"\n",
            minimal()
        ))
        .unwrap();
        let settings = cfg.active_client().unwrap().opencode().cloned().unwrap();
        assert_eq!(settings.url.as_deref(), Some("http://localhost:4222"));
        assert_eq!(settings.model.as_deref(), Some("provider/model"));
        assert_eq!(settings.start_server, ServerStartPolicy::Never);
        assert_eq!(settings.generation, GenerationOverride::V2);
    }

    /// The hand-written key list must match `OpenCodeConfig`'s fields, so a new
    /// option cannot become an "unknown setting" the day it is added.
    #[test]
    fn the_option_key_list_matches_the_opencode_config() {
        use std::collections::BTreeSet;

        let full = OpenCodeConfig {
            url: Some("http://localhost:4222".into()),
            model: Some("provider/model".into()),
            start_server: ServerStartPolicy::Never,
            generation: GenerationOverride::V2,
        };
        let toml::Value::Table(serialised) = toml::Value::try_from(&full).unwrap() else {
            panic!("a config struct serialises to a table");
        };
        let declared: BTreeSet<&str> = OPENCODE_CLIENT_KEYS.iter().copied().collect();
        let fields: BTreeSet<&str> = serialised.keys().map(String::as_str).collect();
        assert_eq!(
            declared, fields,
            "OPENCODE_CLIENT_KEYS must list every OpenCodeConfig field"
        );
    }

    /// The same rule for the second kind: every `CodexConfig` field is an
    /// accepted client key, and the union the parser removes from `unknown` is
    /// derived from the per-kind lists — one source of truth per kind.
    #[test]
    fn the_key_lists_match_the_codex_config_and_the_union_is_derived() {
        use std::collections::BTreeSet;

        let full = CodexConfig {
            connection: CodexConnectionOptions {
                start_server: ServerStartPolicy::Never,
            },
            new_thread: CodexNewThreadDefaults {
                sandbox: Some(SandboxMode::DangerFullAccess),
                approval_policy: Some(ApprovalPolicy::OnRequest),
                reasoning_summary: ReasoningSummary::Detailed,
            },
            capabilities: CodexCapabilityOptions::default(),
        };
        let toml::Value::Table(serialised) = toml::Value::try_from(&full).unwrap() else {
            panic!("a config struct serialises to a table");
        };
        let declared: BTreeSet<&str> = CODEX_CLIENT_KEYS.iter().copied().collect();
        let fields: BTreeSet<&str> = serialised.keys().map(String::as_str).collect();
        assert_eq!(
            declared, fields,
            "CODEX_CLIENT_KEYS must list every CodexConfig field"
        );

        let union: BTreeSet<&str> = client_option_keys().collect();
        let expected: BTreeSet<&str> = OPENCODE_CLIENT_KEYS
            .iter()
            .chain(CODEX_CLIENT_KEYS)
            .chain(ACP_CLIENT_KEYS)
            .copied()
            .collect();
        assert_eq!(union, expected);
        assert!(
            OPENCODE_CLIENT_KEYS.contains(&"start_server") && CODEX_CLIENT_KEYS.contains(&"start_server"),
            "start_server is the one key both kinds accept, read from each kind's own list"
        );
    }

    /// A `codex` Agent Client reads the same `start_server` key and policy the
    /// `opencode` kind does (spec #860 ticket #877), and `config show` prints
    /// the key the file spelled.
    #[test]
    fn a_codex_client_reads_the_shared_start_server_policy() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             start_server = \"never\"\n",
            minimal()
        ))
        .unwrap();
        let active = cfg.active_client().unwrap();
        assert_eq!(
            active.codex().unwrap().connection.start_server,
            ServerStartPolicy::Never
        );
        assert_eq!(active.opencode(), None);

        let dumped = masked_config_toml(&cfg).unwrap();
        assert!(
            dumped.contains("start_server = \"never\""),
            "the codex option the file spelled must print: {dumped}"
        );

        // Unset is the same lazy default the opencode kind has.
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n",
            minimal()
        ))
        .unwrap();
        assert_eq!(
            cfg.active_client()
                .unwrap()
                .codex()
                .unwrap()
                .connection
                .start_server,
            ServerStartPolicy::Auto
        );
    }

    /// ADR-0142 acceptance: the flat Codex keys parse into their authority
    /// layers, resolve, and `config show` prints them without nested tables.
    #[test]
    fn a_codex_client_resolves_flat_keys_and_config_show_keeps_them_flat() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             start_server = \"never\"\nsandbox = \"danger-full-access\"\n\
             approval_policy = \"on-request\"\nreasoning_summary = \"detailed\"\n",
            minimal()
        ))
        .unwrap();
        let active = cfg.active_client().unwrap();
        let settings = active.codex().unwrap();
        assert_eq!(settings.connection.start_server, ServerStartPolicy::Never);
        assert_eq!(settings.new_thread.sandbox, Some(SandboxMode::DangerFullAccess));
        assert_eq!(
            settings.new_thread.approval_policy,
            Some(ApprovalPolicy::OnRequest)
        );
        assert_eq!(settings.new_thread.reasoning_summary, ReasoningSummary::Detailed);

        let dumped = masked_config_toml(&cfg).unwrap();
        for expected in [
            "start_server = \"never\"",
            "sandbox = \"danger-full-access\"",
            "approval_policy = \"on-request\"",
            "reasoning_summary = \"detailed\"",
        ] {
            assert!(
                dumped.contains(expected),
                "config show must print {expected}: {dumped}"
            );
        }
        assert!(
            !dumped.contains("[clients.ada."),
            "config show must not add nested tables: {dumped}"
        );
        for nested in ["connection", "new_thread", "capabilities"] {
            assert!(
                !dumped.contains(&format!("{nested} =")),
                "config show must not add a nested {nested} setting: {dumped}"
            );
        }
    }

    /// The thread defaults (#898): both keys parse into their protocol values,
    /// an unset pair sends nothing, and `config show` prints what the file
    /// spelled — the only place an operator sees the effective choice.
    #[test]
    fn a_codex_client_reads_its_new_thread_sandbox_and_approval_policy() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             sandbox = \"danger-full-access\"\napproval_policy = \"on-request\"\n",
            minimal()
        ))
        .unwrap();
        let settings = cfg.active_client().unwrap().codex().cloned().unwrap();
        assert_eq!(settings.new_thread.sandbox, Some(SandboxMode::DangerFullAccess));
        assert_eq!(
            settings.new_thread.approval_policy,
            Some(ApprovalPolicy::OnRequest)
        );

        let dumped = masked_config_toml(&cfg).unwrap();
        for expected in [
            "sandbox = \"danger-full-access\"",
            "approval_policy = \"on-request\"",
        ] {
            assert!(
                dumped.contains(expected),
                "config show must print {expected}: {dumped}"
            );
        }

        // Unset means "send nothing", so the client table must not grow keys
        // `config show` would make look deliberate.
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n",
            minimal()
        ))
        .unwrap();
        let settings = cfg.active_client().unwrap().codex().cloned().unwrap();
        assert_eq!(settings.new_thread.sandbox, None);
        assert_eq!(settings.new_thread.approval_policy, None);

        let dumped = masked_config_toml(&cfg).unwrap();
        for absent in ["sandbox", "approval_policy"] {
            assert!(
                !dumped.contains(absent),
                "an unset default must not be invented by config show: {absent} in {dumped}"
            );
        }
    }

    /// ADR-0142: `apply_on_adopt` is retired for both values. Resolution names
    /// the key and what replaced it, distinctly from a generic unknown key.
    #[test]
    fn apply_on_adopt_is_rejected_as_retired_for_both_values() {
        for value in ["true", "false"] {
            let cfg: Config = toml::from_str(&format!(
                "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
                 apply_on_adopt = {value}\n",
                minimal()
            ))
            .unwrap();
            let err = cfg.active_client().unwrap_err();
            let ClientConfigError::RetiredSetting { id, key, replacement } = &err else {
                panic!("apply_on_adopt = {value} must be a retired-setting error, got {err:?}");
            };
            assert_eq!(id, "ada");
            assert_eq!(key, "apply_on_adopt");
            assert!(
                replacement.contains("new-thread defaults")
                    && replacement.contains("thread/start")
                    && replacement.contains("thread/resume"),
                "the error must name the replacement contract: {replacement}"
            );

            let message = err.to_string();
            for expected in [
                "clients.ada.apply_on_adopt",
                "retired",
                "sandbox",
                "approval_policy",
                "reasoning_summary",
                "new-thread defaults",
                "thread/start",
                "thread/resume",
            ] {
                assert!(
                    message.contains(expected),
                    "the retired-key error names {expected}: {message}"
                );
            }
            assert!(
                !message.contains("not a recognised Agent Client setting"),
                "a retired key must not read as a generic unknown setting: {message}"
            );
            assert_ne!(
                err,
                ClientConfigError::UnknownSetting {
                    id: "ada".into(),
                    key: "apply_on_adopt".into(),
                }
            );
        }
    }

    /// The reasoning summary (#900): the key parses into its protocol value,
    /// defaults to `auto` when the file is silent, and `config show` prints what
    /// the file spelled.
    #[test]
    fn a_codex_client_reads_its_reasoning_summary() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             reasoning_summary = \"detailed\"\n",
            minimal()
        ))
        .unwrap();
        let settings = cfg.active_client().unwrap().codex().cloned().unwrap();
        assert_eq!(settings.new_thread.reasoning_summary, ReasoningSummary::Detailed);
        let dumped = masked_config_toml(&cfg).unwrap();
        assert!(
            dumped.contains("reasoning_summary = \"detailed\""),
            "config show must print the summary the file spelled: {dumped}"
        );

        // Silent means `auto` — the fix for the invisible reasoning — but an
        // unspelled key must stay out of `config show`.
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n",
            minimal()
        ))
        .unwrap();
        assert_eq!(
            cfg.active_client()
                .unwrap()
                .codex()
                .unwrap()
                .new_thread
                .reasoning_summary,
            ReasoningSummary::Auto
        );
        let dumped = masked_config_toml(&cfg).unwrap();
        assert!(
            !dumped.contains("reasoning_summary"),
            "an unset summary must not be invented by config show: {dumped}"
        );
    }

    /// An unknown summary value names the key, the value and the accepted set.
    #[test]
    fn an_unknown_reasoning_summary_names_the_key_and_the_choices() {
        let err = toml::from_str::<Config>(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             reasoning_summary = \"verbose\"\n",
            minimal()
        ))
        .unwrap_err()
        .to_string();
        for expected in ["reasoning_summary", "verbose", "detailed"] {
            assert!(
                err.contains(expected),
                "the summary error names {expected}: {err}"
            );
        }
    }

    /// The computer_use opt-in (#1468): flat Codex capability option, defaults
    /// false, accepts true, and prints only when the file spells it.
    #[test]
    fn codex_computer_use_defaults_false_and_accepts_true() {
        let silent: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n",
            minimal()
        ))
        .unwrap();
        assert!(
            !silent
                .active_client()
                .unwrap()
                .codex()
                .unwrap()
                .capabilities
                .computer_use,
            "computer_use must default off"
        );

        let enabled: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = true\n",
            minimal()
        ))
        .unwrap();
        assert!(
            enabled
                .active_client()
                .unwrap()
                .codex()
                .unwrap()
                .capabilities
                .computer_use
        );
    }

    #[test]
    fn codex_computer_use_config_show_prints_only_spelled_values() {
        let silent: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n",
            minimal()
        ))
        .unwrap();
        let dumped = masked_config_toml(&silent).unwrap();
        assert!(
            !dumped.contains("computer_use"),
            "an unspelled capability option must not be invented by config show: {dumped}"
        );

        for value in ["false", "true"] {
            let cfg: Config = toml::from_str(&format!(
                "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = {value}\n",
                minimal()
            ))
            .unwrap();
            let dumped = masked_config_toml(&cfg).unwrap();
            let expected = format!("computer_use = {value}");
            assert!(
                dumped.contains(&expected),
                "config show must print the explicit {expected}: {dumped}"
            );
        }

        let opencode: Config = toml::from_str(&format!(
            "{}\n[opencode]\nurl = \"http://localhost:4096\"\n",
            minimal()
        ))
        .unwrap();
        let dumped = masked_config_toml(&opencode).unwrap();
        assert!(
            !dumped.contains("computer_use"),
            "an opencode client must not print an unspelled codex capability key: {dumped}"
        );
    }

    #[test]
    fn codex_computer_use_rejects_invalid_values_naming_key_and_choices() {
        for bad in ["\"yes\"", "1"] {
            let err = toml::from_str::<Config>(&format!(
                "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\ncomputer_use = {bad}\n",
                minimal()
            ))
            .unwrap_err()
            .to_string();
            for expected in ["computer_use", "`true`", "`false`", bad.trim_matches('"')] {
                assert!(
                    err.contains(expected),
                    "invalid computer_use error must name {expected}: {err}"
                );
            }
            assert!(
                !err.contains("invalid type:"),
                "the error must name the key and choices instead of a generic serde path: {err}"
            );
        }
    }

    /// An unknown mode names the key, the value and the accepted set — the
    /// parser sees a `toml::Value` table, so the field's own error is what says
    /// which key to fix.
    #[test]
    fn an_unknown_sandbox_and_approval_value_names_the_key_and_the_choices() {
        let err = toml::from_str::<Config>(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             sandbox = \"read-write\"\n",
            minimal()
        ))
        .unwrap_err()
        .to_string();
        for expected in ["sandbox", "read-write", "danger-full-access"] {
            assert!(
                err.contains(expected),
                "the sandbox error names {expected}: {err}"
            );
        }

        let err = toml::from_str::<Config>(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             approval_policy = \"always\"\n",
            minimal()
        ))
        .unwrap_err()
        .to_string();
        for expected in ["approval_policy", "always", "on-request"] {
            assert!(
                err.contains(expected),
                "the approval error names {expected}: {err}"
            );
        }
    }

    /// The parse table is the single source of the values: every accepted
    /// value parses to the variant whose `as_str` — and so its serialisation —
    /// is that same string. A drift would let `config show` print a value the
    /// parser rejects.
    #[test]
    fn every_sandbox_and_approval_value_round_trips() {
        for (value, mode) in SandboxMode::CHOICES {
            let cfg: CodexConfig = toml::from_str(&format!("sandbox = \"{value}\"")).unwrap();
            assert_eq!(cfg.new_thread.sandbox, Some(*mode), "`{value}` parses");
            assert_eq!(mode.as_str(), *value, "`{value}` serialises back");
        }
        for (value, policy) in ApprovalPolicy::CHOICES {
            let cfg: CodexConfig = toml::from_str(&format!("approval_policy = \"{value}\"")).unwrap();
            assert_eq!(cfg.new_thread.approval_policy, Some(*policy), "`{value}` parses");
            assert_eq!(policy.as_str(), *value, "`{value}` serialises back");
        }
        for (value, summary) in ReasoningSummary::CHOICES {
            let cfg: CodexConfig = toml::from_str(&format!("reasoning_summary = \"{value}\"")).unwrap();
            assert_eq!(cfg.new_thread.reasoning_summary, *summary, "`{value}` parses");
            assert_eq!(summary.as_str(), *value, "`{value}` serialises back");
        }
    }

    /// A row missing from a choice table is not a compile error — `CHOICES`
    /// governs parsing, `as_str` is an exhaustive match — so this test names
    /// every current variant and asserts each one is present. A future variant
    /// cannot be added without an `as_str` arm (the match fails to compile);
    /// this is the reminder that its parse row is due with it.
    #[test]
    fn every_choice_table_names_every_variant() {
        let sandboxes = [
            SandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite,
            SandboxMode::DangerFullAccess,
        ];
        assert_eq!(SandboxMode::CHOICES.len(), sandboxes.len());
        for mode in sandboxes {
            assert!(
                SandboxMode::CHOICES.iter().any(|(_, value)| *value == mode),
                "{mode:?} is missing from the choice table"
            );
        }

        let policies = [
            ApprovalPolicy::Untrusted,
            ApprovalPolicy::OnRequest,
            ApprovalPolicy::Never,
        ];
        assert_eq!(ApprovalPolicy::CHOICES.len(), policies.len());
        for policy in policies {
            assert!(
                ApprovalPolicy::CHOICES.iter().any(|(_, value)| *value == policy),
                "{policy:?} is missing from the choice table"
            );
        }

        let summaries = [
            ReasoningSummary::Auto,
            ReasoningSummary::Concise,
            ReasoningSummary::Detailed,
            ReasoningSummary::None,
        ];
        assert_eq!(ReasoningSummary::CHOICES.len(), summaries.len());
        for summary in summaries {
            assert!(
                ReasoningSummary::CHOICES
                    .iter()
                    .any(|(_, value)| *value == summary),
                "{summary:?} is missing from the choice table"
            );
        }
    }

    /// The overrides belong to the `codex` kind: an `opencode` client carrying
    /// one is rejected naming the key, never accepted and ignored.
    #[test]
    fn a_sandbox_override_on_an_opencode_client_is_rejected() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"work\"\n\n[clients.work]\nkind = \"opencode\"\n\
             sandbox = \"danger-full-access\"\n",
            minimal()
        ))
        .unwrap();
        let err = cfg.active_client().unwrap_err();
        assert_eq!(
            err,
            ClientConfigError::OptionForAnotherKind {
                id: "work".into(),
                key: "sandbox".into(),
                kind: "opencode".into(),
            }
        );
        assert!(err.to_string().contains("clients.work.sandbox"), "{err}");
    }

    /// Reading resolves but never writes: neither `load` nor resolution may
    /// rewrite the user's hand-maintained file.
    #[test]
    fn reading_a_config_never_rewrites_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        let original = format!(
            "{}\n[opencode]\nmodel = \"opencode/x\"\n\n[bridge]\ndefault_client = \"ada\"\n\
             \n[clients.ada]\nkind = \"codex\"\n",
            minimal()
        );
        std::fs::write(&path, &original).unwrap();

        let mut cfg = load(&path).unwrap();
        cfg.resolve_active_client().unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            original,
            "reading must leave the file byte-identical"
        );
    }

    /// `cola config validate` parses AND resolves, so a broken client table is
    /// caught by the same command that check-parses the file.
    #[test]
    fn config_run_validate_checks_the_active_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            format!("{}\n[bridge]\ndefault_client = \"nope\"\n", minimal()),
        )
        .unwrap();
        let err = run(ConfigAction::Validate, path.to_str()).unwrap_err();
        assert!(
            err.to_string().contains("bridge.default_client"),
            "expected the resolution error, got: {err}"
        );
    }

    /// `cola config validate` must fail a `codex` Agent Client carrying an
    /// `opencode` option, naming the key — not accept it and let `show`/boot
    /// silently drop the option.
    #[test]
    fn config_run_validate_rejects_an_opencode_option_on_a_codex_client() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cola.toml");
        std::fs::write(
            &path,
            format!(
                "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
                 model = \"provider/model\"\n",
                minimal()
            ),
        )
        .unwrap();
        let err = run(ConfigAction::Validate, path.to_str()).unwrap_err();
        assert!(
            err.to_string().contains("clients.ada.model"),
            "expected the option/kind error, got: {err}"
        );
    }

    /// `cola config show` renders declared clients (they are not dropped), and
    /// an empty map adds no `[clients]` table to the output.
    #[test]
    fn masked_config_toml_renders_declared_clients() {
        let bare: Config = toml::from_str(minimal()).unwrap();
        let dumped = masked_config_toml(&bare).unwrap();
        assert!(!dumped.contains("[clients"), "no empty table: {dumped}");

        let cfg: Config =
            toml::from_str(&format!("{}\n[clients.ada]\nkind = \"codex\"\n", minimal())).unwrap();
        let dumped = masked_config_toml(&cfg).unwrap();
        let clients = dumped
            .split("[clients.ada]")
            .nth(1)
            .unwrap_or_else(|| panic!("no clients table: {dumped}"));
        assert!(clients.contains("kind = \"codex\""), "{dumped}");
        assert!(
            !clients.contains("start_server") && !clients.contains("generation"),
            "a codex client has no opencode options to print: {dumped}"
        );

        // A codex entry that does spell an `opencode` option is rejected on
        // resolution, but `config show` must still print what the file says.
        let misapplied: Config = toml::from_str(&format!(
            "{}\n[clients.ada]\nkind = \"codex\"\nmodel = \"provider/model\"\n",
            minimal()
        ))
        .unwrap();
        let dumped = masked_config_toml(&misapplied).unwrap();
        assert!(
            dumped.contains("model = \"provider/model\""),
            "an option resolution rejects must not vanish from show: {dumped}"
        );

        let opencode: Config = toml::from_str(&format!(
            "{}\n[clients.work]\nkind = \"opencode\"\nmodel = \"opencode/work\"\n",
            minimal()
        ))
        .unwrap();
        let dumped = masked_config_toml(&opencode).unwrap();
        assert!(dumped.contains("model = \"opencode/work\""), "{dumped}");

        // A setting resolution rejects is still printed: `config show` must not
        // be the quiet half of the silent-drop bug.
        let nested: Config = toml::from_str(&format!(
            "{}\n[clients.ada]\nkind = \"opencode\"\n\n[clients.ada.opencode]\nmodel = \"p/m\"\n",
            minimal()
        ))
        .unwrap();
        let dumped = masked_config_toml(&nested).unwrap();
        assert!(
            dumped.contains("[clients.ada.opencode]"),
            "unknown settings stay visible: {dumped}"
        );
    }

    // ---- ACP Agent Client launch config (ADR-0147, ticket #1602) ----

    fn acp_minimal(default_client: &str, table: &str) -> String {
        format!(
            "{}[bridge]\ndefault_client = \"{default_client}\"\n\n[clients.ada]\nkind = \"acp\"\n{table}",
            minimal()
        )
    }

    #[test]
    fn an_acp_client_resolves_command_args_and_env() {
        let cfg: Config = toml::from_str(&acp_minimal(
            "ada",
            "command = \"/usr/local/bin/acp-agent\"\nargs = [\"--stdio\", \"--verbose\"]\n\n\
             [clients.ada.env]\nACP_TOKEN = \"secret\"\nDEBUG = \"1\"\n",
        ))
        .unwrap();

        let active = cfg.active_client().unwrap();
        assert_eq!(active.id, "ada");
        assert_eq!(active.kind, ClientKind::Acp);
        assert_eq!(
            active.acp().unwrap(),
            &AcpConfig {
                command: "/usr/local/bin/acp-agent".into(),
                args: vec!["--stdio".into(), "--verbose".into()],
                env: BTreeMap::from([
                    ("ACP_TOKEN".into(), "secret".into()),
                    ("DEBUG".into(), "1".into()),
                ]),
            }
        );
        assert!(active.opencode().is_none());
        assert!(active.codex().is_none());
        assert_eq!(
            active.settings,
            ClientSettings::Acp(active.acp().unwrap().clone())
        );
        assert_eq!(active.acp().unwrap().command_line(), "/usr/local/bin/acp-agent");
        assert!(!active.acp().unwrap().command_line().contains("--stdio"));
        assert_eq!(
            active.acp().unwrap().endpoint(),
            "stdio:///usr/local/bin/acp-agent"
        );
    }

    #[test]
    fn acp_command_defaults_args_and_env_when_omitted() {
        let cfg: Config = toml::from_str(&acp_minimal("ada", "command = \"acp-agent\"\n")).unwrap();
        let active = cfg.active_client().unwrap();
        let settings = active.acp().unwrap();
        assert_eq!(settings.command, "acp-agent");
        assert!(settings.args.is_empty());
        assert!(settings.env.is_empty());
    }

    #[test]
    fn an_acp_client_rejects_missing_and_blank_command_naming_the_key() {
        let missing: Config = toml::from_str(&acp_minimal("ada", "")).unwrap();
        let error = missing.active_client().unwrap_err();
        assert_eq!(error, ClientConfigError::InvalidAcpCommand { id: "ada".into() });
        assert!(error.to_string().contains("clients.ada.command"), "{error}");

        for blank in ["\"\"", "\"   \""] {
            let cfg: Config = toml::from_str(&acp_minimal("ada", &format!("command = {blank}\n"))).unwrap();
            let error = cfg.active_client().unwrap_err();
            assert_eq!(error, ClientConfigError::InvalidAcpCommand { id: "ada".into() });
            assert!(error.to_string().contains("clients.ada.command"), "{error}");
        }
    }

    #[test]
    fn an_acp_client_rejects_wrong_types_naming_each_key() {
        let cases = [
            ("command = 123\n", "command"),
            ("command = \"agent\"\nargs = \"--flag\"\n", "args"),
            ("command = \"agent\"\nargs = [\"ok\", 5]\n", "args"),
            ("command = \"agent\"\nenv = [\"A=1\"]\n", "env"),
            ("command = \"agent\"\n\n[clients.ada.env]\nKEY = 5\n", "env"),
        ];
        for (table, key) in cases {
            let cfg: Config = toml::from_str(&acp_minimal("ada", table)).unwrap();
            let error = cfg.active_client().unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains(&format!("clients.ada.{key}")),
                "expected clients.ada.{key}, got: {message}"
            );
        }
    }

    #[test]
    fn an_acp_client_rejects_unknown_and_foreign_keys_naming_the_key() {
        let unknown: Config =
            toml::from_str(&acp_minimal("ada", "command = \"agent\"\nmodel_typo = \"x\"\n")).unwrap();
        let error = unknown.active_client().unwrap_err();
        assert_eq!(
            error,
            ClientConfigError::UnknownSetting {
                id: "ada".into(),
                key: "model_typo".into(),
            }
        );
        assert!(error.to_string().contains("clients.ada.model_typo"), "{error}");

        let foreign: Config = toml::from_str(&acp_minimal(
            "ada",
            "command = \"agent\"\nmodel = \"provider/model\"\n",
        ))
        .unwrap();
        let error = foreign.active_client().unwrap_err();
        assert_eq!(
            error,
            ClientConfigError::OptionForAnotherKind {
                id: "ada".into(),
                key: "model".into(),
                kind: "acp".into(),
            }
        );
        assert!(error.to_string().contains("clients.ada.model"), "{error}");

        let acp_key_on_codex: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"codex\"\n\
             command = \"agent\"\n",
            minimal()
        ))
        .unwrap();
        let error = acp_key_on_codex.active_client().unwrap_err();
        assert_eq!(
            error,
            ClientConfigError::OptionForAnotherKind {
                id: "ada".into(),
                key: "command".into(),
                kind: "codex".into(),
            }
        );
        assert!(error.to_string().contains("clients.ada.command"), "{error}");
    }

    #[test]
    fn the_acp_key_list_matches_the_config_struct() {
        use std::collections::BTreeSet;

        let full = AcpConfig {
            command: "agent".into(),
            args: vec!["--stdio".into()],
            env: BTreeMap::from([("KEY".into(), "value".into())]),
        };
        let toml::Value::Table(serialised) = toml::Value::try_from(&full).unwrap() else {
            panic!("AcpConfig serialises to a table");
        };
        let declared: BTreeSet<&str> = ACP_CLIENT_KEYS.iter().copied().collect();
        let fields: BTreeSet<&str> = serialised.keys().map(String::as_str).collect();
        assert_eq!(
            declared, fields,
            "ACP_CLIENT_KEYS must list every AcpConfig field"
        );
    }

    #[test]
    fn config_show_masks_acp_env_values_and_keeps_launch_options_visible() {
        let cfg: Config = toml::from_str(&format!(
            "{}\n[bridge]\ndefault_client = \"ada\"\n\n[clients.ada]\nkind = \"acp\"\n\
             command = \"/bin/acp\"\nargs = [\"--stdio\"]\n\n[clients.ada.env]\n\
             OPENAI_API_KEY = \"sk-active-secret-token\"\n\n[clients.bob]\nkind = \"acp\"\n\
             command = \"/bin/other-acp\"\n\n[clients.bob.env]\n\
             ANTHROPIC_API_KEY = \"sk-inactive-secret-token\"\n",
            minimal()
        ))
        .unwrap();
        let dumped = masked_config_toml(&cfg).unwrap();
        for expected in [
            "kind = \"acp\"",
            "command = \"/bin/acp\"",
            "args = [\"--stdio\"]",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
        ] {
            assert!(
                dumped.contains(expected),
                "config show must print {expected}: {dumped}"
            );
        }
        for secret in ["sk-active-secret-token", "sk-inactive-secret-token"] {
            assert!(!dumped.contains(secret), "secret leaked: {dumped}");
        }
        assert!(!dumped.contains("[clients.ada.acp]"), "{dumped}");

        let parsed: toml::Value = toml::from_str(&dumped).expect("masked config stays valid TOML");
        assert_eq!(
            parsed["clients"]["ada"]["env"]["OPENAI_API_KEY"].as_str(),
            Some(mask_secret("sk-active-secret-token").as_str())
        );
        assert_eq!(
            parsed["clients"]["bob"]["env"]["ANTHROPIC_API_KEY"].as_str(),
            Some(mask_secret("sk-inactive-secret-token").as_str())
        );
        assert_eq!(parsed["clients"]["ada"]["command"].as_str(), Some("/bin/acp"));
        // Masking is display-only: the live config retains the real values.
        assert_eq!(
            cfg.clients["ada"].acp_settings("ada").unwrap().env["OPENAI_API_KEY"],
            "sk-active-secret-token"
        );
        assert_eq!(
            cfg.clients["bob"].acp_settings("bob").unwrap().env["ANTHROPIC_API_KEY"],
            "sk-inactive-secret-token"
        );
    }
    #[test]
    fn config_show_masks_malformed_acp_env_values_without_leaking() {
        for table in [
            "command = \"acp\"\nenv = \"raw-env-secret\"\n",
            "command = \"acp\"\n\n[clients.ada.env]\nKEY = [\"entry-secret\"]\n",
        ] {
            let cfg: Config = toml::from_str(&acp_minimal("ada", table)).unwrap();
            let dumped = masked_config_toml(&cfg).unwrap();
            assert!(!dumped.contains("raw-env-secret"), "{dumped}");
            assert!(!dumped.contains("entry-secret"), "{dumped}");
            toml::from_str::<toml::Value>(&dumped).expect("masked config stays valid TOML");
        }
    }
    #[test]
    fn config_show_masks_credential_bearing_acp_args() {
        let cfg: Config = toml::from_str(&acp_minimal(
            "ada",
            "command = \"/bin/acp\"\nargs = [\"--token\", \"super-secret-token\", \"--api-key=inline-secret\", \"--api_key\", \"underscore-secret\", \"--password:colon-secret\", \"--stdio\"]\n",
        ))
        .unwrap();
        let dumped = masked_config_toml(&cfg).unwrap();
        for secret in [
            "super-secret-token",
            "inline-secret",
            "underscore-secret",
            "colon-secret",
        ] {
            assert!(!dumped.contains(secret), "secret leaked: {dumped}");
        }
        assert!(dumped.contains("--token"), "{dumped}");
        assert!(dumped.contains("--api-key="), "{dumped}");
        assert!(dumped.contains("--password:"), "{dumped}");
        assert!(dumped.contains("--stdio"), "{dumped}");
        let parsed: toml::Value = toml::from_str(&dumped).expect("masked config stays valid TOML");
        let args = parsed["clients"]["ada"]["args"].as_array().expect("args array");
        let values: Vec<&str> = args.iter().filter_map(toml::Value::as_str).collect();
        assert_eq!(
            values,
            vec![
                "--token",
                mask_secret("super-secret-token").as_str(),
                format!("--api-key={}", mask_secret("inline-secret")).as_str(),
                "--api_key",
                mask_secret("underscore-secret").as_str(),
                format!("--password:{}", mask_secret("colon-secret")).as_str(),
                "--stdio",
            ]
        );
        // Masking is display-only: the live config retains the real arguments.
        assert_eq!(
            cfg.clients["ada"].acp_settings("ada").unwrap().args,
            vec![
                "--token",
                "super-secret-token",
                "--api-key=inline-secret",
                "--api_key",
                "underscore-secret",
                "--password:colon-secret",
                "--stdio",
            ]
        );
    }
}
