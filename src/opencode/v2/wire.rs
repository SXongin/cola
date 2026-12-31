//! V2 wire shapes for the read surface (spec #364, S4a session reads + S4b
//! transcript decode).
//!
//! V2's session payloads differ from V1's in ways the neutral DTOs cannot
//! express: every read is wrapped in a `{data: ...}` envelope, the directory
//! rides in `location.directory` (not a top-level `directory`), and the list
//! cursor is an opaque body field (`cursor.next`) instead of a response
//! header. The run state has no `retry` entry at all, so the strategy derives
//! it from the newest assistant message's `retry` field.
//!
//! The transcript read is not V1's `{info, parts}` envelope: a projected
//! message is a tagged union (`type: user | assistant | …`), an assistant's
//! body is `content[]` (text / reasoning / tool — only a tool carries an id),
//! and a step's completion is the message's `finish` field rather than a
//! `step-finish` part. The decode below re-derives the neutral transcript from
//! those shapes exactly as tolerantly as the V1 decoder: unknown message kinds
//! and content items keep their raw payload, and a missing field never fails
//! the read (ADR-0053).
//!
//! These private shapes decode that wire into the generation-blind DTOs
//! ([`SessionListInfo`], [`SessionInfo`], [`SessionTranscript`]); nothing here
//! escapes the strategy (ADR-0055). The V1 coupling guard's denylist never
//! applies to V2 literals, but generation-distinctive names still stay inside
//! this module.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

use crate::backend::types::{
    AgentInfo, FormFieldKind, McpServerState, McpServerStatus, ModelInfo, ModelOption, PermissionRequest,
    QuestionInfo, QuestionOption, QuestionRequest, SessionInfo, SessionListInfo, SessionModel,
    SessionSelection, SessionTime, UncollectableReason,
};
use crate::backend::{
    BackgroundLaunch, BackgroundTask, ChildEvidence, Compaction, CompactionReason, CompactionStatus,
    ContentBlock, DEFAULT_FILE_MIME, Execution, ExecutionOutcome, FileContent, FinishReason, MessageError,
    MessageErrorKind, MessageId, MessageRole, MessageTime, ModelIdentity, OtherPart, Part, ReasoningPart,
    SessionTranscript, ShellEnd, ShellRuntime, SkillInfo, StepFinish, TextPart, TokenUsage, ToolCall,
    ToolIdentity, ToolOutput, ToolStatus, TranscriptMessage, TurnDiffFile, Wake, WakeSource,
};
use crate::opencode::tool_semantics::ToolPayloads;

/// `{data: T}` — the envelope most V2 reads share (R2's "unwrap per route —
/// there is no single rule").
#[derive(Debug, Deserialize)]
pub(super) struct DataEnvelope<T> {
    pub(super) data: T,
}

/// `GET /api/session/{id}/diff` — one `FileDiff.Info` entry. The wire spells
/// the path `file`; the neutral model calls it `path`. Every field is required
/// by that schema: an incomplete entry fails the read with a decode error
/// naming the missing field, rather than decoding to an empty/zero value that
/// would present a misleading diff (spec #797, ticket #799).
#[derive(Debug, Deserialize)]
pub(super) struct RawTurnDiffFile {
    pub(super) file: String,
    pub(super) patch: String,
    pub(super) additions: usize,
    pub(super) deletions: usize,
    pub(super) status: String,
}

impl RawTurnDiffFile {
    /// The neutral per-file view: `file` → `path`, the patch and counts kept
    /// verbatim.
    pub(super) fn into_neutral(self) -> TurnDiffFile {
        TurnDiffFile {
            path: self.file,
            patch: self.patch,
            additions: self.additions,
            deletions: self.deletions,
            status: self.status,
        }
    }
}

/// `GET /api/session` — `{data: Session.Info[], cursor: {previous?, next?}}`.
#[derive(Debug, Deserialize)]
pub(super) struct SessionListPage {
    pub(super) data: Vec<RawSessionInfo>,
    #[serde(default)]
    pub(super) cursor: PageCursor,
}

/// The page cursor. It is generated for every non-empty page, so a client
/// following `cursor.next` always makes one final request that yields an empty
/// `data` and no `next` (the store's anchor is exclusive).
#[derive(Debug, Default, Deserialize)]
pub(super) struct PageCursor {
    #[serde(default)]
    pub(super) next: Option<String>,
}

/// One `Session.Info` as the list/get envelopes serialize it.
#[derive(Debug, Deserialize)]
pub(super) struct RawSessionInfo {
    pub(super) id: String,
    #[serde(rename = "parentID", default)]
    pub(super) parent_id: Option<String>,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(default)]
    pub(super) agent: Option<String>,
    #[serde(default)]
    pub(super) model: Option<Value>,
    #[serde(default)]
    pub(super) location: Option<RawLocation>,
    #[serde(default)]
    pub(super) time: Option<SessionTime>,
}

/// `Location.PublicRef` — the only location field the public session surfaces.
#[derive(Debug, Deserialize)]
pub(super) struct RawLocation {
    pub(super) directory: String,
}

impl RawSessionInfo {
    /// The neutral `/switch`/`/dir` row: V1's top-level `directory` becomes
    /// `location.directory`, and the optional title reads as empty (the same
    /// tolerance [`SessionListInfo`] has for a missing one).
    pub(super) fn into_list_info(self) -> SessionListInfo {
        SessionListInfo {
            id: self.id,
            title: self.title.unwrap_or_default(),
            directory: self
                .location
                .map(|location| crate::paths::plain_display(&location.directory))
                .unwrap_or_default(),
            parent_id: self.parent_id,
            agent: self.agent,
            model: self.model,
            time: self.time,
        }
    }

    /// The neutral parent-chain/effective-model read. A malformed `model` is a
    /// decode error, exactly as it would be for V1's direct deserialize.
    pub(super) fn into_session_info(self) -> serde_json::Result<SessionInfo> {
        Ok(SessionInfo {
            id: self.id,
            parent_id: self.parent_id,
            directory: self
                .location
                .map(|location| crate::paths::plain_display(&location.directory))
                .unwrap_or_default(),
            title: self.title,
            agent: self.agent,
            model: decode_model_ref(self.model)?.map(RawModelRef::into_session_model),
            time: self.time,
        })
    }

    /// The neutral durable-selection read: the session's model ref (variant
    /// inside it) and agent. The same [`RawModelRef`] decode as
    /// [`Self::into_session_info`] — one model decoder, so the two reads cannot
    /// drift.
    pub(super) fn into_selection(self) -> serde_json::Result<SessionSelection> {
        Ok(SessionSelection {
            model: decode_model_ref(self.model)?.map(RawModelRef::into_model_info),
            agent: self.agent,
        })
    }
}

/// Decode `Session.Info.model` through one shared [`RawModelRef`] decoder.
fn decode_model_ref(model: Option<Value>) -> serde_json::Result<Option<RawModelRef>> {
    model.map(serde_json::from_value::<RawModelRef>).transpose()
}

/// `Session.Info.model` — the `Model.Ref` a durable selection carries. The
/// variant is part of the ref (V2's `/think` semantics).
#[derive(Debug, Deserialize)]
struct RawModelRef {
    #[serde(rename = "providerID")]
    provider_id: String,
    id: String,
    #[serde(default)]
    variant: Option<String>,
}

impl RawModelRef {
    /// The neutral session-info model, variant included when the server
    /// reported a real one (the single-session read feeds topic-cover display
    /// too); V2's reserved `"default"` sentinel is never a real variant
    /// (ADR-0020).
    fn into_session_model(self) -> SessionModel {
        SessionModel {
            provider_id: self.provider_id,
            id: self.id,
            variant: real_variant(self.variant),
        }
    }

    /// The neutral model ref, variant included.
    fn into_model_info(self) -> ModelInfo {
        ModelInfo {
            id: self.id,
            provider_id: self.provider_id,
            variant: real_variant(self.variant),
        }
    }
}

/// The one "no variant" spelling: V2 normalizes an absent variant to the
/// literal `"default"` on session and message model refs and treats that
/// spelling as unset everywhere else, so the neutral refs must never carry it
/// as a real variant (ADR-0020: clearing is a mechanism, never a value word).
fn real_variant(variant: Option<String>) -> Option<String> {
    variant.filter(|variant| variant != "default")
}

/// `GET /api/agent` — one `Agent.Info`. `id` is the wire identity a session
/// switch takes; the neutral view carries it as the agent's selectable name
/// (V1's agent name IS its id). `name` is the display name, which only the
/// server-side catalog knows and cola does not show on the picker today.
#[derive(Debug, Deserialize)]
pub(super) struct RawAgentInfo {
    pub(super) id: String,
    #[serde(default)]
    pub(super) description: Option<String>,
    #[serde(default)]
    pub(super) mode: Option<String>,
    #[serde(default)]
    pub(super) hidden: Option<bool>,
}

impl RawAgentInfo {
    pub(super) fn into_neutral(self) -> AgentInfo {
        AgentInfo {
            value: None,
            name: self.id,
            description: self.description,
            mode: self.mode,
            hidden: self.hidden,
        }
    }
}

/// `GET /api/skill` — one `Skill.Info` (spec #652, tickets #656/#655). `id` is
/// the wire identity the structured prompt `skills` request carries and the
/// picker sends back; `name` is the human-facing name. `description` and
/// `content` are optional (a description-less skill must still list). `path`/
/// `autoinvoke` are ignored: the list only needs what the picker shows and the
/// prompt resolution attaches, and the read is deliberately unfiltered.
#[derive(Debug, Deserialize)]
pub(super) struct RawSkillInfo {
    pub(super) id: String,
    pub(super) name: String,
    #[serde(default)]
    pub(super) description: Option<String>,
    #[serde(default)]
    pub(super) content: Option<String>,
}

impl RawSkillInfo {
    pub(super) fn into_neutral(self) -> SkillInfo {
        SkillInfo {
            id: self.id,
            name: self.name,
            description: self.description,
            content: self.content,
        }
    }
}

/// `GET /api/model` — one `Model.Info`. Only the catalog fields the `/model`
/// picker and the context-window footer read; `GET /api/model` already serves
/// the enabled set, so no `enabled`/`status` filter is applied here.
#[derive(Debug, Deserialize)]
pub(super) struct RawModelInfo {
    pub(super) id: String,
    #[serde(rename = "providerID")]
    pub(super) provider_id: String,
    #[serde(default)]
    pub(super) variants: Vec<RawModelVariant>,
    #[serde(default)]
    pub(super) limit: Option<RawModelLimit>,
}

impl RawModelInfo {
    pub(super) fn into_option(self) -> ModelOption {
        ModelOption {
            id: self.id,
            variants: self.variants.into_iter().map(|variant| variant.id).collect(),
            ..ModelOption::default()
        }
    }
}

/// One declared thinking-level variant (`Model.Variant`).
#[derive(Debug, Deserialize)]
pub(super) struct RawModelVariant {
    pub(super) id: String,
}

/// The model's declared limits; only the context window is read.
#[derive(Debug, Deserialize)]
pub(super) struct RawModelLimit {
    #[serde(default)]
    pub(super) context: Option<i64>,
}

/// `POST /api/session/{id}/prompt` — `{data: SessionInbox.User}`. The admitted
/// item's `id` is the durable user-message id the caller chose (the server
/// persists it and reconciles a retry onto the same row), and the only field
/// the write path reads.
#[derive(Debug, Deserialize)]
pub(super) struct RawAdmittedPrompt {
    pub(super) id: String,
}

/// `GET /api/session/active` — `{data: Record<SessionID, {type:"running"}>}`.
/// Only `running` exists; absence means inactive.
#[derive(Debug, Deserialize)]
pub(super) struct ActiveSessions {
    pub(super) data: HashMap<String, Value>,
}

impl ActiveSessions {
    /// `Some(true)` = the session is running, `Some(false)` = the server
    /// reported an active entry whose type cola does not know (never guessed),
    /// `None` = the session is absent (not active).
    pub(super) fn state(&self, session_id: &str) -> Option<bool> {
        self.data
            .get(session_id)
            .map(|entry| entry.get("type").and_then(Value::as_str) == Some("running"))
    }
}

/// `GET /api/shell` — `{location, data: Shell.Info[]}`. The list carries only
/// currently running shells; exited ones are retained for `get`/`output` only,
/// so a shell absent from the list is asked about individually.
#[derive(Debug, Deserialize)]
pub(super) struct ShellList {
    #[serde(default)]
    pub(super) data: Vec<RawShell>,
}

/// One `Shell.Info` as the runtime read uses it: identity, status and
/// completion time. `metadata`/`command`/`cwd`/`exit` are deliberately not
/// decoded — the transcript already owns the task's label and times, and the
/// neutral verdict carries the terminal status the copy reads.
#[derive(Debug, Deserialize)]
pub(super) struct RawShell {
    pub(super) id: String,
    pub(super) status: String,
    #[serde(default)]
    pub(super) time: Option<RawShellTime>,
}

/// One page of a shell's captured output (`GET /api/shell/{id}/output`, spec
/// #588, #592): the page's decoded byte range, the record's total captured
/// size, the absolute cursor after the page, and whether the server itself
/// clipped the page. The cursor is what tells the decode's own byte span: a
/// page that begins inside a character opens with one replacement character per
/// split continuation byte, and the span distinguishes that artifact from the
/// record's genuine U+FFFD (review, PR #595).
#[derive(Debug, Deserialize)]
pub(super) struct ShellOutputPage {
    pub(super) output: String,
    pub(super) cursor: u64,
    pub(super) size: u64,
    #[serde(default)]
    pub(super) truncated: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawShellTime {
    #[serde(default)]
    pub(super) completed: Option<i64>,
}

impl RawShell {
    /// This shell's neutral runtime verdict: `running` stays live, the three
    /// documented terminal statuses map to their [`ShellEnd`] arm, and a status
    /// this build does not know stays verbatim (never misread as success).
    pub(super) fn into_runtime(self) -> ShellRuntime {
        let completed_at = self.time.and_then(|time| time.completed);
        match self.status.as_str() {
            "running" => ShellRuntime::Running,
            "exited" => ShellRuntime::Ended {
                end: ShellEnd::Exited,
                completed_at,
            },
            "timeout" => ShellRuntime::Ended {
                end: ShellEnd::Timeout,
                completed_at,
            },
            "killed" => ShellRuntime::Ended {
                end: ShellEnd::Killed,
                completed_at,
            },
            other => ShellRuntime::Ended {
                end: ShellEnd::Other(other.to_string()),
                completed_at,
            },
        }
    }
}

/// `GET /api/permission/request` — `{location, data: Permission.Request[]}`.
/// The request field names are V2's own: `action`/`resources`/`save` where V1
/// spells `permission`/`patterns`/`always`.
#[derive(Debug, Deserialize)]
pub(super) struct RawPermission {
    pub(super) id: String,
    #[serde(rename = "sessionID")]
    pub(super) session_id: String,
    pub(super) action: String,
    #[serde(default)]
    pub(super) resources: Vec<String>,
    #[serde(default)]
    pub(super) save: Vec<String>,
    #[serde(default)]
    pub(super) metadata: Option<Value>,
}

impl RawPermission {
    pub(super) fn into_neutral(self) -> PermissionRequest {
        PermissionRequest {
            request_id: self.id,
            session_id: Some(self.session_id),
            permission: Some(self.action),
            patterns: self.resources,
            metadata: self.metadata,
            always: self.save,
            options: crate::backend::types::default_permission_options(true),
            decision: Default::default(),
            tool: None,
        }
    }
}

/// `GET /api/mcp` — `{location, data: Mcp.Server[]}`: the MCP pull surface's
/// server list. The status is a tagged union (`connected`, `pending`,
/// `disabled`, `failed`, `needs_auth`), and `failed`/`needs_auth` carry an
/// `error`. The wire's `status` string is kept as the tag while decoding so an
/// unknown future state degrades to `Unknown` instead of failing the whole
/// read.
#[derive(Debug, Deserialize)]
pub(super) struct RawMcpServer {
    pub(super) name: String,
    pub(super) status: RawMcpStatus,
}

#[derive(Debug, Deserialize)]
pub(super) struct RawMcpStatus {
    pub(super) status: String,
    #[serde(default)]
    pub(super) error: Option<String>,
}

impl RawMcpServer {
    /// The neutral status row. `needs_auth` is the fact `/mcp` must make
    /// unmistakable; an unknown tag is never read as connected.
    pub(super) fn into_neutral(self) -> McpServerStatus {
        let state = match self.status.status.as_str() {
            "connected" => McpServerState::Connected,
            "pending" => McpServerState::Pending,
            "disabled" => McpServerState::Disabled,
            "failed" => McpServerState::Failed,
            "needs_auth" => McpServerState::NeedsAuth,
            _ => McpServerState::Unknown,
        };
        McpServerStatus {
            name: self.name,
            state,
            error: self.status.error,
        }
    }
}

/// The session sentinel an OpenCode location-owned MCP elicitation carries
/// (`GLOBAL_ELICITATION_SESSION_ID`). It is the *wire's* spelling: the neutral
/// model maps it to [`crate::backend::types::RequestScope::Location`], and the
/// bridge never reads this string.
pub(super) const GLOBAL_ELICITATION_SESSION_ID: &str = "global";

/// The metadata an MCP elicitation carries (`metadata.kind`, `server`,
/// `message`). A form without it is an ordinary session-backed form; an
/// unmarked session-less form keeps #489's WARN-and-skip.
#[derive(Debug, Default, Deserialize)]
pub(super) struct RawFormMetadata {
    #[serde(default)]
    pub(super) kind: Option<String>,
    #[serde(default)]
    pub(super) server: Option<String>,
    #[serde(default)]
    pub(super) message: Option<String>,
}

impl RawFormMetadata {
    /// Whether this metadata marks the form as an MCP elicitation (ADR-0103).
    fn is_mcp_elicitation(&self) -> bool {
        self.kind.as_deref() == Some("mcp-elicitation")
    }
}

/// `GET /api/form` — `{location, data: Form.Info[]}`.
#[derive(Debug, Deserialize)]
pub(super) struct RawForm {
    pub(super) id: String,
    #[serde(rename = "sessionID")]
    pub(super) session_id: String,
    #[serde(default)]
    pub(super) title: String,
    #[serde(default)]
    pub(super) fields: Vec<RawFormField>,
    /// Kept raw and decoded leniently: a malformed/unknown metadata shape must
    /// never fail the whole form list, it only loses the elicitation marker.
    #[serde(default)]
    pub(super) metadata: Option<Value>,
}

impl RawForm {
    /// The neutral form: the title is the card header, each field keeps its
    /// answer key and typed kind. The `when` visibility conditions are
    /// deliberately not carried — cola renders every field (spec #364, out of
    /// scope: V2-only form behaviour beyond parity).
    ///
    /// Ownership is decided HERE, at the adapter boundary: a form whose
    /// metadata marks it `mcp-elicitation` **and** whose session is the
    /// `global` sentinel is a Location Form. Its session id is cleared, so no
    /// bridge path can mistake the wire sentinel for a Session. Every other
    /// form keeps its Session (including an unmarked session-less one, which
    /// #489 then skips).
    pub(super) fn into_neutral(self) -> QuestionRequest {
        let RawForm {
            id,
            session_id,
            title,
            fields,
            metadata,
        } = self;
        let metadata = metadata
            .and_then(|value| serde_json::from_value::<RawFormMetadata>(value).ok())
            .unwrap_or_default();
        let location = session_id == GLOBAL_ELICITATION_SESSION_ID && metadata.is_mcp_elicitation();
        let questions: Vec<QuestionInfo> = fields.into_iter().map(RawFormField::into_neutral).collect();
        // A secret field can never be collected on a shared card — the card is
        // a shared surface whether the request is session-backed or owned by a
        // directory (the Codex path's same rule, and ADR-0103's rationale), so
        // the whole request is uncollectable with the existing secret-input
        // reason and every surface offers only a decline.
        let uncollectable = questions
            .iter()
            .any(|field| field.secret)
            .then_some(UncollectableReason::SecretInput);
        if location {
            // The owner constructor owns the "no Session" invariant, so the
            // adapter cannot pair a Location owner with an id.
            return QuestionRequest::location(
                id,
                title,
                questions,
                metadata.server,
                metadata.message,
                uncollectable,
            );
        }
        QuestionRequest {
            id,
            session_id,
            title,
            questions,
            uncollectable,
            scope: crate::backend::types::RequestScope::Session,
            server: metadata.server,
            message: metadata.message,
            url: None,
            supports_cancel: false,
        }
    }
}

/// One `Form.Field` — V2's tagged union keyed by `type`. Only the fields cola
/// renders are decoded; unknown extra fields (formats, bounds, `when`) are
/// ignored, so a form with a shape this build does not know still lists.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(super) enum RawFormField {
    String {
        key: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        required: bool,
        #[serde(default)]
        custom: Option<bool>,
        #[serde(default)]
        options: Vec<RawFormOption>,
        /// The field's wire format (`email`, `uri`, …). A secret format
        /// (`password`) makes the whole form uncollectable.
        #[serde(default)]
        format: Option<String>,
    },
    Number {
        key: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        required: bool,
    },
    Integer {
        key: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        required: bool,
    },
    Boolean {
        key: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        required: bool,
    },
    Multiselect {
        key: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        required: bool,
        #[serde(default)]
        custom: Option<bool>,
        #[serde(default)]
        options: Vec<RawFormOption>,
    },
    External {
        key: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        description: Option<String>,
        url: String,
    },
}

