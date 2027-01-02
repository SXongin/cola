//! The shared DTOs of the backend contract (spec #860, #870).
//!
//! They carry the request and response shapes the `Backend` trait speaks —
//! sessions, permissions, questions, providers, agents, models — so they live
//! beside the trait instead of inside one adapter. A second adapter is written
//! against these names (ADR-0090); neutralising them is decision 7 of that ADR
//! and is deliberately *not* done here: this module is the relocation, not a
//! reshape.
//!
//! Today every type mirrors the OpenCode server's JSON contract; camelCase
//! fields carry `#[serde(rename)]` (AGENTS.md pitfall `wire-shapes`).
//! Request-body builders and payload parsing live with the generation strategy
//! (`opencode::v1`), never here.
//!
//! These DTOs are the documented out-of-scope exception to the generation seam
//! (spec #332): a strategy decodes its generation's payloads into them, so a
//! few generation-flavoured shapes (the session-list entry, the permission
//! request's V1 field names, the status fan-out) still surface here. The typed
//! form model ([`QuestionRequest`]/[`QuestionInfo`]) is genuinely neutral: the
//! V1 strategy maps its positional questions onto it and the V2 strategy
//! decodes its `Form.Field` union into it, so the card layer never learns a
//! generation (spec #364, S6). Generation-private wire structs live with the
//! strategy instead (the V2 read model's landed in `opencode::v2::wire`, spec
//! #364 S4a) and convert into these neutral shapes.

#![allow(dead_code)] // protocol types — field coverage matches server contract

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub struct CreateSessionResponse {
    pub data: Session,
}

/// One entry from the canonical `GET /session` list — `Session.Info` with the
/// fields the discovery commands need. Server JSON uses camelCase; serde
/// renames are required (AGENTS.md pitfall `wire-shapes`).
#[derive(Debug, Clone, Deserialize)]
pub struct SessionListInfo {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default, deserialize_with = "crate::paths::deserialize_plain_directory")]
    pub directory: String,
    #[serde(rename = "parentID", default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<serde_json::Value>,
    #[serde(default)]
    pub time: Option<SessionTime>,
}

/// The structural filter a session-list read asks for. It carries only facts a
/// backend can answer without interpreting keywords: the parent relation, an
/// optional directory, and an optional newest-first row limit. Keyword matching
/// stays in the bridge layer (spec #1429).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SessionListQuery {
    pub parent: ParentFilter,
    pub directory: Option<String>,
    pub limit: Option<usize>,
}

/// Which sessions in the store a list read keeps by their parent relation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum ParentFilter {
    /// Every session, including child sessions.
    #[default]
    Any,
    /// Top-level sessions only (`parentID` absent/null).
    RootsOnly,
    /// Direct children of this session id.
    ChildrenOf(String),
}

impl SessionListQuery {
    /// Apply this query to a list already read in full. The local fallback for
    /// backends that cannot filter or limit server-side (V1, Codex): filter by
    /// parent and directory in the existing order, then cap at `limit` and
    /// report truncation when the source was truncated or more matching rows
    /// existed than the limit kept.
    pub fn apply_locally(self, list: SessionList) -> SessionList {
        let mut sessions: Vec<SessionListInfo> = list
            .sessions
            .into_iter()
            .filter(|session| self.matches(session))
            .collect();
        let mut truncated = list.truncated;
        if let Some(limit) = self.limit
            && sessions.len() > limit
        {
            truncated = true;
            sessions.truncate(limit);
        }
        SessionList::new(sessions, truncated)
    }

    /// Whether one session row satisfies this query's structural filters.
    pub(crate) fn matches(&self, session: &SessionListInfo) -> bool {
        let parent_matches = match &self.parent {
            ParentFilter::Any => true,
            ParentFilter::RootsOnly => !session.is_child(),
            ParentFilter::ChildrenOf(id) => session.is_child_of(id),
        };
        parent_matches
            && self
                .directory
                .as_deref()
                .is_none_or(|directory| session.directory == directory)
    }
}

/// One session-list read: the fetched rows and whether the backend stopped
/// following pages before the store was exhausted (the page cap was hit while a
/// next cursor was still present). Callers that search for a session must not
/// claim it does not exist when `truncated` is true — the target may lie
/// outside the pages read.
#[derive(Debug, Clone, Default)]
pub struct SessionList {
    pub sessions: Vec<SessionListInfo>,
    pub truncated: bool,
}

impl SessionList {
    pub fn new(sessions: Vec<SessionListInfo>, truncated: bool) -> Self {
        Self { sessions, truncated }
    }
}

impl SessionListInfo {
    /// Sub-task child sessions (created by the `task` tool) keep a `parentID`
    /// and are excluded from `/switch` auto-adoption and the `/switch` card.
    pub fn is_child(&self) -> bool {
        self.parent_id.is_some()
    }

    /// Whether this session is a direct child of `parent_id` (`parentID`
    /// equals it) — the scoped lookup behind `/sub` and the `/sub attach`
    /// takeover.
    pub fn is_child_of(&self, parent_id: &str) -> bool {
        self.parent_id.as_deref() == Some(parent_id)
    }

    /// Whether the session is archived (`time.archived` set). A missing `time`
    /// reads as not archived, like every session surface that excludes them.
    pub fn is_archived(&self) -> bool {
        self.time.as_ref().is_some_and(|t| t.is_archived())
    }
}

/// An available agent (`GET /agent`, `Agent.Info`): `name`, `mode`
/// (`primary`/`subagent`/`all`), optional `description`. Used by the `/agent`
/// card to offer a picker.
#[derive(Debug, Clone, Deserialize)]
pub struct AgentInfo {
    pub name: String,
    /// The callback/wire value selecting this agent when it differs from the
    /// display name (ACP mode choices carry an exact option value beside a
    /// possibly duplicated display name). `None` falls back to `name`.
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub hidden: Option<bool>,
}

impl AgentInfo {
    /// The exact value a picker button sends and a selection applies.
    pub fn callback_value(&self) -> &str {
        self.value
            .as_deref()
            .filter(|value| !value.is_empty())
            .unwrap_or(&self.name)
    }

    /// The server's default agent entry: the first primary, visible agent in
    /// `GET /agent` order. The server's own agent service sorts the configured
    /// default (or `build`) first, so this is its `defaultInfo` fallback
    /// without a `/config` round trip — an ordering the live V2 selection
    /// chain validates against a real server whose `default_agent` is a custom
    /// agent. `None` when the server listed nothing usable.
    pub fn default_agent_info(agents: &[AgentInfo]) -> Option<&AgentInfo> {
        agents
            .iter()
            .find(|a| a.mode.as_deref() != Some("subagent") && a.hidden != Some(true))
    }

    /// The default agent's callback value (exact option value when the client
    /// supplies one, else its name).
    pub fn default_agent(agents: &[AgentInfo]) -> Option<String> {
        Self::default_agent_info(agents).map(|agent| agent.callback_value().to_string())
    }
}

/// A provider's available models (`GET /provider`), rendered as one `/model`
/// card row per provider. Each model carries its declared variants (the
/// thinking-level options `/think` surfaces).
#[derive(Debug, Clone)]
pub struct ProviderModels {
    pub provider: String,
    pub models: Vec<ModelOption>,
}

/// One selectable option under a provider or a model scope.
#[derive(Debug, Clone, Default)]
pub struct ModelOption {
    /// The option's identity in its scope — a model id on a model page, a
    /// provider id on a provider page.
    pub id: String,
    /// The model's declared variants (e.g. `["low", "medium", "high"]`),
    /// empty when it declares none. `GET /provider` serializes each model's
    /// variants as a Record keyed by variant id (`model.variants` →
    /// `{"high": {...}}`); the names are its keys. There is no universal
    /// scale — each model declares its own set (ADR-0020).
    pub variants: Vec<String>,
    /// The button label, when it differs from [`Self::id`] (a display name
    /// or a clipped row). `None` shows `id`.
    pub label: Option<String>,
    /// The callback value a pick sends, when it differs from [`Self::id`].
    /// `None` sends `id` — OpenCode's provider page sends the provider id,
    /// its model page sends `provider/model`.
    pub value: Option<String>,
    /// The section an option belongs to inside one scope (#908: the built-in
    /// catalog must render as its own group, never under a provider). `None`
    /// leaves the option ungrouped.
    pub group: Option<String>,
    /// A row that is **listed but cannot be picked** (#908 AC1: a status row
    /// about a provider). The card renders it as text, never a button.
    pub disabled: bool,
    /// Overrides the scope's [`PickKind`] for this option, so one page can mix
    /// concrete picks with a drill-down. `None` uses the scope's.
    pub pick: Option<PickKind>,
}

impl ModelOption {
    /// A plain option whose label and callback value are its `id`.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            ..Self::default()
        }
    }

    /// The label the card shows.
    pub fn display_label(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.id)
    }

    /// The callback value a pick sends.
    pub fn callback_value(&self) -> &str {
        self.value.as_deref().unwrap_or(&self.id)
    }
}

/// What a pick on a scope's options does when the bridge receives it.
///
/// It is stated by the surface rather than inferred from the scope id: a
/// `provider` scope can mean **navigation** (drill into that provider's
/// models, OpenCode) and a model scope means a concrete selection. The card
/// carries the distinction as the button's callback `level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PickKind {
    /// A concrete model ref (`provider/model`) for the next turn — the default,
    /// and every scope whose options are model refs.
    #[default]
    Model,
    /// Another surface page: the bridge asks the client for the drilled
    /// surface, naming this scope and the tapped option (OpenCode's provider →
    /// model flow).
    DrillDown,
    /// A Session Config Option value: the pick writes the option through the
    /// neutral config-option seam (ACP's `model`-category option).
    ConfigOption,
}

/// What one axis of a client's model surface can offer, and where it may
/// change. A scope is one titled section of the `/model` card: a provider
/// list (OpenCode), a provider's models, or Codex's flat catalog.
#[derive(Debug, Clone, Default)]
pub struct ModelScope {
    /// The scope's identity: the drill-down key a card sends back and the
    /// callback `level` of its options where they are model picks
    /// (`"provider"` / `"model"` / `"catalog"` …). [`Self::pick`] decides what
    /// a click does, never this name.
    pub id: String,
    /// The section's title, also the card's header when it is the only scope.
    pub title: String,
    /// Where a pick on this scope takes effect.
    pub changeable: ChangeScope,
    /// What a pick on this scope does — navigation or a selection — so the
    /// bridge routes it without reading a scope's name as a command.
    pub pick: PickKind,
    /// The options, possibly empty.
    pub options: Vec<ModelOption>,
    /// A markdown note shown with the scope (why a list is empty, what a
    /// failed probe means). `None` renders nothing.
    pub note: Option<String>,
    /// A hand-write hint shown beside the scope (e.g. `codex/<id>`).
    pub free_text: Option<String>,
    /// The instruction line above the options (e.g. `**选择 provider**（共
    /// 3 个）：`). Kept as the client's own wording so the rendered card can
    /// stay byte-identical to the hand-built one it replaces.
    pub intro: Option<String>,
}

/// Where changing a model selection takes effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChangeScope {
    /// The next turn picks it up (Codex's `turn/start.model`).
    #[default]
    ThisTurn,
    /// Only a newly started thread can use it.
    NewThread,
}

/// The running model selection for a session: the display label and the wire
/// reference a pick would record.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelSelection {
    /// `provider/model@variant`, what the card's "current model" line shows.
    pub label: String,
    /// `provider/model`, the wire reference a pick records.
    pub reference: String,
}

/// What a client can offer on `/model`, and where each axis may change.
#[derive(Debug, Clone, Default)]
pub struct ModelSurface {
    /// The running selection, shown as the "current model" line. `None` when
    /// no rung of the caller's ladder resolves (or this page omits it).
    pub current: Option<ModelSelection>,
    /// The page's scopes, each rendered as one titled section.
    pub scopes: Vec<ModelScope>,
}

