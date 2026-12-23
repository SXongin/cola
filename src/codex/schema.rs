//! The pinned `codex app-server` surface and the probe that checks it
//! (spec #860, ticket #876; ADR-0090's probe-and-degrade consequence).
//!
//! Codex does not advertise its method list at runtime: `initialize`'s result
//! carries the binary's identity (`userAgent`, `codexHome`, platform) and
//! nothing else. The declared surface is therefore checked in as the reference
//! document generated from the pinned binary —
//! `docs/reference/codex-app-server-0.166.0.md`, produced by
//! `codex app-server generate-json-schema --out <dir>` — and the adapter reads
//! that document as its contract. A server reporting the pinned version is
//! checked against it directly.
//!
//! A server reporting another version is never assumed compatible. Its own
//! binary is asked for a schema (`generate-json-schema`) and the required
//! subset is checked against that; the binary's `--version` must match the
//! version the server reported, so a 0.165 CLI cannot vouch for a 0.166
//! daemon. A missing required method fails construction, named — never at the
//! first prompt. An older binary is refused outright.
//!
//! The check is at **method-name granularity by design**. The generated method
//! lists are the protocol's stable surface (a build either registers a method
//! or it does not); payload shapes are consumed by the adapter's typed
//! decoders in the tickets that implement the read model and the approval
//! flow, where a changed field fails as a named decode error on the read that
//! uses it. Shipping the full per-method JSON Schema and diffing every shape
//! would pin the adapter's boot path to a machine-local document for a check
//! the typed decoders already make strictly, so the constructor keeps the
//! method contract and records the version; the ADR amendment carries the
//! measured shape diff for the pinned-to-running delta.
//!
//! One capability is finer than a method name, and is read from the response
//! schemas: whether an approval method advertises a session-scoped decision
//! (`acceptForSession` / `approved_for_session`). The method list cannot say
//! it, and a newer daemon that kept the method while dropping the variant
//! would otherwise get a card control the server refuses (ticket #882). That
//! read is deliberately **fail-safe**: a response file the directory does not
//! carry advertises nothing.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use super::client::ServerVersion;
use super::error::{CodexError, Result};

/// The version the adapter was written against, and the version of the checked
/// in reference document.
pub(crate) const PINNED_VERSION: &str = "0.166.0";

/// Bound the two subprocesses a non-pinned server costs: `--version` plus
/// `generate-json-schema`. A probe that hangs must not hang the attach.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// The methods this adapter calls. A surface missing any of them cannot serve
/// a single feature cola's Codex path promises, so construction fails.
///
/// Every **production** request the adapter makes belongs here, not only the
/// prompt/read path: rename (`thread/name/set`), delete (`thread/delete`, also
/// the doctor probe's cleanup) and the liveness probe
/// (`thread/loaded/list`) are construction requirements too.
/// `the_required_set_covers_every_production_client_request` scans the
/// adapter's production sources so a new call cannot silently skip the gate.
pub(crate) const REQUIRED_CLIENT_METHODS: &[&str] = &[
    "initialize",
    "mcpServerStatus/list",
    "model/list",
    "skills/list",
    "thread/compact/start",
    "thread/delete",
    "thread/fork",
    "thread/items/list",
    "thread/list",
    "thread/loaded/list",
    "thread/name/set",
    "thread/read",
    "thread/resume",
    "thread/start",
    "thread/turns/list",
    "thread/unsubscribe",
    "turn/interrupt",
    "turn/start",
    "turn/steer",
];

/// The notifications the read model, Session Sync and card withdrawal consume
/// (tickets #879, #882, #883).
pub(crate) const REQUIRED_NOTIFICATIONS: &[&str] = &[
    "error",
    "item/agentMessage/delta",
    "item/commandExecution/outputDelta",
    "item/completed",
    "item/fileChange/outputDelta",
    "item/fileChange/patchUpdated",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/textDelta",
    "item/started",
    "serverRequest/resolved",
    "thread/compacted",
    "thread/started",
    "thread/status/changed",
    "thread/tokenUsage/updated",
    "turn/completed",
    "turn/diff/updated",
    "turn/plan/updated",
    "turn/started",
];

/// The server-initiated requests cola answers (the ten the ADR's correction
/// records). The three the adapter does not answer — account token refresh,
/// attestation and dynamic `item/tool/call` — are part of the pinned surface
/// but not part of this required set: a server that never sends them needs no
/// handler from cola.
pub(crate) const REQUIRED_SERVER_REQUESTS: &[&str] = &[
    "applyPatchApproval",
    "execCommandApproval",
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
    "item/permissions/requestApproval",
    "item/tool/requestUserInput",
    "mcpServer/elicitation/request",
];