impl RawFormField {
    pub(super) fn into_neutral(self) -> QuestionInfo {
        let field = |key: String,
                     title: Option<String>,
                     description: Option<String>,
                     kind: FormFieldKind,
                     options: Vec<RawFormOption>,
                     custom: Option<bool>,
                     required: bool| QuestionInfo {
            key,
            header: title.unwrap_or_default(),
            question: description.unwrap_or_default(),
            kind,
            options: options.into_iter().map(RawFormOption::into_neutral).collect(),
            custom,
            required,
            ..Default::default()
        };
        match self {
            RawFormField::String {
                key,
                title,
                description,
                required,
                custom,
                options,
                format,
            } => {
                let mut field = field(
                    key,
                    title,
                    description,
                    FormFieldKind::String,
                    options,
                    custom,
                    required,
                );
                // The MCP schema has no `password` format today; the guard
                // covers the shape the protocol permits (ADR-0103).
                field.secret = matches!(format.as_deref(), Some("password" | "secret"));
                field
            }
            RawFormField::Number {
                key,
                title,
                description,
                required,
            } => field(
                key,
                title,
                description,
                FormFieldKind::Number,
                Vec::new(),
                None,
                required,
            ),
            RawFormField::Integer {
                key,
                title,
                description,
                required,
            } => field(
                key,
                title,
                description,
                FormFieldKind::Integer,
                Vec::new(),
                None,
                required,
            ),
            RawFormField::Boolean {
                key,
                title,
                description,
                required,
            } => field(
                key,
                title,
                description,
                FormFieldKind::Boolean,
                Vec::new(),
                None,
                required,
            ),
            RawFormField::Multiselect {
                key,
                title,
                description,
                required,
                custom,
                options,
            } => field(
                key,
                title,
                description,
                FormFieldKind::Multiselect,
                options,
                custom,
                required,
            ),
            RawFormField::External {
                key,
                title,
                description,
                url,
            } => QuestionInfo {
                key,
                header: title.unwrap_or_default(),
                question: description.unwrap_or_default(),
                kind: FormFieldKind::External,
                options: Vec::new(),
                custom: None,
                required: false,
                url: Some(url),
                ..Default::default()
            },
        }
    }
}

/// One `Form.Option`: the submitted `value` and the display `label` differ.
#[derive(Debug, Deserialize)]
pub(super) struct RawFormOption {
    pub(super) value: String,
    pub(super) label: String,
    #[serde(default)]
    pub(super) description: Option<String>,
}

impl RawFormOption {
    pub(super) fn into_neutral(self) -> QuestionOption {
        QuestionOption {
            value: self.value,
            label: self.label,
            description: self.description.unwrap_or_default(),
        }
    }
}

/// `GET /api/session/{id}/message` — `{data: Session.Message.Info[], cursor}`.
///
/// Items stay raw [`Value`]s: the projected message is an eleven-arm tagged
/// union whose bodies differ per type, and the decode below must preserve
/// unknown arms verbatim (the V1 decoder's policy, for the same reason).
#[derive(Debug, Deserialize)]
pub(super) struct MessagesPage {
    #[serde(default)]
    pub(super) data: Vec<Value>,
    #[serde(default)]
    pub(super) cursor: PageCursor,
}

impl MessagesPage {
    /// The first assistant message in the page. A `type=assistant`-filtered
    /// one-message read makes this the newest assistant; the tolerant scan
    /// keeps the answer correct if a server ever ignores the filter (the first
    /// assistant present is still "the newest one present").
    pub(super) fn newest_assistant(&self) -> Option<&Value> {
        self.data
            .iter()
            .find(|message| message.get("type").and_then(Value::as_str) == Some("assistant"))
    }

    /// Whether the newest assistant message is scheduled for retry. The
    /// strategy requests `type=assistant&order=desc&limit=1`, so this is the
    /// latest assistant; the tolerant scan keeps the answer correct if a server
    /// ever ignores the filter (the first assistant is still "the newest one
    /// present"). An absent `retry` — including an explicit JSON null, which is
    /// how V2 serializes the cleared field — means no retry.
    pub(super) fn newest_assistant_retrying(&self) -> bool {
        self.newest_assistant()
            .and_then(|message| message.get("retry"))
            .is_some_and(|retry| !retry.is_null())
    }

    /// The evidence the newest assistant message carries about its run (#591,
    /// issue #464). A terminal `finish` TOGETHER WITH the message's completion
    /// stamp is terminal evidence — the server writes both in the same step-end
    /// update, so a terminal reason still missing its stamp is a read that
    /// cannot conclude; everything else (no assistant message, a non-terminal
    /// finish, a missing finish) is no evidence, never a guess. The finish
    /// decode is the transcript decode's own, so a spelled-out `"unknown"`
    /// stays terminal exactly as it does there.
    pub(super) fn newest_assistant_evidence(&self) -> ChildEvidence {
        let Some(message) = self.newest_assistant() else {
            return ChildEvidence::Unfinished;
        };
        let terminal = message
            .get("finish")
            .and_then(Value::as_str)
            .is_some_and(|reason| decode_finish_reason(Some(reason)).is_terminal());
        match (
            terminal,
            message.pointer("/time/completed").and_then(Value::as_i64),
        ) {
            (true, Some(completed_at)) => ChildEvidence::Terminal {
                completed_at,
                started_at: None,
            },
            _ => ChildEvidence::Unfinished,
        }
    }
}

/// Decode a session's projected messages — the `data` arrays a
/// `GET /api/session/{id}/message` read carries, in server order — into the
/// neutral [`SessionTranscript`].
///
/// The neutral model's completion contract is an assistant message's terminal
/// step finish, so each assistant message's `finish` becomes a
/// [`Part::StepFinish`]: on V2 the finish reason is a message field, not a
/// part. An explicit `"unknown"` is a spelled-out reason (the provider ended
/// the step without naming why) and stays terminal, unlike a missing reason —
/// the same distinction the neutral [`FinishReason::Unknown`] documents.
///
/// The read's interaction facts decode alongside the messages: a durable
/// `idle` marker becomes an [`Execution`], a `synthetic` message becomes a
/// [`Wake`], and the assistant tool parts that backgrounded a run become the
/// [`BackgroundTask`]s no Wake has retired yet. All three follow the read's own
/// order — the strategy requests `order=asc` and the decoder never re-sorts —
/// so the transcript's messages and facts stay consistent. All three are
/// V2-only shapes; the neutral fields stay empty on a generation that records
/// none.
pub(super) fn decode_messages(data: &[Value]) -> SessionTranscript {
    let executions: Vec<Execution> = data.iter().filter_map(decode_execution).collect();
    let wakes: Vec<Wake> = data.iter().filter_map(decode_wake).collect();
    let messages: Vec<TranscriptMessage> = data.iter().map(decode_message).collect();
    let background_tasks = decode_background_tasks(&messages, &wakes);
    let wakes_for_runs = wakes.clone();
    let mut transcript = SessionTranscript::new(messages)
        .with_executions(executions)
        .with_wakes(wakes)
        .with_background_tasks(background_tasks);
    // A Wake that retired the task also retired its run (one run, one ending):
    // the launch-derived run must not survive beside the Wake's completion.
    transcript.runs.retain(|run| {
        let task = crate::backend::BackgroundTask {
            tool: crate::backend::ToolIdentity {
                name: "subagent".to_string(),
                call_id: run.ending_key().to_string(),
            },
            shell_id: None,
            child_id: run.child_id.clone(),
            started_at: run.started_at,
            ..Default::default()
        };
        !wakes_for_runs.iter().any(|wake| wake.retires(&task))
    });
    transcript
}

/// Decode one durable `idle` marker into an Execution boundary. A marker
/// without a server time is still a boundary fact — the outcome is never
/// dropped — it just cannot be placed in time (`ended_ms` stays `None`).
fn decode_execution(message: &Value) -> Option<Execution> {
    if message.get("type").and_then(Value::as_str) != Some("idle") {
        return None;
    }
    Some(Execution {
        id: message_id(message),
        ended_ms: message.pointer("/time/created").and_then(Value::as_i64),
        outcome: decode_execution_outcome(message.get("outcome").and_then(Value::as_str)),
    })
}

/// How an Execution ended. A missing outcome never declares success: it is its
/// own arm, exactly like every other missing field the decoders tolerate.
fn decode_execution_outcome(outcome: Option<&str>) -> ExecutionOutcome {
    match outcome {
        Some("succeeded") => ExecutionOutcome::Succeeded,
        Some("failed") => ExecutionOutcome::Failed,
        Some("interrupted") => ExecutionOutcome::Interrupted,
        Some(other) => ExecutionOutcome::Other(other.to_string()),
        None => ExecutionOutcome::Unknown,
    }
}

/// Decode one `synthetic` message into a Wake. Its metadata carries the source
/// marker and the correlation keys (`shellID`/`jobID`/`childID`/`state`); a
/// continuation written without metadata is still a Wake, it just names no
/// source and retires nothing. The reported state prefers the notice's own tag
/// over `metadata.state`: OpenCode 2.3+ reports a subagent on every idle, and
/// the tag says `running` while the child still has background work, where the
/// metadata keeps the JOB's status (`completed`). A Wake without a server time
/// is still decoded — its keys retire their task, as durable evidence — it
/// just cannot be ordered (`created_ms` stays `None`).
fn decode_wake(message: &Value) -> Option<Wake> {
    if message.get("type").and_then(Value::as_str) != Some("synthetic") {
        return None;
    }
    let metadata = non_null(message.get("metadata"));
    let source = decode_wake_source(metadata);
    let state = super::notice::wake_state(message, &source).or_else(|| string_field(metadata, "state"));
    Some(Wake {
        id: message_id(message),
        created_ms: message.pointer("/time/created").and_then(Value::as_i64),
        label: super::notice::wake_label(message, &source),
        source,
        shell_id: string_field(metadata, "shellID"),
        job_id: string_field(metadata, "jobID"),
        child_id: string_field(metadata, "childID"),
        state,
    })
}

/// A Wake's source: the marker the backend wrote (`metadata.source`, or the
/// restart notice's `metadata.notice`). No marker is its own arm — never
/// guessed — and an unknown one stays verbatim.
fn decode_wake_source(metadata: Option<&Value>) -> WakeSource {
    let marker = metadata
        .and_then(|metadata| metadata.get("source").or_else(|| metadata.get("notice")))
        .and_then(Value::as_str);
    match marker {
        Some("shell") => WakeSource::Shell,
        Some("subagent") => WakeSource::Subagent,
        Some("restart") => WakeSource::Restart,
        Some("interrupt") => WakeSource::Interrupt,
        Some(other) => WakeSource::Other(other.to_string()),
        None => WakeSource::Unknown,
    }
}

/// The Background Tasks a read leaves live: every assistant tool part that
/// recorded a backgrounded run, minus the ones a Wake retired. Derived from
/// the read's own typed parts, through the same call-level fact the panel's 🌙
/// marker reads ([`ToolCall::background_launch`]), so the ledger and the
/// running call can never disagree. The predicate is the backend's own — the
/// exact derivation the official 2.0.x app uses
/// (`packages/app/src/session/requests/background.ts`): a `shell` or
/// `subagent` tool part whose call has completed (it returned the background
/// handle) while its metadata still says the run is `running`. The input's
/// `background: true` flag is deliberately NOT required: a foreground run the
/// user moved to the background (`POST /api/session/:sessionID/background` →
/// the shell tool's `jobs.block` returns `backgrounded` and it returns the
/// background handle) carries no request-time flag, and the app counts it.
/// A settled tool's metadata says `completed`, so it is not live.
fn decode_background_tasks(messages: &[TranscriptMessage], wakes: &[Wake]) -> Vec<BackgroundTask> {
    let mut tasks: Vec<BackgroundTask> = Vec::new();
    for message in messages {
        if message.role != MessageRole::Assistant {
            continue;
        }
        for part in &message.parts {
            let Part::Tool(call) = part else {
                continue;
            };
            let Some(task) = call.background_task() else {
                continue;
            };
            if wakes.iter().any(|wake| wake.retires(&task)) {
                continue;
            }
            // A resumed subagent (#552): a child session runs at most one run
            // at a time, so a later launch on the SAME child supersedes the
            // earlier one — the earlier launch is the run the resume replaced,
            // never a second live task. The read is oldest-first (V2 reads
            // `order=asc`), so the later launch wins; removing the earlier one
            // first keeps the survivor at its own (later) position in the
            // list. The replaced launch records no entry and no retirement:
            // the interrupted run has no completion to report, and the
            // child's eventual Wake renders exactly one completion entry.
            if let Some(child) = task.child_id.as_deref()
                && let Some(superseded) = tasks
                    .iter()
                    .position(|existing| existing.child_id.as_deref() == Some(child))
            {
                tasks.remove(superseded);
            }
            tasks.push(task);
        }
    }
    tasks
}

/// One `Job.Info` as the list serializes it. Every field but the identity is
/// optional: the union's base and per-kind fields arrive flat, and a shape
/// this build does not know still decodes what it names rather than failing
/// the whole read (ADR-0053's tolerant decoders).
#[derive(Debug, Deserialize)]
pub(super) struct RawJob {
    pub(super) id: String,
    pub(super) kind: String,
    #[serde(rename = "sessionID", default)]
    pub(super) session_id: Option<String>,
    #[serde(default)]
    pub(super) status: Option<String>,
    #[serde(default)]
    pub(super) title: Option<String>,
    #[serde(rename = "shellID", default)]
    pub(super) shell_id: Option<String>,
    #[serde(rename = "childSessionID", default)]
    pub(super) child_id: Option<String>,
    #[serde(default)]
    pub(super) command: Option<String>,
    #[serde(default)]
    pub(super) description: Option<String>,
    #[serde(default)]
    pub(super) path: Option<String>,
    #[serde(default)]
    pub(super) time: Option<RawJobTime>,
}

/// `Job.Time`: the `started` clock a ledger row reads. `completed` is not
/// decoded here — the list is read running-only, and a finished job's record
/// comes from its Wake, not from this read.
#[derive(Debug, Deserialize)]
pub(super) struct RawJobTime {
    #[serde(default)]
    pub(super) started: Option<i64>,
}

impl RawJob {
    fn into_neutral(self) -> BackgroundJob {
        BackgroundJob {
            id: self.id,
            kind: self.kind,
            session_id: self.session_id,
            // The read asked for running jobs; an entry that reports no status
            // carries no evidence against that filter, so it stays running.
            status: self.status.unwrap_or_else(|| "running".to_string()),
            title: non_empty(self.title),
            shell_id: non_empty(self.shell_id),
            child_id: non_empty(self.child_id),
            command: non_empty(self.command),
            description: non_empty(self.description),
            path: non_empty(self.path),
            started_at: self.time.and_then(|time| time.started),
        }
    }
}

/// One decoded job from the running list: the neutral facts `merge_job_tasks`
/// needs. Nothing here escapes the strategy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BackgroundJob {
    pub(super) id: String,
    pub(super) kind: String,
    pub(super) session_id: Option<String>,
    pub(super) status: String,
    pub(super) title: Option<String>,
    pub(super) shell_id: Option<String>,
    pub(super) child_id: Option<String>,
    pub(super) command: Option<String>,
    pub(super) description: Option<String>,
    pub(super) path: Option<String>,
    pub(super) started_at: Option<i64>,
}

/// Decode the `{data: Job.Info[]}` body of the experimental job list. `None`
/// when the read is NOT a verdict: the body is not that envelope at all (a
/// gateway's 200 error object, a `data` that is not an array), or ANY entry
/// fails to decode — a malformed entry could be a running job the caller must
/// not treat as gone, so the caller keeps the last successful rows instead.
/// An unknown `kind` with valid required fields still decodes and merges (the
/// kind word is opaque). An empty array is a real verdict.
pub(super) fn decode_job_list(body: &Value) -> Option<Vec<BackgroundJob>> {
    let entries = body.get("data").and_then(Value::as_array)?;
    let mut jobs = Vec::with_capacity(entries.len());
    for entry in entries {
        let raw: RawJob = serde_json::from_value(entry.clone()).ok()?;
        jobs.push(raw.into_neutral());
    }
    Some(jobs)
}

/// A string field that carries something: an absent field and a blank value
/// both read as "no label".
fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

/// Merge a read's running jobs into `transcript.background_tasks` (ADR-0118):
/// the transcript-derived rows keep their existing order, job rows append
/// sorted by `time.started` then id, and a job a task already names adds no
/// row — deduped on the job id against the task's call id / job id, `shellID`
/// against its shell id, and `childSessionID` against its child id. A Wake in
/// the same read retires a job like any Background Task (its id is the task's
/// call id, which [`Wake::retires`] already matches). A deduped tool task
/// carries the job id too ([`BackgroundTask::job_id`]), so a Wake that names
/// only the job retires that row as well — its launch metadata never flips, so
/// nothing else would end it. `session_id` is the session whose card reads
/// these rows: a job owned by any other session is a **Child Job** and carries
/// its owning subagent row's label when one is present, and stays marked as
/// one (`child_job`) even when no row names it.
///
/// Child Job owner labels are resolved AFTER the whole list is folded
/// ([`resolve_owner_labels`]), so an owner job row that appears later in the
/// response (or sorts after the child) is still found.
///
/// Returns the task built for every running job, post-Wake and PRE-dedupe, in
/// the same start-then-id order the appended rows use: the failed-read cache
/// must keep a job even when a tool-part task outranks it in this read. The
/// tool-part marker never flips, so the launch part can leave a later read
/// (compaction, the ascending page cap); the job list is then the run's only
/// representation, and a failed read must re-attach it rather than settle a
/// live job.
pub(super) fn merge_job_tasks(
    transcript: &mut SessionTranscript,
    session_id: &str,
    jobs: &[BackgroundJob],
) -> Vec<BackgroundTask> {
    // The sessions that own a running job: a child listed here is provably
    // working even when its session reads idle (issue #599). The whole list
    // (before any Wake filtering) is the liveness fact; the rows below are the
    // ledger's.
    transcript.busy_sessions = jobs
        .iter()
        .filter(|job| job.status == "running")
        .filter_map(|job| job.session_id.clone())
        .collect();
    let mut tasks = std::mem::take(&mut transcript.background_tasks);
    // The transcript-derived rows keep their order at the front; job rows
    // append after them. A Wake can remove an original row (the deduped tool
    // task below), so the boundary is tracked, not assumed.
    let mut originals = tasks.len();
    let mut built: Vec<BackgroundTask> = Vec::new();
    for job in jobs.iter().filter(|job| job.status == "running") {
        let task = job.task(transcript, session_id);
        let retired = transcript.wakes.iter().any(|wake| wake.retires(&task));
        match fold_job_task(&mut tasks, &task, retired) {
            JobFold::Removed { index } => {
                if index < originals {
                    originals -= 1;
                }
            }
            // A deduped job is cached too (the tool-part launch can leave a
            // later read); a retired one is not.
            JobFold::Matched | JobFold::Appended => built.push(task),
            JobFold::Retired => {}
        }
    }
    sort_job_rows(&mut tasks[originals..]);
    sort_job_rows(&mut built);
    // The owner of a Child Job may be a job row that the list placed later or
    // that sorted after it, so resolve the marker only once every row is in.
    resolve_owner_labels(jobs, &mut tasks, &mut built);
    transcript.background_tasks = tasks;
    built
}

/// Resolve every Child Job's owner label once the WHOLE read is known
/// (ADR-0118): the owner may be another job-sourced row that appears later in
/// the list or sorts after the child, so a mid-loop lookup would miss it.
/// `jobs` supplies each job id's owner session; the candidates are the final
/// row set and the cache set (a transcript-derived tool task or a job row both
/// count). A child no row names keeps `None` — the render's `↳ 子会话`
/// fallback.
fn resolve_owner_labels(jobs: &[BackgroundJob], rows: &mut [BackgroundTask], cached: &mut [BackgroundTask]) {
    let mut owner_sessions: HashMap<&str, &str> = HashMap::new();
    for job in jobs.iter().filter(|job| job.status == "running") {
        if let Some(session) = job.session_id.as_deref() {
            owner_sessions.insert(job.id.as_str(), session);
        }
    }
    let mut labels: HashMap<String, String> = HashMap::new();
    for row in rows.iter().chain(cached.iter()) {
        if let (Some(child), Some(label)) = (row.child_id.as_deref(), row.label.as_deref()) {
            labels
                .entry(child.to_string())
                .or_insert_with(|| label.to_string());
        }
    }
    for row in rows.iter_mut().chain(cached.iter_mut()) {
        if !row.is_job_sourced() || !row.child_job {
            continue;
        }
        row.owner_label = owner_sessions
            .get(row.tool.call_id.as_str())
            .and_then(|session| labels.get(*session))
            .cloned();
    }
}