/// The context a [`ModelSurface`] read is made in. The session identity is
/// part of the request because `current` is a session fact and a client may
/// need the thread's provider (#908); nothing is read from global state.
#[derive(Debug, Clone, Default)]
pub struct ModelSurfaceQuery<'a> {
    /// The thread's target session (`None` for a Pending Session).
    pub session_id: Option<&'a str>,
    /// The directory the session is rooted at (a location-scoped read).
    pub directory: Option<&'a str>,
    /// The running selection the caller resolved (its settings mirror →
    /// configured default → server-recorded ladder). A backend that knows a
    /// stronger session fact may replace it; the bridge passes it so the
    /// card's current line keeps its one source of truth.
    pub current: Option<ModelSelection>,
    /// A pair the bridge **recorded** for the next prompt but has not applied
    /// to the thread yet (a next-turn pick, deferred or in flight). A client
    /// with a thread-level provider shows it separately from the current line,
    /// which must stay the thread fact (#908).
    pub pending: Option<&'a str>,
    /// The scope the card has drilled into (`None` = the root page).
    pub scope: Option<&'a str>,
    /// The option tapped on the parent page that selected [`Self::scope`]
    /// (OpenCode: the provider id).
    pub selected: Option<&'a str>,
    /// Ask for the bare catalog only, with no config read and no provider
    /// probe. Set **only** by `/think`'s context-free variant lookup, which runs
    /// on a card callback's short ack budget; every card page — a Pending
    /// Session's included — leaves it false.
    pub catalog_only: bool,
    /// When this read answers a card callback, that callback's total budget
    /// (Feishu's 2 s ack budget). An adapter must fit callback-originated
    /// network work inside it; `None` means the read is not bounded by an ack —
    /// a command's page, or a callback's **validation** read whose completeness
    /// matters more than its toast (the handler keeps running and still records
    /// the outcome). OpenCode ignores it; Codex derives its config-read and
    /// catalog slices from it and serves probe answers from cache only.
    pub ack_budget: Option<Duration>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    #[serde(rename = "projectID")]
    pub project_id: Option<String>,
    pub agent: Option<String>,
    pub title: Option<String>,
    pub location: Option<serde_json::Value>,
    pub cost: Option<f64>,
    pub time: Option<SessionTime>,
}

/// Minimal `Session.Info` (canonical `GET /session/{id}`) — enough to resolve
/// a sub-task session's parent, and the session's server-recorded model (the
/// last rung of the `/think` effective-model resolution).
#[derive(Debug, Clone, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    #[serde(rename = "parentID")]
    pub parent_id: Option<String>,
    /// The session's current working directory (V1's top-level `directory`, V2's
    /// `location.directory`, Codex's thread `cwd`). Empty when the source carries
    /// none.
    #[serde(default, deserialize_with = "crate::paths::deserialize_plain_directory")]
    pub directory: String,
    /// The server-managed session title (what OpenChamber shows).
    #[serde(default)]
    pub title: Option<String>,
    /// The session's selected agent, when the backend reports one.
    #[serde(default)]
    pub agent: Option<String>,
    /// The model the server has recorded for the session
    /// (`Session.Info.model`: `{id, providerID, variant?}`).
    #[serde(default)]
    pub model: Option<SessionModel>,
    /// The session's server timestamps, when the backend reports them.
    #[serde(default)]
    pub time: Option<SessionTime>,
}

impl SessionInfo {
    /// The list row shape of this single-session read, for discovery/adoption
    /// paths that resolve one exact id without walking the session list.
    pub fn into_list_info(self) -> SessionListInfo {
        SessionListInfo {
            id: self.id,
            title: self.title.unwrap_or_default(),
            directory: crate::paths::plain_display(&self.directory),
            parent_id: self.parent_id,
            agent: self.agent,
            model: self.model.map(|model| {
                let mut value = serde_json::Map::new();
                value.insert("id".to_string(), serde_json::Value::String(model.id));
                value.insert(
                    "providerID".to_string(),
                    serde_json::Value::String(model.provider_id),
                );
                // The server's internal `"default"` spelling means unset and
                // is never a real variant on the neutral row (ADR-0020).
                if let Some(variant) = model.variant.filter(|variant| variant != "default") {
                    value.insert("variant".to_string(), serde_json::Value::String(variant));
                }
                serde_json::Value::Object(value)
            }),
            time: self.time,
        }
    }
}

/// The model reference on a session (`Session.Info.model`).
#[derive(Debug, Clone, Deserialize)]
pub struct SessionModel {
    #[serde(rename = "providerID")]
    pub provider_id: String,
    pub id: String,
    #[serde(default)]
    pub variant: Option<String>,
}

/// A session's durable model/agent selection — V2's session-scoped switches
/// (`Session.Info.model` + `Session.Info.agent`). On a generation that keeps
/// the selection server-side the next turn uses it with nothing re-sent, and
/// every client sharing the store sees the same pick; a generation whose
/// selection rides each prompt (V1) reports `None` instead.
#[derive(Debug, Clone, Default)]
pub struct SessionSelection {
    /// The selected model ref (`Model.Ref`, variant inside it).
    pub model: Option<ModelInfo>,
    /// The selected agent id, when the session has one recorded.
    pub agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTime {
    pub created: i64,
    pub updated: i64,
    /// When set, the session is archived (`time.archived`, a timestamp).
    #[serde(default)]
    pub archived: Option<i64>,
}

impl SessionTime {
    pub fn is_archived(&self) -> bool {
        self.archived.is_some()
    }
}

#[derive(Debug, Serialize)]
pub struct CreateSessionInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    /// Durable Thread Origin for this creation (ADR-0142): only a
    /// `ColaCreated` thread may receive capability provisioning at `thread/start`.
    #[serde(skip)]
    pub origin: crate::config::ThreadOrigin,
    /// The originating Chat/Topic for a session creation triggered by an
    /// inbound message, when the bridge knows it (used to route an auth card
    /// for `session/new` back to the originating conversation).
    #[serde(skip)]
    pub origin_thread: Option<crate::config::ThreadKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(rename = "providerID")]
    pub provider_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// The agent-owned model display label and thought-level variant captured under
/// the same Session snapshot as a prompt submit (ACP model-category Session
/// Config Options).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptModelFooter {
    pub label: String,
    pub variant: Option<String>,
}

pub use super::config_option::{
    SessionConfigOption, SessionConfigOptionChoice, SessionConfigOptionGroup, SessionConfigOptionKind,
    SessionConfigOptionValue,
};

/// A provider fact used to validate a `/model` prefix. `generation` identifies
/// the attached client's fact cache, so a pick can detect a daemon replacement
/// after it reads `provider_id` and fall back to the neutral model ref.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderFactSnapshot {
    /// The known provider channel, or `None` when this fact is unknown.
    pub provider_id: Option<String>,
    /// The connection/cache generation this observation belongs to.
    pub generation: u64,
}

#[derive(Debug, Serialize)]
pub struct Location {
    pub directory: String,
}

/// One inbound platform attachment sent with a prompt — a Feishu image or file
/// (GLOSSARY: Prompt Attachment; ADR-0076's inbound amendment). `mime` is the
/// media type the server will read it as (the four image mimes, `application/pdf`,
/// or a text file normalized to `text/plain`), `data_base64` its bytes, and
/// `name` its display name — `None` for an image, which has none. Each
/// generation serializes it into its own payload: V1 a `{type:"file", mime,
/// filename?, url:"data:<mime>;base64,…"}` part, V2 a `{uri, name?}` `files[]`
/// entry, and Codex an inline `{type:"image", url:"data:<mime>;base64,…"}`
/// input part — its protocol has no document variant, so a non-image is a named
/// refusal there (issue #1055). An image requires a vision-capable model; an
/// unsupported one surfaces an error, and the Codex adapter refuses an image
/// up front when its catalog says the model is text-only while treating an
/// unknown (custom-provider) model as capable.
#[derive(Debug, Clone)]
pub struct PromptFile {
    pub mime: String,
    pub data_base64: String,
    pub name: Option<String>,
}

/// The typed kind of a form field (V2 `Form.Field`). V1 questions map onto
/// [`Self::String`] and [`Self::Multiselect`]; the other kinds exist for V2
/// forms and render as their own controls (spec #364, S6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormFieldKind {
    #[default]
    String,
    Number,
    Integer,
    Boolean,
    Multiselect,
    External,
}

/// One selectable option of a form field (or a V1 question).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QuestionOption {
    /// The value submitted when this option is chosen. V1 options carry no
    /// separate value, so an empty `value` reads as the label (the V2 question
    /// tool builds both from the label); the display always uses `label`.
    pub value: String,
    pub label: String,
    pub description: String,
}

impl QuestionOption {
    /// The answer value this option submits (the label when no value is set).
    pub fn answer_value(&self) -> &str {
        if self.value.is_empty() {
            &self.label
        } else {
            &self.value
        }
    }
}

/// One field of a pending form (V2) / question (V1): a typed input with an
/// answer key. V1 has no keys or types — its questions become `String` or
/// `Multiselect` fields keyed positionally (`q0`, `q1`, …) at reply time.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QuestionInfo {
    /// The answer key (V2 `Form.Field.key`). Empty synthesizes `q{index}` for
    /// the V1 questions, which carry no key.
    pub key: String,
    /// The full question/description text.
    pub question: String,
    /// The short header/title shown first.
    pub header: String,
    pub kind: FormFieldKind,
    pub options: Vec<QuestionOption>,
    /// Whether a free-text answer is allowed (default true, V1's `custom`).
    pub custom: Option<bool>,
    pub required: bool,
    /// Minimum character count for a string field when known (`minLength`).
    pub min_length: Option<usize>,
    /// Whether an explicit empty string satisfies a required string field
    /// (ACP elicitation JSON-schema presence semantics). Legacy MCP/Location
    /// Form fields leave this false so empty remains unanswered/rejected.
    pub allow_empty_required: bool,
    /// The link of an `external` field (not answerable; acknowledged).
    pub url: Option<String>,
    /// The schema's declared default value for the field, when it carries one.
    pub default_value: Option<FormValue>,
    /// Whether this field's form may be submitted with no field finalized yet
    /// (ACP elicitation forms: an optional-only form accepts defaults/omits).
    pub accept_blank_submit: bool,
    /// The wire marked this field as a secret (`format: "password"`): its
    /// value must never be collected on a shared card, so the whole request
    /// is uncollectable with [`UncollectableReason::SecretInput`].
    pub secret: bool,
    /// ACP secret-format string field collected through a masked password
    /// input and redacted from every rendered/stored answer view after entry.
    /// Distinct from [`Self::secret`], which keeps legacy MCP/Location/Codex
    /// forms decline-only.
    pub masked: bool,
}

/// The user-facing placeholder shown in place of a masked field's answer in
/// completion bodies, receipts, headings, cards and cached state.
pub const MASKED_ANSWER_DISPLAY: &str = "••••••（已隐藏）";

impl QuestionInfo {
    /// Whether this field's answer is a list of values (V2 `multiselect`).
    pub fn is_multi(&self) -> bool {
        self.kind == FormFieldKind::Multiselect
    }

    /// Whether a custom (typed) answer may be given.
    pub fn custom_allowed(&self) -> bool {
        self.custom.unwrap_or(true)
    }

    /// The display title: the header when set, else the full question.
    pub fn title(&self) -> &str {
        if self.header.is_empty() {
            &self.question
        } else {
            &self.header
        }
    }