/// The checked-in reference document is the pinned surface's source of truth:
/// the same list the schema diff is read against, embedded so a build cannot
/// drift from the document it ships beside.
const PINNED_REFERENCE: &str = include_str!("../../docs/reference/codex-app-server-0.166.0.md");

/// The approval methods whose **response** schema can carry a session-scoped
/// decision, and the generated file that declares it. `item/permissions/\
/// requestApproval` is deliberately absent: its response is a granted profile
/// with a `turn`/`session` scope, not an `acceptForSession` variant.
const SESSION_DECISION_RESPONSES: &[(&str, &str)] = &[
    (
        "item/commandExecution/requestApproval",
        "CommandExecutionRequestApprovalResponse.json",
    ),
    (
        "item/fileChange/requestApproval",
        "FileChangeRequestApprovalResponse.json",
    ),
    ("execCommandApproval", "ExecCommandApprovalResponse.json"),
    ("applyPatchApproval", "ApplyPatchApprovalResponse.json"),
];

/// The variants a response schema uses to spell "the same answer for the rest
/// of the session" — the modern `acceptForSession` decision and the legacy
/// `approved_for_session` one.
const SESSION_DECISION_VARIANTS: &[&str] = &["acceptForSession", "approved_for_session"];

/// The optional Thread Settings mutation method, detected from a server's
/// experimental schema surface instead of being required on the core baseline.
pub(crate) const SETTINGS_UPDATE_METHOD: &str = "thread/settings/update";

/// One server's own method lists, in the three directions the protocol
/// defines, plus the approval methods whose response advertises a session-wide
/// decision.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Surface {
    pub(crate) client_requests: BTreeSet<String>,
    pub(crate) notifications: BTreeSet<String>,
    pub(crate) server_requests: BTreeSet<String>,
    /// Methods whose generated response schema advertises a session-scoped
    /// decision (ticket #882). An empty set offers no session control at all,
    /// so a surface that could not be read is fail-safe rather than permissive.
    pub(crate) session_decisions: BTreeSet<String>,
    /// Client methods present only in the server's experimental schema; they
    /// are never required at construction and gate optional capabilities.
    pub(crate) optional_client_requests: BTreeSet<String>,
}

impl Surface {
    /// The pinned `0.166.0` surface, parsed from the checked-in reference.
    ///
    /// The session-decision set is the four methods the pinned response
    /// schemas advertise, recorded from
    /// [`SESSION_DECISION_RESPONSES`] rather than parsed: the reference
    /// document lists method names, not response variants.
    pub(crate) fn pinned() -> Self {
        let mut surface = Self::default();
        let mut section = None;
        for line in PINNED_REFERENCE.lines() {
            if let Some(heading) = line.strip_prefix("## ") {
                section = Section::from_heading(heading);
                continue;
            }
            let Some(section) = section else {
                continue;
            };
            let Some(method) = bullet_method(line) else {
                continue;
            };
            match section {
                Section::ClientRequests => {
                    surface.client_requests.insert(method.to_string());
                }
                Section::Notifications => {
                    surface.notifications.insert(method.to_string());
                }
                Section::ServerRequests => {
                    surface.server_requests.insert(method.to_string());
                }
            }
        }
        for (method, _) in SESSION_DECISION_RESPONSES {
            surface.session_decisions.insert((*method).to_string());
        }
        surface
    }

    /// Read the three lists — and the approval response variants — out of a
    /// `generate-json-schema` directory.
    pub(crate) fn from_generated_dir(directory: &Path) -> Result<Self> {
        Ok(Self {
            client_requests: methods_in(&directory.join("ClientRequest.json"))?,
            notifications: methods_in(&directory.join("ServerNotification.json"))?,
            server_requests: methods_in(&directory.join("ServerRequest.json"))?,
            session_decisions: session_decisions_in(directory),
            optional_client_requests: BTreeSet::new(),
        })
    }

    /// Record the methods that only an `--experimental` schema carries, so an
    /// optional method is detected without joining the required baseline.
    pub(crate) fn absorb_experimental_dir(&mut self, directory: &Path) {
        let Ok(experimental) = methods_in(&directory.join("ClientRequest.json")) else {
            return;
        };
        for method in experimental {
            if !self.client_requests.contains(&method) {
                self.optional_client_requests.insert(method);
            }
        }
    }

    /// Whether this server advertises `method` on the stable surface or — only
    /// when the connection opted in — its optional experimental surface.
    pub(crate) fn supports_client_request(&self, method: &str, experimental_api: bool) -> bool {
        self.client_requests.contains(method)
            || (experimental_api && self.optional_client_requests.contains(method))
    }