/// How one job row folded into a read's task list.
enum JobFold {
    /// An existing task already named the run: it keeps its identity/kind and
    /// only has the job id associated (the tool-part derivation wins).
    Matched,
    /// An existing task named the run and this read's Wake retired the job:
    /// the task left the list at this index.
    Removed { index: usize },
    /// No task named the run; the job row itself was appended.
    Appended,
    /// No task named the run and this read's Wake retired the job.
    Retired,
}

/// Fold one job row into `tasks` (ADR-0118) — the ONE rule the success merge
/// and the failed-read render share, so the two paths cannot drift.
///
/// The tool-part derivation wins: a matching task keeps its call identity, type
/// word and label, and only gets the job id associated, so a Wake naming only
/// the job retires that row too. When `retired`, the matching task is removed
/// instead — its launch metadata never flips, so nothing else would end it. A
/// job no task names is appended unless this read's Wake retired it.
fn fold_job_task(tasks: &mut Vec<BackgroundTask>, job_task: &BackgroundTask, retired: bool) -> JobFold {
    if let Some(index) = tasks.iter().position(|current| same_run(current, job_task)) {
        if retired {
            tasks.remove(index);
            return JobFold::Removed { index };
        }
        if !tasks[index].is_job_sourced() && tasks[index].job_id.is_none() {
            tasks[index].job_id = job_task.job_id.clone();
        }
        return JobFold::Matched;
    }
    if retired {
        return JobFold::Retired;
    }
    tasks.push(job_task.clone());
    JobFold::Appended
}

/// Render the given current job rows onto `transcript` (ADR-0118): drop this
/// read's own job-sourced rows, then fold every row — association with a
/// freshly decoded tool task, removal when this read's Wake retires it, append
/// when no task names it.
///
/// The caller supplies rows it read under its OWN cache lock, and this function
/// must run inside that acquisition: no await and no second lock read, so a
/// newer verdict can neither slip between the read and the transcript nor be
/// overwritten by this read's stale clone.
pub(super) fn render_job_rows(transcript: &mut SessionTranscript, rows: &[BackgroundTask]) {
    let retired: Vec<bool> = rows
        .iter()
        .map(|task| transcript.wakes.iter().any(|wake| wake.retires(task)))
        .collect();
    let mut tasks = std::mem::take(&mut transcript.background_tasks);
    tasks.retain(|task| !task.is_job_sourced());
    for (task, retired) in rows.iter().zip(retired) {
        let _ = fold_job_task(&mut tasks, task, retired);
    }
    transcript.background_tasks = tasks;
}

/// Whether `task` already names the run `job_task` came from — identity, never
/// order. The tool-part derivation wins because every existing task is
/// compared before a job row is appended.
fn same_run(task: &BackgroundTask, job_task: &BackgroundTask) -> bool {
    let named = |id: &str| task.tool.call_id == id || task.job_id.as_deref() == Some(id);
    job_task.job_id.as_deref().is_some_and(named)
        || (job_task.shell_id.is_some() && job_task.shell_id == task.shell_id)
        || (job_task.child_id.is_some() && job_task.child_id == task.child_id)
}

/// Job rows sort by start time then id, so they never trade places between
/// reads. A job with no start cannot be placed and sorts after the dated ones.
fn sort_job_rows(tasks: &mut [BackgroundTask]) {
    tasks.sort_by(|a, b| {
        a.started_at
            .unwrap_or(i64::MAX)
            .cmp(&b.started_at.unwrap_or(i64::MAX))
            .then_with(|| a.tool.call_id.cmp(&b.tool.call_id))
    });
}

impl BackgroundJob {
    /// This job as a neutral Background Task: the job id is its call identity
    /// (so a Wake naming the job retires it), the kind is its type word, and
    /// its label comes from the read's own facts. A job any other session owns
    /// is marked as a **Child Job** (ADR-0118), so a row whose owner no longer
    /// names it still renders the neutral `↳` marker; its owner label is
    /// resolved in a second pass once the whole read is merged.
    fn task(&self, transcript: &SessionTranscript, session_id: &str) -> BackgroundTask {
        BackgroundTask {
            tool: ToolIdentity {
                name: self.kind.clone(),
                call_id: self.id.clone(),
            },
            shell_id: self.shell_id.clone(),
            child_id: self.child_id.clone(),
            started_at: self.started_at,
            job_id: Some(self.id.clone()),
            job_sourced: true,
            label: self.label(transcript),
            // Resolved once the whole read is merged (a later job row or a
            // sorted-after owner must be found too).
            owner_label: None,
            child_job: self.session_id.as_deref() != Some(session_id),
        }
    }

    /// The kind's own label (ADR-0118): a Code Mode script's first non-empty
    /// line from the launching `execute` part, else the job's title, else its
    /// id; an image/video's path; a shell job's command; a subagent job's
    /// description.
    fn label(&self, transcript: &SessionTranscript) -> Option<String> {
        match self.kind.as_str() {
            "codemode" => self
                .launch_label(transcript)
                .or_else(|| self.title.clone())
                .or_else(|| Some(self.id.clone())),
            "image" | "video" => self.path.clone(),
            "shell" => self.command.clone(),
            "subagent" => self.description.clone(),
            // A kind this build does not model still names its own work, when
            // the payload carries one of the generic fields.
            _ => self
                .title
                .clone()
                .or_else(|| self.path.clone())
                .or_else(|| self.command.clone())
                .or_else(|| self.description.clone()),
        }
    }

    /// The label the `execute` / `generate_image` / `generate_video` part that
    /// launched this job records — the part joins it through
    /// `metadata.jobID`, the same key the job's completion entry joins on, so
    /// the live row and the entry cannot name one run two ways.
    fn launch_label(&self, transcript: &SessionTranscript) -> Option<String> {
        transcript
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .find_map(|part| match part {
                Part::Tool(call) if call.job_launch_id() == Some(self.id.as_str()) => call.job_launch_label(),
                _ => None,
            })
    }
}

impl ToolCall {
    /// One backgrounded run as its typed tool call recorded it. The part's name
    /// decides which identity the task carries: a `shell` reports its shell id,
    /// a `subagent` the child session it runs in — the names and metadata keys
    /// of OpenCode 2.0.x's own plugins (`packages/core/src/tool/plugin/{shell,
    /// subagent}.ts`). OpenCode 1's `task` tool is a different generation: its
    /// foreground parts do appear in shared-store reads, but they carry no
    /// background marker and their completions never produce a V2 Wake, so they
    /// are never a Background Task here.
    ///
    /// One derivation, so the read's live-task list and a retiring Wake's
    /// completion entry (which joins its launch back through this shape and
    /// [`Wake::retires`]) can never disagree.
    pub(crate) fn background_task(&self) -> Option<BackgroundTask> {
        let (shell_id, child_id) = match self.background_launch()? {
            BackgroundLaunch::Shell { shell_id } => (shell_id, None),
            BackgroundLaunch::Subagent { child_id } => (None, child_id),
        };
        // Upstream 2.4 keys a backgrounded shell's job by its `shellID` and a
        // subagent's by its `childSessionID` (`jobs.start({ id })`), so the
        // tool task carries that alias from decode time: a Wake naming only
        // the JOB id then retires this task on the very next read, before any
        // job list could associate it. The row stays a tool task —
        // `job_sourced` is false and its call identity is unchanged.
        let job_id = match self.identity.name.as_str() {
            "shell" => shell_id.clone(),
            "subagent" => child_id.clone(),
            _ => None,
        };
        // The launch's own neutral label: a shell's command, a subagent's
        // description. It is also the label a Child Job renders as its owner.
        let label = match self.identity.name.as_str() {
            "shell" => non_empty(string_field(self.input.as_ref(), "command")),
            "subagent" => non_empty(string_field(self.input.as_ref(), "description")),
            _ => None,
        };
        Some(BackgroundTask {
            tool: self.identity.clone(),
            shell_id,
            child_id,
            started_at: self.started_at,
            job_id,
            job_sourced: false,
            label,
            owner_label: None,
            child_job: false,
        })
    }