    /// The display labels for submitted answer values: an option's label when
    /// the value names one of its values, else the raw value collapsed to one
    /// line (a custom answer, kept verbatim on the wire but never allowed to
    /// break the card's markdown).
    pub fn display_values(&self, values: &[String]) -> Vec<String> {
        if self.masked && !values.is_empty() {
            return vec![MASKED_ANSWER_DISPLAY.to_string()];
        }
        values
            .iter()
            .map(|value| {
                self.options
                    .iter()
                    .find(|option| option.answer_value() == value)
                    .map(|option| option.label.clone())
                    .unwrap_or_else(|| value.split_whitespace().collect::<Vec<_>>().join(" "))
            })
            .collect()
    }
}

/// One keyed answer of a form reply (V2 `Form.Answer`'s value union).
#[derive(Debug, Clone, PartialEq)]
pub enum FormValue {
    Text(String),
    Number(f64),
    /// An `integer`-kind field's answer, kept integral so the wire value is a
    /// JSON integer (never `3.0`) — V2 validates `Number.isInteger`.
    Integer(i64),
    Bool(bool),
    List(Vec<String>),
}

impl FormValue {
    /// The positional string form V1's `answers: string[][]` carries (and the
    /// test recordings use). The reverse of a V2 keyed answer is not needed:
    /// V2 decodes its own keys.
    pub fn to_strings(&self) -> Vec<String> {
        match self {
            FormValue::Text(text) => vec![text.clone()],
            FormValue::Number(number) => vec![number.to_string()],
            FormValue::Integer(integer) => vec![integer.to_string()],
            FormValue::Bool(flag) => vec![flag.to_string()],
            FormValue::List(values) => values.clone(),
        }
    }
}

/// One keyed form answer, in field order. `value` is `None` for a field the
/// user never finalized: V1 keeps its positional slot (`answers: [[]]`) and V2
/// omits the key (the server applies its own `required` rule).
#[derive(Debug, Clone, PartialEq)]
pub struct FormAnswer {
    pub key: String,
    pub value: Option<FormValue>,
}

/// Build the keyed answers a form reply carries from the positional string
/// answers the card accumulates, one entry per field in order. `answers[i]` is
/// `None` until field `i` is finalized (a confirmed multi-select may be
/// `Some(vec![])` — "不选"); a numeric field whose typed text cannot parse (or a
/// non-integral value in an `integer` field) is left unanswered — never sent as
/// a value the server's schema would reject.
pub fn build_form_answers(questions: &[QuestionInfo], answers: &[Option<Vec<String>>]) -> Vec<FormAnswer> {
    questions
        .iter()
        .enumerate()
        .map(|(index, field)| FormAnswer {
            key: if field.key.is_empty() {
                format!("q{index}")
            } else {
                field.key.clone()
            },
            value: answers
                .get(index)
                .and_then(|slot| slot.as_ref())
                .and_then(|values| field_answer(field, values)),
        })
        .collect()
}

/// Parse one card-entered integer exactly without passing through `f64`.
/// Supports optional sign, whole decimal text (`3.0`), and scientific notation
/// with an integral result, rejecting fractional or out-of-`i64` values.
fn parse_card_integer(text: &str) -> Option<i64> {
    if text.is_empty() {
        return None;
    }
    let (negative, rest) = match text.as_bytes()[0] {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(index) => {
            let exponent = rest[index + 1..].parse::<i64>().ok()?;
            (&rest[..index], exponent)
        }
        None => (rest, 0),
    };
    let (integer_part, fraction_part) = match mantissa.split_once('.') {
        Some((integer, fraction)) if !fraction.contains('.') => (integer, fraction),
        Some(_) => return None,
        None => (mantissa, ""),
    };
    if integer_part.is_empty() && fraction_part.is_empty() {
        return None;
    }
    if !integer_part.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction_part.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let mut digits = String::with_capacity(integer_part.len() + fraction_part.len());
    digits.push_str(integer_part);
    digits.push_str(fraction_part);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Some(0);
    }
    let mut significant = trimmed.to_string();
    let scale = exponent.checked_sub(fraction_part.len() as i64)?;
    if scale < 0 {
        let zeros = scale.checked_neg()? as u64;
        if zeros > significant.len() as u64 {
            return None;
        }
        let keep = significant.len() - zeros as usize;
        if !significant[keep..].bytes().all(|byte| byte == b'0') {
            return None;
        }
        significant.truncate(keep);
    } else {
        let extra = scale as u64;
        if extra > 20 || significant.len() as u64 + extra > 20 {
            return None;
        }
        significant.extend(std::iter::repeat_n('0', extra as usize));
    }
    let signed = if negative {
        format!("-{significant}")
    } else {
        significant
    };
    signed.parse::<i64>().ok()
}

/// Validate and decode one finalized field's typed answer, with a clear error
/// when the text cannot satisfy the field's primitive. The card submit paths
/// reject invalid edits with this message instead of letting a dropped value
/// fall back to the schema default.
pub fn validate_form_answer(field: &QuestionInfo, values: &[String]) -> Result<FormValue, String> {
    match field.kind {
        // External fields are acknowledged (not answered): a `true` answer
        // records the acknowledgement.
        FormFieldKind::External => values
            .iter()
            .any(|value| value == "true")
            .then_some(FormValue::Bool(true))
            .ok_or_else(|| "请先确认此链接".to_string()),
        FormFieldKind::Multiselect => {
            if !field.custom_allowed()
                && !field.options.is_empty()
                && values
                    .iter()
                    .any(|value| !field.options.iter().any(|option| option.answer_value() == value))
            {
                return Err("请选择列表中的选项".to_string());
            }
            Ok(FormValue::List(values.to_vec()))
        }
        FormFieldKind::Boolean => match values.first().map(String::as_str) {
            Some("true") => Ok(FormValue::Bool(true)),
            Some("false") => Ok(FormValue::Bool(false)),
            _ => Err("请选择「是」或「否」".to_string()),
        },
        // A numeric answer must be a finite JSON number; `NaN`/`inf` parse as
        // f64 but cannot be represented on the wire.
        FormFieldKind::Number => values
            .first()
            .map(|value| value.trim())
            .and_then(|text| text.parse::<f64>().ok())
            .filter(|number| number.is_finite())
            .map(FormValue::Number)
            .ok_or_else(|| "请输入有效的数字".to_string()),
        // An integer answer is parsed exactly without an f64 round-trip:
        // `3.0` still narrows to `3`, while `2^53 + 1` keeps its exact value and
        // fractional/out-of-range text is rejected cleanly.
        FormFieldKind::Integer => values
            .first()
            .map(|value| value.trim())
            .and_then(parse_card_integer)
            .map(FormValue::Integer)
            .ok_or_else(|| "请输入有效的整数".to_string()),
        FormFieldKind::String => {
            if values.is_empty() && field.required {
                return Err("此项为必填项".to_string());
            }
            let text = values.first().cloned().unwrap_or_default();
            if !field.custom_allowed()
                && !field.options.is_empty()
                && !field.options.iter().any(|option| option.answer_value() == text)
            {
                return Err("请选择列表中的选项".to_string());
            }
            if text.is_empty() && field.required && !field.allow_empty_required {
                return Err("此项为必填项".to_string());
            }
            if let Some(min) = field.min_length
                && text.chars().count() < min
            {
                return Err(format!("此项至少需要 {min} 个字符"));
            }
            Ok(FormValue::Text(text))
        }
    }
}

/// The user-facing validation error for one field slot, when its typed value
/// is present but cannot satisfy the field's primitive.
pub fn form_answer_field_error(index: usize, field: &QuestionInfo, values: &[String]) -> Option<String> {
    validate_form_answer(field, values).err().map(|error| {
        let title = field.title();
        if title.is_empty() {
            format!("第 {} 题：{error}", index + 1)
        } else {
            format!("第 {} 题「{}」：{error}", index + 1, title)
        }
    })
}

/// The first invalid finalized answer in slot order, if any. Used before a
/// backend reply so an invalid typed edit is rejected rather than dropped from
/// the keyed answers and silently replaced by the schema default.
pub fn form_answers_validation_error(
    questions: &[QuestionInfo],
    answers: &[Option<Vec<String>>],
) -> Option<String> {
    questions.iter().enumerate().find_map(|(index, field)| {
        let values = answers.get(index)?.as_ref()?;
        form_answer_field_error(index, field, values)
    })
}

/// Decode one finalized field's typed answer, or `None` to leave the field
/// unanswered (V2 omits the key; V1 keeps an empty positional slot).
fn field_answer(field: &QuestionInfo, values: &[String]) -> Option<FormValue> {
    validate_form_answer(field, values).ok()
}

/// Why a question request cannot be collected on a card at all. The neutral
/// shape carries only the reason; each surface renders its own copy (the
/// Feishu card owns the user-facing wording).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UncollectableReason {
    /// The answer is secret; a shared card would expose it, and cola has no
    /// private input channel.
    SecretInput,
    /// The form carries nothing cola can collect (an empty requested schema,
    /// an unexpressible OpenAI field shape, or a privileged approval whose
    /// kind has no surface here). The request is not declined for the user:
    /// the card explains that it must be answered in the host client (issue
    /// #1094).
    ActionRequired,
}

/// What a pending form/question request is scoped to. A Session-scoped
/// request belongs to the Session that asked; a Location-scoped one belongs
/// to a directory (an MCP elicitation from a directory-owned server,
/// ADR-0103), so no Session — and no Turn — owns its surface. Named `scope`,
/// not `owner`: in this repo an **Owner** is the Chat/Topic a Session maps to
/// (ADR-0007).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestScope {
    /// The ordinary case: the request names the asking Session.
    #[default]
    Session,
    /// The request belongs to the directory that listed it; there is no
    /// Session. `QuestionRequest::session_id` is empty for one of these — the
    /// adapter maps its wire sentinel to this scope, and the bridge never
    /// reads that sentinel.
    Location,
    /// An ACP request-scoped elicitation outside a Session (ADR-0147): it may
    /// name the Session whose in-flight request initiated the operation when
    /// the adapter knows it, else `session_id` is empty and the bridge routes
    /// it to the Host's main conversation.
    Request,
    /// An ACP request-scoped elicitation tied to a directory-scoped operation
    /// (`session/new` authentication): it has no Session yet and routes to the
    /// directory's mapped Chat/Topic, never the Host's main conversation.
    Directory,
}

/// A pending question (V1) / form (V2) request: the AI asks the user one or
/// more typed fields and blocks until answered or cancelled.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QuestionRequest {
    pub id: String,
    pub session_id: String,
    /// The form's title (V2 `Form.Info.title`); empty for V1 questions.
    pub title: String,
    pub questions: Vec<QuestionInfo>,
    /// Set when the request has no answerable fields: the surface must show
    /// the reason and offer only a decline. The neutral shape carries the
    /// reason, never the user-facing copy.
    pub uncollectable: Option<UncollectableReason>,
    /// What the request is scoped to. A Location Form carries no Session; its
    /// surface belongs to the directory's Chat/Topic (ADR-0103).
    pub scope: RequestScope,
    /// The asking MCP server of an elicitation (`metadata.server`); `None` on
    /// a session-backed form and every V1 question.
    pub server: Option<String>,
    /// The elicitation's message (`metadata.message`); `None` unless the wire
    /// carried one.
    pub message: Option<String>,
    /// The URL of a URL-mode elicitation consent surface (ADR-0147). When set,
    /// the request has no answerable form fields and renders a consent card.
    pub url: Option<String>,
    /// Whether the backend exposes a distinct `cancel` elicitation action
    /// separate from `decline` (ACP form elicitations, ADR-0147). When set the
    /// form card carries both a decline/reject control and an explicit cancel
    /// control, dispatching `decline` and `cancel` respectively.
    pub supports_cancel: bool,
}