    /// Whether the initialize handshake must opt into `experimentalApi` for
    /// this surface's optional settings method to be served.
    pub(crate) fn needs_experimental_api(&self) -> bool {
        self.optional_client_requests.contains(SETTINGS_UPDATE_METHOD)
    }

    /// The approval methods this server advertises a session decision for.
    pub(crate) fn session_decisions(&self) -> BTreeSet<String> {
        self.session_decisions.clone()
    }

    /// The required methods this surface lacks, in the constants' order (so a
    /// failure names the same method every time).
    pub(crate) fn missing_required(&self) -> Vec<String> {
        let mut missing = Vec::new();
        for method in REQUIRED_CLIENT_METHODS {
            if !self.client_requests.contains(*method) {
                missing.push((*method).to_string());
            }
        }
        for method in REQUIRED_NOTIFICATIONS {
            if !self.notifications.contains(*method) {
                missing.push((*method).to_string());
            }
        }
        for method in REQUIRED_SERVER_REQUESTS {
            if !self.server_requests.contains(*method) {
                missing.push((*method).to_string());
            }
        }
        missing
    }

    /// The three list sizes, for the attach log (the pinned counts are
    /// 106 / 85 / 10).
    pub(crate) fn counts(&self) -> (usize, usize, usize) {
        (
            self.client_requests.len(),
            self.notifications.len(),
            self.server_requests.len(),
        )
    }
}

/// How construction learns the running server's method surface.
#[async_trait]
pub(crate) trait SurfaceProbe: Send + Sync {
    /// Whether the handshake should declare `capabilities.experimentalApi`,
    /// gated on the optional settings surface detection. Default false: a
    /// probe that cannot know before `initialize` keeps the stable request.
    async fn wants_experimental_api(&self) -> Result<bool> {
        Ok(false)
    }

    /// The surface of a server that reported `server`.
    async fn surface(&self, server: &ServerVersion) -> Result<Surface>;

    /// Where the surface came from, for the attach log and `cola doctor`.
    fn source(&self) -> String;
}

/// Accept the pinned surface for the pinned version and refuse every other
/// version loudly. This is the probe for a hermetic construction (tests) and
/// for a caller that has not wired the binary probe yet.
#[allow(dead_code)]
pub(crate) struct PinnedProbe;

#[async_trait]
impl SurfaceProbe for PinnedProbe {
    async fn surface(&self, server: &ServerVersion) -> Result<Surface> {
        if server.is_pinned() {
            return Ok(Surface::pinned());
        }
        if server.is_older_than_pin() {
            return Err(CodexError::OlderServer {
                pinned: PINNED_VERSION.to_string(),
                found: server.to_string(),
            });
        }
        Err(CodexError::Probe(format!(
            "server {server} is newer than the pinned codex-cli {PINNED_VERSION}, and this probe \
             only knows the pinned surface; probe the running binary instead of assuming the pin"
        )))
    }

    fn source(&self) -> String {
        format!("pinned codex-cli {PINNED_VERSION}")
    }
}

/// Probe the running binary: an exact pin uses the checked-in surface, any
/// other version regenerates the schema from that binary and verifies the
/// binary really is the one the server runs.
pub(crate) struct AutoProbe {
    binary: std::path::PathBuf,
    probed: tokio::sync::Mutex<Option<ProbedBinary>>,
}

#[derive(Clone)]
struct ProbedBinary {
    version: ServerVersion,
    surface: Surface,
}

impl AutoProbe {
    pub(crate) fn new(binary: impl Into<std::path::PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            probed: tokio::sync::Mutex::new(None),
        }
    }

    async fn fetch_probed(&self) -> Result<ProbedBinary> {
        if let Some(probed) = self.probed.lock().await.clone() {
            return Ok(probed);
        }
        let probed = probe_binary(&self.binary).await?;
        *self.probed.lock().await = Some(probed.clone());
        Ok(probed)
    }
}

#[async_trait]
impl SurfaceProbe for AutoProbe {
    async fn surface(&self, server: &ServerVersion) -> Result<Surface> {
        if server.is_pinned() {
            return Ok(Surface::pinned());
        }
        if server.is_older_than_pin() {
            return Err(CodexError::OlderServer {
                pinned: PINNED_VERSION.to_string(),
                found: server.to_string(),
            });
        }
        let probed = self.fetch_probed().await?;
        if probed.version.parsed != server.parsed {
            return Err(CodexError::BinaryVersionMismatch {
                binary: self.binary.display().to_string(),
                binary_version: probed.version.to_string(),
                server_version: server.to_string(),
            });
        }
        Ok(probed.surface)
    }

