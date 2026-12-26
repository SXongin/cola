//! The server lifecycle seam (spec #860, ticket #875).
//!
//! Discovering a server, attaching to it, checking it is healthy, optionally
//! starting one, yielding an Owned Server to a Coexistent one and reaping it
//! are all **client** concerns, not bridge concerns. OpenCode has a Shared
//! Store, a Coexistent Server and an Owned Server to yield; Codex's daemon is
//! never owned or reaped (ADR-0090). Putting that policy in the bridge would
//! force a `kind` branch into the poll loop — the double rewrite ADR-0090
//! rejects.
//!
//! So the active client implements this narrow trait, and the bridge has one
//! call ([`ServerLifecycle::ensure_attached`]) plus
//! [`AttachOutcome`] as its failure signal. The vocabulary here is neutral:
//! no OpenCode process class, generation strategy or discovery type crosses the
//! seam. The adapter keeps its richer internal types; only the four shapes a
//! caller needs are shared:
//!
//! - [`EnsureAttached`] — what the caller knows (is a message waiting, is a
//!   turn streaming);
//! - [`AttachOutcome`] — attached / serverless / a server it could not
//!   classify;
//! - [`AttachmentStatus`] — the read `cola status` and `cola doctor` report;
//! - [`RestartOutcome`] — `/restart-runtime`'s neutral result.
//!
//! [`ServerLifecycle::ensure_attached`] is deliberately **required**: a new
//! backend cannot silently inherit a healthy-looking "attached" answer while
//! its runtime is actually unreachable. A client with no lifecycle of its own
//! (a peer attachment the user manages, or a test double) implements the
//! explicit "already attached, nothing to do" body instead.

use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::{FuturesUnordered, StreamExt};

use crate::error::Result;

use super::Backend;

/// One "ensure attached" request from the bridge.
///
/// The bridge only knows these facts; the client owns the policy.
pub struct EnsureAttached<'a> {
    /// A start is allowed (the demand path, or an `eager` boot). The client
    /// still enforces its own start policy.
    pub allow_spawn: bool,
    /// The poll path may start one only when a turn is in flight, so a
    /// mid-stream generation's next poll finds a live server instead of 502ing.
    pub heal_when_busy: bool,
    /// The busy probe. The client calls it **after it has acquired its
    /// lifecycle lock**, at the migration/yield decision, so the answer
    /// describes the serialized pass rather than the moment the bridge built
    /// the request. A contended read is treated as busy by the bridge (the
    /// conservative answer: never migrate when the state cannot be read).
    pub busy: &'a (dyn Fn() -> bool + Sync),
    /// The process-start pass. A start that cannot resolve a generation is
    /// **not** fatal at boot when a default-store server is alive (the next
    /// reconnect pass attaches once it classifies), and boot does not wait on
    /// the extra request-readiness probe the demand path uses — the start
    /// already resolved the generation. The poll and demand paths leave this
    /// false.
    pub boot: bool,
}

/// The result of one ensure pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachOutcome {
    /// A server is attached (or the client has nothing to manage).
    Attached,
    /// No server is attached. For a client that may spawn, none could be
    /// started under the current policy; for one that may not, this is the
    /// steady state.
    Serverless,
    /// A server was found but could not be classified. The evidence is for the
    /// caller to report; the client is serverless and retries on a later pass.
    Inconclusive { url: String, evidence: String },
}

/// One eligible server that is not the canonical attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtherServer {
    pub url: String,
    pub pid: i32,
}

/// What an attachment looks like to a read-only introspection command
/// (`cola status`, `cola doctor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentStatus {
    pub url: String,
    pub pid: i32,
    /// The client's own protocol label for display — for an OpenCode
    /// attachment the resolved generation (`v1`/`v2`), for another client its
    /// equivalent opaque label. `None` when the client could not classify the
    /// attachment; never guessed. The seam does not interpret the value.
    pub generation: Option<String>,
    /// The probe's evidence, the detail line when the generation is unknown.
    pub evidence: String,
    /// Other eligible servers the client is not attached to.
    pub other_servers: Vec<OtherServer>,
}

/// One capability the attached runtime advertised, rendered neutrally for
/// `cola status`/`cola doctor` (ADR-0090 decision 3, ticket #883).
///
/// A capability is a **claim the connection can be held to**, not a feature
/// this build merely hopes for: the Codex adapter lists what its verified
/// `initialize` surface covers, and its counts. The seam never interprets the
/// pair — a caller prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capability {
    pub name: String,
    pub value: String,
}