impl QuestionRequest {
    /// Build the neutral request for a directory-owned **Location Form**
    /// (ADR-0103). The session id is empty BY CONSTRUCTION: the wire sentinel
    /// is an adapter spelling, never a Session, so the bridge has no session
    /// to route or walk.
    pub fn location(
        id: impl Into<String>,
        title: String,
        questions: Vec<QuestionInfo>,
        server: Option<String>,
        message: Option<String>,
        uncollectable: Option<UncollectableReason>,
    ) -> Self {
        Self {
            id: id.into(),
            session_id: String::new(),
            title,
            questions,
            uncollectable,
            scope: RequestScope::Location,
            server,
            message,
            url: None,
            supports_cancel: false,
        }
    }

    /// Build the neutral request for an ACP request-scoped elicitation
    /// (ADR-0147). `session_id` is the initiating Session when the adapter
    /// knows it, else empty (the bridge routes to the Host's main chat).
    pub fn request_scoped(
        id: impl Into<String>,
        session_id: Option<&str>,
        title: String,
        questions: Vec<QuestionInfo>,
        uncollectable: Option<UncollectableReason>,
    ) -> Self {
        Self {
            id: id.into(),
            session_id: session_id.unwrap_or_default().to_string(),
            title,
            questions,
            uncollectable,
            scope: RequestScope::Request,
            server: None,
            message: None,
            url: None,
            supports_cancel: true,
        }
    }

    /// Build the neutral request for a directory-scoped ACP elicitation
    /// (ADR-0147): no Session exists yet, so the owning directory routes it.
    pub fn directory_scoped(
        id: impl Into<String>,
        title: String,
        questions: Vec<QuestionInfo>,
        url: Option<String>,
        uncollectable: Option<UncollectableReason>,
    ) -> Self {
        Self {
            id: id.into(),
            session_id: String::new(),
            title,
            questions,
            uncollectable,
            scope: RequestScope::Directory,
            server: None,
            message: None,
            url,
            supports_cancel: true,
        }
    }

    /// Whether this request belongs to a directory rather than a Session.
    pub fn is_location(&self) -> bool {
        self.scope == RequestScope::Location
    }

    /// Whether this request is an ACP request-scoped elicitation.
    pub fn is_request(&self) -> bool {
        self.scope == RequestScope::Request
    }

    /// Whether this request is a directory-scoped ACP elicitation.
    pub fn is_directory(&self) -> bool {
        self.scope == RequestScope::Directory
    }

    /// Whether this request is a URL consent surface.
    pub fn is_url(&self) -> bool {
        self.url.is_some()
    }

    /// A request cola cannot safely collect at all — a secret input, which
    /// would be visible on a shared card. The shape is a request with no
    /// fields and a named reason, so every surface can show its own copy and
    /// only a reject control; the reject path declines the request.
    pub fn uncollectable(session_id: &str) -> Self {
        Self {
            id: String::new(),
            session_id: session_id.to_string(),
            title: String::new(),
            questions: Vec::new(),
            uncollectable: Some(UncollectableReason::SecretInput),
            scope: RequestScope::Session,
            server: None,
            message: None,
            url: None,
            supports_cancel: false,
        }
    }
}

pub use crate::backend::auth::{AuthFallback, AuthMethod, AuthMethodKind, AuthRequest, AuthRetryOutcome};

/// One MCP server's connection state (ADR-0103's `/mcp` pull surface). The
/// neutral shape carries the wire's states, not its JSON: `needs_auth` in
/// particular is the fact a Host must see before a Location Form naming that
/// server can be answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpServerState {
    Connected,
    Pending,
    Disabled,
    Failed,
    /// The server has no usable credential: the Host must sign in before it
    /// can serve tools or an elicitation.
    NeedsAuth,
    /// A status this build does not know. Never treated as connected.
    Unknown,
}

/// One MCP server as the pull surface lists it: the configured name and its
/// connection state. `error` carries the wire's detail for `failed` and
/// `needs_auth` when the server supplied one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerStatus {
    pub name: String,
    pub state: McpServerState,
    pub error: Option<String>,
}

impl McpServerStatus {
    /// Whether the server needs authentication before it can be used. The
    /// card's `needs_auth` indication reads this, never the raw wire string.
    pub fn needs_auth(&self) -> bool {
        self.state == McpServerState::NeedsAuth
    }
}

/// One capability server as the session-scoped capability read reports it
/// (issue #1440), keeping the raw `runtimeStatus` and `toolsError` detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityServer {
    pub name: String,
    pub state: McpServerState,
    pub runtime_status: Option<String>,
    pub tools_error: Option<String>,
}

/// What one session's capability read reported (issue #1440): only the
/// app-server's own `mcpServerStatus/list` rows, never guessed from files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionCapabilities {
    pub servers: Vec<CapabilityServer>,
    /// Whether the active client's config opted into Computer Use. A local
    /// setting fact used only to explain an absent `cua_repl` server; the
    /// server's `servers` rows remain the sole source of connection state.
    pub computer_use_enabled: bool,
}

/// One server-owned Thread Settings field (ADR-0142). The first scope exposes
/// only the approval policy and sandbox; model/effort stay on their own axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThreadSettingKind {
    ApprovalPolicy,
    Sandbox,
}

impl ThreadSettingKind {
    /// The stable neutral key a card callback or patch names this field by.
    pub fn key(self) -> &'static str {
        match self {
            Self::ApprovalPolicy => "approvalPolicy",
            Self::Sandbox => "sandbox",
        }
    }
}

/// How changing a Thread Settings choice affects the thread's permissions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadSettingRisk {
    /// Tightening or restoring a safe mode; applies directly.
    Direct,
    /// Widens permissions and requires an explicit confirmation first.
    ConfirmationRequired,
}

impl ThreadSettingRisk {
    /// Whether the surface must confirm this choice before mutating.
    pub fn requires_confirmation(self) -> bool {
        matches!(self, Self::ConfirmationRequired)
    }
}

/// One choice a Thread Settings field offers, with its risk metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSettingChoice {
    /// The stable neutral value accepted in [`ThreadSettingsPatch`] and reported
    /// as the current value.
    pub value: String,
    /// The operator-facing label a card renders for this choice.
    pub label: String,
    pub risk: ThreadSettingRisk,
}

/// One Thread Settings field as its server read reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSettingField {
    pub kind: ThreadSettingKind,
    /// The known current choice value, `None` while the server has not reported
    /// a recognised value (never fabricated from defaults).
    pub current: Option<String>,
    pub choices: Vec<ThreadSettingChoice>,
}

impl ThreadSettingField {
    /// The choice metadata matching the current known value, when it is one of
    /// the offered choices.
    pub fn current_choice(&self) -> Option<&ThreadSettingChoice> {
        let current = self.current.as_deref()?;
        self.choices.iter().find(|choice| choice.value == current)
    }
}

/// The neutral Thread Settings capability read for one Session (ADR-0142):
/// the two fields with choices/current values/risk metadata and whether the
/// server exposes an explicit partial mutation. `update_available = false` is
/// a read-only display, not an absent capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSettings {
    pub fields: Vec<ThreadSettingField>,
    pub update_available: bool,
}

impl ThreadSettings {
    /// The named field, when the capability publishes it.
    pub fn field(&self, kind: ThreadSettingKind) -> Option<&ThreadSettingField> {
        self.fields.iter().find(|field| field.kind == kind)
    }
}

/// An explicit partial Thread Settings mutation: only `Some` fields travel to
/// the server, so an unrelated setting is never overwritten by a stale read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThreadSettingsPatch {
    pub approval_policy: Option<String>,
    pub sandbox: Option<String>,
}

impl ThreadSettingsPatch {
    /// Whether the patch names no field at all.
    pub fn is_empty(&self) -> bool {
        self.approval_policy.is_none() && self.sandbox.is_none()
    }
}

/// A session's run state as reported by the server (`GET /session/status`).
/// cola consumes the server's own status service (ADR-0028): idle/busy/retry
/// per session. A read this client cannot interpret is never guessed — it
/// becomes `None` and the caller omits whatever depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    /// The server has no running turn for the session (`{type:"idle"}`, or the
    /// session is absent from the status map — a finished run is removed).
    Idle,
    /// A turn is actively running (`{type:"busy"}`).
    Busy,
    /// The last turn failed and is scheduled for retry (`{type:"retry", …}`).
    Retry,
}

impl SessionStatus {
    /// Whether the server reports a LIVE run for the session: `Busy` (a turn
    /// is running) or `Retry` (the last turn failed and is scheduled to run
    /// again) — `Idle` is the only non-live status. This is ADR-0059's "live
    /// Execution" fact, and every busy read in the Bridge and the cards goes
    /// through it, so the predicate is spelled once.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Busy | Self::Retry)
    }
}

/// The permission **target** display budget — the only budget an adapter or a
/// developer tunes.
///
/// The card renders every target of a request in one markdown element, so the
/// budget is charged against the **sum** of their character counts
/// ([`PermissionRequest::targets_are_fully_shown`]), never against one target
/// at a time. ADR-0102 derives the value from the platform's measured
/// single-element render point.
///
/// This is not the whole proof: the card also has to fit its ONE element, and
/// the renderer adds a header, reason, metadata lines and a footer. That is the
/// separate render invariant [`PERMISSION_BODY_MAX_CHARS`]; the two bounds
/// together answer "shown in full". A body past the render invariant takes the
/// companion lane (ADR-0102), not a refusal.
pub const PERMISSION_TARGET_MAX_CHARS: usize = 3000;

/// The measured single-element render ceiling for a permission card, in
/// **characters** — a render invariant, not a second display budget.
///
/// ADR-0102 carries the derivation: cola applies the widest-script (CJK)
/// measured full-render point as the safe bound for every script. This ceiling
/// bounds the whole rendered body — targets plus the renderer's scaffolding —
/// and the proof measures the **sanitized** body in characters. A body past it
/// is `PermissionOverflow::Body` and takes the companion lane.
///
/// A body that actually renders a diff is exempt (its own escaped-byte cap and
/// truncation note, #792/#794). The exemption is keyed on the diff being present
/// in the metadata, not on the action name: an `edit` with no diff still renders
/// its scaffolding in one element.
pub const PERMISSION_BODY_MAX_CHARS: usize = 3060;

/// One agent-offered way to answer a permission request, in ACP's vocabulary.
/// The card renders [`name`](Self::name) with kind-based styling and replies
/// with [`option_id`](Self::option_id).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

impl PermissionOptionKind {
    /// Whether this option approves the request.
    pub fn is_allow(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }

    /// The stable spelling a card callback carries.
    pub fn callback_key(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowAlways => "allow_always",
            Self::RejectOnce => "reject_once",
            Self::RejectAlways => "reject_always",
        }
    }

    /// Parse [`Self::callback_key`].
    pub fn from_callback_key(key: &str) -> Option<Self> {
        match key {
            "allow_once" => Some(Self::AllowOnce),
            "allow_always" => Some(Self::AllowAlways),
            "reject_once" => Some(Self::RejectOnce),
            "reject_always" => Some(Self::RejectAlways),
            _ => None,
        }
    }
}

/// One entry in a permission request's ordered option list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKind,
}

/// The neutral tool-call context an agent-driven permission request carries
/// (ACP `session/request_permission`'s `toolCall`): the same `ToolKind`,
/// `ToolDetail`, title and locations the Tool Panel renders, plus the
/// renderable output blocks the call carries. Cola's host confirmations and
/// existing adapters leave the context empty and keep the action-name table
/// (ADR-0105, ADR-0147).
#[derive(Debug, Clone, PartialEq)]
pub struct PermissionToolContext {
    pub kind: crate::backend::ToolKind,
    pub detail: crate::backend::ToolDetail,
    pub title: Option<String>,
    pub locations: Vec<crate::backend::ToolLocation>,
    /// Renderable content blocks the tool call carried, including the diff
    /// text a mixed-content edit produces beside `ToolDetail::Opaque`.
    pub blocks: Vec<crate::backend::ContentBlock>,
}