    fn source(&self) -> String {
        format!(
            "pinned codex-cli {PINNED_VERSION}, otherwise generated from {}",
            self.binary.display()
        )
    }
}

async fn probe_binary(binary: &Path) -> Result<ProbedBinary> {
    let mut version_command = tokio::process::Command::new(binary);
    version_command.arg("--version").kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        version_command.creation_flags(CREATE_NO_WINDOW);
    }
    let version = tokio::time::timeout(PROBE_TIMEOUT, version_command.output())
        .await
        .map_err(|_| {
            CodexError::Probe(format!(
                "`{} --version` did not answer within {PROBE_TIMEOUT:?}",
                binary.display()
            ))
        })?
        .map_err(|error| CodexError::Probe(format!("run `{} --version`: {error}", binary.display())))?;
    if !version.status.success() {
        return Err(CodexError::Probe(format!(
            "`{} --version` exited with {}; a failing binary is not trusted",
            binary.display(),
            version.status
        )));
    }
    let printed = String::from_utf8_lossy(&version.stdout);
    let binary_version = ServerVersion::parse(&printed).ok_or_else(|| {
        CodexError::Probe(format!(
            "`{} --version` printed no recognisable version: {printed:?}",
            binary.display()
        ))
    })?;
    if binary_version.is_pinned() || binary_version.is_older_than_pin() {
        return Ok(ProbedBinary {
            version: binary_version,
            surface: Surface::pinned(),
        });
    }

    let directory = tempfile::TempDir::new()
        .map_err(|error| CodexError::Probe(format!("create a schema directory: {error}")))?;
    generate_schema(binary, directory.path(), false).await?;
    let mut surface = Surface::from_generated_dir(directory.path())?;

    // The optional settings surface is detected separately and best-effort:
    // a binary that cannot generate an experimental schema still attaches on
    // the stable contract, reporting the optional capability unavailable.
    let experimental = tempfile::TempDir::new()
        .map_err(|error| CodexError::Probe(format!("create a schema directory: {error}")))?;
    if generate_schema(binary, experimental.path(), true).await.is_ok() {
        surface.absorb_experimental_dir(experimental.path());
    }
    Ok(ProbedBinary {
        version: binary_version,
        surface,
    })
}

async fn generate_schema(binary: &Path, directory: &Path, experimental: bool) -> Result<()> {
    let mut schema_command = tokio::process::Command::new(binary);
    schema_command
        .args(["app-server", "generate-json-schema", "--out"])
        .arg(directory);
    if experimental {
        schema_command.arg("--experimental");
    }
    schema_command.kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        schema_command.creation_flags(CREATE_NO_WINDOW);
    }
    let status = tokio::time::timeout(PROBE_TIMEOUT, schema_command.status())
        .await
        .map_err(|_| {
            CodexError::Probe(format!(
                "`{} app-server generate-json-schema` did not finish within {PROBE_TIMEOUT:?}",
                binary.display()
            ))
        })?
        .map_err(|error| {
            CodexError::Probe(format!(
                "run `{} app-server generate-json-schema`: {error}",
                binary.display()
            ))
        })?;
    if !status.success() {
        return Err(CodexError::Probe(format!(
            "`{} app-server generate-json-schema` exited with {status}",
            binary.display()
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Section {
    ClientRequests,
    Notifications,
    ServerRequests,
}

impl Section {
    fn from_heading(heading: &str) -> Option<Self> {
        if heading.starts_with("Client → server methods") {
            Some(Self::ClientRequests)
        } else if heading.starts_with("Notifications") {
            Some(Self::Notifications)
        } else if heading.starts_with("Server → client requests") {
            Some(Self::ServerRequests)
        } else {
            None
        }
    }
}

/// One `- \`method\`` bullet. Prose bullets (no backtick) are not methods, and
/// a later section's bullets are ignored because its heading selects no
/// [`Section`].
fn bullet_method(line: &str) -> Option<&str> {
    line.strip_prefix("- `")?.split('`').next()
}

/// The approval methods a generated directory advertises a session decision
/// for, read from the four response schemas.
///
/// Fail-safe by construction: a file the directory does not carry (an older
/// server, or one whose generator was restricted) advertises nothing, so the
/// card offers no session control rather than a decision the server would
/// refuse; an unparseable file is treated the same way. The check is the
/// variant's presence as a **schema value** (`enum` member or `const`), not a
/// substring of the document, so prose in a description cannot advertise a
/// decision the schema does not define.
fn session_decisions_in(directory: &Path) -> BTreeSet<String> {
    let mut methods = BTreeSet::new();
    for (method, file) in SESSION_DECISION_RESPONSES {
        let Ok(raw) = std::fs::read_to_string(directory.join(file)) else {
            continue;
        };
        let Ok(response) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if carries_session_variant(&response) {
            methods.insert((*method).to_string());
        }
    }
    methods
}

/// Whether a schema value declares a session-decision variant as one of its
/// legal values. Every `enum` member and `const` is inspected, at any depth:
/// the generated shape nests the decision under `properties`/`oneOf`.
fn carries_session_variant(value: &Value) -> bool {
    let is_variant = |name: &str| SESSION_DECISION_VARIANTS.contains(&name);
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| match key.as_str() {
            "enum" => value
                .as_array()
                .is_some_and(|values| values.iter().filter_map(Value::as_str).any(is_variant)),
            "const" => value.as_str().is_some_and(is_variant),
            _ => carries_session_variant(value),
        }),
        Value::Array(items) => items.iter().any(carries_session_variant),
        _ => false,
    }
}

fn methods_in(path: &Path) -> Result<BTreeSet<String>> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| CodexError::Probe(format!("read {}: {error}", path.display())))?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| CodexError::Probe(format!("parse {}: {error}", path.display())))?;
    let mut methods = BTreeSet::new();
    collect_methods(&value, &mut methods);
    if methods.is_empty() {
        return Err(CodexError::Probe(format!(
            "{} carries no method definitions",
            path.display()
        )));
    }
    Ok(methods)
}