/// What is proven about one local process using this client's runtime
/// (ADR-0090 decision 3's diagnosis).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserClientState {
    /// The process holds a live connection to the discovered runtime (proven
    /// from its open socket file descriptor where the OS exposes it).
    Attached,
    /// The process runs its own embedded runtime and shares nothing.
    Embedded,
    /// The process may share the runtime, but neither its argv nor its open
    /// descriptors settle it.
    Unverified,
    /// The process points at an endpoint that is not the discovered runtime,
    /// or at no reachable runtime at all, so it cannot share this one.
    Unreachable,
}

/// One local client process the active adapter observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserClient {
    pub pid: i32,
    pub binary: String,
    pub state: UserClientState,
    /// Why the state was concluded, for the report and the log.
    pub detail: String,
}

/// The runtime's state as the active client reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientState {
    /// Attached and answering.
    Attached,
    /// A runtime was found but this process could not attach to it.
    Unattached,
    /// No runtime was found.
    Absent,
}

/// The read-only diagnosis `cola status` and `cola doctor` report for the
/// **active** client (ADR-0090 decision 3, ticket #883).
///
/// Deliberately neutral: the id and kind come from the config, and everything
/// an adapter knows about its own runtime — endpoint, capabilities, the local
/// clients it can prove something about — arrives here. The CLI never spells a
/// runtime-specific type, so a second adapter reports through the same shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientReport {
    /// The endpoint this client targets, even when no runtime is serving it
    /// (a unix socket path or a `ws://` URL).
    pub endpoint: String,
    pub state: ClientState,
    /// The evidence for `state` — the daemon's own report, or why it is
    /// absent.
    pub detail: String,
    /// The binary the runtime executes, when it can be learned (Codex's
    /// managed daemon binary is not the CLI on `PATH`).
    pub runtime_binary: Option<String>,
    /// The connected server's version, platform and verified surface.
    pub version: Option<String>,
    pub platform: Option<String>,
    pub surface_source: Option<String>,
    /// What the connected server's verified surface covers.
    pub capabilities: Vec<Capability>,
    /// Local processes using this client, in pid order.
    pub user_clients: Vec<UserClient>,
    /// The client binary this install would run, resolved where the adapter
    /// would spawn it.
    pub client_binary: Option<String>,
}

/// The `cola doctor` turn outcome (ADR-0090's amendment: a turn with no
/// usable credential is accepted and then fails as a retryable `error`, so a
/// login-shaped check would pass while every turn died).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnProbe {
    /// The configured provider completed a minimal turn. `cleanup` names a
    /// failure to remove the probe's scratch thread (or stop its turn): the
    /// provider worked, but the diagnostic must not present a clean pass when
    /// it left its own write behind.
    Passed { detail: String, cleanup: Option<String> },
    /// The turn failed — a retryable or terminal error, a refusal, a closed
    /// connection, or the budget expiry. A cleanup failure is appended to the
    /// detail.
    Failed { detail: String },
    /// The probe could not run (no runtime attached, or the user opted out).
    NotAttempted { detail: String },
}

/// `/restart-runtime`'s neutral outcome. A runtime is restartable when cola may
/// touch it — one it started, or the V2 Shared Service through its own
/// `opencode service restart` (ADR-0085), which cola does not own (ADR-0128).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartOutcome {
    /// An Owned server was restarted.
    Restarted,
    /// The managed Shared Service was restarted.
    RestartedService,
    /// Another tool's server — never touched.
    NotOwned,
    /// No server is running.
    NoServer,
}

/// What [`ServerLifecycle::restart_server`] **would** do, decided without side
/// effects (ADR-0128). The bridge asks this first, so it can say "this runtime
/// is not mine" before it offers a confirmation that would interrupt work for
/// nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPlan {
    /// The runtime is cola's to restart.
    Restartable,
    /// A runtime exists, but another tool — or the user — owns it.
    NotOwned,
    /// No runtime is running. `may_start` reports the client's `start_server`
    /// policy: whether the next message would start one, which the reply names
    /// instead of promising a start this command will not perform.
    NoServer { may_start: bool },
}

/// How long a process that is about to exit lets a client give back what it
/// holds on the runtime (issue #918).
///
/// A hint, not a security boundary: the caller wraps the call in its own
/// [`tokio::time::timeout`], so a wedged runtime delays an exit by at most this
/// much (plus scheduling). Kept short — a restart's user-visible cost — because
/// the work is a handful of local round trips on an already-open connection.
pub const DETACH_BUDGET: Duration = Duration::from_millis(300);