impl PermissionToolContext {
    /// Decode a permission request's tool call through the one neutral tool
    /// decoder, so the permission card and Tool Panel classify it identically.
    pub fn from_tool_call(call: &crate::backend::ToolCall) -> Self {
        Self {
            kind: call.kind,
            detail: call.detail.clone(),
            title: call.title.clone(),
            locations: call.locations.clone(),
            blocks: call.output.blocks.clone(),
        }
    }

    /// One location in the display spelling `path` or `path:line`; shared by
    /// the card renderer and the target budget.
    pub fn location_text(location: &crate::backend::ToolLocation) -> String {
        match location.line {
            Some(line) => format!("{}:{line}", location.path),
            None => location.path.clone(),
        }
    }

    /// Every detail subject the context names, in order: a command, a read
    /// path, every edited file or a search query.
    pub fn detail_subjects(&self) -> Vec<String> {
        match &self.detail {
            crate::backend::ToolDetail::Command { command, .. } if !command.trim().is_empty() => {
                vec![command.clone()]
            }
            crate::backend::ToolDetail::Read { path: Some(path), .. } if !path.trim().is_empty() => {
                vec![path.clone()]
            }
            crate::backend::ToolDetail::FileEdits(edits) => edits
                .iter()
                .map(|edit| edit.path.clone())
                .filter(|path| !path.trim().is_empty())
                .collect(),
            crate::backend::ToolDetail::Search {
                query: Some(query), ..
            } if !query.trim().is_empty() => {
                vec![query.clone()]
            }
            _ => Vec::new(),
        }
    }

    /// The context's target strings for the Permission card's display budget
    /// and companion lane: the title, locations, detail subjects and every
    /// renderable block's text.
    pub fn targets(&self) -> Vec<String> {
        let mut targets = Vec::new();
        let mut push = |value: &str| {
            let value = value.trim();
            if !value.is_empty() && !targets.iter().any(|existing| existing == value) {
                targets.push(value.to_string());
            }
        };
        if let Some(title) = &self.title {
            push(title);
        }
        for location in &self.locations {
            push(&Self::location_text(location));
        }
        for subject in self.detail_subjects() {
            push(&subject);
        }
        for block in &self.blocks {
            match block {
                crate::backend::ContentBlock::Text(text) => push(text),
                crate::backend::ContentBlock::Terminal { output, .. } if !output.trim().is_empty() => {
                    push(output);
                }
                crate::backend::ContentBlock::SessionReference(id) => push(id),
                _ => {}
            }
        }
        targets
    }
}

/// The fixed once/always/reject projection an existing adapter (OpenCode V1/V2
/// and Codex) maps its decisions onto, and a legacy serialized request without
/// an `options` field deserializes to. The option ids stay the legacy reply
/// strings so existing adapters keep their wire behavior unchanged.
pub fn default_permission_options(always_supported: bool) -> Vec<PermissionOption> {
    let mut options = vec![PermissionOption {
        option_id: "once".into(),
        name: "✅ 允许一次".into(),
        kind: PermissionOptionKind::AllowOnce,
    }];
    if always_supported {
        options.push(PermissionOption {
            option_id: "always".into(),
            name: "🔁 始终允许".into(),
            kind: PermissionOptionKind::AllowAlways,
        });
    }
    options.push(PermissionOption {
        option_id: "reject".into(),
        name: "🚫 拒绝".into(),
        kind: PermissionOptionKind::RejectOnce,
    });
    options
}

/// Whether an option list offers a session-scoped always allow. One predicate
/// shared by the request accessor, the card controls and the split estimate,
/// so the scope note and the control cannot disagree.
pub fn options_offer_always(options: &[PermissionOption]) -> bool {
    options
        .iter()
        .any(|option| option.kind == PermissionOptionKind::AllowAlways)
}

/// Whether an option list offers the allow-once option `/autoaccept` answers
/// through. A request without it cannot be auto-accepted or auto-toggled.
pub fn options_offer_allow_once(options: &[PermissionOption]) -> bool {
    options
        .iter()
        .any(|option| option.kind == PermissionOptionKind::AllowOnce)
}

/// The offered reject option id a refusal should carry: the first
/// `reject_once` option, else the first `reject_always`, else `None` when the
/// agent offered only allow options. A synthetic id the agent never offered is
/// never returned; callers fall back to the neutral cancel seam instead.
pub fn select_reject_option_id(options: &[PermissionOption]) -> Option<&str> {
    let find = |kind: PermissionOptionKind| {
        options
            .iter()
            .find(|option| option.kind == kind)
            .map(|option| option.option_id.as_str())
    };
    find(PermissionOptionKind::RejectOnce).or_else(|| find(PermissionOptionKind::RejectAlways))
}

/// Whether an option list is exactly the fixed legacy once/always/reject
/// projection. A custom agent option list must be reconstructed from pending
/// state, never replaced by this projection on a failed read.
pub fn is_legacy_permission_options(options: &[PermissionOption], always_supported: bool) -> bool {
    options == default_permission_options(always_supported).as_slice()
}

/// A stable fingerprint (16 hex characters) of the ordered Permission Option
/// list — every option's id, name and kind in order. New card callbacks carry
/// it so a click can prove the authoritative pending request still has the
/// exact option list the card was rendered from before resolving an index,
/// kind, or short inline id.
pub fn permission_options_digest(options: &[PermissionOption]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update((options.len() as u64).to_be_bytes());
    for option in options {
        hasher.update((option.option_id.len() as u64).to_be_bytes());
        hasher.update(option.option_id.as_bytes());
        hasher.update((option.name.len() as u64).to_be_bytes());
        hasher.update(option.name.as_bytes());
        hasher.update([match option.kind {
            PermissionOptionKind::AllowOnce => 0u8,
            PermissionOptionKind::AllowAlways => 1,
            PermissionOptionKind::RejectOnce => 2,
            PermissionOptionKind::RejectAlways => 3,
        }]);
    }
    let digest = hasher.finalize();
    let value = u64::from_be_bytes(digest[..8].try_into().expect("sha256 is 32 bytes"));
    format!("{value:016x}")
}

#[derive(Debug, Clone, Serialize)]
pub struct PermissionRequest {
    #[serde(rename = "id")]
    pub request_id: String,
    #[serde(rename = "sessionID")]
    pub session_id: Option<String>,
    pub permission: Option<String>,
    pub patterns: Vec<String>,
    pub metadata: Option<serde_json::Value>,
    pub always: Vec<String>,
    /// The agent's ordered Permission Options. Existing adapters project their
    /// fixed once/always/reject decisions onto this list; a legacy serialized
    /// fixture without the field gets that default projection.
    pub options: Vec<PermissionOption>,
    /// Which decisions this request may be answered with, and whether
    /// `/autoaccept` may answer it (issue #1094). Defaults to
    /// [`PermissionDecision::Ordinary`]: every existing backend keeps the
    /// ordinary once/always/reject ask.
    pub decision: PermissionDecision,
    /// The neutral tool-call context for an agent permission request; `None`
    /// for existing action-name requests and cola host confirmations. Not
    /// serialized: the context is rebuilt from the live pending request.
    #[serde(skip)]
    pub tool: Option<Box<PermissionToolContext>>,
}

/// The pre-options serialized shape: `always_supported` still deserializes a
/// legacy fixture's request and seeds its default option projection.
#[derive(Deserialize)]
struct LegacyPermissionRequest {
    #[serde(rename = "id")]
    request_id: String,
    #[serde(rename = "sessionID")]
    session_id: Option<String>,
    #[serde(default)]
    permission: Option<String>,
    #[serde(default)]
    patterns: Vec<String>,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
    #[serde(default)]
    always: Vec<String>,
    #[serde(default = "always_supported_default")]
    always_supported: bool,
    #[serde(default)]
    options: Option<Vec<PermissionOption>>,
    #[serde(default)]
    decision: PermissionDecision,
}

fn always_supported_default() -> bool {
    true
}

impl<'de> Deserialize<'de> for PermissionRequest {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let legacy = LegacyPermissionRequest::deserialize(deserializer)?;
        let options = legacy
            .options
            .unwrap_or_else(|| default_permission_options(legacy.always_supported));
        Ok(Self {
            request_id: legacy.request_id,
            session_id: legacy.session_id,
            permission: legacy.permission,
            patterns: legacy.patterns,
            metadata: legacy.metadata,
            always: legacy.always,
            options,
            decision: legacy.decision,
            tool: None,
        })
    }
}

/// The decision surface a permission ask owns (issue #1094).
///
/// Most asks are [`Self::Ordinary`]. A **privileged** approval — a Codex
/// browser sign-in — is still a real decision, but it is the user's alone:
/// Auto-Accept must never answer it, because the delegated decision would
/// start a host-side authorization the user has not seen (ADR-0121). A
/// request cola cannot express at all is not a permission at all; the adapter
/// projects it as an action-required question (ADR-0121).
///
/// The variant travels in the neutral model, never inferred from a client's
/// action name: an adapter names the decision, the surface owns how to render
/// it (ADR-0107).
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecision {
    /// Allow once / allow always (when advertised) / reject. `/autoaccept`
    /// may answer it.
    #[default]
    Ordinary,
    /// Allow once / allow always (when advertised) / reject, but never
    /// automatically: the approval is privileged, so the user must answer it.
    Explicit,
}

impl PermissionDecision {
    /// Whether `/autoaccept` may answer a request carrying this decision.
    pub fn auto_acceptable(self) -> bool {
        matches!(self, Self::Ordinary)
    }

    /// The stable spelling a card callback carries, so a rebuild from a
    /// callback value keeps the decision it was rendered with.
    pub fn callback_key(self) -> &'static str {
        match self {
            Self::Ordinary => "ordinary",
            Self::Explicit => "explicit",
        }
    }

    /// Parse [`Self::callback_key`]; a missing or unknown value is the
    /// ordinary decision (a card from an older build never carried one).
    pub fn from_callback_key(key: Option<&str>) -> Self {
        match key {
            Some("explicit") => Self::Explicit,
            _ => Self::Ordinary,
        }
    }
}

impl PermissionRequest {
    /// Whether the backend offered a session-scoped always allow: derived from
    /// an `allow_always` option's presence, never a separate flag that could
    /// disagree with the options the card renders.
    pub fn always_supported(&self) -> bool {
        options_offer_always(&self.options)
    }

    /// The id `/autoaccept` should reply with: the request's allow-once option
    /// id, if any.
    pub fn allow_once_option_id(&self) -> Option<&str> {
        self.options
            .iter()
            .find(|option| option.kind == PermissionOptionKind::AllowOnce)
            .map(|option| option.option_id.as_str())
    }

    /// The offered option id a refusal should carry, if the request offers a
    /// reject option; a request with only allow options refuses through the
    /// neutral cancel seam instead.
    pub fn reject_option_id(&self) -> Option<&str> {
        select_reject_option_id(&self.options)
    }

    /// Whether the card renders **every** target in full within
    /// [`PERMISSION_TARGET_MAX_CHARS`].
    ///
    /// The budget is charged against the **sum** of every target's character
    /// count, because the card renders them all in one element: two 1,500
    /// character patterns are as long as one 3,000 character pattern, and the
    /// element sees both the same way. This is the only target rule; the bridge's
    /// `permission_overflow` adds the rendered-body render invariant around it.
    ///
    /// `false` means the card would have to clip something, so the request
    /// cannot be approved from the card alone: the buttons must not approve
    /// text the user never saw. ADR-0102 delivers the full target as a
    /// **companion message** and the card carries a summary; a companion that
    /// cannot be delivered takes the fallback card's explicit risk
    /// confirmation. Every client is covered here rather than in its adapter —
    /// the card is the shared decision surface, so the completeness proof
    /// belongs to the same layer as the renderer that clips. An Auto-Accept
    /// session renders no card; it approves the request unseen and records its
    /// length (ADR-0101), so this proof has nothing to guard there.
    pub fn targets_are_fully_shown(&self) -> bool {
        self.total_target_len() <= PERMISSION_TARGET_MAX_CHARS
    }