/// Walk a generated schema and collect every `properties.method` enum. The
/// request/notification/request unions are the only shapes with that key, so
/// one recursive pass covers the file. A real definition has one value; every
/// enum member is collected so a merged fixture cannot silently lose one.
fn collect_methods(value: &Value, methods: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::Object(properties)) = map.get("properties") {
                match properties.get("method") {
                    Some(Value::String(name)) => {
                        methods.insert(name.clone());
                    }
                    Some(Value::Object(object)) => {
                        if let Some(name) = object.get("const").and_then(Value::as_str) {
                            methods.insert(name.to_string());
                        }
                        if let Some(values) = object.get("enum").and_then(Value::as_array) {
                            for name in values.iter().filter_map(Value::as_str) {
                                methods.insert(name.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
            for nested in map.values() {
                collect_methods(nested, methods);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_methods(item, methods);
            }
        }
        _ => {}
    }
}

/// Write a `generate-json-schema`-shaped fixture directory. Tests only: the
/// schema directories the probe reads are machine-generated, so a unit test
/// writes the three list files with the shape the parser expects.
#[cfg(test)]
pub(crate) fn write_generated_surface(
    directory: &Path,
    client_requests: &[&str],
    notifications: &[&str],
    server_requests: &[&str],
) -> std::io::Result<()> {
    for (file, methods) in [
        ("ClientRequest.json", client_requests),
        ("ServerNotification.json", notifications),
        ("ServerRequest.json", server_requests),
    ] {
        let one_of: Vec<Value> = methods
            .iter()
            .map(|method| {
                serde_json::json!({
                    "properties": { "method": { "enum": [method] } },
                    "required": ["method"],
                    "type": "object",
                })
            })
            .collect();
        std::fs::write(
            directory.join(file),
            serde_json::json!({ "oneOf": one_of }).to_string(),
        )?;
    }
    Ok(())
}

/// Write one approval response schema with `decisions` as its decision enum —
/// the shape a response-variant probe reads. Tests use it to model a newer
/// daemon that kept a method but dropped `acceptForSession`.
#[cfg(test)]
pub(crate) fn write_response_schema(directory: &Path, file: &str, decisions: &[&str]) {
    std::fs::write(
        directory.join(file),
        serde_json::json!({
            "type": "object",
            "properties": { "decision": { "type": "string", "enum": decisions } },
        })
        .to_string(),
    )
    .expect("write response schema fixture");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pinned_surface_matches_the_reference_counts() {
        let surface = Surface::pinned();
        assert_eq!(
            surface.counts(),
            (106, 85, 10),
            "the checked-in reference must parse to the pinned counts"
        );
        assert!(
            surface.missing_required().is_empty(),
            "the pinned surface must carry every required method: {:?}",
            surface.missing_required()
        );
    }

    /// ADR-0142 acceptance 3: `thread/settings/update` is optional, never part
    /// of the required core baseline, and is detected only from an
    /// experimental surface so an older server still attaches.
    #[test]
    fn the_settings_update_method_is_optional_and_detected_from_the_experimental_surface() {
        assert!(
            !REQUIRED_CLIENT_METHODS.contains(&SETTINGS_UPDATE_METHOD),
            "the optional settings mutation must not be required at construction"
        );
        assert!(
            !Surface::pinned().supports_client_request(SETTINGS_UPDATE_METHOD, true),
            "the pinned public reference omits the experimental method"
        );
        assert!(
            Surface::pinned().missing_required().is_empty(),
            "the older pinned surface still meets the core baseline"
        );

        let pinned = Surface::pinned();
        let stable_methods: Vec<&str> = pinned.client_requests.iter().map(String::as_str).collect();
        let notifications: Vec<&str> = pinned.notifications.iter().map(String::as_str).collect();
        let server_requests: Vec<&str> = pinned.server_requests.iter().map(String::as_str).collect();
        let mut experimental_methods = stable_methods.clone();
        experimental_methods.push(SETTINGS_UPDATE_METHOD);

        let stable = tempfile::tempdir().expect("tempdir");
        write_generated_surface(stable.path(), &stable_methods, &notifications, &server_requests)
            .expect("write stable fixture");
        let experimental = tempfile::tempdir().expect("tempdir");
        write_generated_surface(
            experimental.path(),
            &experimental_methods,
            &notifications,
            &server_requests,
        )
        .expect("write experimental fixture");

        let mut surface = Surface::from_generated_dir(stable.path()).expect("stable surface");
        assert!(!surface.needs_experimental_api());
        surface.absorb_experimental_dir(experimental.path());
        assert!(!surface.supports_client_request(SETTINGS_UPDATE_METHOD, false));
        assert!(surface.supports_client_request(SETTINGS_UPDATE_METHOD, true));
        assert!(surface.needs_experimental_api());
        assert!(
            surface.missing_required().is_empty(),
            "the optional method is not promoted into the required check"
        );
    }

    #[test]
    fn a_generated_directory_yields_the_same_lists() {
        let directory = tempfile::tempdir().expect("tempdir");
        write_generated_surface(directory.path(), &["alpha", "beta"], &["gamma"], &["delta"])
            .expect("write schema fixture");

        let surface = Surface::from_generated_dir(directory.path()).expect("generated surface");
        assert!(surface.client_requests.contains("alpha"));
        assert!(surface.client_requests.contains("beta"));
        assert!(surface.notifications.contains("gamma"));
        assert!(surface.server_requests.contains("delta"));
        assert!(
            surface.session_decisions().is_empty(),
            "a directory with no response schemas offers no session control"
        );
    }

    /// The pinned surface's session decisions are the four approval methods the
    /// `0.166.0` response schemas advertise; the permissions grant is not one.
    #[test]
    fn the_pinned_surface_offers_the_four_session_decisions() {
        let decisions = Surface::pinned().session_decisions();
        assert_eq!(
            decisions,
            [
                "applyPatchApproval",
                "execCommandApproval",
                "item/commandExecution/requestApproval",
                "item/fileChange/requestApproval",
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
        );
    }

    /// The set comes from the generated response schemas, not the method list:
    /// a schema that dropped `acceptForSession` advertises no session decision
    /// even though the method itself is still served.
    #[test]
    fn a_generated_directory_reads_the_session_decisions_from_its_responses() {
        let directory = tempfile::tempdir().expect("tempdir");
        write_generated_surface(
            directory.path(),
            &["m"],
            &["n"],
            &[
                "item/commandExecution/requestApproval",
                "item/fileChange/requestApproval",
                "execCommandApproval",
                "applyPatchApproval",
            ],
        )
        .expect("write schema fixture");
        write_response_schema(
            directory.path(),
            "CommandExecutionRequestApprovalResponse.json",
            &["accept", "acceptForSession", "decline"],
        );
        write_response_schema(
            directory.path(),
            "FileChangeRequestApprovalResponse.json",
            &["accept", "acceptForSession", "decline"],
        );
        write_response_schema(
            directory.path(),
            "ExecCommandApprovalResponse.json",
            &["approved", "approved_for_session", "denied"],
        );
        write_response_schema(
            directory.path(),
            "ApplyPatchApprovalResponse.json",
            &["approved", "approved_for_session", "denied"],
        );

        let surface = Surface::from_generated_dir(directory.path()).expect("generated surface");
        assert_eq!(
            surface.session_decisions(),
            Surface::pinned().session_decisions(),
            "a modern directory carries the same four methods"
        );

        // A newer daemon that kept the method but removed the variant: the
        // session decision is not offered, and the other three are untouched.
        write_response_schema(
            directory.path(),
            "CommandExecutionRequestApprovalResponse.json",
            &["accept", "decline"],
        );
        let surface = Surface::from_generated_dir(directory.path()).expect("generated surface");
        let decisions = surface.session_decisions();
        assert!(
            !decisions.contains("item/commandExecution/requestApproval"),
            "a dropped variant must not be offered: {decisions:?}"
        );
        assert_eq!(decisions.len(), 3);
        assert!(decisions.contains("item/fileChange/requestApproval"));
        assert!(decisions.contains("execCommandApproval"));
        assert!(decisions.contains("applyPatchApproval"));

        // The same method staying in the request list proves the set is read
        // from the response, not inferred from the method's presence.
        assert!(
            surface
                .server_requests
                .contains("item/commandExecution/requestApproval")
        );
    }

    /// A schema that only *mentions* the variant — in prose — advertises
    /// nothing: the decision has to be one of its legal values.
    #[test]
    fn prose_mentioning_the_variant_is_not_an_advertisement() {
        let directory = tempfile::tempdir().expect("tempdir");
        write_generated_surface(
            directory.path(),
            &["m"],
            &["n"],
            &["item/commandExecution/requestApproval"],
        )
        .expect("write schema fixture");
        std::fs::write(
            directory
                .path()
                .join("CommandExecutionRequestApprovalResponse.json"),
            serde_json::json!({
                "type": "object",
                "description": "acceptForSession is never offered by this build",
                "properties": { "decision": { "type": "string", "enum": ["accept", "decline"] } },
            })
            .to_string(),
        )
        .expect("write response schema");

        let surface = Surface::from_generated_dir(directory.path()).expect("generated surface");
        assert!(
            surface.session_decisions().is_empty(),
            "prose is not a legal value: {:?}",
            surface.session_decisions()
        );
    }

    #[test]
    fn a_missing_required_method_is_reported_by_name() {
        let mut surface = Surface::pinned();
        surface.client_requests.remove("turn/steer");
        surface.notifications.remove("thread/status/changed");

        let missing = surface.missing_required();
        assert!(missing.contains(&"turn/steer".to_string()));
        assert!(missing.contains(&"thread/status/changed".to_string()));
    }

    /// The gate exists so a newer daemon's generated surface cannot pass with a
    /// method the adapter calls: rename, delete and the liveness probe are as
    /// much a construction requirement as the prompt path. The sources are
    /// scanned rather than mirrored in a second hand-kept list, so adding a
    /// `request("…")` call fails here until `REQUIRED_CLIENT_METHODS` covers it.
    #[test]
    fn the_required_set_covers_every_production_client_request() {
        let mut called = BTreeSet::new();
        for source in [
            include_str!("approvals.rs"),
            include_str!("backend.rs"),
            include_str!("capabilities.rs"),
            include_str!("client.rs"),
            include_str!("diagnostics.rs"),
            include_str!("lifecycle.rs"),
            include_str!("threads.rs"),
            include_str!("transport.rs"),
        ] {
            called.extend(request_methods(source));
        }
        // The liveness probe names its method through a constant, so no literal
        // is at the call site; the constant itself is pinned here.
        called.insert(crate::codex::lifecycle::LIVENESS_METHOD.to_string());
        // One deliberate exception to the construction contract:
        // `experimentalFeature/list` is a best-effort diagnosis read
        // (ticket #883). It is not part of the adapter's required surface,
        // because an older or non-experimental server may not serve it; a
        // failure only makes the `agent_questions` capability `unknown`.
        called.remove("experimentalFeature/list");

        let required: BTreeSet<&str> = REQUIRED_CLIENT_METHODS.iter().copied().collect();
        let uncovered: Vec<&str> = called
            .iter()
            .map(String::as_str)
            .filter(|method| !required.contains(method))
            .collect();
        assert!(
            uncovered.is_empty(),
            "the adapter calls these client methods without requiring them at \
             construction: {uncovered:?}"
        );
    }

    /// The string literals passed as the method to `.request(…)` in `source`,
    /// scanning only its production half — each file's tests module follows
    /// everything else, so its scripted calls are excluded (they use methods
    /// like `thread/loaded/list` and `test/malformed` for fixtures, not the
    /// adapter's contract).
    fn request_methods(source: &str) -> BTreeSet<String> {
        let production = source.split("\nmod tests {").next().unwrap_or(source);
        let mut methods = BTreeSet::new();
        let mut rest = production;
        while let Some(position) = rest.find(".request(") {
            rest = &rest[position + ".request(".len()..];
            let call = rest.trim_start();
            let Some(literal) = call.strip_prefix('"') else {
                continue;
            };
            let Some(end) = literal.find('"') else {
                continue;
            };
            methods.insert(literal[..end].to_string());
        }
        methods
    }

    #[tokio::test]
    async fn the_pinned_probe_refuses_an_older_or_newer_server_loudly() {
        let pinned = PinnedProbe;
        for (raw, needle) in [
            ("codex-tui/0.162.0 (test)", "0.162.0"),
            ("codex-tui/0.167.0 (test)", "0.167.0"),
        ] {
            let server = ServerVersion::parse(raw).expect("version");
            let error = pinned.surface(&server).await.expect_err("refused").to_string();
            assert!(error.contains(needle), "{error}");
        }
    }

    /// Ticket #953's acceptance: the previous pin (`0.163.0`) is now older than
    /// the pin, so it is refused outright with the named version error rather
    /// than probed or assumed compatible. The rule is ordering-based, so
    /// `0.164.0` and `0.165.0` are refused by the same path.
    #[tokio::test]
    async fn the_previous_pin_is_refused_with_the_named_version_error() {
        let server = ServerVersion::parse("codex-tui/0.163.0 (test)").expect("version");
        for probe in [
            &PinnedProbe as &dyn SurfaceProbe,
            &AutoProbe::new("/nonexistent/codex"),
        ] {
            match probe
                .surface(&server)
                .await
                .expect_err("0.163.0 is older than the pin")
            {
                CodexError::OlderServer { pinned, found } => {
                    assert_eq!(pinned, "0.166.0");
                    assert_eq!(found, "0.163.0");
                }
                other => panic!("expected the named older-server error, got {other}"),
            }
        }
    }

    /// The pin costs no subprocess: the checked-in surface is used directly.
    #[tokio::test]
    async fn the_auto_probe_short_circuits_the_pinned_version() {
        let server = ServerVersion::parse("codex-tui/0.166.0 (test)").expect("version");
        let surface = AutoProbe::new("/nonexistent/codex")
            .surface(&server)
            .await
            .expect("the pin needs no binary");
        assert_eq!(surface.counts(), (106, 85, 10));
    }

    /// A non-pinned server is described by regenerating its own binary's
    /// schema, and a binary that is not the running one is refused. The fake
    /// binary stands in for `codex` so the probe's subprocess boundary is
    /// exercised hermetically.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_binary_probe_generates_and_verifies_a_newer_surface() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("tempdir");
        let binary = directory.path().join("codex");
        std::fs::write(
            &binary,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "codex-cli 0.167.0"
  exit 0
fi
out="$4"
mkdir -p "$out" || exit 1
printf '%s' '{"oneOf":[{"properties":{"method":{"enum":["initialize","turn/steer"]}}}]}' > "$out/ClientRequest.json"
printf '%s' '{"oneOf":[{"properties":{"method":{"enum":["turn/started"]}}}]}' > "$out/ServerNotification.json"
printf '%s' '{"oneOf":[{"properties":{"method":{"enum":["item/tool/requestUserInput"]}}}]}' > "$out/ServerRequest.json"
"#,
        )
        .expect("write fake codex");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .expect("make fake codex executable");

        let probe = AutoProbe::new(&binary);
        let newer = ServerVersion::parse("codex-tui/0.167.0 (test)").expect("version");
        let surface = probe.surface(&newer).await.expect("generated surface");
        assert!(surface.client_requests.contains("turn/steer"));
        assert_eq!(surface.counts(), (2, 1, 1));

        let other = ServerVersion::parse("codex-tui/0.168.0 (test)").expect("version");
        let error = probe
            .surface(&other)
            .await
            .expect_err("a different binary is refused");
        assert!(
            matches!(error, CodexError::BinaryVersionMismatch { .. }),
            "expected a version mismatch, got {error}"
        );
    }

    /// A binary that cannot run the generator is a loud probe failure.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unusable_probe_binary_is_a_loud_failure() {
        let newer = ServerVersion::parse("codex-tui/0.167.0 (test)").expect("version");
        let error = AutoProbe::new("/nonexistent/codex")
            .surface(&newer)
            .await
            .expect_err("an unusable binary is refused");
        assert!(matches!(error, CodexError::Probe(_)), "{error}");
    }

    /// A `--version` that prints a plausible string but exits unsuccessfully is
    /// not evidence of identity.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_version_command_is_not_trusted() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().expect("tempdir");
        let binary = directory.path().join("codex");
        std::fs::write(&binary, "#!/bin/sh\necho \"codex-cli 0.167.0\"\nexit 3\n").expect("write fake codex");
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
            .expect("make fake codex executable");

        let newer = ServerVersion::parse("codex-tui/0.167.0 (test)").expect("version");
        let error = AutoProbe::new(&binary)
            .surface(&newer)
            .await
            .expect_err("a failing binary is refused");
        assert!(error.to_string().contains("exited with"), "{error}");
    }
}