    /// The background job this call handed its work to (ADR-0118): the
    /// `jobID` a settled `execute`, `generate_image` or `generate_video` part
    /// records when its run moves to a job. The key lives here, where the
    /// generation's payload knowledge does; the bridge joins a job completion
    /// Wake back to its launch by it. `None` for a call that started no job.
    pub(crate) fn job_launch_id(&self) -> Option<&str> {
        self.metadata
            .as_ref()
            .and_then(|metadata| metadata.get("jobID"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    }

    /// The label a job-launching part records for its run (ADR-0118): a Code
    /// Mode script's first non-empty line (`input.code`), or the path an image
    /// or video generation saves to (`metadata.path`). `None` when the part
    /// names none — the entry renders bare rather than inventing one.
    pub(crate) fn job_launch_label(&self) -> Option<String> {
        let code_line = self
            .input
            .as_ref()
            .and_then(|input| input.get("code"))
            .and_then(Value::as_str)
            .and_then(first_code_line);
        code_line.or_else(|| non_empty(string_field(self.metadata.as_ref(), "path")))
    }

    /// The background run this call left behind, if it moved its run to the
    /// background (ADR-0059/0060). This is V2's own marker, read here where the
    /// generation's payload knowledge lives: a `shell`/`subagent` call that
    /// SETTLED — it returned the background handle, so its status is
    /// [`ToolStatus::Completed`] — while its recorded metadata still says the
    /// run is `running`. Those three facts are the backend's own predicate
    /// (the official 2.0.x app derives its live background tasks from exactly
    /// them), and they are durable: the metadata never flips when the run
    /// retires, so this stays true for the call's whole life. `None` for every
    /// foreground call and every generation that records no such marker (V1
    /// has no `shell`/`subagent` tools and no recorded run status).
    pub(crate) fn background_launch(&self) -> Option<BackgroundLaunch> {
        if self.status != ToolStatus::Completed {
            return None;
        }
        let metadata = self.metadata.as_ref();
        if string_field(metadata, "status").as_deref() != Some("running") {
            return None;
        }
        match self.identity.name.as_str() {
            "shell" => Some(BackgroundLaunch::Shell {
                shell_id: string_field(metadata, "shellID"),
            }),
            "subagent" => Some(BackgroundLaunch::Subagent {
                child_id: string_field(metadata, "sessionID"),
            }),
            _ => None,
        }
    }
}

/// Decode one projected message. Its identity, role, server time and recorded
/// failure are the neutral facts; the body depends on the message type.
fn decode_message(message: &Value) -> TranscriptMessage {
    let kind = message.get("type").and_then(Value::as_str);
    let (role, parts) = decode_body(kind, message);
    TranscriptMessage {
        id: message_id(message),
        role,
        time: decode_time(message),
        model: decode_model(message.get("model")),
        tokens: decode_tokens(message.get("tokens")),
        error: message.get("error").and_then(decode_message_error),
        parts,
    }
}

/// A message's identity: the server's own id, or empty when the payload lost
/// it — the tolerant read every message-level fact shares.
fn message_id(message: &Value) -> MessageId {
    MessageId::new(
        message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    )
}

/// The neutral server time. A message without a numeric `time.created` cannot
/// be ordered or anchored and reads as timeless — never as epoch 0.
fn decode_time(message: &Value) -> Option<MessageTime> {
    let created = message.pointer("/time/created").and_then(Value::as_i64)?;
    Some(MessageTime {
        created,
        // `streamed` (the provider body ended, tools may still settle) is not a
        // completion stamp: a message without `completed` is still in flight.
        completed: message.pointer("/time/completed").and_then(Value::as_i64),
    })
}

/// The model that produced an assistant message (`Model.Ref`), when named. The
/// variant is normalized through [`real_variant`] so the reserved `"default"`
/// sentinel never reads as a real thinking level (ADR-0020).
fn decode_model(model: Option<&Value>) -> Option<ModelIdentity> {
    let model = model?;
    let model_id = model.get("id").and_then(Value::as_str)?;
    Some(ModelIdentity {
        provider_id: model
            .get("providerID")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        model_id: model_id.to_string(),
        variant: real_variant(model.get("variant").and_then(Value::as_str).map(str::to_string)),
    })
}

/// The model ref one projected message names, decoded to the neutral
/// variant-carrying [`ModelInfo`] the effective-model ladder speaks. Shares
/// [`decode_model`] with the transcript decode, so the two cannot drift.
pub(super) fn decode_message_model(message: &Value) -> Option<ModelInfo> {
    decode_model(message.get("model")).map(|model| ModelInfo {
        id: model.model_id,
        provider_id: model.provider_id,
        variant: model.variant,
    })
}

/// The token usage an assistant message reports. V2 carries no `total`, so the
/// neutral total is the server's own sum — `input + output + reasoning +
/// cache.read + cache.write` (`TokenUsage.total()` upstream) — which is what
/// the footer's context figure reads.
fn decode_tokens(tokens: Option<&Value>) -> Option<TokenUsage> {
    let tokens = tokens?;
    let read = |field: &str| tokens.get(field).and_then(Value::as_i64).unwrap_or(0);
    let cache_read = tokens.pointer("/cache/read").and_then(Value::as_i64).unwrap_or(0);
    let cache_write = tokens
        .pointer("/cache/write")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let input = read("input");
    let output = read("output");
    let reasoning = read("reasoning");
    Some(TokenUsage {
        input,
        output,
        total: input + output + reasoning + cache_read + cache_write,
        cache_read,
        cache_write,
        ..Default::default()
    })
}

/// Decode a message body into its neutral role and parts. Conversation is only
/// ever user/assistant; the message types that are neither (system, synthetic,
/// skill, shell, idle, the switch markers) stay out of the conversation
/// projections by role, and unknown kinds keep their raw payload so a newer
/// server never breaks the read. A `compaction` is the one non-conversation
/// kind this build models: it decodes to the typed [`Part::Compaction`] while
/// keeping its verbatim kind as its role, exactly as `synthetic` and `skill`
/// keep theirs — so no language-model role gains a member, and a compaction can
/// never become a Turn anchor.
fn decode_body(kind: Option<&str>, message: &Value) -> (MessageRole, Vec<Part>) {
    match kind {
        Some("user") => (MessageRole::User, decode_user_parts(message)),
        Some("assistant") => (MessageRole::Assistant, decode_assistant_parts(message)),
        Some("system") => (MessageRole::System, decode_text_body(message)),
        // A synthetic/system-style message is not a User: it must never become
        // a Turn anchor. The verbatim type keeps it distinguishable.
        Some("synthetic") => (
            MessageRole::Other("synthetic".to_string()),
            decode_text_body(message),
        ),
        Some("skill") => (MessageRole::Other("skill".to_string()), decode_text_body(message)),
        Some("compaction") => (
            MessageRole::Other("compaction".to_string()),
            vec![Part::Compaction(decode_compaction(message))],
        ),
        Some(other) => (
            MessageRole::Other(other.to_string()),
            vec![raw_message_part(other, message)],
        ),
        None => (MessageRole::Unknown, vec![raw_message_part("", message)]),
    }
}

/// A V2 `compaction` message as the neutral fact (ADR-0082): its own `status`
/// (absent reads as completed — V1's shape, which has no such field), `reason`,
/// `summary` and `recent`, the usage of its own request, and the failure's
/// error. A payload missing a field never fails the read: a missing or unknown
/// status and reason degrade to the values that render safely, and a compaction
/// is never dropped.
fn decode_compaction(message: &Value) -> Compaction {
    Compaction {
        // `completed`, an unknown status, and no status at all (V1's shape, which
        // has no such field) all read as the value that renders safely.
        status: match message.get("status").and_then(Value::as_str) {
            Some("running") => CompactionStatus::Running,
            Some("failed") => CompactionStatus::Failed,
            _ => CompactionStatus::Completed,
        },
        // Likewise: `auto`, an unknown reason, and no reason at all.
        reason: match message.get("reason").and_then(Value::as_str) {
            Some("manual") => CompactionReason::Manual,
            _ => CompactionReason::Auto,
        },
        summary: message
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        usage: decode_tokens(message.get("tokens")),
        error: message.get("error").and_then(decode_error),
        recent: message
            .get("recent")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    }
}

/// A user message's parts: its `text` (a malformed one stays raw, like V1's
/// decoder) followed by one part per `files` attachment — the typed
/// [`FileContent`] when the attachment inlines its bytes, its raw payload when
/// it does not.
fn decode_user_parts(message: &Value) -> Vec<Part> {
    let mut parts = Vec::new();
    match message.get("text") {
        Some(Value::String(text)) => parts.push(Part::Text(TextPart {
            text: text.clone(),
            started_at: None,
        })),
        Some(other) => parts.push(Part::Other(OtherPart {
            kind: "text".to_string(),
            raw: other.clone(),
        })),
        None => {}
    }
    if let Some(files) = message.get("files").and_then(Value::as_array) {
        for file in files {
            parts.push(match decode_attachment(file) {
                Some(content) => Part::File(content),
                None => Part::Other(OtherPart {
                    kind: "file".to_string(),
                    raw: file.clone(),
                }),
            });
        }
    }
    parts
}

/// A user message's `files` entry as a File Content. V2 persists a prompt
/// attachment as `{data: <base64>, mime, source, name?}` — the prompt's inline
/// `data:` URI materialized into a bare base64 `data` beside its mime (its
/// `source.uri` is provenance, not the payload) — while a prompt-input shaped
/// `{uri}` entry is read directly.
fn decode_attachment(file: &Value) -> Option<FileContent> {
    let mime = non_null(file.get("mime")).and_then(Value::as_str);
    let name = non_null(file.get("name")).and_then(Value::as_str);
    match non_null(file.get("data")).and_then(Value::as_str) {
        Some(data) => {
            let mime = mime.unwrap_or(DEFAULT_FILE_MIME);
            FileContent::decode(&format!("data:{mime};base64,{data}"), Some(mime), name)
        }
        None => FileContent::decode(non_null(file.get("uri")).and_then(Value::as_str)?, mime, name),
    }
}

/// An assistant message's parts: its `content[]` in order, then the message's
/// step completion as a [`Part::StepFinish`] (absent while in flight).
fn decode_assistant_parts(message: &Value) -> Vec<Part> {
    let mut parts = decode_content(message.get("content"));
    if let Some(reason) = message.get("finish").and_then(Value::as_str) {
        parts.push(Part::StepFinish(StepFinish {
            reason: decode_finish_reason(Some(reason)),
        }));
    }
    parts
}

/// A message whose conversational body is a plain `text` field (system,
/// synthetic, skill): the guarded text arm, or nothing when it carries none.
fn decode_text_body(message: &Value) -> Vec<Part> {
    match message.get("text") {
        Some(Value::String(text)) => vec![Part::Text(TextPart {
            text: text.clone(),
            started_at: None,
        })],
        Some(other) => vec![Part::Other(OtherPart {
            kind: "text".to_string(),
            raw: other.clone(),
        })],
        None => Vec::new(),
    }
}

/// A message kind this build does not model, kept raw as one part so the
/// payload survives for later slices.
fn raw_message_part(kind: &str, message: &Value) -> Part {
    Part::Other(OtherPart {
        kind: kind.to_string(),
        raw: message.clone(),
    })
}

/// Decode an assistant's `content[]`.
fn decode_content(content: Option<&Value>) -> Vec<Part> {
    content
        .and_then(Value::as_array)
        .map(|items| items.iter().map(decode_content_item).collect())
        .unwrap_or_default()
}

/// One content item: text, reasoning, or a tool call. A text item whose `text`
/// is not a string is malformed and stays raw (V1's arm, so a valid+malformed
/// pair never joins an extra line); reasoning has no id anywhere, so the
/// decoded order is the whole identity, and dedup stays content-based in the
/// renderer (AGENTS.md pitfall `wire-shapes`).
fn decode_content_item(item: &Value) -> Part {
    match item.get("type").and_then(Value::as_str) {
        Some("text") => match item.get("text").and_then(Value::as_str) {
            Some(text) => Part::Text(TextPart {
                text: text.to_string(),
                started_at: None,
            }),
            None => Part::Other(OtherPart {
                kind: "text".to_string(),
                raw: item.clone(),
            }),
        },
        Some("reasoning") => Part::Reasoning(ReasoningPart {
            text: item
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            started_at: item.pointer("/time/created").and_then(Value::as_i64),
        }),
        Some("tool") => Part::Tool(decode_tool(item)),
        Some(other) => Part::Other(OtherPart {
            kind: other.to_string(),
            raw: item.clone(),
        }),
        None => Part::Other(OtherPart {
            kind: String::new(),
            raw: item.clone(),
        }),
    }
}

/// One assistant `tool` content item. `id` is the tool call's own id (the only
/// content identity that exists), and the item carries the call's timing;
/// `state` carries status/input/metadata/content.
fn decode_tool(item: &Value) -> ToolCall {
    let state = non_null(item.get("state"));
    let identity = decode_tool_identity(item.get("name"), item.get("id"));
    let status = decode_tool_status(state.and_then(|state| state.get("status")));
    // The raw structured input (a string while `streaming`: the arguments are
    // still arriving, so there is nothing structured to read yet).
    let input = state.and_then(|state| non_null(state.get("input"))).cloned();
    let metadata = state.and_then(|state| non_null(state.get("metadata"))).cloned();
    // V2's `ToolState` carries no human title, so the neutral title stays
    // `None`. `ToolCall::declared` attaches the same shared semantics V1 uses,
    // so a shared id cannot drift between the generations (ADR-0105).
    ToolCall::declared(
        identity,
        None,
        status.clone(),
        item.pointer("/time/created").and_then(Value::as_i64),
        ToolPayloads::new(input, metadata),
        decode_tool_output(state),
    )
}

/// Decode one tool item into its neutral call — the cross-adapter conformance
/// test's entry point, so the suite drives this generation's real decoder.
#[cfg(test)]
pub(crate) fn decode_tool_item(item: &Value) -> ToolCall {
    decode_tool(item)
}

/// A tool's identity: its built-in name — the historical `"tool"` fallback
/// when the payload lost it — and the call's id, falling back to the name so a
/// call without one still folds onto a single panel.
fn decode_tool_identity(name: Option<&Value>, call_id: Option<&Value>) -> ToolIdentity {
    let name = name.and_then(Value::as_str).unwrap_or("tool").to_string();
    let call_id = call_id
        .and_then(Value::as_str)
        .unwrap_or(name.as_str())
        .to_string();
    ToolIdentity { name, call_id }
}

/// A tool lifecycle status. `streaming` (the model is still sending the call's
/// arguments) maps onto the neutral pending arm: the call has not executed yet.
/// Anything else keeps its spelling; a missing one is its own arm.
fn decode_tool_status(status: Option<&Value>) -> ToolStatus {
    match status.and_then(Value::as_str) {
        Some("streaming") => ToolStatus::Pending,
        Some("pending") => ToolStatus::Pending,
        Some("running") => ToolStatus::Running,
        Some("completed") => ToolStatus::Completed,
        Some("error") => ToolStatus::Error,
        Some(other) => ToolStatus::Other(other.to_string()),
        None => ToolStatus::Unknown,
    }
}

/// Why a step finished. V2 spells the reason out (its `unknown` literal is a
/// reported reason, so it stays terminal); a missing one never declares
/// completion.
fn decode_finish_reason(reason: Option<&str>) -> FinishReason {
    match reason {
        Some("tool-calls") => FinishReason::ToolCalls,
        Some("stop") => FinishReason::Stop,
        Some("length") => FinishReason::Length,
        Some("content-filter") => FinishReason::ContentFilter,
        Some("error") => FinishReason::Error,
        Some(other) => FinishReason::Other(other.to_string()),
        None => FinishReason::Unknown,
    }
}

/// Decode a tool state's output side: its `content` blocks and the failure
/// message. Text blocks carry their text verbatim; any other block stays raw
/// (ADR-0042's per-tool presentation reads [`ToolOutput::blocks`]). A decoded
/// failure's message lives apart, exactly as V1's does, so the panel appends
/// its `❌ …` line once. V2 has no `metadata.output` fallback rung: the state's
/// `content` is the output source.
fn decode_tool_output(state: Option<&Value>) -> ToolOutput {
    let Some(state) = state else {
        return ToolOutput::default();
    };
    let mut blocks = Vec::new();
    let content = non_null(state.get("content"));
    if let Some(items) = content.and_then(Value::as_array) {
        for item in items {
            match item.get("text").and_then(Value::as_str) {
                Some(text) if item.get("type").and_then(Value::as_str) == Some("text") => {
                    blocks.push(ContentBlock::Text(text.to_string()));
                }
                _ => blocks.push(content_block(item)),
            }
        }
    }
    ToolOutput {
        // The output payload the state actually carries; an empty content array
        // is the server saying "no output".
        raw: content.filter(|value| has_payload(value)).cloned(),
        blocks,
        error: state.get("error").and_then(decode_error),
    }
}

/// One non-text tool-output content item: the typed File Content when it
/// inlines its payload — the `file` block `read` returns for an image or PDF,
/// the same shape an MCP resource part carries — and the raw item otherwise, so
/// a `file://`/`https://` reference is preserved rather than decoded.
///
/// Deliberately a V2-local copy of the block V1's decoder carries, not a
/// shared helper: each generation's decoder owns its own payload field names
/// (ADR-0055), the same split `non_null`/`has_payload` already keep.
fn content_block(item: &Value) -> ContentBlock {
    if item.get("type").and_then(Value::as_str) == Some("file")
        && let Some(uri) = non_null(item.get("uri")).and_then(Value::as_str)
        && let Some(content) = FileContent::decode(
            uri,
            non_null(item.get("mime")).and_then(Value::as_str),
            non_null(item.get("name")).and_then(Value::as_str),
        )
    {
        return ContentBlock::File(content);
    }
    ContentBlock::Other(item.clone())
}

/// Normalize a failure payload: a plain string message or an object carrying
/// `message` (V2 serializes `SessionError.Error` as `{type, message, status?}`).
fn decode_error(error: &Value) -> Option<String> {
    match error {
        Value::String(message) => Some(message.clone()),
        Value::Object(fields) => fields.get("message").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

/// Normalize an assistant message's recorded failure to the neutral
/// [`MessageError`] (ADR-0120): V2's `SessionError.Error` is `{type, message}`,
/// so the `type` classifies the kind and is carried verbatim (`provider.auth`,
/// `provider.rate-limit`, …) for the provider-copy follow-up.
fn decode_message_error(error: &Value) -> Option<MessageError> {
    match error {
        // A bare string is a loose, type-less shape: an unclassified failure.
        Value::String(message) => Some(MessageError::unclassified(message.clone())),
        Value::Object(fields) => Some(MessageError::new(
            MessageErrorKind::of_type(fields.get("type").and_then(Value::as_str)),
            fields.get("message").and_then(Value::as_str)?,
        )),
        _ => None,
    }
}

/// A JSON field that was actually reported: absent and explicit `null` both
/// read as "not there".
fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

/// One string field of a JSON object, when the payload carries it as a string.
/// The one read every metadata key (`shellID`, `sessionID`, a Wake's keys)
/// goes through, so their tolerance cannot drift.
pub(super) fn string_field(value: Option<&Value>, field: &str) -> Option<String> {
    value
        .and_then(|value| value.get(field))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// The first non-empty, trimmed line of a Code Mode program — the label a
/// `codemode` job and its completion entry show. `None` when every line is
/// blank.
fn first_code_line(code: &str) -> Option<String> {
    code.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// Whether a payload field carries anything: an empty array or object is the
/// server saying "no output", not an output.
fn has_payload(value: &Value) -> bool {
    match value {
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_session_info_maps_location_parent_and_model_onto_the_neutral_dtos() {
        // A real `session.list`/`session.get` entry: directory in
        // `location.directory` (not V1's top-level field), `parentID`
        // camelCase, `model` a `Model.Ref`.
        let raw: RawSessionInfo = serde_json::from_value(serde_json::json!({
            "id": "ses_child",
            "parentID": "ses_parent",
            "projectID": "proj_x",
            "title": "子会话",
            "agent": "build",
            "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go"},
            "location": {"directory": "/work/cola"},
            "time": {"created": 1, "updated": 2},
            "cost": 0.0,
        }))
        .unwrap();

        let list = raw.into_list_info();
        assert_eq!(list.id, "ses_child");
        assert_eq!(list.title, "子会话");
        assert_eq!(list.directory, "/work/cola");
        assert_eq!(list.parent_id.as_deref(), Some("ses_parent"));
        assert!(list.is_child());
        assert_eq!(list.model.as_ref().unwrap()["providerID"], "opencode-go");

        let raw: RawSessionInfo = serde_json::from_value(serde_json::json!({
            "id": "ses_child",
            "parentID": "ses_parent",
            "title": "子会话",
            "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go"},
            "location": {"directory": "/work/cola"},
        }))
        .unwrap();
        let info = raw.into_session_info().unwrap();
        assert_eq!(info.parent_id.as_deref(), Some("ses_parent"));
        assert_eq!(info.directory, "/work/cola");
        let model = info.model.expect("the model must survive the envelope");
        assert_eq!(model.provider_id, "opencode-go");
        assert_eq!(model.id, "deepseek-v4-flash");

        let raw: RawSessionInfo = serde_json::from_value(serde_json::json!({
            "id": "ses_default_variant",
            "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go", "variant": "default"},
        }))
        .unwrap();
        assert!(
            raw.into_session_info().unwrap().model.unwrap().variant.is_none(),
            "V2's reserved `default` sentinel is never a real variant"
        );
    }

    /// A missing title/location reads empty, like every tolerant session row;
    /// a malformed model is a loud decode error, never a silently dropped
    /// field.
    #[test]
    fn raw_session_info_tolerates_missing_optionals_but_not_a_malformed_model() {
        let raw: RawSessionInfo = serde_json::from_value(serde_json::json!({"id": "ses_root"})).unwrap();
        let info = raw.into_session_info().unwrap();
        assert_eq!(info.directory, "");
        let raw: RawSessionInfo = serde_json::from_value(serde_json::json!({"id": "ses_root"})).unwrap();
        let list = raw.into_list_info();
        assert_eq!(list.title, "");
        assert_eq!(list.directory, "");
        assert!(list.parent_id.is_none());

        let raw: RawSessionInfo = serde_json::from_value(serde_json::json!({
            "id": "ses_root",
            "model": {"id": "only-an-id"},
        }))
        .unwrap();
        assert!(raw.into_session_info().is_err());
    }

    #[test]
    fn active_state_distinguishes_running_unknown_and_absent() {
        let active: ActiveSessions =
            serde_json::from_value(serde_json::json!({"data": {"ses_run": {"type": "running"}}})).unwrap();
        assert_eq!(active.state("ses_run"), Some(true));
        assert_eq!(active.state("ses_gone"), None);

        let odd: ActiveSessions =
            serde_json::from_value(serde_json::json!({"data": {"ses_odd": {"type": "zombie"}}})).unwrap();
        assert_eq!(
            odd.state("ses_odd"),
            Some(false),
            "unknown is never guessed as running"
        );
    }

    #[test]
    fn newest_assistant_retrying_reads_the_retry_field_not_a_null_or_a_absence() {
        let page: MessagesPage = serde_json::from_value(serde_json::json!({
            "data": [{"type": "assistant", "retry": {"attempt": 2, "at": 5000, "error": {"message": "boom"}}}]
        }))
        .unwrap();
        assert!(page.newest_assistant_retrying());

        let cleared: MessagesPage = serde_json::from_value(serde_json::json!({
            "data": [{"type": "assistant", "retry": null}]
        }))
        .unwrap();
        assert!(!cleared.newest_assistant_retrying());

        let none: MessagesPage = serde_json::from_value(serde_json::json!({
            "data": [{"type": "assistant", "content": []}]
        }))
        .unwrap();
        assert!(!none.newest_assistant_retrying());

        let empty: MessagesPage = serde_json::from_value(serde_json::json!({"data": []})).unwrap();
        assert!(!empty.newest_assistant_retrying());
    }

    /// The list cursor is a body field: a missing `cursor` object and a cursor
    /// without `next` both mean "the end".
    #[test]
    fn page_cursor_reads_next_or_the_end() {
        let page: SessionListPage = serde_json::from_value(serde_json::json!({
            "data": [],
            "cursor": {"previous": "p", "next": "n"}
        }))
        .unwrap();
        assert_eq!(page.cursor.next.as_deref(), Some("n"));

        let no_cursor: SessionListPage = serde_json::from_value(serde_json::json!({"data": []})).unwrap();
        assert!(no_cursor.cursor.next.is_none());
    }

    /// Decode one message's parts, for the content-level tests.
    fn parts_of(message: Value) -> Vec<Part> {
        decode_messages(&[message])
            .messages
            .into_iter()
            .next()
            .unwrap()
            .parts
    }

    /// A user message's `text` is its text part; a message with no text has no
    /// text part (never a manufactured empty one).
    #[test]
    fn a_user_message_decodes_its_text_and_never_invents_one() {
        let parts = parts_of(serde_json::json!({"id": "msg_u", "type": "user", "text": "你好"}));
        assert_eq!(
            parts,
            vec![Part::Text(TextPart {
                text: "你好".into(),
                started_at: None
            })]
        );

        assert!(parts_of(serde_json::json!({"id": "msg_u", "type": "user"})).is_empty());
        // A non-string text is malformed and stays raw, as in V1.
        assert_eq!(
            parts_of(serde_json::json!({"id": "msg_u", "type": "user", "text": 7})),
            vec![Part::Other(OtherPart {
                kind: "text".into(),
                raw: Value::Number(7.into())
            })]
        );
    }

    /// A synthetic message is NOT a user message: it must never become a Turn
    /// anchor. Its verbatim type and text survive into the neutral view.
    #[test]
    fn a_synthetic_message_keeps_its_type_and_stays_out_of_the_user_role() {
        let transcript = decode_messages(&[serde_json::json!({
            "id": "msg_s", "type": "synthetic", "text": "continue"
        })]);
        let message = &transcript.messages[0];
        assert_eq!(message.role, MessageRole::Other("synthetic".into()));
        assert_eq!(message.text(), "continue");
        assert!(transcript.newest_user().is_none());
    }

    /// Assistant content decodes in order: text, reasoning (with its per-item
    /// start time) and tool; the message's `finish` closes the step.
    #[test]
    fn assistant_content_decodes_in_order_with_finish_as_a_step_finish_part() {
        let transcript = decode_messages(&[serde_json::json!({
            "id": "msg_a",
            "type": "assistant",
            "time": {"created": 1000, "streamed": 1100, "completed": 1200},
            "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go", "variant": "high"},
            "tokens": {"input": 11, "output": 7, "reasoning": 3, "cache": {"read": 5, "write": 2}},
            "content": [
                {"type": "text", "text": "答案"},
                {"type": "reasoning", "text": "想想", "time": {"created": 1050, "completed": 1060}},
                {"type": "tool", "id": "call_1", "name": "shell",
                 "state": {"status": "completed", "input": {"command": "ls"},
                           "content": [{"type": "text", "text": "a.rs"}],
                           "metadata": {"exit": 0}},
                 "time": {"created": 1070, "ran": 1080, "completed": 1190}}
            ],
            "finish": "stop"
        })]);
        let message = &transcript.messages[0];

        assert_eq!(message.role, MessageRole::Assistant);
        assert_eq!(message.time.unwrap().created, 1000);
        assert_eq!(message.time.unwrap().completed, Some(1200));
        let model = message.model.as_ref().unwrap();
        assert_eq!(model.provider_id, "opencode-go");
        assert_eq!(model.model_id, "deepseek-v4-flash");
        assert_eq!(model.variant.as_deref(), Some("high"));
        assert_eq!(
            message.tokens.clone().unwrap(),
            TokenUsage {
                input: 11,
                output: 7,
                total: 28,
                cache_read: 5,
                cache_write: 2,
                ..Default::default()
            },
            "V2's token shape has no total; the neutral total is upstream's own sum"
        );

        assert_eq!(
            message.parts[0],
            Part::Text(TextPart {
                text: "答案".into(),
                started_at: None
            })
        );
        assert_eq!(
            message.parts[1],
            Part::Reasoning(ReasoningPart {
                text: "想想".into(),
                started_at: Some(1050)
            })
        );
        let Part::Tool(tool) = &message.parts[2] else {
            panic!("expected a tool part: {:?}", message.parts[2]);
        };
        assert_eq!(tool.identity.name, "shell");
        assert_eq!(tool.identity.call_id, "call_1");
        assert_eq!(tool.status, ToolStatus::Completed);
        assert_eq!(tool.started_at, Some(1070));
        assert_eq!(tool.input.as_ref().unwrap()["command"], "ls");
        assert_eq!(tool.metadata.as_ref().unwrap()["exit"], 0);
        assert_eq!(tool.output.blocks, vec![ContentBlock::Text("a.rs".into())]);
        assert_eq!(
            message.parts[3],
            Part::StepFinish(StepFinish {
                reason: FinishReason::Stop
            })
        );
    }

    /// The reserved `"default"` variant sentinel is unset on message refs too
    /// (ADR-0020: clearing is a mechanism, never a value word) — the same
    /// normalization the session read applies — while a real level and a
    /// missing variant keep their meaning.
    #[test]
    fn message_model_refs_never_carry_the_reserved_default_variant() {
        fn assistant(variant: Option<&str>) -> Value {
            let mut model = serde_json::json!({"id": "deepseek-v4-flash", "providerID": "opencode-go"});
            if let Some(variant) = variant {
                model["variant"] = Value::String(variant.to_string());
            }
            serde_json::json!({"id": "msg_a", "type": "assistant", "model": model})
        }

        let defaulted = decode_messages(&[assistant(Some("default"))]);
        assert!(
            defaulted.messages[0].model.as_ref().unwrap().variant.is_none(),
            "the transcript ref must not carry the sentinel"
        );
        assert!(
            decode_message_model(&assistant(Some("default")))
                .expect("a model")
                .variant
                .is_none(),
            "the message-ref decode must not carry the sentinel"
        );
        assert_eq!(
            decode_message_model(&assistant(Some("high")))
                .expect("a model")
                .variant
                .as_deref(),
            Some("high")
        );
        assert!(
            decode_message_model(&assistant(None))
                .expect("a model")
                .variant
                .is_none()
        );
    }

    /// An assistant still in flight has no completion stamp and no finish: it
    /// belongs to whatever turn is current.
    #[test]
    fn an_inflight_assistant_has_no_completion_and_no_finish_part() {
        let transcript = decode_messages(&[serde_json::json!({
            "id": "msg_a",
            "type": "assistant",
            "time": {"created": 1000, "streamed": 1100},
            "content": [{"type": "reasoning", "text": "还在想"}]
        })]);
        let message = &transcript.messages[0];
        assert_eq!(message.time.unwrap().completed, None);
        assert!(
            !message
                .parts
                .iter()
                .any(|part| matches!(part, Part::StepFinish(_))),
            "an unreported finish is not a completion: {:?}",
            message.parts
        );
    }

    /// The tool states: `streaming` is the not-yet-executed pending arm,
    /// `running`/`completed`/`error` keep their neutral arms, and an unknown or
    /// missing one is never guessed.
    #[test]
    fn tool_states_map_onto_the_neutral_arms() {
        let tool = |state: Value| {
            let parts = parts_of(serde_json::json!({
                "id": "msg_a", "type": "assistant", "content": [
                    {"type": "tool", "id": "call_1", "name": "shell", "state": state}
                ]
            }));
            let Part::Tool(call) = &parts[0] else {
                panic!("expected a tool part: {:?}", parts[0]);
            };
            call.clone()
        };

        let streaming = tool(serde_json::json!({"status": "streaming", "input": "{\"command\":"}));
        assert_eq!(streaming.status, ToolStatus::Pending);
        assert_eq!(
            streaming.input.as_ref().unwrap().as_str().unwrap(),
            "{\"command\":"
        );
        assert!(streaming.output.blocks.is_empty());

        let running = tool(serde_json::json!({"status": "running", "input": {}, "metadata": {}}));
        assert_eq!(running.status, ToolStatus::Running);
        assert!(running.status.is_live());

        let failed = tool(serde_json::json!({
            "status": "error",
            "input": {},
            "error": {"type": "Tool.Error", "message": "boom"},
            "content": [{"type": "text", "text": "partial"}]
        }));
        assert_eq!(failed.status, ToolStatus::Error);
        assert_eq!(failed.output.error.as_deref(), Some("boom"));
        assert_eq!(failed.output.blocks, vec![ContentBlock::Text("partial".into())]);

        assert_eq!(
            tool(serde_json::json!({"status": "weird"})).status,
            ToolStatus::Other("weird".into())
        );
        assert_eq!(tool(serde_json::json!({})).status, ToolStatus::Unknown);
    }

    /// A `file` block that only *references* a file (no inline payload) is not
    /// a File Content and stays raw — as does any other non-text kind (only
    /// `text` content is text, ADR-0042).
    #[test]
    fn a_file_output_block_stays_raw() {
        let file = serde_json::json!({"type": "file", "uri": "file:///a", "mime": "text/plain"});
        let parts = parts_of(serde_json::json!({
            "id": "msg_a", "type": "assistant", "content": [
                {"type": "tool", "id": "call_1", "name": "read",
                 "state": {"status": "completed", "input": {},
                           "content": [file.clone(), {"type": "text", "text": "a.rs"}]}}
            ]
        }));
        let Part::Tool(call) = &parts[0] else {
            panic!("expected a tool part: {:?}", parts[0]);
        };
        assert_eq!(
            call.output.blocks,
            vec![ContentBlock::Other(file), ContentBlock::Text("a.rs".into())]
        );
        assert_eq!(call.output.raw.as_ref().unwrap().as_array().unwrap().len(), 2);
    }

    /// The `file` block `read` returns for an image or PDF (an inline `data:`
    /// URI with its mime and name) decodes into the neutral File Content view,
    /// and the output payload stays verbatim beside the typed block.
    #[test]
    fn an_inline_tool_file_block_decodes_into_the_file_content_view() {
        let file = serde_json::json!({
            "type": "file",
            "uri": "data:image/png;base64,QUJD",
            "mime": "image/png",
            "name": "shot.png"
        });
        let parts = parts_of(serde_json::json!({
            "id": "msg_a", "type": "assistant", "content": [
                {"type": "tool", "id": "call_1", "name": "read",
                 "state": {"status": "completed", "input": {},
                           "content": [{"type": "text", "text": "Image read successfully"}, file.clone()]}}
            ]
        }));
        let Part::Tool(call) = &parts[0] else {
            panic!("expected a tool part: {:?}", parts[0]);
        };
        assert_eq!(
            call.output.blocks,
            vec![
                ContentBlock::Text("Image read successfully".into()),
                ContentBlock::File(FileContent {
                    uri: "data:image/png;base64,QUJD".into(),
                    mime: "image/png".into(),
                    name: "shot.png".into(),
                    size: 3,
                    data: None,
                }),
            ]
        );
        assert_eq!(
            call.output.raw,
            Some(serde_json::json!([
                {"type": "text", "text": "Image read successfully"},
                file
            ])),
            "the raw payload is preserved verbatim"
        );
    }

    /// The same typed view comes out when the block carries no mime or name:
    /// the sane default replaces each, and the payload still decodes.
    #[test]
    fn an_inline_tool_file_block_reads_defaults_for_missing_mime_and_name() {
        let parts = parts_of(serde_json::json!({
            "id": "msg_a", "type": "assistant", "content": [
                {"type": "tool", "id": "call_1", "name": "read",
                 "state": {"status": "completed", "input": {},
                           "content": [{"type": "file", "uri": "data:application/pdf;base64,QUJD"}]}}
            ]
        }));
        let Part::Tool(call) = &parts[0] else {
            panic!("expected a tool part: {:?}", parts[0]);
        };
        assert_eq!(
            call.output.blocks,
            vec![ContentBlock::File(FileContent {
                uri: "data:application/pdf;base64,QUJD".into(),
                mime: DEFAULT_FILE_MIME.into(),
                name: "file".into(),
                size: 3,
                data: None,
            })]
        );
    }

    /// A user message's `files` entry decodes into the same typed view: V2
    /// persists the prompt's inline URI as a bare base64 `data` beside its
    /// mime, and a missing name reads the sane default.
    #[test]
    fn an_inline_user_file_entry_decodes_into_the_file_content_view() {
        let parts = parts_of(serde_json::json!({
            "id": "msg_u", "type": "user", "text": "看看",
            "files": [
                {"data": "QUJD", "mime": "image/png", "source": {"type": "inline"}, "name": "shot.png"},
                {"data": "QUJD", "mime": "image/png", "source": {"type": "inline"}}
            ]
        }));
        assert_eq!(
            parts[0],
            Part::Text(TextPart {
                text: "看看".into(),
                started_at: None
            })
        );
        assert_eq!(
            parts[1],
            Part::File(FileContent {
                uri: "data:image/png;base64,QUJD".into(),
                mime: "image/png".into(),
                name: "shot.png".into(),
                size: 3,
                data: None,
            })
        );
        assert_eq!(
            parts[2],
            Part::File(FileContent {
                uri: "data:image/png;base64,QUJD".into(),
                mime: "image/png".into(),
                name: "file".into(),
                size: 3,
                data: None,
            })
        );
    }

    /// A `files` entry that inlines no payload is not a File Content: it keeps
    /// its raw part, exactly as every unmodelled attachment did.
    #[test]
    fn a_user_file_entry_without_an_inline_payload_stays_raw() {
        let entry =
            serde_json::json!({"mime": "image/png", "source": {"type": "uri", "uri": "file:///a.png"}});
        let parts = parts_of(serde_json::json!({
            "id": "msg_u", "type": "user", "files": [entry.clone()]
        }));
        assert_eq!(
            parts,
            vec![Part::Other(OtherPart {
                kind: "file".into(),
                raw: entry
            })]
        );
    }

    /// A `files` entry can carry the inline URI directly (a prompt-input shaped
    /// read); it decodes the same way.
    #[test]
    fn a_user_file_entry_with_an_inline_uri_decodes_too() {
        let parts = parts_of(serde_json::json!({
            "id": "msg_u", "type": "user",
            "files": [{"uri": "data:image/png;base64,QUJD", "name": "shot.png"}]
        }));
        assert_eq!(
            parts,
            vec![Part::File(FileContent {
                uri: "data:image/png;base64,QUJD".into(),
                mime: DEFAULT_FILE_MIME.into(),
                name: "shot.png".into(),
                size: 3,
                data: None,
            })]
        );
    }

    /// Every message type this build does not model (shell, idle, the switch
    /// markers) keeps its raw payload as one part and stays out of the
    /// conversation roles.
    #[test]
    fn unmodelled_message_types_keep_their_raw_payload() {
        let transcript = decode_messages(&[
            serde_json::json!({"id": "msg_sh", "type": "shell", "command": "ls"}),
            serde_json::json!({"id": "msg_i", "type": "idle", "outcome": "succeeded", "time": {"created": 1}}),
        ]);

        for (message, kind) in transcript.messages.iter().zip(["shell", "idle"]) {
            assert_eq!(message.role, MessageRole::Other(kind.into()));
            let Part::Other(raw) = &message.parts[0] else {
                panic!("expected a raw part: {:?}", message.parts[0]);
            };
            assert_eq!(raw.kind, kind);
            assert_eq!(raw.raw.get("type").and_then(Value::as_str), Some(kind));
        }
    }

    /// A V2 compaction is a first-class fact (ADR-0082): the message keeps its
    /// verbatim kind as its role and decodes to one typed part for every
    /// status, with the usage of the compaction request itself, the summary
    /// only once the server wrote it, and the failure's own error.
    #[test]
    fn a_compaction_message_decodes_to_the_typed_fact_for_every_status() {
        let transcript = decode_messages(&[
            serde_json::json!({
                "id": "msg_run", "type": "compaction", "status": "running", "reason": "auto",
                "summary": "", "recent": "最近的对话", "time": {"created": 1_000}
            }),
            serde_json::json!({
                "id": "msg_done", "type": "compaction", "status": "completed", "reason": "manual",
                "summary": "保留了结论。", "recent": "最近的对话", "time": {"created": 2_000},
                "providerContext": {"tokens": 9},
                "tokens": {"input": 11, "output": 7, "reasoning": 3, "cache": {"read": 5, "write": 2}}
            }),
            serde_json::json!({
                "id": "msg_fail", "type": "compaction", "status": "failed", "reason": "auto",
                "error": {"message": "provider exploded"}, "time": {"created": 3_000},
                "tokens": {"input": 1, "output": 0, "reasoning": 0, "cache": {"read": 0, "write": 0}}
            }),
        ]);

        for message in &transcript.messages {
            assert_eq!(
                message.role,
                MessageRole::Other("compaction".into()),
                "the verbatim kind keeps a compaction out of the conversation roles — and so out \
                 of every usage read, which takes an assistant message's own tokens"
            );
        }

        let Part::Compaction(running) = &transcript.messages[0].parts[0] else {
            panic!(
                "expected a compaction part: {:?}",
                transcript.messages[0].parts[0]
            );
        };
        assert_eq!(running.status, CompactionStatus::Running);
        assert_eq!(running.reason, CompactionReason::Auto);
        assert!(running.summary.is_empty(), "a running row has no summary yet");
        assert_eq!(running.recent, "最近的对话");
        assert!(running.usage.is_none());
        assert!(running.error.is_none());

        let Part::Compaction(done) = &transcript.messages[1].parts[0] else {
            panic!(
                "expected a compaction part: {:?}",
                transcript.messages[1].parts[0]
            );
        };
        assert_eq!(done.status, CompactionStatus::Completed);
        assert_eq!(done.reason, CompactionReason::Manual);
        assert_eq!(done.summary, "保留了结论。");
        assert_eq!(done.recent, "最近的对话");
        assert_eq!(
            done.usage.clone().unwrap(),
            TokenUsage {
                input: 11,
                output: 7,
                total: 28,
                cache_read: 5,
                cache_write: 2,
                ..Default::default()
            },
            "the compaction's own usage is the server's own sum, like every V2 token shape"
        );
        assert!(
            done.error.is_none(),
            "a completion carries no error, whatever its providerContext says"
        );

        let Part::Compaction(failed) = &transcript.messages[2].parts[0] else {
            panic!(
                "expected a compaction part: {:?}",
                transcript.messages[2].parts[0]
            );
        };
        assert_eq!(failed.status, CompactionStatus::Failed);
        assert_eq!(failed.error.as_deref(), Some("provider exploded"));
        assert_eq!(failed.usage.as_ref().unwrap().total, 1);

        // A compaction message without a numeric `time.created` cannot be
        // ordered among the parts, and one without a `status` is V1's shape:
        // completed.
        let statusless = decode_messages(&[serde_json::json!({
            "id": "msg_v1ish", "type": "compaction", "reason": "auto", "summary": "s"
        })]);
        let Part::Compaction(fact) = &statusless.messages[0].parts[0] else {
            panic!(
                "expected a compaction part: {:?}",
                statusless.messages[0].parts[0]
            );
        };
        assert_eq!(fact.status, CompactionStatus::Completed);
        assert!(statusless.messages[0].time.is_none());
    }

    /// The message id survives verbatim (V2's `msg_` rule is tighter than V1's
    /// but the neutral model only carries it), and a message without a numeric
    /// `time.created` is timeless rather than anchored at epoch 0.
    #[test]
    fn id_survives_and_a_message_without_a_numeric_time_is_timeless() {
        let transcript = decode_messages(&[serde_json::json!({
            "id": "msg_cola_live_fixture",
            "type": "user",
            "text": "hi",
            "time": {"created": "not-a-number"}
        })]);
        let message = &transcript.messages[0];
        assert_eq!(message.id.as_str(), "msg_cola_live_fixture");
        assert!(message.time.is_none());
        assert!(message.anchor().is_none());
    }

    /// The admitted prompt keeps its id and nothing else about the envelope
    /// matters to the write path.
    #[test]
    fn admitted_prompt_reads_the_inbox_id() {
        let admitted: RawAdmittedPrompt = serde_json::from_value(serde_json::json!({
            "id": "msg_cola_1",
            "sessionID": "ses_1",
            "type": "user",
            "delivery": "steer",
            "time": {"created": 1},
            "payload": {"text": "hi"},
        }))
        .unwrap();
        assert_eq!(admitted.id, "msg_cola_1");
    }

    /// A projected message's `error` lands on the neutral message with its
    /// classified kind (ADR-0120): `aborted` is an interrupted step, every
    /// other `type` is a failure carried verbatim, and a bare string is an
    /// unclassified failure.
    #[test]
    fn message_errors_decode_onto_the_neutral_message() {
        let transcript = decode_messages(&[
            serde_json::json!({
                "id": "msg_aborted", "type": "assistant",
                "time": {"created": 110, "completed": 120},
                "error": {"type": "aborted", "message": "Step interrupted"},
            }),
            serde_json::json!({
                "id": "msg_auth", "type": "assistant",
                "time": {"created": 125, "completed": 126},
                "error": {"type": "provider.auth", "message": "no credential"},
            }),
            serde_json::json!({
                "id": "msg_null", "type": "assistant",
                "time": {"created": 130, "completed": 140},
                "error": null,
            }),
            serde_json::json!({
                "id": "msg_str", "type": "assistant",
                "time": {"created": 150, "completed": 160},
                "error": "just a string",
            }),
        ]);
        assert_eq!(
            transcript.messages[0].error,
            Some(MessageError::aborted("Step interrupted")),
            "an aborted step classifies as interrupted"
        );
        assert_eq!(
            transcript.messages[1].error,
            Some(MessageError::new(
                MessageErrorKind::Other("provider.auth".to_string()),
                "no credential"
            )),
            "a provider type stays a failure, carried verbatim"
        );
        assert!(
            transcript.messages[2].error.is_none(),
            "an explicit null is no error"
        );
        assert_eq!(
            transcript.messages[3].error,
            Some(MessageError::unclassified("just a string")),
            "a bare string is an unclassified failure, never an interruption"
        );
    }

    /// The `data` array of one committed recording.
    fn fixture_data(recorded: &crate::opencode::wire::RecordedResponse) -> Vec<Value> {
        recorded
            .response
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| {
                panic!(
                    "the recorded response carries a data array: {:#?}",
                    recorded.response
                )
            })
    }

    /// A `shell` tool part that returned its background handle: the exact shape
    /// the recorded #403 read carries — the call completed, its metadata still
    /// says the run is `running`, and the shell id names the run.
    fn background_shell_part(call_id: &str, shell_id: &str) -> Value {
        serde_json::json!({
            "type": "tool",
            "id": call_id,
            "name": "shell",
            "state": {
                "status": "completed",
                "input": {"command": "sleep 2", "background": true},
                "content": [{"type": "text", "text": "Command moved to the background"}],
                "metadata": {"status": "running", "truncated": false, "shellID": shell_id},
            },
            "time": {"created": 1000},
        })
    }

    /// A `subagent` tool part that returned its background handle, mirroring
    /// the real shape the corpus records (`v2_subagent_wake`): the child
    /// session rides in the metadata and the run is still `running`.
    fn background_subagent_part(call_id: &str, child_id: &str) -> Value {
        serde_json::json!({
            "type": "tool",
            "id": call_id,
            "name": "subagent",
            "state": {
                "status": "completed",
                "input": {"description": "review", "background": true},
                "content": [{"type": "text", "text": "The subagent is working in the background"}],
                "metadata": {"status": "running", "sessionID": child_id},
            },
            "time": {"created": 1000},
        })
    }

    /// One `synthetic` message with the given metadata.
    fn synthetic_wake(id: &str, created_ms: i64, metadata: Value) -> Value {
        serde_json::json!({
            "id": id,
            "type": "synthetic",
            "text": "wake",
            "time": {"created": created_ms},
            "metadata": metadata,
        })
    }

    /// The Wake label is the Wake text's OWN tag attribute — the recorded
    /// subagent read names the task in the text (`description="…"`), not in
    /// the message's top-level `description` (which is the Wake's own prose) —
    /// and a source that has no label, or a text that names none, stays `None
    /// forever: the merged entry never invents detail.
    #[test]
    fn a_wake_label_comes_from_its_own_tag_attribute() {
        // The recorded subagent read: the text attribute wins.
        let data = fixture_data(&crate::opencode::wire::v2_subagent_wake());
        let transcript = decode_messages(&data);
        let subagent = transcript
            .wakes
            .iter()
            .find(|wake| wake.source == WakeSource::Subagent)
            .expect("the fixture carries a subagent wake");
        assert_eq!(subagent.label.as_deref(), Some("live-harness-task-a"));

        // The recorded interruption continuation: correct source, no label.
        let data = fixture_data(&crate::opencode::wire::v2_interrupt_continuation());
        let transcript = decode_messages(&data);
        assert!(
            transcript.wakes.iter().all(|wake| wake.label.is_none()),
            "an interruption continuation names no task: {:#?}",
            transcript.wakes
        );

        // A shell Wake whose text names no command, and one whose command
        // carries spaces and `>`: read up to the closing quote.
        let mut no_command = synthetic_wake(
            "msg_wake_none",
            1_000,
            serde_json::json!({"source": "shell", "shellID": "sh_1"}),
        );
        no_command["text"] = Value::String("<shell id=\"sh_1\" state=\"completed\">".into());
        let transcript = decode_messages(&[no_command]);
        assert_eq!(transcript.wakes[0].label, None);

        let mut redirects = synthetic_wake(
            "msg_wake_redirect",
            1_000,
            serde_json::json!({"source": "shell", "shellID": "sh_2"}),
        );
        redirects["text"] = Value::String(
            "<shell id=\"sh_2\" command=\"sh -c 'echo hi > /tmp/x' &amp;&amp; true\">\nout\n</shell>".into(),
        );
        let transcript = decode_messages(&[redirects]);
        assert_eq!(
            transcript.wakes[0].label.as_deref(),
            Some("sh -c 'echo hi > /tmp/x' &amp;&amp; true")
        );
    }

    /// OpenCode 2.4 unified every background result into one
    /// `<background-result kind="…">` block, so the Wake label moved from the
    /// dedicated `<subagent>`/`<shell>` tag into its `description`/`command`
    /// attribute. The 2.4.2 read also proves the launch is still a live task
    /// and run before the child's Wake lands — the row the card shows.
    #[test]
    fn a_242_background_result_wake_keeps_its_label_and_its_live_launch() {
        let recorded = crate::opencode::wire::v2_background_result_wake();
        assert_eq!(recorded.capture.source, "opencode 2.4.2");
        let data = fixture_data(&recorded);
        let transcript = decode_messages(&data);

        let wake = transcript
            .wakes
            .first()
            .expect("the fixture carries the child's completion Wake");
        assert_eq!(wake.source, WakeSource::Subagent);
        assert_eq!(wake.child_id.as_deref(), Some("ses_child_fixture"));
        assert_eq!(
            wake.label.as_deref(),
            Some("review the diff"),
            "2.4 moved the label into `<background-result kind=\"subagent\" description=\"…\">`"
        );
        assert!(
            transcript.background_tasks.is_empty(),
            "the Wake retires the launch it names: {:#?}",
            transcript.background_tasks
        );

        // Before the Wake, the same launch is the live task and its run.
        let before: Vec<Value> = data
            .iter()
            .filter(|message| message.get("type").and_then(Value::as_str) != Some("synthetic"))
            .cloned()
            .collect();
        let live = decode_messages(&before);
        assert_eq!(
            live.background_tasks.len(),
            1,
            "the launch is a live Background Task: {:#?}",
            live.background_tasks
        );
        assert_eq!(
            live.background_tasks[0].child_id.as_deref(),
            Some("ses_child_fixture")
        );
        assert_eq!(live.runs.len(), 1, "and a live AgentRun: {:#?}", live.runs);
        assert_eq!(live.runs[0].child_id.as_deref(), Some("ses_child_fixture"));
    }

    /// The 2.4 shell Wake uses the same unified block; its label is `command`,
    /// and a block of another `kind` never lends its attribute to this source.
    #[test]
    fn a_242_shell_background_result_wake_reads_its_command() {
        let mut wake = synthetic_wake(
            "msg_wake_shell",
            5_000,
            serde_json::json!({
                "source": "shell",
                "shellID": "sh_fixture",
                "jobID": "job_fixture",
                "state": "completed",
            }),
        );
        wake["text"] = Value::String(
            "<background-result kind=\"shell\" id=\"job_fixture\" state=\"completed\" \
             command=\"cargo test --all\">\nout\n</background-result>"
                .into(),
        );
        let transcript = decode_messages(&[wake]);
        assert_eq!(transcript.wakes[0].label.as_deref(), Some("cargo test --all"));

        // A command containing `>` must not cut the opening tag short.
        let mut redirect = synthetic_wake(
            "msg_wake_redirect",
            5_000,
            serde_json::json!({"source": "shell", "shellID": "sh_fixture", "state": "completed"}),
        );
        redirect["text"] = Value::String(
            "<background-result kind=\"shell\" id=\"job_fixture\" state=\"completed\" \
             command=\"cargo test > /tmp/out.log && echo ok\">\n</background-result>"
                .into(),
        );
        let transcript = decode_messages(&[redirect]);
        assert_eq!(
            transcript.wakes[0].label.as_deref(),
            Some("cargo test > /tmp/out.log && echo ok")
        );

        let mut wrong_kind = synthetic_wake(
            "msg_wake_wrong_kind",
            5_000,
            serde_json::json!({"source": "subagent", "childID": "ses_child_fixture"}),
        );
        wrong_kind["text"] = Value::String(
            "<background-result kind=\"shell\" id=\"job_fixture\" description=\"not a subagent\">\n</background-result>"
                .into(),
        );
        let transcript = decode_messages(&[wrong_kind]);
        assert_eq!(
            transcript.wakes[0].label, None,
            "a shell block never labels a subagent Wake"
        );

        let mut wrong_kind_subagent = synthetic_wake(
            "msg_wake_wrong_kind_shell",
            5_000,
            serde_json::json!({"source": "shell", "shellID": "sh_fixture"}),
        );
        wrong_kind_subagent["text"] = Value::String(
            "<background-result kind=\"subagent\" sessionID=\"ses_child\" description=\"not a shell\">\n</background-result>"
                .into(),
        );
        let transcript = decode_messages(&[wrong_kind_subagent]);
        assert_eq!(
            transcript.wakes[0].label, None,
            "a subagent block never labels a shell Wake"
        );
    }

    /// A generation job's completion notice names its own saved path
    /// (ADR-0118): an image's body carries the exact path — the only source of
    /// the real extension, where `metadata.path` is the requested stem — and a
    /// video's structured `metadata.path` IS the exact first file, its body
    /// never parsed. A body this build cannot read falls back to
    /// `metadata.path`, and a `codemode` notice (arbitrary script output) names
    /// no label at all.
    #[test]
    fn a_generation_notice_names_its_saved_path() {
        let label = |source: &str, metadata_path: Option<&str>, body: &str| {
            let mut wake = synthetic_wake(
                "msg_wake_gen",
                5_000,
                serde_json::json!({
                    "source": source,
                    "jobID": "job_gen",
                    "state": "completed",
                    "path": metadata_path,
                }),
            );
            wake["text"] = Value::String(body.into());
            decode_messages(&[wake]).wakes.remove(0).label
        };

        assert_eq!(
            label(
                "generate_image",
                Some("/tmp/out/cat"),
                "<background-result kind=\"image\" id=\"job_gen\" state=\"completed\">\n\
                 Image request finished. Saved image: /tmp/out/cat.png (acme/image).\n\
                 Use the read tool on this path to view the image.\n</background-result>",
            )
            .as_deref(),
            Some("/tmp/out/cat.png"),
            "the body's exact path wins over the stem metadata.path"
        );

        assert_eq!(
            label(
                "generate_image",
                None,
                "<background-result kind=\"image\" id=\"job_gen\" state=\"completed\">\n\
                 Image request finished. Saved image: /tmp/my cat.png (acme/image).\n\
                 Use the read tool on this path to view the image.\n</background-result>",
            )
            .as_deref(),
            Some("/tmp/my cat.png"),
            "a path may carry spaces"
        );

        assert_eq!(
            label(
                "generate_image",
                Some("/tmp/out/cat"),
                "<background-result kind=\"image\" id=\"job_gen\" state=\"completed\">\n\
                 Image request finished. Saved image: /tmp/cat (1).png (acme/image).\n\
                 </background-result>",
            )
            .as_deref(),
            Some("/tmp/cat (1).png"),
            "a path's own parentheses are not the model suffix"
        );

        assert_eq!(
            label(
                "generate_image",
                None,
                "<background-result kind=\"image\" id=\"job_gen\" state=\"completed\">\n\
                 Image request finished. Saved image: /tmp/out/cat.png (acme/image). \
                 Use the read tool on this path to view the image.\n</background-result>",
            )
            .as_deref(),
            Some("/tmp/out/cat.png"),
            "prose after the sentence on the same line never joins the path"
        );

        assert_eq!(
            label(
                "generate_video",
                Some("/tmp/out/live.mp4"),
                "<background-result kind=\"video\" id=\"job_gen\" state=\"completed\">\n\
                 Video request finished. Saved video: /tmp/out/live.mp4. \
                 Use the read tool on this path to view the video.\n</background-result>",
            )
            .as_deref(),
            Some("/tmp/out/live.mp4"),
            "prose after the sentence on the same line never joins the path"
        );

        assert_eq!(
            label(
                "generate_video",
                None,
                "<background-result kind=\"video\" id=\"job_gen\" state=\"completed\">\n\
                 Video request finished. Saved video: /tmp/out/a, b.mp4.\n</background-result>",
            ),
            None,
            "a video body without metadata.path names no label — never invented from prose"
        );

        assert_eq!(
            label(
                "generate_image",
                None,
                "<background-result kind=\"image\" id=\"job_gen\" state=\"completed\">\n\
                 Schema note: Saved stale.png\n\
                 Image request finished. Saved image: /tmp/out/live.png (acme/image).\n\
                 </background-result>",
            ),
            None,
            "only the body's first line is read; a later line never labels it"
        );

        assert_eq!(
            label(
                "generate_video",
                Some("/tmp/out/live.mp4"),
                "<background-result kind=\"video\" id=\"job_gen\" state=\"completed\">\n\
                 Video request finished. Saved 3 videos: /tmp/out/live.mp4, /tmp/out/live-1.mp4, \
                 /tmp/out/live-2.mp4.\n</background-result>",
            )
            .as_deref(),
            Some("/tmp/out/live.mp4"),
            "the first saved video is the label"
        );

        // A path may itself contain `. ` or `, `. The structured video path is
        // the exact first file, so it is authoritative over any body split.
        assert_eq!(
            label(
                "generate_video",
                Some("/tmp/out/cat. final.mp4"),
                "<background-result kind=\"video\" id=\"job_gen\" state=\"completed\">\n\
                 Video request finished. Saved video: /tmp/out/cat. final.mp4.\n</background-result>",
            )
            .as_deref(),
            Some("/tmp/out/cat. final.mp4"),
            "a structured video path keeps its own sentence period"
        );

        assert_eq!(
            label(
                "generate_video",
                Some("/tmp/out/exact.mp4"),
                "<background-result kind=\"video\" id=\"job_gen\" state=\"completed\">\n\
                 Video request finished. Saved video: /tmp/out/other.mp4.\n</background-result>",
            )
            .as_deref(),
            Some("/tmp/out/exact.mp4"),
            "the structured video path wins over a disagreeing body"
        );

        assert_eq!(
            label(
                "generate_video",
                Some("/tmp/cat, final.mp4"),
                "<background-result kind=\"video\" id=\"job_gen\" state=\"completed\">\n\
                 Video request finished. Saved 2 videos: /tmp/cat, final.mp4, /tmp/cat-2.mp4.\n\
                 </background-result>",
            )
            .as_deref(),
            Some("/tmp/cat, final.mp4"),
            "a structured video path keeps its own comma in a plural list"
        );

        assert_eq!(
            label(
                "generate_video",
                None,
                "<background-result kind=\"video\" id=\"job_gen\" state=\"completed\">\n\
                 Saved image: /tmp/wrong.png (acme/image).\n</background-result>",
            ),
            None,
            "an image sentence never labels a video notice"
        );

        assert_eq!(
            label(
                "generate_image",
                Some("/tmp/out/cat"),
                "<background-result kind=\"image\" id=\"job_gen\" state=\"failed\">\n\
                 Image request failed for /tmp/out/cat: boom\n</background-result>",
            )
            .as_deref(),
            Some("/tmp/out/cat"),
            "a body without a Saved sentence falls back to the structured path"
        );

        assert_eq!(
            label(
                "codemode",
                None,
                "<background-result kind=\"codemode\" id=\"job_gen\" state=\"completed\">\n\
                 Saved image: /tmp/not-a-job-path.png\n</background-result>",
            ),
            None,
            "a codemode body is arbitrary output, never a label"
        );
    }

    /// The backend's own opening tag wins over a copy the child echoed inside
    /// the body, in both directions: a 2.4 body quoting `<subagent …>`, and a
    /// 2.3 body quoting `<background-result …>`.
    #[test]
    fn a_wake_body_echo_never_hijacks_the_label() {
        let mut current = synthetic_wake(
            "msg_wake_echo",
            5_000,
            serde_json::json!({"source": "subagent", "childID": "ses_child"}),
        );
        current["text"] = Value::String(
            "<background-result kind=\"subagent\" sessionID=\"ses_child\" state=\"completed\" \
             description=\"real task\">\nThe child said: <subagent description=\"echoed task\">\n\
             </background-result>"
                .into(),
        );
        let transcript = decode_messages(&[current]);
        assert_eq!(transcript.wakes[0].label.as_deref(), Some("real task"));

        let mut legacy = synthetic_wake(
            "msg_wake_echo_legacy",
            5_000,
            serde_json::json!({"source": "subagent", "childID": "ses_child"}),
        );
        legacy["text"] = Value::String(
            "<subagent sessionID=\"ses_child\" description=\"legacy task\">\n\
             <background-result kind=\"subagent\" description=\"echoed task\">\n</subagent>"
                .into(),
        );
        let transcript = decode_messages(&[legacy]);
        assert_eq!(transcript.wakes[0].label.as_deref(), Some("legacy task"));
    }

    /// A read made of one assistant message carrying `part` plus every `wake`,
    /// decoded in server order.
    fn read_with(part: Value, wakes: Vec<Value>) -> SessionTranscript {
        let mut data = vec![serde_json::json!({
            "id": "msg_a",
            "type": "assistant",
            "time": {"created": 1000, "completed": 2000},
            "content": [part],
        })];
        data.extend(wakes);
        decode_messages(&data)
    }

    /// The Background Task one recorded tool part started, before any Wake
    /// retires it — the read derives its live list through the same typed call,
    /// so a retired run's own task is still reachable here.
    fn started_task(transcript: &SessionTranscript, call_id: &str) -> BackgroundTask {
        transcript
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .find_map(|part| match part {
                Part::Tool(call) if call.identity.call_id == call_id => call.background_task(),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the recorded `{call_id}` part starts a background task"))
    }

    /// The real #403 read (2.0.18): one unfiltered response carries the
    /// Execution boundary (the durable `idle`), the shell Wake with its source
    /// and correlation keys, and two backgrounded runs — the one the Wake
    /// names retired, the one whose Wake had not arrived still live.
    #[test]
    fn the_recorded_background_read_decodes_its_execution_wake_and_live_task() {
        let recorded = crate::opencode::wire::v2_background_wake();
        assert_eq!(recorded.capture.generation, "v2");
        assert_eq!(recorded.capture.source, "opencode v2.0.18");
        let data = fixture_data(&recorded);
        let transcript = decode_messages(&data);

        // The Execution boundary: the durable idle marker, succeeded.
        assert_eq!(transcript.executions.len(), 1, "{:#?}", transcript.executions);
        let execution = &transcript.executions[0];
        assert_eq!(execution.id.as_str(), "msg_idle");
        assert_eq!(execution.outcome, ExecutionOutcome::Succeeded);
        assert!(execution.ended_ms.is_some_and(|ms| ms > 0));

        // The Wake: source and correlation keys survive.
        assert_eq!(transcript.wakes.len(), 1, "{:#?}", transcript.wakes);
        let wake = &transcript.wakes[0];
        assert_eq!(wake.id.as_str(), "msg_wake_shell");
        assert_eq!(wake.source, WakeSource::Shell);
        assert_eq!(wake.shell_id.as_deref(), Some("sh_fixture_retired"));
        assert_eq!(wake.job_id.as_deref(), Some("sh_fixture_retired"));
        assert_eq!(wake.state.as_deref(), Some("completed"));
        assert!(wake.child_id.is_none());
        // The label is the Wake text's own `command` attribute, for the merged
        // receipt's copy.
        assert_eq!(wake.label.as_deref(), Some("sleep 2; echo live-harness-tool"));

        // Both backgrounded runs are in the read's messages...
        let started: Vec<&str> = transcript
            .messages
            .iter()
            .flat_map(|message| message.parts.iter())
            .filter_map(|part| match part {
                Part::Tool(call)
                    if call
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("status"))
                        .and_then(Value::as_str)
                        == Some("running") =>
                {
                    Some(call.identity.call_id.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            started,
            vec!["call_background_retired", "call_background_live"],
            "the recorded read carries both backgrounded runs: {transcript:#?}"
        );

        // ...and only the one without a Wake is still live.
        assert_eq!(
            transcript
                .background_tasks
                .iter()
                .map(|task| task.tool.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["call_background_live"],
            "the Wake retires the run it names; the other stays live: {:#?}",
            transcript.background_tasks
        );
        let live = &transcript.background_tasks[0];
        assert_eq!(live.tool.name, "shell");
        assert_eq!(live.shell_id.as_deref(), Some("sh_fixture_live"));
        assert!(live.child_id.is_none());

        // The recorded Wake retires the recorded retired run, and not the live
        // one: the correlation is the backend's own, on real keys.
        let retired = started_task(&transcript, "call_background_retired");
        assert!(
            wake.retires(&retired),
            "the recorded Wake must retire its own run"
        );
        assert!(!wake.retires(live), "and must not retire the live one");
    }

    /// The real #403 interruption continuation (2.0.18): a `synthetic` with no
    /// metadata at all is still a Wake — it just names no source and no
    /// correlation key, and never becomes a user message — while the idle that
    /// closes its Execution decodes as the boundary.
    #[test]
    fn the_recorded_interruption_continuation_decodes_as_a_sourceless_wake() {
        let recorded = crate::opencode::wire::v2_interrupt_continuation();
        assert_eq!(recorded.capture.source, "opencode v2.0.18");
        let data = fixture_data(&recorded);
        let transcript = decode_messages(&data);

        assert_eq!(transcript.wakes.len(), 2, "{:#?}", transcript.wakes);
        for wake in &transcript.wakes {
            assert_eq!(wake.source, WakeSource::Unknown, "{wake:#?}");
            assert!(
                wake.shell_id.is_none()
                    && wake.job_id.is_none()
                    && wake.child_id.is_none()
                    && wake.state.is_none(),
                "a continuation without metadata names no key: {wake:#?}"
            );
        }

        let continuation = transcript
            .messages
            .iter()
            .find(|message| message.id.as_str() == "msg_interrupt_continuation_1")
            .expect("the recorded continuation is in the read");
        assert!(
            continuation
                .text()
                .starts_with("The previous response was interrupted"),
            "the continuation's text survives verbatim: {continuation:#?}"
        );
        assert!(
            transcript.newest_user().is_none(),
            "a Wake is never a user message"
        );

        assert_eq!(transcript.executions.len(), 1, "{:#?}", transcript.executions);
        assert_eq!(transcript.executions[0].outcome, ExecutionOutcome::Succeeded);
        assert!(
            transcript.background_tasks.is_empty(),
            "an interrupted continuation backgrounds nothing: {:#?}",
            transcript.background_tasks
        );
    }

    /// The real 2.0.18 background-subagent read: two `subagent` parts returned
    /// their background handles, the first child's completion Wake retires it
    /// by `childID`, and the second child's run is still live.
    #[test]
    fn the_recorded_subagent_read_retires_by_child_id() {
        let recorded = crate::opencode::wire::v2_subagent_wake();
        assert_eq!(recorded.capture.generation, "v2");
        assert_eq!(recorded.capture.source, "opencode v2.0.18");
        let data = fixture_data(&recorded);
        let transcript = decode_messages(&data);

        assert_eq!(
            transcript
                .background_tasks
                .iter()
                .map(|task| (task.tool.name.as_str(), task.child_id.as_deref()))
                .collect::<Vec<_>>(),
            vec![("subagent", Some("ses_fixture_child_b"))],
            "the Wake retires the child it names; the other stays live: {:#?}",
            transcript.background_tasks
        );

        assert_eq!(transcript.wakes.len(), 1, "{:#?}", transcript.wakes);
        let wake = &transcript.wakes[0];
        assert_eq!(wake.id.as_str(), "msg_wake_subagent_a");
        assert_eq!(wake.source, WakeSource::Subagent);
        assert_eq!(wake.child_id.as_deref(), Some("ses_fixture_child_a"));
        assert_eq!(wake.state.as_deref(), Some("completed"));
        assert!(wake.shell_id.is_none() && wake.job_id.is_none());

        assert_eq!(transcript.executions.len(), 2, "{:#?}", transcript.executions);
        assert!(
            transcript
                .executions
                .iter()
                .all(|execution| execution.outcome == ExecutionOutcome::Succeeded),
            "{:#?}",
            transcript.executions
        );

        // The recorded Wake retires the recorded retired child, and not the
        // still-running one.
        let retired = started_task(&transcript, "call_subagent_a");
        let live = &transcript.background_tasks[0];
        assert!(wake.retires(&retired), "the recorded Wake must retire its child");
        assert!(!wake.retires(live), "and must not retire the live child");
    }

    /// #552: a resumed subagent — the same child session relaunched after an
    /// interruption — must not leave its earlier launch as a SECOND live task.
    /// A child runs one run at a time, so the decoder keeps only the newest
    /// launch per child, and the child's completion Wake then retires that one.
    #[test]
    fn a_resumed_subagent_supersedes_its_earlier_launch_by_child_id() {
        let read = |wakes: Vec<Value>| {
            let mut data = vec![
                serde_json::json!({
                    "id": "msg_a1",
                    "type": "assistant",
                    "time": {"created": 1000, "completed": 1500},
                    "content": [background_subagent_part("call_subagent_1", "ses_child")],
                }),
                serde_json::json!({
                    "id": "msg_a2",
                    "type": "assistant",
                    "time": {"created": 3000, "completed": 3500},
                    "content": [background_subagent_part("call_subagent_2", "ses_child")],
                }),
            ];
            data.extend(wakes);
            decode_messages(&data)
        };

        // While the resume runs: ONE live task, the newest call.
        let transcript = read(vec![]);
        assert_eq!(
            transcript.background_tasks.len(),
            1,
            "one child, one live task: {:#?}",
            transcript.background_tasks
        );
        let live = &transcript.background_tasks[0];
        assert_eq!(
            live.tool.call_id.as_str(),
            "call_subagent_2",
            "the newest launch supersedes the earlier one"
        );
        assert_eq!(live.child_id.as_deref(), Some("ses_child"));

        // The resume completing: the child's Wake retires the survivor.
        let transcript = read(vec![synthetic_wake(
            "msg_wake_sub",
            4_000,
            serde_json::json!({"source": "subagent", "childID": "ses_child", "state": "completed"}),
        )]);
        assert!(
            transcript.background_tasks.is_empty(),
            "the child's Wake retires the one surviving launch: {:#?}",
            transcript.background_tasks
        );
    }

    /// A `subagent` launch whose metadata names no child session carries no
    /// identity to merge on: two such launches stay two live tasks.
    #[test]
    fn a_subagent_launch_without_a_child_id_is_never_merged() {
        let mut first = background_subagent_part("call_subagent_1", "");
        let mut second = background_subagent_part("call_subagent_2", "");
        for part in [&mut first, &mut second] {
            part["state"]["metadata"]
                .as_object_mut()
                .expect("metadata object")
                .remove("sessionID");
        }
        let data = vec![
            serde_json::json!({
                "id": "msg_a1",
                "type": "assistant",
                "time": {"created": 1000, "completed": 1500},
                "content": [first],
            }),
            serde_json::json!({
                "id": "msg_a2",
                "type": "assistant",
                "time": {"created": 3000, "completed": 3500},
                "content": [second],
            }),
        ];
        let transcript = decode_messages(&data);
        assert_eq!(
            transcript.background_tasks.len(),
            2,
            "no child id, nothing to supersede: {:#?}",
            transcript.background_tasks
        );
        assert!(
            transcript
                .background_tasks
                .iter()
                .all(|task| task.child_id.is_none())
        );
    }

    /// A backgrounded run is retired by its Wake under every correlation key
    /// the backend writes — the shell id, the job id, or the tool part's own id
    /// (the official app's predicate) — while a Wake that names nothing of the
    /// sort retires nothing. A real 2.0.18 shell Wake carries `jobID ==
    /// shellID` (the shell job is keyed by its shell id), so the
    /// distinct-`jobID` pair pins the key/part-id branches the app's
    /// `completed.has(part.id)` arm defines.
    #[test]
    fn a_background_task_is_retired_by_shell_id_job_id_or_part_id() {
        let part = background_shell_part("call_bg", "sh_bg");
        for key in ["shellID", "jobID"] {
            for id in ["sh_bg", "call_bg"] {
                let wake = synthetic_wake(
                    "msg_w",
                    2000,
                    serde_json::json!({"source": "shell", key: id, "state": "completed"}),
                );
                let transcript = read_with(part.clone(), vec![wake]);
                assert!(
                    transcript.background_tasks.is_empty(),
                    "`{key}` = `{id}` must retire the run: {:#?}",
                    transcript.background_tasks
                );
            }
        }

        let unrelated = synthetic_wake(
            "msg_w",
            2000,
            serde_json::json!({"source": "shell", "shellID": "sh_other", "jobID": "job_other", "state": "completed"}),
        );
        let transcript = read_with(part.clone(), vec![unrelated]);
        assert_eq!(
            transcript
                .background_tasks
                .iter()
                .map(|task| task.tool.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["call_bg"],
            "an unrelated Wake retires nothing"
        );

        // A Wake written before the task started cannot have completed it, even
        // when it names the task's own keys (the read is authoritative, but its
        // rows can be replayed in any order).
        let predating = synthetic_wake(
            "msg_w",
            500,
            serde_json::json!({"source": "shell", "shellID": "sh_bg", "state": "completed"}),
        );
        let transcript = read_with(part.clone(), vec![predating]);
        assert_eq!(
            transcript.background_tasks.len(),
            1,
            "a Wake predating the task retires nothing: {:#?}",
            transcript.background_tasks
        );

        // The job id can name the tool call on its own (the app's
        // `completed.has(part.id)` arm): a Wake whose `jobID` differs from its
        // `shellID` and matches the part still retires.
        let distinct_job = synthetic_wake(
            "msg_w",
            2000,
            serde_json::json!({"source": "shell", "shellID": "sh_other", "jobID": "call_bg", "state": "completed"}),
        );
        let transcript = read_with(part.clone(), vec![distinct_job]);
        assert!(
            transcript.background_tasks.is_empty(),
            "a distinct job id naming the tool part retires: {:#?}",
            transcript.background_tasks
        );

        // ...while one that names nothing retires nothing.
        let nameless_job = synthetic_wake(
            "msg_w",
            2000,
            serde_json::json!({"source": "shell", "shellID": "sh_other", "jobID": "job_other", "state": "completed"}),
        );
        let transcript = read_with(part, vec![nameless_job]);
        assert_eq!(
            transcript
                .background_tasks
                .iter()
                .map(|task| task.tool.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["call_bg"],
            "a job id that names nothing retires nothing"
        );
    }

    /// A `synthetic` whose payload lost its time is still a Wake: its keys
    /// retire their task (the record of completion is durable evidence), it
    /// just cannot be ordered.
    #[test]
    fn a_wake_without_a_time_still_retires_its_task() {
        let part = background_shell_part("call_bg", "sh_bg");
        let untimed = serde_json::json!({
            "id": "msg_w",
            "type": "synthetic",
            "text": "wake",
            "metadata": {"source": "shell", "shellID": "sh_bg", "state": "completed"},
        });
        let transcript = read_with(part, vec![untimed]);

        assert_eq!(transcript.wakes.len(), 1, "{:#?}", transcript.wakes);
        assert_eq!(transcript.wakes[0].created_ms, None);
        assert!(
            transcript.background_tasks.is_empty(),
            "an untimed Wake still retires its task: {:#?}",
            transcript.background_tasks
        );
    }

    /// A subagent's backgrounded run is retired by the Wake's `childID`; a
    /// child the Wake does not name leaves it live.
    #[test]
    fn a_subagent_wake_retires_by_child_id() {
        let part = background_subagent_part("call_sub", "ses_child");

        let matching = synthetic_wake(
            "msg_w",
            2000,
            serde_json::json!({"source": "subagent", "childID": "ses_child", "state": "completed"}),
        );
        let transcript = read_with(part.clone(), vec![matching]);
        assert!(
            transcript.background_tasks.is_empty(),
            "{:#?}",
            transcript.background_tasks
        );

        let unrelated = synthetic_wake(
            "msg_w",
            2000,
            serde_json::json!({"source": "subagent", "childID": "ses_other", "state": "completed"}),
        );
        let transcript = read_with(part, vec![unrelated]);
        assert_eq!(transcript.background_tasks.len(), 1);
        assert_eq!(
            transcript.background_tasks[0].child_id.as_deref(),
            Some("ses_child")
        );
    }

    /// Issue #599: OpenCode 2.3+ reports a subagent's idle to its parent even
    /// while the child's own background work is still running. The notice's
    /// tag says `state="running"`, while `metadata.state` stays the JOB's
    /// status (`completed`), so the metadata is not the report: the notice is
    /// not a completion, and the task stays live.
    #[test]
    fn a_pending_subagent_notice_does_not_retire_its_task() {
        let part = background_subagent_part("call_sub", "ses_child");
        let mut notice = synthetic_wake(
            "msg_w",
            2000,
            serde_json::json!({"source": "subagent", "childID": "ses_child", "state": "completed"}),
        );
        notice["text"] = Value::String(
            "<background-result kind=\"subagent\" sessionID=\"ses_child\" state=\"running\" \
             description=\"review\">\nstarted.\n\nBackground work still running:\n\
             - shell (sh_bg): sleep 120\n</background-result>"
                .into(),
        );

        let transcript = read_with(part, vec![notice]);

        assert_eq!(transcript.wakes.len(), 1, "{:#?}", transcript.wakes);
        assert_eq!(
            transcript.wakes[0].state.as_deref(),
            Some("running"),
            "the notice's own tag is the report, not the job's metadata"
        );
        assert_eq!(
            transcript.background_tasks.len(),
            1,
            "a notice that says work continues does not retire the task: {:#?}",
            transcript.background_tasks
        );
    }

    /// A pending notice keeps the run live; the terminal notice that follows
    /// retires it. This is the OpenCode 2.3+ shape: one child reports on every
    /// idle, and only the report without outstanding work is its completion.
    #[test]
    fn a_terminal_subagent_notice_after_a_pending_one_retires_its_task() {
        let part = background_subagent_part("call_sub", "ses_child");
        let notice = |id: &str, created_ms: i64, state: &str| {
            let mut value = synthetic_wake(
                id,
                created_ms,
                serde_json::json!({"source": "subagent", "childID": "ses_child", "state": "completed"}),
            );
            value["text"] = Value::String(format!(
                "<background-result kind=\"subagent\" sessionID=\"ses_child\" state=\"{state}\" \
                 description=\"review\">\nbody\n</background-result>"
            ));
            value
        };

        let pending = read_with(part.clone(), vec![notice("msg_w1", 2000, "running")]);
        assert_eq!(
            pending.background_tasks.len(),
            1,
            "a pending notice keeps the run live: {:#?}",
            pending.background_tasks
        );
        assert!(pending.child_notice_pending("ses_child", Some(1000)));

        let terminal = read_with(
            part,
            vec![
                notice("msg_w1", 2000, "running"),
                notice("msg_w2", 3000, "completed"),
            ],
        );
        assert!(
            terminal.background_tasks.is_empty(),
            "the terminal report retires it: {:#?}",
            terminal.background_tasks
        );
        assert!(!terminal.child_notice_pending("ses_child", Some(1000)));
    }

    /// The legacy 2.3 tag carries the same state attribute: the unified
    /// `<background-result>` shape is 2.4's, not the only one.
    #[test]
    fn a_legacy_subagent_notice_reports_its_pending_state() {
        let part = background_subagent_part("call_sub", "ses_child");
        let mut notice = synthetic_wake(
            "msg_w",
            2000,
            serde_json::json!({"source": "subagent", "childID": "ses_child", "state": "completed"}),
        );
        notice["text"] = Value::String(
            "<subagent sessionID=\"ses_child\" state=\"running\" description=\"review\">\n\
             started.\n</subagent>"
                .into(),
        );

        let transcript = read_with(part, vec![notice]);

        assert_eq!(
            transcript.wakes[0].state.as_deref(),
            Some("running"),
            "the legacy tag's own state is the report"
        );
        assert_eq!(
            transcript.background_tasks.len(),
            1,
            "a pending legacy notice retires nothing"
        );
    }

    /// The call-level background marker (ADR-0059/0060) is exactly the
    /// backend's own predicate: settled (`completed`), a `shell`/`subagent`,
    /// and metadata still saying the run is `running`, read through
    /// `string_field` like every other metadata key. Every other fact — a live
    /// call, a finished run, a failure, another tool, a V1 `task`, no metadata
    /// — is not a launch.
    #[test]
    fn background_launch_reads_the_settled_calls_running_marker() {
        let call = |name: &str, status: ToolStatus, metadata: Option<Value>| ToolCall {
            identity: ToolIdentity {
                name: name.into(),
                call_id: format!("call_{name}"),
            },
            status,
            started_at: Some(1_000),
            input: None,
            metadata,
            output: ToolOutput::default(),
            ..ToolCall::default()
        };

        assert_eq!(
            call(
                "shell",
                ToolStatus::Completed,
                Some(serde_json::json!({"status": "running", "shellID": "sh_1"}))
            )
            .background_launch(),
            Some(BackgroundLaunch::Shell {
                shell_id: Some("sh_1".into())
            })
        );
        assert_eq!(
            call(
                "subagent",
                ToolStatus::Completed,
                Some(serde_json::json!({"status": "running", "sessionID": "ses_1"}))
            )
            .background_launch(),
            Some(BackgroundLaunch::Subagent {
                child_id: Some("ses_1".into())
            })
        );
        // The identity is optional: a marker without its id is still a launch,
        // and a malformed one (a non-string id) is tolerated like any other
        // metadata key.
        assert_eq!(
            call(
                "shell",
                ToolStatus::Completed,
                Some(serde_json::json!({"status": "running"}))
            )
            .background_launch(),
            Some(BackgroundLaunch::Shell { shell_id: None })
        );
        assert_eq!(
            call(
                "shell",
                ToolStatus::Completed,
                Some(serde_json::json!({"status": "running", "shellID": 42}))
            )
            .background_launch(),
            Some(BackgroundLaunch::Shell { shell_id: None })
        );

        let not_launches = [
            // A live call has not returned its handle yet.
            (
                "a running call",
                call(
                    "shell",
                    ToolStatus::Running,
                    Some(serde_json::json!({"status": "running", "shellID": "sh_1"})),
                ),
            ),
            // A settled run's metadata says `completed`.
            (
                "a finished run",
                call(
                    "shell",
                    ToolStatus::Completed,
                    Some(serde_json::json!({"status": "completed"})),
                ),
            ),
            // A failure is not a background launch.
            (
                "a failed call",
                call(
                    "shell",
                    ToolStatus::Error,
                    Some(serde_json::json!({"status": "running", "shellID": "sh_1"})),
                ),
            ),
            // Only the two tools that background through this shape.
            (
                "another tool",
                call(
                    "read",
                    ToolStatus::Completed,
                    Some(serde_json::json!({"status": "running"})),
                ),
            ),
            // V1's `task` carries no run status.
            (
                "a V1 task",
                call(
                    "task",
                    ToolStatus::Completed,
                    Some(serde_json::json!({"sessionId": "ses_child"})),
                ),
            ),
            // No metadata at all, and an explicit null.
            ("no metadata", call("shell", ToolStatus::Completed, None)),
            (
                "null metadata",
                call("shell", ToolStatus::Completed, Some(Value::Null)),
            ),
        ];
        for (label, not_launch) in not_launches {
            assert_eq!(not_launch.background_launch(), None, "{label} is not a launch");
        }
    }

    /// Only a completed call whose recorded run is still `running` is a live
    /// Background Task: a settled run and a call that has not returned its
    /// background handle yet are not.
    #[test]
    fn a_backgrounded_run_stays_live_only_while_its_recorded_run_is_running() {
        let part = background_shell_part("call_bg", "sh_bg");
        let transcript = read_with(part.clone(), Vec::new());
        assert_eq!(
            transcript
                .background_tasks
                .iter()
                .map(|task| task.tool.call_id.as_str())
                .collect::<Vec<_>>(),
            vec!["call_bg"],
            "no Wake yet: the run is live"
        );

        let mut settled = part.clone();
        settled["state"]["metadata"]["status"] = Value::String("completed".into());
        assert!(read_with(settled, Vec::new()).background_tasks.is_empty());

        let mut running = part;
        running["state"]["status"] = Value::String("running".into());
        assert!(read_with(running, Vec::new()).background_tasks.is_empty());

        // A tool that never backgrounds through this shape is not a task, even
        // with the same metadata.
        let mut other = background_shell_part("call_other", "sh_other");
        other["name"] = Value::String("read".into());
        assert!(read_with(other, Vec::new()).background_tasks.is_empty());

        // A foreground run moved to the background mid-flight carries no
        // `background` input flag; the metadata still marks it (the official
        // app's predicate), so it counts.
        let mut moved = background_shell_part("call_moved", "sh_moved");
        moved["state"]["input"] = serde_json::json!({"command": "sleep 2"});
        assert_eq!(read_with(moved, Vec::new()).background_tasks.len(), 1);
    }

    /// OpenCode 1's `task` tool parts appear in shared-store reads (the live
    /// 2.0.18 store holds both generations' rows), but they are not V2
    /// Background Tasks: their metadata carries no run status or background
    /// marker (`metadata.sessionId`, camelCase), and the V1 line's completion
    /// never produces a V2 Wake — counting one would leave a phantom task live
    /// forever.
    #[test]
    fn a_v1_task_tool_part_is_not_a_background_task() {
        let task = serde_json::json!({
            "type": "tool",
            "id": "call_task",
            "name": "task",
            "state": {
                "status": "completed",
                "input": {"description": "review", "prompt": "…", "subagent_type": "general"},
                "content": [{"type": "text", "text": "…"}],
                "metadata": {
                    "parentSessionId": "ses_parent",
                    "sessionId": "ses_child",
                    "truncated": false,
                },
            },
            "time": {"created": 1000},
        });
        let transcript = read_with(task, Vec::new());
        assert!(
            transcript.background_tasks.is_empty(),
            "the V1 task shape is never a V2 Background Task: {:#?}",
            transcript.background_tasks
        );
    }

    /// A Wake's source decodes from the marker the backend wrote: the shell and
    /// subagent metadata carry `source`, the restart notice carries `notice`,
    /// an unknown marker stays verbatim, and an absent one is its own arm.
    #[test]
    fn wake_sources_decode_from_the_recorded_marker_or_stay_unknown() {
        let sources = |metadata: Value| synthetic_wake("msg_w", 2000, metadata);
        let source_of = |wake: Value| decode_messages(&[wake]).wakes[0].source.clone();

        assert_eq!(
            source_of(sources(serde_json::json!({"source": "shell"}))),
            WakeSource::Shell
        );
        assert_eq!(
            source_of(sources(serde_json::json!({"source": "subagent"}))),
            WakeSource::Subagent
        );
        // 2.0.18's restart notice spells its marker as `notice`
        // (`packages/core/src/session/execution/restart.ts`, `metadata: {notice:
        // "restart"}`); it has no recorded occurrence in this store's sessions,
        // so this is the upstream shape, constructed here.
        assert_eq!(
            source_of(sources(serde_json::json!({"notice": "restart"}))),
            WakeSource::Restart
        );
        assert_eq!(
            source_of(sources(serde_json::json!({"source": "interrupt"}))),
            WakeSource::Interrupt
        );
        // A source this build does not know stays verbatim.
        assert_eq!(
            source_of(sources(serde_json::json!({"source": "compaction"}))),
            WakeSource::Other("compaction".into())
        );
        // No metadata at all (the real interruption continuation): never guessed.
        assert_eq!(source_of(sources(serde_json::json!({}))), WakeSource::Unknown);
        assert_eq!(
            source_of(sources(serde_json::json!({"description": "no marker"}))),
            WakeSource::Unknown
        );
    }

    /// A shutdown writes no `idle` marker: the Execution boundary is absent —
    /// never invented — and a Wake in the same read still decodes. A marker
    /// whose payload carries no usable time is still a boundary fact: its
    /// outcome survives with no `ended_ms`, never erased and never placed at
    /// epoch 0.
    #[test]
    fn a_shutdown_leaves_no_execution_boundary_and_a_timeless_marker_keeps_its_outcome() {
        let transcript = decode_messages(&[synthetic_wake(
            "msg_w",
            2000,
            serde_json::json!({"source": "restart"}),
        )]);
        assert!(transcript.executions.is_empty(), "{:#?}", transcript.executions);
        assert_eq!(transcript.wakes.len(), 1);

        let timeless = decode_messages(&[serde_json::json!({
            "id": "msg_i", "type": "idle", "outcome": "failed"
        })]);
        assert_eq!(timeless.executions.len(), 1, "{:#?}", timeless.executions);
        let boundary = &timeless.executions[0];
        assert_eq!(boundary.id.as_str(), "msg_i");
        assert_eq!(boundary.outcome, ExecutionOutcome::Failed);
        assert_eq!(
            boundary.ended_ms, None,
            "a boundary with no recorded time is still a boundary, just unplaceable"
        );
    }

    /// The fact vectors keep the read's order: the decoder never re-sorts, so
    /// `messages`, `executions` and `wakes` all follow the backend response
    /// (V2 requests `order=asc`, so production reads arrive oldest first).
    /// Deliberately out-of-time rows prove the order is the response's, not a
    /// re-sort by time.
    #[test]
    fn interaction_facts_keep_the_backend_read_order() {
        let idle = |id: &str, created_ms: i64| {
            serde_json::json!({
                "id": id, "type": "idle", "outcome": "succeeded", "time": {"created": created_ms}
            })
        };
        let transcript = decode_messages(&[
            synthetic_wake("msg_w_late", 9000, serde_json::json!({"source": "shell"})),
            idle("msg_i_late", 8000),
            synthetic_wake("msg_w_early", 1000, serde_json::json!({"source": "shell"})),
            idle("msg_i_early", 2000),
        ]);

        assert_eq!(
            transcript
                .messages
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            vec!["msg_w_late", "msg_i_late", "msg_w_early", "msg_i_early"]
        );
        assert_eq!(
            transcript
                .wakes
                .iter()
                .map(|wake| wake.id.as_str())
                .collect::<Vec<_>>(),
            vec!["msg_w_late", "msg_w_early"],
            "wakes follow the read, not their times"
        );
        assert_eq!(
            transcript
                .executions
                .iter()
                .map(|execution| execution.id.as_str())
                .collect::<Vec<_>>(),
            vec!["msg_i_late", "msg_i_early"],
            "executions follow the read, not their times"
        );
    }

    /// Every outcome arm decodes exactly, and one this build does not know (or
    /// a missing one) is never read as success.
    #[test]
    fn execution_outcomes_decode_exactly() {
        let outcome_of = |outcome: Value| {
            decode_messages(&[serde_json::json!({
                "id": "msg_i", "type": "idle", "outcome": outcome, "time": {"created": 1}
            })])
            .executions[0]
                .outcome
                .clone()
        };

        assert_eq!(
            outcome_of(serde_json::json!("succeeded")),
            ExecutionOutcome::Succeeded
        );
        assert_eq!(outcome_of(serde_json::json!("failed")), ExecutionOutcome::Failed);
        assert_eq!(
            outcome_of(serde_json::json!("interrupted")),
            ExecutionOutcome::Interrupted
        );
        assert_eq!(
            outcome_of(serde_json::json!("weird")),
            ExecutionOutcome::Other("weird".into())
        );
        assert_eq!(outcome_of(Value::Null), ExecutionOutcome::Unknown);
    }

    /// A hand-authored job-list body in v2.4.2's `{data: Job.Info[]}` shape
    /// (`packages/schema/src/job.ts` on the `v2.4.2` tag): the union tagged by
    /// `kind`, the base fields every kind carries (`id`, `sessionID`, `status`,
    /// optional `title`, `time.started`), and each kind's own fields. The live
    /// recording replaces this body once the 2.4.2 capture lands (spec #1220).
    fn hand_authored_job_list() -> Value {
        serde_json::json!({
            "data": [
                {
                    "id": "job_cc", "kind": "codemode", "sessionID": "ses_1",
                    "status": "running", "title": "code mode title",
                    "time": {"started": 3000},
                },
                {
                    "id": "job_img", "kind": "image", "sessionID": "ses_1",
                    "status": "running", "time": {"started": 1000},
                    "path": "/tmp/cover.png", "model": "img-model",
                },
                {
                    "id": "job_vid", "kind": "video", "sessionID": "ses_1",
                    "status": "running", "time": {"started": 2000},
                    "path": "/tmp/clip.mp4",
                },
                {
                    "id": "job_done", "kind": "shell", "sessionID": "ses_1",
                    "status": "completed", "time": {"started": 500},
                    "shellID": "sh_done", "command": "npm test",
                },
            ]
        })
    }

    /// An `execute` tool part that launched a Code Mode job: it carries the
    /// job id in its metadata and its program in `input.code`, but no
    /// `metadata.status = "running"` marker, so it derives no task of its own.
    fn codemode_part(call_id: &str, job_id: &str, code: &str) -> Value {
        serde_json::json!({
            "type": "tool",
            "id": call_id,
            "name": "execute",
            "state": {
                "status": "completed",
                "input": {"code": code},
                "content": [{"type": "text", "text": "running in the background"}],
                "metadata": {"jobID": job_id},
            },
            "time": {"created": 900},
        })
    }

    /// AC1: the hand-authored 2.4.2 list yields one task per running job, with
    /// the job id, `started_at == time.started`, and the label each kind
    /// carries. The completed entry adds nothing, and job rows append sorted by
    /// start time then id — the list's own order never shows.
    #[test]
    fn running_jobs_merge_as_background_tasks_with_their_labels() {
        let jobs = decode_job_list(&hand_authored_job_list()).expect("the recorded envelope");
        assert_eq!(jobs.len(), 4, "every entry decodes; the merge filters status");

        let mut transcript = decode_messages(&[serde_json::json!({
            "id": "msg_a",
            "type": "assistant",
            "time": {"created": 900},
            "content": [codemode_part(
                "call_cc",
                "job_cc",
                "\n  const answer = 42\n  return answer\n",
            )],
        })]);
        assert!(
            transcript.background_tasks.is_empty(),
            "an execute part naming a job id but no running status is not a tool-part task"
        );

        merge_job_tasks(&mut transcript, "ses_1", &jobs);

        let ids: Vec<&str> = transcript
            .background_tasks
            .iter()
            .map(|task| task.tool.call_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["job_img", "job_vid", "job_cc"],
            "running jobs only, appended by time.started then id"
        );
        let task = |id: &str| {
            transcript
                .background_tasks
                .iter()
                .find(|task| task.job_id.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("the `{id}` job must merge"))
        };
        for (id, kind, label, started) in [
            ("job_img", "image", "/tmp/cover.png", 1000),
            ("job_vid", "video", "/tmp/clip.mp4", 2000),
            ("job_cc", "codemode", "const answer = 42", 3000),
        ] {
            let task = task(id);
            assert_eq!(task.tool.name, kind, "the job's own kind is the type word");
            assert_eq!(task.label.as_deref(), Some(label), "{id} label");
            assert_eq!(task.started_at, Some(started), "{id} started_at == time.started");
            assert_eq!(task.job_id.as_deref(), Some(id));
            assert_eq!(task.owner_label, None, "a parent job carries no owner label");
        }
    }

    /// A 200 body that is valid JSON but not the `{data: Job.Info[]}` envelope
    /// is NOT an empty list: an empty list retires rows, so a gateway's error
    /// object must reach the failed-read arm instead (a `data` that is not an
    /// array included). Only a real (possibly empty) array is a successful
    /// read.
    #[test]
    fn a_non_envelope_job_body_is_not_an_empty_list() {
        for body in [
            serde_json::json!({"error": "gateway"}),
            serde_json::json!({"data": {}}),
            serde_json::json!([{"id": "job_1", "kind": "shell"}]),
        ] {
            assert!(
                decode_job_list(&body).is_none(),
                "a non-envelope body must not read as no jobs: {body}"
            );
        }
        assert_eq!(
            decode_job_list(&serde_json::json!({"data": []})),
            Some(Vec::new()),
            "an empty data array is a successful empty read"
        );
    }

    /// A malformed entry makes the WHOLE read "not a verdict": it could be a
    /// running job the caller would otherwise treat as gone, so the cache must
    /// stand. An unknown kind with valid required fields still decodes and
    /// merges (the kind word is opaque).
    #[test]
    fn a_malformed_job_entry_is_not_a_verdict() {
        let valid = serde_json::json!({
            "id": "job_1", "kind": "shell", "sessionID": "ses_1",
            "status": "running", "time": {"started": 1000},
            "shellID": "sh_1", "command": "sleep 2",
        });
        for bad in [
            serde_json::json!({"kind": "shell"}),
            serde_json::json!({"id": 42, "kind": "shell"}),
            serde_json::json!({"id": "job_2"}),
        ] {
            let body = serde_json::json!({"data": [valid.clone(), bad]});
            assert!(
                decode_job_list(&body).is_none(),
                "a malformed entry makes the read incomplete: {body}"
            );
        }
        assert_eq!(
            decode_job_list(&serde_json::json!({"data": []})),
            Some(Vec::new()),
            "an empty data array is a successful empty read"
        );

        // An unknown kind with valid required fields is tolerated.
        let unknown = serde_json::json!({
            "id": "job_future", "kind": "future-kind", "sessionID": "ses_1",
            "status": "running", "time": {"started": 1000},
        });
        let jobs = decode_job_list(&serde_json::json!({"data": [unknown]})).expect("a valid entry");
        assert_eq!(jobs[0].kind, "future-kind");
    }

    /// The codemode label falls back to the job's title and then to the id when
    /// no launching `execute` part names the job in this read.
    #[test]
    fn a_codemode_label_falls_back_to_the_title_then_the_job_id() {
        let labelled = serde_json::json!({
            "data": [{
                "id": "job_1", "kind": "codemode", "sessionID": "ses_1",
                "status": "running", "title": "named program", "time": {"started": 1000},
            }]
        });
        let mut transcript = decode_messages(&[]);
        merge_job_tasks(
            &mut transcript,
            "ses_1",
            &decode_job_list(&labelled).expect("the envelope"),
        );
        assert_eq!(
            transcript.background_tasks[0].label.as_deref(),
            Some("named program"),
            "the job's title is the second source"
        );

        let untitled = serde_json::json!({
            "data": [{
                "id": "job_2", "kind": "codemode", "sessionID": "ses_1",
                "status": "running", "time": {"started": 1000},
            }]
        });
        let mut transcript = decode_messages(&[]);
        merge_job_tasks(
            &mut transcript,
            "ses_1",
            &decode_job_list(&untitled).expect("the envelope"),
        );
        assert_eq!(
            transcript.background_tasks[0].label.as_deref(),
            Some("job_2"),
            "the job id is the last resort"
        );
    }

    /// AC2: a job is skipped when its `id` matches a task's call id, its
    /// `shellID` a task's shell id, or its `childSessionID` a task's child id —
    /// the tool-part derivation wins, one row per identity.
    #[test]
    fn a_job_a_task_already_names_adds_no_row() {
        let mut transcript = decode_messages(&[serde_json::json!({
            "id": "msg_a",
            "type": "assistant",
            "time": {"created": 900},
            "content": [
                background_shell_part("call_shell", "sh_1"),
                background_subagent_part("call_sub", "ses_child"),
            ],
        })]);
        assert_eq!(transcript.background_tasks.len(), 2);

        let jobs = serde_json::json!({
            "data": [
                {
                    // Upstream keys a shell job by its shellID.
                    "id": "sh_1", "kind": "shell", "sessionID": "ses_1",
                    "status": "running", "time": {"started": 1000},
                    "shellID": "sh_1", "command": "sleep 2",
                },
                {
                    // ... and a subagent job by its childSessionID.
                    "id": "ses_child", "kind": "subagent", "sessionID": "ses_1",
                    "status": "running", "time": {"started": 1000},
                    "childSessionID": "ses_child", "agent": "general",
                    "description": "review",
                },
                {
                    "id": "call_shell", "kind": "codemode", "sessionID": "ses_1",
                    "status": "running", "time": {"started": 1000},
                },
                {
                    "id": "job_new", "kind": "image", "sessionID": "ses_1",
                    "status": "running", "time": {"started": 1000},
                    "path": "/tmp/new.png", "model": "img-model",
                },
            ]
        });
        let cached = merge_job_tasks(
            &mut transcript,
            "ses_1",
            &decode_job_list(&jobs).expect("the envelope"),
        );
        assert_eq!(
            cached
                .iter()
                .map(|task| task.job_id.as_deref())
                .collect::<Vec<_>>(),
            [
                Some("call_shell"),
                Some("job_new"),
                Some("ses_child"),
                Some("sh_1"),
            ],
            "every running job is cached (the deduped ones included), in row order"
        );

        let ids: Vec<&str> = transcript
            .background_tasks
            .iter()
            .map(|task| task.tool.call_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["call_shell", "call_sub", "job_new"],
            "only the identity no task already names adds a row"
        );
        // The deduped tool tasks carry upstream's job alias from decode time
        // (so a Wake naming only the job retires them) but keep their launch
        // identity, so the lifecycle still treats them as tool tasks.
        let by_call = |call_id: &str| {
            transcript
                .background_tasks
                .iter()
                .find(|task| task.tool.call_id == call_id)
                .expect("the deduped tool task")
        };
        assert_eq!(by_call("call_shell").job_id.as_deref(), Some("sh_1"));
        assert_eq!(by_call("call_sub").job_id.as_deref(), Some("ses_child"));
        assert!(!by_call("call_shell").is_job_sourced());
        assert!(!by_call("call_sub").is_job_sourced());
        assert!(by_call("job_new").is_job_sourced());
    }

    /// AC3 across reads for a deduped tool task: upstream keys a subagent job
    /// by its `childSessionID`, so the tool task carries that alias from decode
    /// time. A Wake naming only the job id then retires it on the very NEXT
    /// read too — the job list no longer reports it, but the launch part's
    /// metadata still says `running`, so without the alias the row would come
    /// back forever.
    #[test]
    fn a_wake_naming_only_the_job_retires_its_deduped_tool_task() {
        let launch = || {
            serde_json::json!({
                "id": "msg_a",
                "type": "assistant",
                "time": {"created": 900},
                "content": [background_subagent_part("call_sub", "ses_child")],
            })
        };

        // Read 1: the job list still reports the child job, so the tool-part
        // derivation wins the row and the job is deduped (and cached).
        let mut first = decode_messages(&[launch()]);
        let jobs = serde_json::json!({
            "data": [{
                // Upstream keys the subagent job by its child session id.
                "id": "ses_child", "kind": "subagent", "sessionID": "ses_1",
                "status": "running", "time": {"started": 1000},
                "childSessionID": "ses_child", "agent": "general",
                "description": "review",
            }]
        });
        let cached = merge_job_tasks(
            &mut first,
            "ses_1",
            &decode_job_list(&jobs).expect("the envelope"),
        );
        assert_eq!(first.background_tasks.len(), 1, "the tool task wins");
        assert_eq!(first.background_tasks[0].tool.call_id, "call_sub");
        assert_eq!(
            first.background_tasks[0].job_id.as_deref(),
            Some("ses_child"),
            "the decode carries upstream's job alias"
        );
        assert!(!cached.is_empty(), "the deduped job is cached");

        // Read 2: the same launch (metadata still says running), the Wake
        // naming only the job id, and no running job in the list. The row must
        // NOT return.
        let mut second = decode_messages(&[
            launch(),
            synthetic_wake(
                "msg_w",
                5_000,
                serde_json::json!({"source": "subagent", "jobID": "ses_child"}),
            ),
        ]);
        merge_job_tasks(&mut second, "ses_1", &[]);
        assert!(
            second.background_tasks.is_empty(),
            "the next read must not resurrect the retired tool task: {:#?}",
            second.background_tasks
        );
    }

    /// A job whose id happens to equal a tool task's call id only corroborates
    /// the run: the explicit `job_sourced` fact (never id equality) keeps the
    /// tool row, its kind and its lifecycle, and the render appends no job row
    /// over it (AC2 — the tool-part derivation wins).
    #[test]
    fn a_tool_task_whose_call_id_is_the_job_id_stays_a_tool_task() {
        let mut transcript = decode_messages(&[serde_json::json!({
            "id": "msg_a",
            "type": "assistant",
            "time": {"created": 900},
            "content": [background_shell_part("job1", "job1")],
        })]);
        let jobs = serde_json::json!({
            "data": [{
                "id": "job1", "kind": "shell", "sessionID": "ses_1",
                "status": "running", "time": {"started": 1000},
                "shellID": "job1", "command": "sleep 2",
            }]
        });
        let cached = merge_job_tasks(
            &mut transcript,
            "ses_1",
            &decode_job_list(&jobs).expect("the envelope"),
        );
        assert_eq!(transcript.background_tasks.len(), 1, "the tool task wins");
        let task = &transcript.background_tasks[0];
        assert_eq!(task.tool.call_id, "job1");
        assert_eq!(task.tool.name, "shell", "the tool kind survives");
        assert_eq!(task.job_id.as_deref(), Some("job1"), "the association is set");
        assert!(
            !task.is_job_sourced(),
            "a corroborated tool task is not the job's own row"
        );

        // The cache render (the sync both paths share) keeps the tool row and
        // never swaps in the job row's identity.
        render_job_rows(&mut transcript, &cached);
        assert_eq!(transcript.background_tasks.len(), 1);
        assert_eq!(transcript.background_tasks[0].tool.name, "shell");
        assert!(!transcript.background_tasks[0].is_job_sourced());
    }

    /// The failed-read render shares the merge's association/retire step: a
    /// cached job row whose Wake names only the job removes the freshly decoded
    /// tool task it dedupes against, so the row cannot stay live beside its
    /// completion entry.
    #[test]
    fn rendering_a_wake_retired_cached_job_removes_its_tool_task() {
        let mut transcript = decode_messages(&[
            serde_json::json!({
                "id": "msg_a",
                "type": "assistant",
                "time": {"created": 900},
                "content": [background_shell_part("call_shell", "sh1")],
            }),
            synthetic_wake(
                "msg_w",
                5_000,
                serde_json::json!({"source": "shell", "jobID": "job1"}),
            ),
        ]);
        assert_eq!(
            transcript.background_tasks.len(),
            1,
            "the decode alone cannot retire the tool task"
        );
        let cached = vec![BackgroundTask {
            tool: ToolIdentity {
                name: "shell".into(),
                call_id: "job1".into(),
            },
            shell_id: Some("sh1".into()),
            started_at: Some(1_000),
            job_id: Some("job1".into()),
            job_sourced: true,
            ..Default::default()
        }];

        render_job_rows(&mut transcript, &cached);

        assert!(
            transcript.background_tasks.is_empty(),
            "the Wake retires the cached job and its matched tool task: {:#?}",
            transcript.background_tasks
        );
    }

    /// AC3 (the same-read half): a Wake naming the job retires it even though
    /// the list still reports it running, through the job id the task carries
    /// as its call id.
    #[test]
    fn a_wake_naming_the_job_retires_it_in_the_same_read() {
        let mut transcript = decode_messages(&[synthetic_wake(
            "msg_w",
            5_000,
            serde_json::json!({"source": "codemode", "jobID": "job_cc"}),
        )]);
        let cached = merge_job_tasks(
            &mut transcript,
            "ses_1",
            &decode_job_list(&hand_authored_job_list()).expect("the recorded envelope"),
        );
        assert_eq!(
            cached
                .iter()
                .map(|task| task.job_id.as_deref())
                .collect::<Vec<_>>(),
            [Some("job_img"), Some("job_vid")],
            "a Wake-retired job is never cached"
        );

        let ids: Vec<&str> = transcript
            .background_tasks
            .iter()
            .map(|task| task.tool.call_id.as_str())
            .collect();
        assert_eq!(ids, ["job_img", "job_vid"], "the Wake retires job_cc");
    }

    /// The job list's session ids are the read's busy set (issue #599): a child
    /// that owns a running job is provably working even when its session is
    /// idle, and a finished job's session is not busy.
    #[test]
    fn the_running_job_list_names_the_busy_sessions() {
        let mut transcript = SessionTranscript::new(vec![]);
        let jobs = serde_json::json!({
            "data": [
                {
                    "id": "job_child", "kind": "shell", "sessionID": "ses_child",
                    "status": "running", "shellID": "sh_1", "command": "sleep 60",
                    "time": {"started": 1000},
                },
                {
                    "id": "job_done", "kind": "shell", "sessionID": "ses_done",
                    "status": "completed", "shellID": "sh_2", "command": "true",
                    "time": {"started": 2000, "completed": 3000},
                },
            ]
        });

        merge_job_tasks(
            &mut transcript,
            "ses_1",
            &decode_job_list(&jobs).expect("the envelope"),
        );

        assert!(
            transcript.busy_sessions.contains("ses_child"),
            "a running job's session is busy: {:?}",
            transcript.busy_sessions
        );
        assert!(
            !transcript.busy_sessions.contains("ses_done"),
            "a finished job's session is not busy"
        );
    }

    /// A Child Job carries the subagent row label its owner session names, and
    /// `None` when no row names that child (the render falls back to
    /// `↳ 子会话`).
    #[test]
    fn a_child_job_carries_its_owner_rows_label() {
        let mut transcript = decode_messages(&[serde_json::json!({
            "id": "msg_a",
            "type": "assistant",
            "time": {"created": 900},
            "content": [background_subagent_part("call_sub", "ses_child")],
        })]);
        let jobs = serde_json::json!({
            "data": [
                {
                    "id": "job_in_child", "kind": "codemode", "sessionID": "ses_child",
                    "status": "running", "time": {"started": 1000},
                },
                {
                    "id": "job_orphan", "kind": "image", "sessionID": "ses_gone",
                    "status": "running", "time": {"started": 2000},
                    "path": "/tmp/orphan.png", "model": "img-model",
                },
                {
                    "id": "job_own", "kind": "video", "sessionID": "ses_1",
                    "status": "running", "time": {"started": 500},
                    "path": "/tmp/own.mp4",
                },
            ]
        });
        merge_job_tasks(
            &mut transcript,
            "ses_1",
            &decode_job_list(&jobs).expect("the envelope"),
        );

        let task = |id: &str| {
            transcript
                .background_tasks
                .iter()
                .find(|task| task.job_id.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("the `{id}` job must merge"))
        };
        assert_eq!(
            task("job_in_child").owner_label.as_deref(),
            Some("review"),
            "the subagent row's own label names the child"
        );
        assert_eq!(
            task("job_orphan").owner_label,
            None,
            "no row names the orphan child"
        );
        // ADR-0118: the neutral child fact is the job's own owner session, not
        // the label — an own-session job and a child no row names both leave
        // `owner_label` `None`, so the row's `↳` fallback needs this field.
        assert!(
            task("job_in_child").child_job,
            "a descendant's job is a Child Job"
        );
        assert!(
            task("job_orphan").child_job,
            "an unattributed descendant is still a child"
        );
        assert!(
            !task("job_own").child_job,
            "the session's own job is not a Child Job"
        );
    }

    /// A Child Job's owner may be a job row that appears LATER in the list (or
    /// sorts after it): the owner label is resolved after the whole read is
    /// merged, so the row still renders `↳ review the diff` rather than the
    /// `↳ 子会话` fallback.
    #[test]
    fn a_child_job_finds_an_owner_row_later_in_the_same_response() {
        let mut transcript = decode_messages(&[]);
        let jobs = serde_json::json!({
            "data": [
                // The child comes FIRST and sorts first, while its owner
                // (`childSessionID = ses_child`) comes later and starts later.
                {
                    "id": "job_child", "kind": "codemode", "sessionID": "ses_child",
                    "status": "running", "time": {"started": 1000},
                },
                {
                    "id": "job_owner", "kind": "subagent", "sessionID": "ses_1",
                    "status": "running", "time": {"started": 2000},
                    "childSessionID": "ses_child", "agent": "general",
                    "description": "review the diff",
                },
            ]
        });
        let cached = merge_job_tasks(
            &mut transcript,
            "ses_1",
            &decode_job_list(&jobs).expect("the envelope"),
        );

        let task = |id: &str| {
            transcript
                .background_tasks
                .iter()
                .find(|task| task.job_id.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("the `{id}` job must merge"))
        };
        assert_eq!(
            task("job_child").owner_label.as_deref(),
            Some("review the diff"),
            "the later job row names the child"
        );
        assert_eq!(
            task("job_owner").owner_label,
            None,
            "the owner is a parent row, not a Child Job"
        );
        // The cache carries the same resolved marker, so a later failed read
        // re-attaches a correctly labelled row.
        let cached_child = cached
            .iter()
            .find(|task| task.job_id.as_deref() == Some("job_child"))
            .expect("the child job is cached");
        assert_eq!(cached_child.owner_label.as_deref(), Some("review the diff"));
    }

    /// ADR-0118: the part a job Wake joins back to — the `metadata.jobID` of
    /// the `execute` / `generate_image` call — also records the entry's label:
    /// a Code Mode script's first line, or the path a generation saves to.
    #[test]
    fn a_job_launch_part_exposes_its_job_and_label() {
        let code = decode_tool_item(&codemode_part(
            "call_exec",
            "job_cc",
            "\n\n  const answer = 42\nawait ship(answer)",
        ));
        assert_eq!(code.job_launch_id(), Some("job_cc"));
        assert_eq!(code.job_launch_label().as_deref(), Some("const answer = 42"));

        let image = decode_tool_item(&serde_json::json!({
            "type": "tool",
            "id": "call_img",
            "name": "generate_image",
            "state": {
                "status": "completed",
                "input": {"prompt": "a red apple"},
                "content": [{"type": "text", "text": "started"}],
                "metadata": {"path": "/work/out/apple", "model": "acme/image", "jobID": "job_img"},
            },
            "time": {"created": 900},
        }));
        assert_eq!(image.job_launch_id(), Some("job_img"));
        assert_eq!(
            image.job_launch_label().as_deref(),
            Some("/work/out/apple"),
            "an image/video launch's label is the path it saves to"
        );

        // A part that started no job names neither.
        let shell = decode_tool_item(&serde_json::json!({
            "type": "tool",
            "id": "call_shell",
            "name": "read",
            "state": {"status": "completed", "input": {"filePath": "/tmp/a"}},
            "time": {"created": 900},
        }));
        assert_eq!(shell.job_launch_id(), None);
        assert_eq!(shell.job_launch_label(), None);
    }
}