    /// The longest target by character count, if the request carries any. Used
    /// for the Auto-Accept audit line's bounded first-line excerpt, never for
    /// the display proof (which is the summed length).
    pub fn longest_target(&self) -> Option<&str> {
        self.patterns
            .iter()
            .max_by_key(|pattern| pattern.chars().count())
            .map(String::as_str)
    }

    /// The summed character count of every target, 0 when the request carries
    /// none. This is what the target budget bounds: the card renders the
    /// targets together in one element.
    pub fn total_target_len(&self) -> usize {
        self.patterns.iter().map(|pattern| pattern.chars().count()).sum()
    }
}

/// How one Agent Client can show a **child agent** (ADR-0106's `child_agents`
/// axis, spec #1057 P5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildAgentMode {
    /// The client launches no child agents at all.
    None,
    /// The client runs each child as its own child session, whose transcript
    /// can be read for liveness (OpenCode's `task`/`subagent`).
    ChildSessions,
    /// The client only reports a child's lifecycle activity (Codex's
    /// `subAgentActivity`); it has no readable child session of its own.
    ActivityReports,
}

/// Where a client states a **plan** (ADR-0106's `plan` axis).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanMode {
    /// The client has no plan surface.
    None,
    /// A `todowrite`-style tool call replaces a card-tail list (OpenCode V1
    /// only: V2 removed the tool, and Codex states its plan through
    /// `turn/plan/updated`).
    TodoTool,
    /// A turn-scoped plan notification replaces the card-tail list (Codex's
    /// `turn/plan/updated`).
    TurnPlan,
}

impl PlanMode {
    /// Whether this client states a plan at all — the one predicate every plan
    /// gate reads.
    pub const fn is_absent(self) -> bool {
        matches!(self, Self::None)
    }
}

/// How a client reports **token usage** for the card footer (ADR-0106's
/// `usage` axis).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageMode {
    /// The client reports no token usage.
    None,
    /// Usage is stated for the turn/message that just ran (each assistant
    /// message, or a turn-scoped usage notification).
    PerTurn,
    /// Usage is a running cumulative total the client keeps across turns.
    ///
    /// ACP's session `usage_update` reports this shape; OpenCode's per-message
    /// counters and Codex's turn-scoped notification remain per-turn.
    Cumulative,
}

/// Which **questions/forms** a client can surface (ADR-0106's `questions`
/// axis). The location arm is the directory-owned Location Form (ADR-0103).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionMode {
    /// The client has no question/form surface.
    None,
    /// Session-backed questions only.
    Session,
    /// Session-backed questions **and** directory-owned Location Forms.
    SessionAndLocation,
}

impl QuestionMode {
    /// Whether this client surfaces no question at all.
    pub const fn is_absent(self) -> bool {
        matches!(self, Self::None)
    }

    /// Whether this mode surfaces `question` — the ONE rule both the poll
    /// listing and the Session Card read (ADR-0106): `Session` drops a
    /// directory-owned Location Form, `SessionAndLocation` keeps both, and
    /// `None` keeps neither.
    pub fn accepts(self, question: &QuestionRequest) -> bool {
        match self {
            Self::None => false,
            Self::Session => !question.is_location(),
            Self::SessionAndLocation => true,
        }
    }
}

/// One Agent Client's **capability declaration** (ADR-0106, spec #1057 P5).
///
/// Every optional surface asks this struct instead of guessing from an empty
/// read or a failed request. It is a property of the **attachment**: a reattach
/// may change it, so a value read from a stale connection must not render a new
/// one. The fields are declared explicitly per client — there is deliberately
/// no `Default` impl, so a client cannot leave an axis at an accidental value.
///
/// The permission always-scope is **not** an axis: it rides each
/// [`PermissionRequest::always_supported`](crate::backend::types::PermissionRequest)
/// (ADR-0018).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentCapabilities {
    /// The client publishes Background Tasks (live shells/child sessions).
    pub background_runs: bool,
    /// How the client shows child agents.
    pub child_agents: ChildAgentMode,
    /// Whether a child's terminal item can be read (run retirement evidence).
    pub child_evidence: bool,
    /// Where the client states a plan.
    pub plan: PlanMode,
    /// Whether the client emits Compaction facts.
    pub compaction: bool,
    /// How the client reports token usage.
    pub usage: UsageMode,
    /// Which question surfaces the client has.
    pub questions: QuestionMode,
    /// Whether the client can select an **agent** (`/agent`): an agent list
    /// plus a per-session selection/override. This is agent *selection*, not
    /// mere agent metadata — a client with a fixed single agent declares false
    /// and the command reports the surface as unsupported. ACP carries no
    /// agent-selection category and always declares false; each Session is
    /// still checked through `session_supports_agent`. ACP session modes live
    /// on `/mode` instead.
    pub modes: bool,
    /// Whether the client exposes a **Model Surface** (`/model`). ACP reports
    /// the intersection across live, restored Sessions that advertise a
    /// `model`-category Session Config Option; OpenCode and Codex always
    /// declare true. Each Session is still checked through
    /// `session_supports_model` after restore.
    pub models: bool,
    /// Whether the client exposes generic **Session Config Options**
    /// (`/settings`). ACP reports the intersection across live, restored
    /// Sessions carrying a select/boolean option outside
    /// `model`/`mode`/`thought_level`; each Session is still checked through
    /// `session_supports_settings` after restore.
    pub settings: bool,
    /// Whether the client has a session/turn diff read (the card's change
    /// index and its button).
    pub diffs: bool,
    /// Whether the client publishes the **full `/mcp` pull surface**: MCP
    /// server **statuses plus** the directory-owned Location Form (ADR-0103).
    /// A status read alone is not enough — ADR-0103 forbids a status-only
    /// `/mcp` card, so Codex's `mcpServerStatus/list` and V1's status read both
    /// declare `false` here; the card needs the elicitation-form surface too.
    pub mcp: bool,
}

impl AgentCapabilities {
    /// Whether the attachment can retire a child run from its own child
    /// evidence — the one capability the "a child-id run still owes an ending"
    /// settle clause needs. Background-run reporting alone does not answer it.
    pub const fn can_retire_runs(&self) -> bool {
        self.child_evidence
    }

    /// The live-run ledger lists runs, not only background work: a turn-scoped
    /// child is a run too. **Codex is this case** (child evidence, no
    /// background surface). OpenCode V1 is not: it has child sessions but no
    /// child-evidence read, so its derived answer is `false` and its ledger
    /// waits for that read (ADR-0106's Consequences) — the spec's P4 defers it.
    pub fn reports_live_runs(&self) -> bool {
        self.background_runs || self.child_evidence
    }

    /// Every surface present. This is the **neutral unknown** a card holds
    /// before an attachment is known (and the fixture default in tests); a
    /// real client must answer with its own explicit struct, never this value
    /// by omission.
    pub const fn full() -> Self {
        Self {
            background_runs: true,
            child_agents: ChildAgentMode::ChildSessions,
            child_evidence: true,
            plan: PlanMode::TodoTool,
            compaction: true,
            usage: UsageMode::PerTurn,
            questions: QuestionMode::SessionAndLocation,
            modes: true,
            models: true,
            settings: true,
            diffs: true,
            mcp: true,
        }
    }

    /// Every surface absent.
    pub const fn none() -> Self {
        Self {
            background_runs: false,
            child_agents: ChildAgentMode::None,
            child_evidence: false,
            plan: PlanMode::None,
            compaction: false,
            usage: UsageMode::None,
            questions: QuestionMode::None,
            modes: false,
            models: false,
            settings: false,
            diffs: false,
            mcp: false,
        }
    }