/// The active client's discover / attach / health / optionally-start surface.
///
/// [`Self::ensure_attached`] is required: a client must state its attachment
/// explicitly, so a disconnected runtime can never look healthy by inheriting
/// a default. The read-only methods keep defaults stating **this client has
/// nothing to report** — a peer attachment whose daemon the user owns, or a
/// test double.
#[async_trait]
pub trait ServerLifecycle: Send + Sync {
    /// Ensure the client is attached to its runtime, honoring the request's
    /// spawn allowance and busy probe. This is the poll loop's one entry
    /// point; it never returns "which server class"; it returns whether the
    /// client is attached and, when resolution failed, why.
    ///
    /// A client with no lifecycle of its own answers
    /// `Ok(AttachOutcome::Attached)` explicitly.
    async fn ensure_attached(&self, request: EnsureAttached<'_>) -> Result<AttachOutcome>;

    /// Read-only attachment; `Ok(None)` = nothing to report, `Err` = discovery failed.
    async fn attachment_status(&self) -> Result<Option<AttachmentStatus>> {
        Ok(None)
    }

    /// The client-scoped diagnosis `cola status`/`cola doctor` report
    /// (ADR-0090 decision 3): which runtime was found, whether the local
    /// client(s) share it, and what the connection advertised. `None` when the
    /// client has no runtime to diagnose.
    ///
    /// Read-only: a client may dial/attach to learn the capabilities, but it
    /// must not start or write to the runtime. The one write a diagnostic may
    /// need is [`Self::probe_turn`], which the CLI gates explicitly.
    async fn client_report(&self) -> Option<ClientReport> {
        None
    }

    /// Establish that the configured provider can actually complete a turn
    /// (ADR-0090's amendment, ticket #883). This is a **real turn** on a
    /// scratch thread — a side effect on a runtime cola does not own — so a
    /// plain `status` never calls it, and `doctor` calls it by default with
    /// `--no-turn-check` as the explicit opt-out.
    async fn probe_turn(&self) -> TurnProbe {
        TurnProbe::NotAttempted {
            detail: "this client has no turn probe".to_string(),
        }
    }

    /// What [`Self::restart_server`] would do, decided **without side effects**
    /// (ADR-0128). The bridge asks this before a confirmation card, so "not
    /// mine" is answered before the user agrees to interrupt anything.
    ///
    /// Default: nothing to restart.
    async fn restart_plan(&self) -> Result<RestartPlan> {
        Ok(RestartPlan::NoServer { may_start: false })
    }

    /// Restart the runtime **only where cola may touch it** (an Owned Server,
    /// or the V2 Shared Service through its own CLI — ADR-0085/0128). Default:
    /// no server to restart.
    async fn restart_server(&self) -> Result<RestartOutcome> {
        Ok(RestartOutcome::NoServer)
    }

    /// Give back what this client holds on the runtime before the process
    /// exits (issue #918). **Not a stop**: the runtime, its servers and its
    /// sessions are untouched; only this client's own holds — a push
    /// subscription, a lease — are released.
    ///
    /// A client whose runtime has no such concept keeps this default: there is
    /// nothing to give back, and the default is the explicit statement, not a
    /// failed release. Best-effort by contract: an implementation must return
    /// within `budget`, log what it managed, and never panic or fail — the
    /// caller is already leaving and must not be delayed or turned into an
    /// error by it.
    ///
    /// What this buys is bounded: the Codex daemon keeps an unsubscribed
    /// thread loaded for its own grace window, and a release only starts that
    /// window earlier. It is not a correctness guarantee for any operation
    /// (spec #922 made the provider creation-only, so nothing depends on a
    /// thread being cold).
    async fn detach(&self, _budget: Duration) {}
}

/// Run [`ServerLifecycle::detach`] under an exit's hard backstop.
///
/// The client's own pass must respect `budget`; this wrapper is what makes a
/// client that ignores the contract harmless to the exit. The margin lets a
/// slow-but-finishing pass write its own summary line before the hard limit
/// fires. Failures are already the client's to log — this adds one line when
/// the client did not finish in time and then returns, never an error.
pub async fn detach_within<C>(client: &C, budget: Duration)
where
    C: ServerLifecycle + ?Sized,
{
    /// How much longer than the client's own budget the exit waits.
    const BACKSTOP_MARGIN: Duration = Duration::from_millis(50);

    let backstop = budget + BACKSTOP_MARGIN;
    match tokio::time::timeout(backstop, client.detach(budget)).await {
        Ok(()) => {}
        Err(_) => {
            tracing::warn!("the client did not hand back what it holds within {backstop:?}; exiting anyway")
        }
    }
}

/// How long one in-flight readiness probe may take. A slow host or a
/// cold-starting server can take seconds to answer one lightweight request;
/// the generation probe allows 5 s, and a shorter bound would cancel a valid
/// response forever and misreport the server as never having served a request.
const READINESS_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a fresh readiness probe is launched while an earlier one is still
/// unanswered. A server in its startup window swallows requests forever, so
/// waiting out the full attempt bound before launching the next probe would
/// make every Lazy Start pay that bound; hedging recovers as soon as any probe
/// lands after the window while still giving a slow-but-live probe its full
/// attempt bound.
const READINESS_HEDGE_INTERVAL: Duration = Duration::from_millis(300);

/// What one readiness probe established.
enum ReadinessAttempt {
    /// The server answered HTTP (success or error), or the backend reported it
    /// ready.
    Ready,
    /// The probe stayed unanswered or failed at the transport layer.
    Failed(String),
}

/// Wait until a freshly spawned server actually serves requests, within
/// `timeout`.
///
/// A server may accept TCP before its HTTP dispatch is fully wired up;
/// requests landing in that startup window are swallowed silently and hang
/// forever — the Lazy Start flow's first request always landed there, hanging
/// the turn silently (the Lazy Start silent-hang incident). Each attempt
/// probes the backend's lightweight [`Backend::readiness_probe`] (V2
/// `GET /api/info`, V1 `GET /global/health`), never the full session-list
/// walk, on a fresh connection. Attempts are hedged at
/// [`READINESS_HEDGE_INTERVAL`] so one swallowed probe cannot hide a server
/// that is already answering, and each attempt is bounded by
/// [`READINESS_ATTEMPT_TIMEOUT`] so a slow response still completes instead of
/// being cancelled at 1.5 s. An **HTTP response** — success or error — counts
/// as ready; a **transport** failure (connect/send/timeout) is not a response
/// and keeps retrying until the outer deadline. On timeout the evidence names
/// the probe count and the last failure, so a slow start is distinguishable
/// from a wedged one.
pub(crate) async fn wait_for_server_ready<T>(
    backend: &T,
    timeout: Duration,
) -> std::result::Result<(), String>
where
    T: Backend + ?Sized,
{
    let deadline = tokio::time::Instant::now() + timeout;
    let mut next_launch = tokio::time::Instant::now();
    let mut attempts = 0u32;
    let mut last_failure: Option<String> = None;
    let mut in_flight = FuturesUnordered::new();
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(readiness_timeout(timeout, attempts, last_failure.as_deref()));
        }
        if now >= next_launch {
            attempts += 1;
            in_flight.push(async move {
                match tokio::time::timeout(READINESS_ATTEMPT_TIMEOUT, backend.readiness_probe()).await {
                    Ok(Ok(())) => ReadinessAttempt::Ready,
                    Ok(Err(error)) if answered(&error) => ReadinessAttempt::Ready,
                    Ok(Err(error)) => ReadinessAttempt::Failed(failure_reason(&error)),
                    Err(_) => ReadinessAttempt::Failed(format!(
                        "no response within {}ms",
                        READINESS_ATTEMPT_TIMEOUT.as_millis()
                    )),
                }
            });
            next_launch = now + READINESS_HEDGE_INTERVAL;
        }
        if in_flight.is_empty() {
            tokio::time::sleep_until(next_launch.min(deadline)).await;
            continue;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                return Err(readiness_timeout(timeout, attempts, last_failure.as_deref()));
            }
            _ = tokio::time::sleep_until(next_launch) => {}
            Some(attempt) = in_flight.next() => match attempt {
                ReadinessAttempt::Ready => return Ok(()),
                ReadinessAttempt::Failed(reason) => last_failure = Some(reason),
            },
        }
    }
}