    /// The optional surfaces this declaration omits, in the ADR-0106 table's
    /// order. [`Self::log_absent`] renders it as the one attach-time line; the
    /// log itself is pinned by `absent_surfaces_and_the_attach_log_name_the_same_set`.
    pub fn absent_surfaces(&self) -> Vec<&'static str> {
        let mut absent = Vec::new();
        if !self.reports_live_runs() {
            absent.push("live-run ledger");
        }
        if self.child_agents == ChildAgentMode::None {
            absent.push("panel liveness");
        }
        if self.plan.is_absent() {
            absent.push("plan");
        }
        if !self.compaction {
            absent.push("compaction");
        }
        if self.usage == UsageMode::None {
            absent.push("usage");
        }
        if self.questions.is_absent() {
            absent.push("questions");
        }
        if !self.modes {
            absent.push("agent picker");
        }
        if !self.models {
            absent.push("model picker");
        }
        if !self.settings {
            absent.push("settings");
        }
        if !self.diffs {
            absent.push("turn diff");
        }
        if !self.mcp {
            absent.push("mcp");
        }
        absent
    }

    /// Record the absent surfaces **once at attach** (ADR-0106 decision 2):
    /// one line naming every surface this client omits, never a warning per
    /// render. A full-capability client logs nothing.
    pub fn log_absent(self, client: &str) {
        let absent = self.absent_surfaces();
        if !absent.is_empty() {
            tracing::info!(
                client,
                absent = ?absent,
                "agent capabilities: surfaces this attachment omits"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The one display budget is charged against the SUM of every target, not
    /// each separately: two patterns under the budget individually can still
    /// overflow the one element the card renders them in.
    #[test]
    fn permission_options_derive_always_supported_from_allow_always() {
        let request = |options: Vec<PermissionOption>| PermissionRequest {
            request_id: "per_1".into(),
            session_id: Some("ses_1".into()),
            permission: Some("bash".into()),
            patterns: Vec::new(),
            metadata: None,
            always: Vec::new(),
            options,
            decision: PermissionDecision::Ordinary,
            tool: None,
        };
        assert!(
            request(default_permission_options(true)).always_supported(),
            "an allow_always option advertises the session scope"
        );
        assert!(
            !request(default_permission_options(false)).always_supported(),
            "the always projection without allow_always does not"
        );
        assert!(
            !request(vec![PermissionOption {
                option_id: "custom-once".into(),
                name: "Once".into(),
                kind: PermissionOptionKind::AllowOnce,
            }])
            .always_supported(),
            "an allow_once option alone does not advertise the always scope"
        );
    }

    #[test]
    fn legacy_permission_json_without_options_gets_the_default_projection() {
        let legacy: PermissionRequest = serde_json::from_str(
            r#"{"id":"per_1","sessionID":"ses_1","permission":"bash","patterns":["ls"],"always":[]}"#,
        )
        .expect("legacy permission deserializes");
        let ids: Vec<&str> = legacy.options.iter().map(|o| o.option_id.as_str()).collect();
        assert_eq!(ids, vec!["once", "always", "reject"]);
        assert_eq!(
            legacy.options.iter().map(|o| o.kind).collect::<Vec<_>>(),
            vec![
                PermissionOptionKind::AllowOnce,
                PermissionOptionKind::AllowAlways,
                PermissionOptionKind::RejectOnce
            ]
        );
        assert!(legacy.always_supported());

        let no_always: PermissionRequest =
            serde_json::from_str(r#"{"id":"per_2","always_supported":false,"patterns":["ls"]}"#)
                .expect("legacy fixture carrying always_supported false");
        assert_eq!(
            no_always
                .options
                .iter()
                .map(|o| o.option_id.as_str())
                .collect::<Vec<_>>(),
            vec!["once", "reject"]
        );
        assert!(!no_always.always_supported());
    }

    #[test]
    fn explicit_options_define_always_supported() {
        let request: PermissionRequest = serde_json::from_str(
            r#"{"id":"per_1","always_supported":true,"options":[
                {"option_id":"yes_always","name":"Always","kind":"allow_always"},
                {"option_id":"no","name":"No","kind":"reject_once"}
            ]}"#,
        )
        .expect("explicit options deserialize");
        assert!(
            request.always_supported(),
            "an explicit allow_always option defines the session scope"
        );
        let without_always: PermissionRequest = serde_json::from_str(
            r#"{"id":"per_2","always_supported":true,"options":[
                {"option_id":"no","name":"No","kind":"reject_once"}
            ]}"#,
        )
        .expect("explicit options without always deserialize");
        assert!(
            !without_always.always_supported(),
            "an explicit option list wins over a legacy always_supported flag"
        );
    }

    #[test]
    fn reject_option_id_prefers_reject_once_over_reject_always() {
        let options = vec![
            PermissionOption {
                option_id: "allow".into(),
                name: "Allow".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "never".into(),
                name: "Never".into(),
                kind: PermissionOptionKind::RejectAlways,
            },
            PermissionOption {
                option_id: "no".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ];
        assert_eq!(select_reject_option_id(&options), Some("no"));
        let request = PermissionRequest {
            request_id: "per_1".into(),
            session_id: None,
            permission: None,
            patterns: Vec::new(),
            metadata: None,
            always: Vec::new(),
            options,
            decision: PermissionDecision::Ordinary,
            tool: None,
        };
        assert_eq!(request.reject_option_id(), Some("no"));
        let allow_only = vec![
            PermissionOption {
                option_id: "opt_allow".into(),
                name: "Allow".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "opt_always".into(),
                name: "Always".into(),
                kind: PermissionOptionKind::AllowAlways,
            },
        ];
        assert_eq!(
            select_reject_option_id(&allow_only),
            None,
            "an allow-only request never invents a reject id"
        );
    }

    #[test]
    fn permission_options_digest_covers_ids_names_kinds_and_order() {
        let base = vec![
            PermissionOption {
                option_id: "allow".into(),
                name: "Allow".into(),
                kind: PermissionOptionKind::AllowOnce,
            },
            PermissionOption {
                option_id: "no".into(),
                name: "No".into(),
                kind: PermissionOptionKind::RejectOnce,
            },
        ];
        let digest = permission_options_digest(&base);
        assert_eq!(digest.len(), 16);
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(digest, permission_options_digest(&base.clone()));

        let mut changed_id = base.clone();
        changed_id[1].option_id = "never".into();
        assert_ne!(digest, permission_options_digest(&changed_id));

        let mut changed_name = base.clone();
        changed_name[0].name = "Allow once".into();
        assert_ne!(digest, permission_options_digest(&changed_name));

        let mut changed_kind = base.clone();
        changed_kind[1].kind = PermissionOptionKind::RejectAlways;
        assert_ne!(digest, permission_options_digest(&changed_kind));

        let mut reordered = base.clone();
        reordered.reverse();
        assert_ne!(digest, permission_options_digest(&reordered));

        let mut appended = base.clone();
        appended.push(PermissionOption {
            option_id: "extra".into(),
            name: "Extra".into(),
            kind: PermissionOptionKind::AllowAlways,
        });
        assert_ne!(digest, permission_options_digest(&appended));
    }

    #[test]
    fn only_ordinary_permission_decisions_are_auto_acceptable() {
        assert!(PermissionDecision::Ordinary.auto_acceptable());
        assert!(!PermissionDecision::Explicit.auto_acceptable());
    }

    #[test]
    fn targets_are_fully_shown_measures_the_sum_at_the_target_budget() {
        let request = |patterns: Vec<&str>| PermissionRequest {
            request_id: "per_1".into(),
            session_id: Some("ses_1".into()),
            permission: Some("bash".into()),
            patterns: patterns.into_iter().map(str::to_string).collect(),
            metadata: None,
            always: Vec::new(),
            options: default_permission_options(true),
            decision: Default::default(),
            tool: None,
        };
        assert_eq!(PERMISSION_TARGET_MAX_CHARS, 3000);
        assert!(
            request(vec![&"a".repeat(1500), &"b".repeat(1500)]).targets_are_fully_shown(),
            "exactly the budget is fully shown"
        );
        assert!(
            !request(vec![&"a".repeat(1500), &"b".repeat(1501)]).targets_are_fully_shown(),
            "two patterns that each fit still overflow the summed budget"
        );
        assert!(
            !request(vec![&"a".repeat(3001)]).targets_are_fully_shown(),
            "a single over-budget target is not fully shown"
        );
        assert!(
            request(vec![]).targets_are_fully_shown(),
            "no targets, nothing to clip"
        );
    }

    /// The one liveness predicate (ADR-0059's "live Execution"): Idle is the
    /// only status that is not a live run; Busy and Retry are.
    #[test]
    fn session_status_is_live_is_busy_or_retry() {
        assert!(!SessionStatus::Idle.is_live());
        assert!(SessionStatus::Busy.is_live());
        assert!(SessionStatus::Retry.is_live());
    }

    /// A creation body carries no provider field at all: a provider is a
    /// config fact (spec #930), never a per-creation choice. The model's own
    /// `providerID` still travels inside the ref.
    #[test]
    fn a_create_session_input_has_no_provider_key() {
        let body = serde_json::to_value(CreateSessionInput {
            id: None,
            agent: None,
            model: Some(ModelInfo {
                id: "gpt-5.1".into(),
                provider_id: "openai".into(),
                variant: None,
            }),
            location: None,
            origin: crate::config::ThreadOrigin::ColaCreated,
            origin_thread: None,
        })
        .unwrap();
        assert!(body.get("provider").is_none(), "{body}");
        assert_eq!(body["model"]["providerID"], "openai", "{body}");
    }

    #[test]
    fn parses_session_list_info_camelcase_fixture() {
        // A real `GET /session` entry (Session.Info, camelCase). ParentID/time
        // must map onto the serde-renamed fields (AGENTS.md pitfall `wire-shapes`).
        let json = r#"{
            "id": "ses_alpha01",
            "slug": "alpha",
            "projectID": "proj_x",
            "directory": "/work/cola",
            "parentID": "ses_parent",
            "title": "重写登录模块",
            "agent": "build",
            "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go"},
            "time": {"created": 1700000000000, "updated": 1700000100000},
            "version": "1"
        }"#;
        let info: SessionListInfo = serde_json::from_str(json).unwrap();
        assert_eq!(info.id, "ses_alpha01");
        assert_eq!(info.title, "重写登录模块");
        assert_eq!(info.directory, "/work/cola");
        assert_eq!(info.parent_id.as_deref(), Some("ses_parent"));
        assert_eq!(info.agent.as_deref(), Some("build"));
        assert_eq!(info.time.as_ref().unwrap().created, 1700000000000);
        assert_eq!(info.time.as_ref().unwrap().updated, 1700000100000);
        assert!(info.is_child());
        assert!(info.is_child_of("ses_parent"));
        assert!(!info.is_archived());
    }

    #[test]
    fn child_session_list_info_is_child() {
        let info: SessionListInfo = serde_json::from_str(
            r#"{"id":"ses_child","title":"Child session - x","directory":"/w",
                "parentID":"ses_parent","time":{"created":1,"updated":2}}"#,
        )
        .unwrap();
        assert!(info.is_child());
        assert!(info.is_child_of("ses_parent"));
        assert!(!info.is_child_of("ses_other"));
        assert_eq!(info.parent_id.as_deref(), Some("ses_parent"));
    }

    #[test]
    fn archived_session_time_reports_archived() {
        let info: SessionListInfo = serde_json::from_str(
            r#"{"id":"ses_a","title":"t","directory":"/w",
                "time":{"created":1,"updated":2,"archived":3}}"#,
        )
        .unwrap();
        assert!(info.time.as_ref().unwrap().is_archived());
        assert!(info.is_archived());
    }

    /// A missing `time` (or one without `archived`) reads as not archived,
    /// which the session surfaces rely on when they exclude archived entries.
    #[test]
    fn missing_time_is_not_archived() {
        let info: SessionListInfo =
            serde_json::from_str(r#"{"id":"ses_a","title":"t","directory":"/w"}"#).unwrap();
        assert!(!info.is_archived());
        assert!(!info.is_child());
    }

    fn field(key: &str, kind: FormFieldKind) -> QuestionInfo {
        QuestionInfo {
            key: key.into(),
            kind,
            ..Default::default()
        }
    }

    /// The typed answer decode: a whole value in an `integer` field narrows to
    /// an `Integer` (never a float), a fractional one is invalid and leaves the
    /// field unanswered, and a required string with no value list is omitted.
    #[test]
    fn form_answers_decode_integers_and_reject_invalid_numbers() {
        let questions = vec![
            field("count", FormFieldKind::Integer),
            field("ratio", FormFieldKind::Number),
            QuestionInfo {
                key: "required".into(),
                kind: FormFieldKind::String,
                required: true,
                allow_empty_required: true,
                ..Default::default()
            },
        ];
        let slots = vec![
            Some(vec!["3".to_string()]),
            Some(vec!["2.5".to_string()]),
            Some(Vec::new()),
        ];
        let decoded = build_form_answers(&questions, &slots);
        assert_eq!(decoded[0].value, Some(FormValue::Integer(3)));
        assert_eq!(decoded[1].value, Some(FormValue::Number(2.5)));
        assert_eq!(decoded[2].value, None, "a missing required value is omitted");
        assert_eq!(
            field_answer(&questions[2], &[String::new()]),
            Some(FormValue::Text(String::new())),
            "an explicit empty string is a present required string"
        );
        let legacy = QuestionInfo {
            key: "legacy_required".into(),
            kind: FormFieldKind::String,
            required: true,
            ..Default::default()
        };
        assert_eq!(
            field_answer(&legacy, &[String::new()]),
            None,
            "legacy required strings keep empty-means-unanswered"
        );
        let minimum_one = QuestionInfo {
            key: "required_min".into(),
            kind: FormFieldKind::String,
            required: true,
            min_length: Some(1),
            ..Default::default()
        };
        assert_eq!(
            field_answer(&minimum_one, &[String::new()]),
            None,
            "minLength:1 still rejects an explicit empty string"
        );
        let optional_min = QuestionInfo {
            key: "optional_min".into(),
            kind: FormFieldKind::String,
            min_length: Some(3),
            ..Default::default()
        };
        assert_eq!(
            field_answer(&optional_min, &["ab".into()]),
            None,
            "an optional string still enforces minLength when supplied"
        );
        assert_eq!(
            field_answer(&optional_min, &["abc".into()]),
            Some(FormValue::Text("abc".into()))
        );
        assert_eq!(
            field_answer(&optional_min, &[]),
            None,
            "an empty value slice still honours minLength"
        );
        assert_eq!(
            field_answer(&optional_min, &[String::new()]),
            None,
            "an optional minLength string omits a blank typed value"
        );
        // The positional wire form keeps the integer integral.
        assert_eq!(decoded[0].value.as_ref().unwrap().to_strings(), vec!["3"]);

        // `3.0` is whole and narrows; `2.5` (or a garbled/NaN value) is not.
        assert_eq!(
            field_answer(&field("i", FormFieldKind::Integer), &["3.0".into()]),
            Some(FormValue::Integer(3))
        );
        assert_eq!(
            field_answer(&field("i", FormFieldKind::Integer), &["2.5".into()]),
            None
        );
        assert_eq!(
            field_answer(&field("i", FormFieldKind::Integer), &["many".into()]),
            None
        );
        assert_eq!(
            field_answer(&field("n", FormFieldKind::Number), &["NaN".into()]),
            None
        );
        // Whole but out-of-range values must not saturate into a wrong answer:
        // `1e30 as i64` would clamp to `i64::MAX`.
        assert_eq!(
            field_answer(&field("i", FormFieldKind::Integer), &["1e30".into()]),
            None
        );
        assert_eq!(
            field_answer(&field("i", FormFieldKind::Integer), &["-1e30".into()]),
            None
        );
        // `2^63` is one past the i64 range (the exclusive upper bound).
        assert_eq!(
            field_answer(
                &field("i", FormFieldKind::Integer),
                &["9223372036854775808".into()]
            ),
            None
        );
        // A large in-range value still narrows.
        assert_eq!(
            field_answer(&field("i", FormFieldKind::Integer), &["9007199254740992".into()]),
            Some(FormValue::Integer(9_007_199_254_740_992))
        );
        // Surrounding whitespace is not part of the number: a box that can carry
        // a newline (a multiline input, or a paste) must not turn `42\n` into an
        // unanswered field after the card already marked it done.
        assert_eq!(
            field_answer(&field("i", FormFieldKind::Integer), &[" 42\n".into()]),
            Some(FormValue::Integer(42))
        );
        assert_eq!(
            field_answer(&field("n", FormFieldKind::Number), &["\n2.5 \t".into()]),
            Some(FormValue::Number(2.5))
        );
        assert_eq!(
            field_answer(&field("i", FormFieldKind::Integer), &[" \n ".into()]),
            None,
            "whitespace alone is still not a number"
        );
        // An unanswered slot stays unanswered in field order.
        let unanswered = build_form_answers(&questions, &[None, None, None]);
        assert_eq!(unanswered.len(), 3);
        assert!(unanswered.iter().all(|answer| answer.value.is_none()));
    }

    /// Card integer parsing is exact above 2^53, still accepts whole decimal
    /// notation, and rejects fractional or out-of-range input cleanly.
    #[test]
    fn card_integer_parsing_is_exact_above_2_53() {
        let integer = field("i", FormFieldKind::Integer);
        assert_eq!(
            field_answer(&integer, &["9007199254740993".into()]),
            Some(FormValue::Integer(9_007_199_254_740_993))
        );
        assert_eq!(
            field_answer(&integer, &["9007199254740993.0".into()]),
            Some(FormValue::Integer(9_007_199_254_740_993))
        );
        assert_eq!(
            field_answer(&integer, &["9007199254740992".into()]),
            Some(FormValue::Integer(9_007_199_254_740_992))
        );
        assert_eq!(
            field_answer(&integer, &["9007199254740992.5".into()]),
            None,
            "fractional text is rejected"
        );
        assert_eq!(
            field_answer(&integer, &["9223372036854775808".into()]),
            None,
            "i64 overflow is rejected"
        );
        assert_eq!(
            field_answer(&integer, &["-9223372036854775808".into()]),
            Some(FormValue::Integer(i64::MIN))
        );
        assert_eq!(
            field_answer(&integer, &["-9223372036854775809".into()]),
            None,
            "i64 underflow is rejected"
        );
        assert_eq!(
            field_answer(&integer, &[" 1e3 ".into()]),
            Some(FormValue::Integer(1000))
        );
        assert_eq!(
            field_answer(&integer, &["1000e-3".into()]),
            Some(FormValue::Integer(1))
        );
        assert_eq!(field_answer(&integer, &["5e-1".into()]), None);
        assert_eq!(field_answer(&integer, &["1e30".into()]), None);
        assert_eq!(field_answer(&integer, &["   ".into()]), None);
    }

    /// Invalid typed values are reported, not silently dropped into a default:
    /// number/integer parse failures, invalid booleans/external acknowledgements
    /// and a required string violating minLength all surface a field error.
    #[test]
    fn invalid_form_answers_are_reported_not_dropped() {
        let questions = vec![
            field("number", FormFieldKind::Number),
            field("integer", FormFieldKind::Integer),
            field("boolean", FormFieldKind::Boolean),
            field("external", FormFieldKind::External),
            QuestionInfo {
                key: "required".into(),
                kind: FormFieldKind::String,
                required: true,
                min_length: Some(1),
                ..Default::default()
            },
        ];
        let slots = vec![
            Some(vec!["not-a-number".into()]),
            Some(vec!["1.5".into()]),
            Some(vec!["maybe".into()]),
            Some(vec!["false".into()]),
            Some(vec![String::new()]),
        ];
        let errors: Vec<String> = questions
            .iter()
            .enumerate()
            .filter_map(|(index, field)| {
                let values = slots[index].as_ref().unwrap();
                form_answer_field_error(index, field, values)
            })
            .collect();
        assert_eq!(errors.len(), questions.len(), "{errors:?}");
        assert!(errors[0].contains("数字"), "{errors:?}");
        assert!(errors[1].contains("整数"), "{errors:?}");
        assert!(errors[2].contains("是"), "{errors:?}");
        assert!(errors[3].contains("确认"), "{errors:?}");
        assert!(errors[4].contains("必填"), "{errors:?}");
        assert!(form_answers_validation_error(&questions, &slots).is_some());
    }

    /// V1 questions carry no key: the neutral decode synthesizes the positional
    /// `q{i}` key, and an external acknowledgement is the `true` answer.
    #[test]
    fn form_answers_synthesize_positional_keys_and_acknowledge_external_fields() {
        let questions = vec![
            field("", FormFieldKind::String),
            field("link", FormFieldKind::External),
        ];
        let decoded = build_form_answers(&questions, &[Some(vec!["/a".into()]), Some(vec!["true".into()])]);
        assert_eq!(decoded[0].key, "q0");
        assert_eq!(decoded[0].value, Some(FormValue::Text("/a".into())));
        assert_eq!(decoded[1].key, "link");
        assert_eq!(decoded[1].value, Some(FormValue::Bool(true)));
    }

    /// `QuestionMode::accepts` is the ONE question-surface rule: the poll
    /// listing and the Session Card both read it (ADR-0106), so a session-only
    /// client can never surface a directory-owned Location Form by one path
    /// while dropping it on the other.
    #[test]
    fn question_mode_accepts_only_the_surfaces_it_declares() {
        let session = QuestionRequest {
            session_id: "ses_1".into(),
            ..QuestionRequest::default()
        };
        let location = QuestionRequest::location("frm_1", "目录".into(), Vec::new(), None, None, None);
        assert!(location.is_location(), "the fixture is a Location Form");
        assert!(!QuestionMode::None.accepts(&session));
        assert!(!QuestionMode::None.accepts(&location));
        assert!(QuestionMode::Session.accepts(&session));
        assert!(
            !QuestionMode::Session.accepts(&location),
            "session-only drops the directory-owned form"
        );
        assert!(QuestionMode::SessionAndLocation.accepts(&session));
        assert!(QuestionMode::SessionAndLocation.accepts(&location));
    }

    /// The attach-time line is the ticket's "log the absent surfaces once":
    /// pin that it names `TestClient`, every omitted surface, and that a full
    /// client logs nothing.
    #[tokio::test]
    async fn absent_surfaces_and_the_attach_log_name_the_same_set() {
        let absent = AgentCapabilities::none().absent_surfaces();
        let ((), logs) = crate::bridge::test_support::capture_logs(async {
            AgentCapabilities::none().log_absent("TestClient");
        })
        .await;
        assert!(
            logs.contains("TestClient"),
            "the line names the attachment's client: {logs}"
        );
        assert!(
            logs.contains("agent capabilities: surfaces this attachment omits"),
            "the line is the one attach-time capability record: {logs}"
        );
        for surface in &absent {
            assert!(
                logs.contains(surface),
                "the line names the omitted {surface:?}: {logs}"
            );
        }

        let ((), logs) = crate::bridge::test_support::capture_logs(async {
            AgentCapabilities::full().log_absent("FullClient");
        })
        .await;
        assert!(
            !logs.contains("FullClient"),
            "a full-capability client logs nothing: {logs}"
        );
    }

    /// The retire-a-run question is child evidence, not the broader live-run
    /// predicate: a client with background runs but no child evidence still
    /// cannot end a terminal child-only run, so settle must not wait for it.
    #[test]
    fn can_retire_runs_requires_child_evidence_not_just_live_runs() {
        let capabilities = AgentCapabilities {
            background_runs: true,
            child_evidence: false,
            ..AgentCapabilities::full()
        };
        assert!(capabilities.reports_live_runs());
        assert!(
            !capabilities.can_retire_runs(),
            "background runs alone cannot read child evidence"
        );

        let mut transcript = crate::backend::SessionTranscript::default();
        transcript.runs = vec![crate::backend::AgentRun {
            run_id: "ses_child".into(),
            task_run_id: Some("ses_child".into()),
            child_id: Some("ses_child".into()),
            label: "review the diff".into(),
            agent: None,
            started_at: Some(1_000),
            status: crate::backend::RunStatus::Completed,
            activity: None,
            observed_at: None,
            launched_by: Vec::new(),
            addressed_by: Vec::new(),
            reported_by: Vec::new(),
        }];
        let anchor = crate::backend::TurnAnchor {
            message_id: crate::backend::MessageId::new("msg_u"),
            created_ms: 1_000,
        };
        assert_eq!(
            transcript.settle_with(Some(&anchor), capabilities.can_retire_runs()),
            crate::backend::TurnSettle::Complete,
            "a background-only client's terminal child run settles"
        );
    }

    #[test]
    fn local_session_query_filters_caps_and_propagates_source_truncation() {
        fn session(id: &str, directory: &str, parent: Option<&str>) -> SessionListInfo {
            SessionListInfo {
                id: id.into(),
                title: id.into(),
                directory: directory.into(),
                parent_id: parent.map(str::to_string),
                agent: None,
                model: None,
                time: None,
            }
        }
        let source = SessionList::new(
            vec![
                session("a", "/work/cola", None),
                session("child", "/work/cola", Some("a")),
                session("b", "/work/other", None),
            ],
            true,
        );
        let roots = SessionListQuery {
            parent: ParentFilter::RootsOnly,
            directory: Some("/work/cola".into()),
            limit: Some(5),
        }
        .apply_locally(source.clone());
        assert_eq!(
            roots.sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["a"]
        );
        assert!(roots.truncated, "source truncation propagates");

        let limited = SessionListQuery {
            parent: ParentFilter::Any,
            directory: None,
            limit: Some(1),
        }
        .apply_locally(SessionList::new(source.sessions, false));
        assert_eq!(
            limited.sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["a"]
        );
        assert!(limited.truncated, "more locally matching rows than the limit");
    }

    #[test]
    fn session_info_into_list_info_drops_the_reserved_default_variant() {
        let info = SessionInfo {
            id: "ses_1".into(),
            parent_id: None,
            directory: "/work/cola".into(),
            title: Some("标题".into()),
            agent: None,
            model: Some(SessionModel {
                provider_id: "opencode-go".into(),
                id: "deepseek-v4-flash".into(),
                variant: Some("default".into()),
            }),
            time: None,
        };
        let row = info.into_list_info();
        assert_eq!(
            crate::bridge::display::model_display(row.model.as_ref()).as_deref(),
            Some("opencode-go/deepseek-v4-flash"),
            "the reserved `default` sentinel is unset, never rendered as a variant"
        );
    }

    #[test]
    fn session_info_into_list_info_carries_agent_model_and_time() {
        let info = SessionInfo {
            id: "ses_1".into(),
            parent_id: Some("ses_parent".into()),
            directory: "/work/cola".into(),
            title: Some("标题".into()),
            agent: Some("build".into()),
            model: Some(SessionModel {
                provider_id: "opencode-go".into(),
                id: "deepseek-v4-flash".into(),
                variant: Some("high".into()),
            }),
            time: Some(SessionTime {
                created: 1,
                updated: 2,
                archived: None,
            }),
        };
        let row = info.into_list_info();
        assert_eq!(row.id, "ses_1");
        assert_eq!(row.title, "标题");
        assert_eq!(row.directory, "/work/cola");
        assert_eq!(row.parent_id.as_deref(), Some("ses_parent"));
        assert_eq!(row.agent.as_deref(), Some("build"));
        assert_eq!(row.time.as_ref().map(|time| time.updated), Some(2));
        assert_eq!(
            crate::bridge::display::model_display(row.model.as_ref()).as_deref(),
            Some("opencode-go/deepseek-v4-flash@high")
        );
    }
}