/// The neutral evidence for a readiness wait that ran out its budget: how
/// many probes were launched and why the latest completed one failed. The
/// adapter owns the runtime's error vocabulary; this helper only reports the
/// neutral facts.
fn readiness_timeout(timeout: Duration, attempts: u32, last_failure: Option<&str>) -> String {
    let last = last_failure.unwrap_or("no probe completed before the deadline");
    format!(
        "accepted connections but never served a request within {timeout:?} ({attempts} probes; last failure: {last})"
    )
}

/// The failure text for one probe, including its underlying causes.
///
/// `reqwest::Error`'s own Display is only the kind and URL; the concrete
/// transport cause (connection refused, TLS, DNS) lives in its `source()`
/// chain. Append the unseen causes (bounded depth) so the timeout evidence can
/// tell a slow start from a refused or broken connection.
fn failure_reason(error: &crate::error::BridgeError) -> String {
    const MAX_CAUSES: usize = 8;
    let mut reason = error.to_string();
    let mut source = std::error::Error::source(error);
    for _ in 0..MAX_CAUSES {
        let Some(cause) = source else { break };
        let text = cause.to_string();
        if !reason.contains(&text) {
            reason.push_str(": ");
            reason.push_str(&text);
        }
        source = cause.source();
    }
    reason
}

/// Whether an error proves the server answered, as opposed to a transport
/// failure before any response.
///
/// `BridgeError::Http` carries the reqwest error, so a status / decode / body
/// failure is a response; connect, keep-alive and send failures are not. Every
/// other variant comes from code that ran after a response was read.
fn answered(error: &crate::error::BridgeError) -> bool {
    match error {
        crate::error::BridgeError::Http(error) => {
            !(error.is_connect() || error.is_timeout() || error.is_request())
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;

    /// A lifecycle that records the exit pass instead of holding anything.
    #[derive(Default)]
    struct RecordingDetach {
        calls: std::sync::atomic::AtomicUsize,
        budget: std::sync::Mutex<Option<Duration>>,
        /// Ignore the budget entirely, the contract violation the backstop is
        /// for.
        hang: bool,
    }

    impl RecordingDetach {
        fn calls(&self) -> usize {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn budget(&self) -> Option<Duration> {
            *self.budget.lock().expect("recorded budget")
        }
    }

    #[async_trait]
    impl ServerLifecycle for RecordingDetach {
        async fn ensure_attached(&self, _request: EnsureAttached<'_>) -> Result<AttachOutcome> {
            Ok(AttachOutcome::Attached)
        }

        async fn detach(&self, budget: Duration) {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            *self.budget.lock().expect("recorded budget") = Some(budget);
            if self.hang {
                std::future::pending::<()>().await;
            }
        }
    }

    /// An exit detach reaches the client once, with the caller's budget.
    #[tokio::test]
    async fn detach_within_calls_the_client_with_its_budget() {
        let client = RecordingDetach::default();
        detach_within(&client, Duration::from_millis(20)).await;
        assert_eq!(client.calls(), 1);
        assert_eq!(client.budget(), Some(Duration::from_millis(20)));
    }

    /// A client that ignores its budget cannot hold the exit past the backstop.
    #[tokio::test]
    async fn detach_within_bounds_a_client_that_never_returns() {
        let client = RecordingDetach {
            hang: true,
            ..RecordingDetach::default()
        };
        let started = std::time::Instant::now();
        // A reverted `detach_within` (a direct `client.detach` await) would
        // hang here; the outer timeout turns that regression into a failure
        // instead of a stuck test.
        tokio::time::timeout(
            Duration::from_secs(2),
            detach_within(&client, Duration::from_millis(20)),
        )
        .await
        .expect("detach_within must return on its own backstop");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the backstop must end the wait near the budget, not on the client"
        );
        assert_eq!(client.calls(), 1);
    }

    #[tokio::test]
    async fn a_connection_failure_is_not_readiness() {
        // `no_proxy`: an environment proxy would answer for the refused port
        // and turn this into a response, hiding the case under test.
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("port 1 must refuse the connection");
        let bridge_error = crate::error::BridgeError::Http(error);
        assert!(
            !answered(&bridge_error),
            "a connect/send failure is not an HTTP response"
        );
        let reason = failure_reason(&bridge_error).to_ascii_lowercase();
        assert!(
            reason.contains("connect") || reason.contains("refused"),
            "the failure reason must carry the transport cause: {reason}"
        );
    }

    #[test]
    fn an_application_error_after_a_response_is_readiness() {
        assert!(answered(&crate::error::BridgeError::OpenCode(
            "request failed: 401 Unauthorized".into()
        )));
    }
}
