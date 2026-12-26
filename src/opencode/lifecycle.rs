//! The OpenCode server lifecycle: discovery, attach, health, an optional start
//! and the yield/reap policy (ADR-0013, ADR-0085; spec #860 ticket #875).
//!
//! This is the OpenCode implementation of
//! [`crate::backend::ServerLifecycle`]. Everything runtime-specific lives here,
//! not in the bridge:
//!
//! - the Shared Store invariant (attach to whatever server reads the default
//!   store, whoever started it — ADR-0013);
//! - the Shared Service / Coexistent / Owned selection order and the
//!   yield-and-reap policy (ADR-0085);
//! - generation re-probing on every attach/reconnect (spec #364 §2);
//! - Lazy Start and the eager boot's spawn.
//!
//! The bridge sees one [`ServerLifecycle::ensure_attached`] call and an
//! [`AttachOutcome`]; it never names a process class or a discovery type.

use std::time::Duration;

use async_trait::async_trait;

use crate::backend::lifecycle::{
    AttachOutcome, AttachmentStatus, Capability, ClientReport, ClientState, EnsureAttached, OtherServer,
    RestartOutcome, RestartPlan, ServerLifecycle,
};
use crate::backend::wait_for_server_ready;
use crate::config::{ServerStartPolicy, port_from_url};
use crate::error::BridgeError;
use crate::opencode::attach;
use crate::opencode::client::OpenCodeBackend;
use crate::opencode::discovery::{self, ServerCandidate};
use crate::opencode::transport::Transport;

/// Whether the server cola is currently attached to is still present in this
/// scan — the same process (pid, when the attach path carried one) on the same
/// port, still on the default store.
///
/// This is the guard that separates "the canonical pick moved to another live
/// server" (defer while a turn is in flight — the server being left behind is
/// still serving) from "the attached server is gone" (reattach immediately,
/// even busy: the endpoint is dead). A replacement on the same port is NOT the
/// attached server — its pid differs, so the old endpoint is gone and the pass
/// must re-resolve now.
fn current_is_alive(candidates: &[ServerCandidate], current: &str, attached_pid: Option<i32>) -> bool {
    let Some(port) = port_from_url(current) else {
        return false;
    };
    candidates.iter().any(|c| {
        c.uses_default_store && c.port != 0 && c.port == port && attached_pid.is_none_or(|pid| c.pid == pid)
    })
}

/// Whether this reconcile pass must re-resolve the attachment: the picked
/// server is not the one currently attached.
///
/// Identity, not just the URL, decides: a server replaced on the SAME port —
/// a new pid — may be the other generation or carry a new password, and
/// `auto` re-probes on every attach/reconnect (spec #364 §2). Comparing only
/// the URL would keep a stale strategy (and stale credentials) for that
/// replacement. A `None` attached pid means the attach path did not carry an
/// identity, so the pass re-resolves.
fn needs_reattach(current_url: &str, attached_pid: Option<i32>, picked: &ServerCandidate) -> bool {
    current_url != picked.url() || attached_pid != Some(picked.pid)
}

/// Terminate cola's Owned Server (verified by pid against the live candidates)
/// and forget it, so the Shared Store returns to one server once cola attached
/// to a Coexistent one. The yield (ADR-0013). The pid file is cleared only
/// after the process is confirmed dead (SIGTERM, escalating to SIGKILL) — a
/// lingering process cola lost the record of could never be reaped.
async fn reap_owned_server(
    layout: &crate::state::StateLayout,
    candidates: &[ServerCandidate],
    self_pid: Option<i32>,
) {
    let Some(self_pid) = self_pid else { return };
    if !candidates.iter().any(|c| c.pid == self_pid) {
        return;
    }
    tracing::info!("yielding: terminating own OpenCode server (pid {})", self_pid);
    if let Err(e) = crate::process::terminate(self_pid) {
        tracing::warn!("yield: failed to terminate Owned Server {}: {}", self_pid, e);
        return;
    }
    if wait_dead(self_pid, 5000).await {
        discovery::clear_self_spawned(layout);
        return;
    }
    tracing::warn!(
        "yield: Owned Server {} did not exit on SIGTERM; sending SIGKILL",
        self_pid
    );
    let _ = crate::process::force_kill(self_pid);
    if wait_dead(self_pid, 5000).await {
        discovery::clear_self_spawned(layout);
    } else {
        tracing::warn!(
            "yield: Owned Server {} did not exit after SIGKILL; keeping its pid record",
            self_pid
        );
    }
}

/// Poll until a process is dead (not alive / not a zombie), within `timeout_ms`.
async fn wait_dead(pid: i32, timeout_ms: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if !crate::process::alive(pid) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Whether a demand-time spawn is wanted for this reconcile pass.
///
/// `allow_spawn` is the message-path demand (Lazy Start). `heal_when_busy` is
/// the poll-path heal: also spawn when a turn is in flight and the server is
/// gone, so a mid-stream generation's next poll finds a live server instead of
/// 502ing forever. `Never` policy is enforced separately by
/// `ServerStartPolicy::spawns_when_needed`.
fn want_to_spawn(allow_spawn: bool, heal_when_busy: bool, busy: bool) -> bool {
    allow_spawn || (heal_when_busy && busy)
}

impl OpenCodeBackend {
    /// One pass of the server-ownership reconcile (ADR-0013, ADR-0085): attach
    /// to the canonical default-store server (Shared Service first, then a
    /// Coexistent Server over cola's Owned), lazily start a server when
    /// `allow_spawn` and none exists (the machine-wide Shared Service first,
    /// else an Owned `serve --port`), and reap a leftover Owned Server once
    /// another server is the pick. A migration — the yield included — is
    /// deferred while a turn is in flight AND the attached server is still
    /// alive, so an appearing Service (or a preferred sibling) never truncates
    /// a streaming generation; a dead attached server reattaches immediately
    /// (the heal path). When more than one eligible server exists, the pass
    /// also WARNs once per distinct set naming the canonical and every ignored
    /// server, so the choice is visible without attempting to sync two servers.
    async fn reconcile(&self, request: &EnsureAttached<'_>) -> crate::error::Result<AttachOutcome> {
        let candidates = match discovery::scan_processes() {
            Ok(candidates) => candidates,
            // An unreadable process table is not "no server is running":
            // starting one here could leave two servers on the same store and
            // break ADR-0085's one-server premise. Stay serverless and let the
            // next pass (or the reconnect loop) retry.
            Err(e) => {
                tracing::warn!(
                    "cannot read the process table; not choosing or starting a server this pass: {e}"
                );
                return Ok(AttachOutcome::Serverless);
            }
        };
        let self_pid = discovery::self_spawned_pid(self.layout());
        let Some(server) = discovery::pick_server(&candidates, self.settings().preferred_port(), self_pid)
        else {
            // No default-store server at all. Lazy Start: start a server on
            // demand (the Shared Service first, else an Owned `serve --port`);
            // otherwise stay serverless (the caller replies that OpenCode is
            // unavailable).
            let want_spawn = want_to_spawn(request.allow_spawn, request.heal_when_busy, (request.busy)());
            if want_spawn && self.settings().start_server.spawns_when_needed() {
                let spawned = match discovery::spawn_own_server(
                    self.layout(),
                    self.settings().preferred_port(),
                    self.settings().generation,
                )
                .await
                {
                    Ok(spawned) => spawned,
                    // A start that could not classify while a default-store
                    // server IS alive (a V2 Shared Service answering 503 while
                    // it migrates, say) must not take the bot down at boot:
                    // stay serverless and let the reconnect loop attach once
                    // the probe classifies. The demand and poll paths keep the
                    // error, so their caller reports it.
                    Err(e) if request.boot && discovery::has_live_default_store_server() => {
                        tracing::warn!("start could not resolve a generation yet; staying serverless: {e}");
                        return Ok(AttachOutcome::Serverless);
                    }
                    Err(e) => return Err(BridgeError::OpenCode(format!("lazy start failed: {e}"))),
                };
                self.reconnect(Some(&spawned));
                // The spawned server only serves requests after a short startup
                // window (requests landing in it are swallowed forever). Wait
                // until it actually responds, so the message flow's first
                // request lands on a live server instead of hanging the turn
                // silently. Boot skips this: `spawn_own_server` already
                // resolved the generation against the live server.
                if !request.boot
                    && let Err(evidence) =
                        wait_for_server_ready(self, discovery::SELF_START_READY_TIMEOUT).await
                {
                    // The helper reports neutral evidence; the adapter owns
                    // the runtime-specific error text and its existing wording.
                    let e = BridgeError::OpenCode(format!("own OpenCode server {evidence}"));
                    tracing::warn!("own OpenCode server never served a request: {}", e);
                    // Reap the wedged server and go serverless, so the NEXT
                    // message re-runs this reconcile and spawns a fresh one —
                    // leaving the record in place would re-attach a scan-found
                    // wedged server (its requests are swallowed, hanging the
                    // turn again).
                    if let Some(pid) = discovery::self_spawned_pid(self.layout()) {
                        if crate::process::terminate(pid).is_ok() && wait_dead(pid, 5000).await {
                            discovery::clear_self_spawned(self.layout());
                        } else {
                            let _ = crate::process::force_kill(pid);
                            if wait_dead(pid, 5000).await {
                                discovery::clear_self_spawned(self.layout());
                            }
                        }
                    }
                    self.reconnect(None);
                    return Err(e);
                }
                if request.boot {
                    tracing::info!(
                        "Started cola's OpenCode server at {} — generation={} (Shared Service when one could be raised, else self-started `opencode serve`)",
                        spawned.url,
                        spawned.generation.as_str()
                    );
                } else if request.allow_spawn {
                    tracing::info!(
                        "lazily started an OpenCode server at {} (generation={})",
                        spawned.url,
                        spawned.generation.as_str()
                    );
                } else {
                    tracing::warn!(
                        "attached server died mid-turn; started an OpenCode server at {} (generation={})",
                        spawned.url,
                        spawned.generation.as_str()
                    );
                }
                return Ok(AttachOutcome::Attached);
            }
            // The attached server, if any, is gone — go serverless so a later
            // message re-attaches or lazily spawns instead of 502ing against
            // the dead endpoint forever.
            if !self.base_url().is_empty() {
                tracing::warn!("attached OpenCode server is gone; going serverless");
                self.reconnect(None);
            }
            return Ok(AttachOutcome::Serverless);
        };
        let url = server.url();
        let ignored = discovery::other_servers(&candidates, server);
        // One server is the premise of real-time sync (ADR-0085). cola cannot
        // aggregate two servers, so make the choice and the ignored servers
        // visible — on a change of the set, not on every pass: an adopted
        // second server is a standing condition, and an identical repeat
        // carries no information (issue #1209, ADR-0117).
        self.note_multi_server(multi_server_condition(server, &ignored));
        let current = self.base_url();
        let attached_pid = self.attached_server_pid();
        let pick_is_owned = self_pid == Some(server.pid);

        if needs_reattach(&current, attached_pid, server) {
            if current_is_alive(&candidates, &current, attached_pid) && (request.busy)() {
                // Defer ANY migration while a turn streams on a server that is
                // still alive — not only the Owned-Server yield. A Shared
                // Service appearing while cola is attached to OpenChamber (or a
                // preferred sibling within the same class) is exactly the case
                // the spec asks to defer, so the in-flight generation is never
                // truncated. A dead current server is not deferred: the heal
                // path reattaches now.
                return Ok(AttachOutcome::Attached);
            }
            tracing::warn!(
                "OpenCode server changed ({} pid {} -> {} pid {}); reconnecting",
                current,
                attached_pid.map_or("?".to_string(), |p| p.to_string()),
                url,
                server.pid
            );
            // Resolve the new attachment's generation before re-pointing (spec
            // #364 §2). A probe that cannot classify the server is never
            // guessed at: cola drops to serverless and the next pass retries —
            // the evidence lets the poll loop's latch report it once, not
            // every tick.
            let resolved = match attach::resolve_candidate(server, self.settings().generation).await {
                Ok(resolved) => resolved,
                Err(evidence) => {
                    if !current.is_empty() {
                        self.reconnect(None);
                    }
                    return Ok(AttachOutcome::Inconclusive { url, evidence });
                }
            };
            self.reconnect(Some(&resolved));
        }

        // Attached to the canonical server. If it is not cola's Owned Server
        // (Shared Service or Coexistent), reap a leftover Owned Server (the
        // yield) — but never while a turn is in flight.
        if !pick_is_owned {
            if (request.busy)() {
                return Ok(AttachOutcome::Attached);
            }
            reap_owned_server(self.layout(), &candidates, self_pid).await;
        }
        Ok(AttachOutcome::Attached)
    }

    /// Report the multi-server condition once per distinct set (issue #1209).
    ///
    /// A reconcile pass re-observes a standing second default-store server
    /// every 5 s, so the same fact at WARN buries the log — the reconnect
    /// loop's stated policy is WARN once per distinct condition, DEBUG on an
    /// identical repeat, INFO on a recovery (ADR-0048's level policy, decided
    /// for this line by ADR-0117; [`crate::bridge::poll::PollLoop`]). `None`
    /// means the canonical server is alone again. The latch lives on the
    /// backend, not in the pass, so it survives across passes and every clone
    /// shares it.
    ///
    /// A pass that finds no server at all leaves the latch untouched: its own
    /// serverless path reports that transition, and a set that comes back with
    /// the same pids, ports and classes would be the same condition anyway —
    /// a genuinely new server carries a new pid and WARNs.
    fn note_multi_server(&self, condition: Option<String>) {
        let mut latch = self
            .multi_server_latch()
            .lock()
            .expect("the multi-server latch is never poisoned");
        // Taking the previous condition leaves the guard free to be rewritten
        // in either branch; a cleared condition is simply not put back.
        let reported = latch.take();
        match condition {
            Some(current) => {
                if reported.as_deref() == Some(current.as_str()) {
                    tracing::debug!("{current} (unchanged since the last pass)");
                } else {
                    tracing::warn!("{current}");
                }
                *latch = Some(current);
            }
            None => {
                if reported.is_some() {
                    tracing::info!(
                        "back to one default-store OpenCode server; the multi-server choice is settled"
                    );
                }
            }
        }
    }
}

/// The standing multi-server condition as one line, or `None` when the
/// canonical server is the only one (issue #1209).
///
/// The wording keeps its historical `multiple default-store OpenCode servers`
/// prefix so existing log filters and triage greps still match it.
fn multi_server_condition(canonical: &ServerCandidate, ignored: &[&ServerCandidate]) -> Option<String> {
    if ignored.is_empty() {
        return None;
    }
    Some(format!(
        "multiple default-store OpenCode servers; canonical {} (pid {}); ignoring {}",
        canonical.url(),
        canonical.pid,
        ignored
            .iter()
            .map(|c| format!(
                "{} (pid {}, {})",
                c.url(),
                c.pid,
                if c.is_service() {
                    "service"
                } else {
                    "not a service"
                }
            ))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// The Background Task capability a **resolved** generation proves (ADR-0079,
/// ticket #883). V2 publishes the shell/child records and runtime verdicts;
/// V1 does not. An unknown generation claims nothing either way.
fn background_tasks_capability(generation: Option<&str>) -> &'static str {
    match generation {
        Some("v2") => "yes",
        Some("v1") => "unsupported",
        _ => "unknown",
    }
}

/// Build the neutral client report from one attachment read.
///
/// Split from [`ServerLifecycle::client_report`] so the one-shot CLI shape is
/// directly testable: `with_tasks` constructs a V1 strategy, and a `cola
/// status` process never runs `reconnect` to replace it with the generation
/// the attach probe resolved. The Background Task capability must therefore
/// follow the **attachment's** generation, exactly like the display row, never
/// the not-yet-attached strategy.
fn configured_endpoint(backend: &OpenCodeBackend) -> String {
    backend
        .settings()
        .url
        .clone()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| "http://localhost:4096".to_string())
}

fn report_from_unreadable(backend: &OpenCodeBackend, error: &BridgeError) -> ClientReport {
    ClientReport {
        endpoint: configured_endpoint(backend),
        state: ClientState::Unattached,
        detail: format!("cannot read the OpenCode process table: {error}"),
        runtime_binary: None,
        version: None,
        platform: None,
        surface_source: None,
        capabilities: Vec::new(),
        user_clients: Vec::new(),
        client_binary: None,
    }
}

fn report_from_attachment(backend: &OpenCodeBackend, attachment: Option<AttachmentStatus>) -> ClientReport {
    let configured = configured_endpoint(backend);
    let endpoint = attachment
        .as_ref()
        .map(|status| status.url.clone())
        .unwrap_or(configured);
    let capabilities = attachment
        .as_ref()
        .map(|status| {
            let generation = status.generation.clone().unwrap_or_else(|| "unknown".to_string());
            vec![
                Capability {
                    name: "generation".to_string(),
                    value: generation,
                },
                Capability {
                    name: "background_tasks".to_string(),
                    value: background_tasks_capability(status.generation.as_deref()).to_string(),
                },
            ]
        })
        .unwrap_or_default();
    let (state, detail) = match attachment {
        Some(status) => (
            ClientState::Attached,
            match status.generation {
                Some(generation) => format!("attached (generation {generation})"),
                None => format!("attached, generation unknown: {}", status.evidence),
            },
        ),
        None => (
            ClientState::Absent,
            "no shared OpenCode server was found; LAZY start or attach-only".to_string(),
        ),
    };
    ClientReport {
        endpoint,
        state,
        detail,
        runtime_binary: None,
        version: None,
        platform: None,
        surface_source: None,
        capabilities,
        user_clients: Vec::new(),
        client_binary: None,
    }
}

#[async_trait]
impl ServerLifecycle for OpenCodeBackend {
    async fn ensure_attached(&self, request: EnsureAttached<'_>) -> crate::error::Result<AttachOutcome> {
        let _guard = self.server_lock().lock().await;
        // The demand path's fast paths (the regex of the old `ensure_server`
        // hook): before rescanning the process table on every message, honour
        // attach-only and an existing attachment. The eager boot also sets
        // `allow_spawn`, but starts serverless, so it falls through to the scan.
        if request.allow_spawn {
            if self.settings().start_server == ServerStartPolicy::Never {
                return Ok(if self.base_url().is_empty() {
                    AttachOutcome::Serverless
                } else {
                    AttachOutcome::Attached
                });
            }
            if !self.base_url().is_empty() {
                return Ok(AttachOutcome::Attached);
            }
        }
        self.reconcile(&request).await
    }

    async fn attachment_status(&self) -> crate::error::Result<Option<AttachmentStatus>> {
        let candidates = discovery::scan_processes()
            .map_err(|error| BridgeError::OpenCode(format!("cannot read the process table: {error}")))?;
        let Some(candidate) = discovery::pick_server(
            &candidates,
            self.settings().preferred_port(),
            discovery::self_spawned_pid(self.layout()),
        ) else {
            return Ok(None);
        };
        let other_servers: Vec<OtherServer> = discovery::other_servers(&candidates, candidate)
            .into_iter()
            .map(|c| OtherServer {
                url: c.url(),
                pid: c.pid,
            })
            .collect();
        // The probe carries Basic credentials and the endpoint is always
        // loopback, so it must bypass any env proxy (ADR-0081) — `new_loopback`,
        // not the production attach transport.
        let transport = Transport::new_loopback(
            Some(&candidate.username),
            Some(&candidate.password),
            candidate.url(),
        );
        let (url, generation, evidence) =
            match attach::resolve_candidate_over(&transport, candidate, self.settings().generation).await {
                Ok(resolved) => (
                    resolved.url,
                    Some(resolved.generation.as_str().to_string()),
                    String::new(),
                ),
                Err(evidence) => (candidate.url(), None, evidence),
            };
        Ok(Some(AttachmentStatus {
            url,
            pid: candidate.pid,
            generation,
            evidence,
            other_servers,
        }))
    }

    /// The client-scoped diagnosis (ticket #883). OpenCode's runtime is the
    /// shared server the attach probe already resolves, so this reuses
    /// [`Self::attachment_status`] rather than inventing a second probe.
    async fn client_report(&self) -> Option<ClientReport> {
        match self.attachment_status().await {
            Ok(attachment) => Some(report_from_attachment(self, attachment)),
            Err(error) => Some(report_from_unreadable(self, &error)),
        }
    }

    /// The pure half of `/restart-runtime` (ADR-0128): the same canonical-pick
    /// scan [`Self::restart_server`] runs, without killing anything.
    async fn restart_plan(&self) -> crate::error::Result<RestartPlan> {
        let candidates = discovery::scan_processes()
            .map_err(|e| BridgeError::OpenCode(format!("restart scan failed: {e}")))?;
        Ok(
            match discovery::restart_plan(
                &candidates,
                self.settings().preferred_port(),
                discovery::self_spawned_pid(self.layout()),
            ) {
                discovery::RestartPlan::Service { .. } | discovery::RestartPlan::Owned { .. } => {
                    RestartPlan::Restartable
                }
                discovery::RestartPlan::NotOwned => RestartPlan::NotOwned,
                discovery::RestartPlan::NoServer => RestartPlan::NoServer {
                    may_start: self.settings().start_server.spawns_when_needed(),
                },
            },
        )
    }

    async fn restart_server(&self) -> crate::error::Result<RestartOutcome> {
        let outcome = discovery::restart_self_spawned_server(self.layout(), self.settings().preferred_port())
            .await
            .map_err(|e| BridgeError::OpenCode(format!("restart opencode failed: {e}")))?;
        Ok(match outcome {
            discovery::RestartOutcome::Restarted => RestartOutcome::Restarted,
            discovery::RestartOutcome::RestartedService => RestartOutcome::RestartedService,
            discovery::RestartOutcome::NotOwned => RestartOutcome::NotOwned,
            discovery::RestartOutcome::NoServer => RestartOutcome::NoServer,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::test_support::{capture_logs, level_count};
    use crate::opencode::discovery::ServerClass;

    fn cand(pid: i32, port: u16) -> ServerCandidate {
        ServerCandidate {
            pid,
            port,
            username: "opencode".into(),
            password: "x".into(),
            uses_default_store: true,
            class: ServerClass::Coexistent,
        }
    }

    #[test]
    fn current_is_alive_tracks_identity_not_just_the_port() {
        let servers = vec![cand(7, 4096)];
        assert!(current_is_alive(&servers, "http://localhost:4096", Some(7)));
        // A replacement on the same port is NOT the attached server: its
        // endpoint is gone, so the pass must reattach immediately.
        assert!(!current_is_alive(&servers, "http://localhost:4096", Some(8)));
        // No identity on the attachment: the port is the only thing to compare.
        assert!(current_is_alive(&servers, "http://localhost:4096", None));
        assert!(!current_is_alive(&servers, "http://localhost:4097", Some(7)));
        assert!(!current_is_alive(&servers, "http://mock", Some(7)));
        assert!(!current_is_alive(&servers, "", Some(7)));
        // A candidate on a custom store is someone else's data — not the
        // attached server, even on the same port.
        let custom = ServerCandidate {
            uses_default_store: false,
            ..cand(7, 4096)
        };
        assert!(!current_is_alive(&[custom], "http://localhost:4096", Some(7)));
    }

    /// Same-URL replacements are the reason identity (pid), not just the URL,
    /// decides: a server swapped on the same port may speak the other
    /// generation or carry a new password, and `auto` re-probes on every
    /// attach/reconnect (spec #364 §2).
    #[test]
    fn needs_reattach_on_url_or_pid_change() {
        let picked = cand(7, 4096);
        assert!(
            !needs_reattach("http://localhost:4096", Some(7), &picked),
            "the same server stays attached"
        );
        assert!(
            needs_reattach("http://localhost:4096", Some(8), &picked),
            "a replacement on the same port must re-resolve"
        );
        assert!(
            needs_reattach("http://localhost:4097", Some(7), &picked),
            "a server on another port must re-resolve"
        );
        assert!(
            needs_reattach("", None, &picked),
            "serverless re-attaches at the picked server"
        );
        assert!(
            needs_reattach("http://localhost:4096", None, &picked),
            "an unknown identity re-resolves rather than trust the URL"
        );
    }

    fn serverless_backend(settings: crate::config::OpenCodeConfig) -> OpenCodeBackend {
        OpenCodeBackend::with_tasks(
            None,
            &settings,
            crate::state::StateLayout::default(),
            crate::bridge::tasks::TasksHandle::new(),
        )
    }

    /// Ticket #883 regression: the one-shot `cola status` process builds the
    /// backend with `with_tasks`, whose constructed strategy is V1, and never
    /// runs `reconnect` with the resolved generation. The report must still
    /// take the Background Task capability from the attachment's generation —
    /// the same fact the display row uses — not from the strategy.
    #[test]
    fn the_report_takes_background_tasks_from_the_attached_generation() {
        let backend = serverless_backend(crate::config::OpenCodeConfig::default());
        assert!(
            !backend.capabilities().background_runs,
            "the one-shot shape's constructed strategy is V1"
        );
        let attachment = |generation: Option<&str>| AttachmentStatus {
            url: "http://localhost:49374".into(),
            pid: 7,
            generation: generation.map(str::to_string),
            evidence: String::new(),
            other_servers: Vec::new(),
        };
        let capability = |report: &ClientReport, name: &str| {
            report
                .capabilities
                .iter()
                .find(|capability| capability.name == name)
                .map(|capability| capability.value.clone())
        };

        let v2 = report_from_attachment(&backend, Some(attachment(Some("v2"))));
        assert_eq!(capability(&v2, "generation").as_deref(), Some("v2"));
        assert_eq!(capability(&v2, "background_tasks").as_deref(), Some("yes"));

        let v1 = report_from_attachment(&backend, Some(attachment(Some("v1"))));
        assert_eq!(
            capability(&v1, "background_tasks").as_deref(),
            Some("unsupported")
        );

        let unknown = report_from_attachment(&backend, Some(attachment(None)));
        assert_eq!(
            capability(&unknown, "background_tasks").as_deref(),
            Some("unknown")
        );

        let absent = report_from_attachment(&backend, None);
        assert!(
            capability(&absent, "background_tasks").is_none(),
            "no attachment advertises no capability"
        );
    }

    /// Issue #1209: the ignored set is a condition, not a per-pass event.
    /// The line keeps its historical prefix (log filters and triage greps
    /// match on it), names the canonical pid, and marks each ignored server's
    /// class.
    #[test]
    fn the_multi_server_condition_names_the_canonical_and_each_ignored_server() {
        let canonical = cand(11, 4096);
        let coexistent = cand(12, 4097);
        let service = ServerCandidate {
            class: ServerClass::Service,
            ..cand(13, 4098)
        };

        let condition = multi_server_condition(&canonical, &[&coexistent, &service])
            .expect("two servers are a condition");

        assert!(
            condition.starts_with("multiple default-store OpenCode servers"),
            "the historical prefix is what existing filters match: {condition}"
        );
        assert!(
            condition.contains("canonical http://localhost:4096 (pid 11)"),
            "{condition}"
        );
        assert!(
            condition.contains("http://localhost:4097 (pid 12, not a service)"),
            "{condition}"
        );
        assert!(
            condition.contains("http://localhost:4098 (pid 13, service)"),
            "{condition}"
        );
    }

    #[test]
    fn a_single_server_has_no_multi_server_condition() {
        assert_eq!(multi_server_condition(&cand(11, 4096), &[]), None);
    }

    /// The first observation WARNs, an identical repeat is DEBUG, a changed set
    /// WARNs again (issue #1209): the 5 s pass must not repeat a standing fact.
    #[tokio::test]
    async fn an_identical_multi_server_condition_warns_once_then_debugs() {
        let backend = serverless_backend(crate::config::OpenCodeConfig::default());
        let (_, logs) = capture_logs(async {
            backend.note_multi_server(Some(multi_condition_line("a")));
            backend.note_multi_server(Some(multi_condition_line("a")));
            backend.note_multi_server(Some(multi_condition_line("b")));
        })
        .await;

        assert_eq!(
            level_count(&logs, "multiple default-store", "WARN"),
            2,
            "the first observation and the changed set warn:\n{logs}"
        );
        assert_eq!(
            level_count(&logs, "unchanged since the last pass", "DEBUG"),
            1,
            "the identical repeat is DEBUG:\n{logs}"
        );
    }

    /// A clear is INFO once — not on every following single-server pass — and a
    /// condition that comes back is a fresh WARN.
    #[tokio::test]
    async fn a_cleared_multi_server_condition_reports_once_and_rearms() {
        let backend = serverless_backend(crate::config::OpenCodeConfig::default());
        let (_, logs) = capture_logs(async {
            backend.note_multi_server(Some(multi_condition_line("a")));
            backend.note_multi_server(None);
            backend.note_multi_server(None);
            backend.note_multi_server(Some(multi_condition_line("a")));
        })
        .await;

        assert_eq!(
            level_count(&logs, "back to one default-store", "INFO"),
            1,
            "a clear reports once; the next single-server pass is silent:\n{logs}"
        );
        assert_eq!(
            level_count(&logs, "multiple default-store", "WARN"),
            2,
            "a condition that reappears after a clear is a fresh WARN:\n{logs}"
        );
    }

    /// The latch is backend state shared by every clone; a per-clone latch
    /// would warn once per clone for the same condition.
    #[tokio::test]
    async fn the_multi_server_latch_is_shared_across_clones() {
        let backend = serverless_backend(crate::config::OpenCodeConfig::default());
        let clone = backend.clone();
        let (_, logs) = capture_logs(async {
            backend.note_multi_server(Some(multi_condition_line("a")));
            clone.note_multi_server(Some(multi_condition_line("a")));
        })
        .await;

        assert_eq!(
            level_count(&logs, "multiple default-store", "WARN"),
            1,
            "a clone reports the same standing condition as DEBUG:\n{logs}"
        );
    }

    /// A hand-built condition with the production prefix, so the level asserts
    /// can match on it.
    fn multi_condition_line(ignored: &str) -> String {
        format!("multiple default-store OpenCode servers; ignoring {ignored}")
    }

    /// The demand path's real decision, not an extracted helper: with
    /// `start_server = "never"`, a serverless cola reports serverless (the
    /// caller replies NoServer) and an attached one reports attached.
    #[tokio::test]
    async fn the_demand_path_honours_the_attach_only_policy() {
        let settings = crate::config::OpenCodeConfig {
            start_server: ServerStartPolicy::Never,
            ..Default::default()
        };
        let backend = serverless_backend(settings);
        let never_busy = || false;
        let request = || EnsureAttached {
            allow_spawn: true,
            heal_when_busy: true,
            busy: &never_busy,
            boot: false,
        };

        assert_eq!(
            backend.ensure_attached(request()).await.unwrap(),
            AttachOutcome::Serverless,
            "attach-only with no server is the NoServer state"
        );

        backend.reconnect(Some(&crate::opencode::discovery::ResolvedServer {
            url: "http://localhost:4096".into(),
            username: "opencode".into(),
            password: "pw".into(),
            pid: Some(4242),
            generation: crate::opencode::strategy::Generation::V1,
        }));
        assert_eq!(
            backend.ensure_attached(request()).await.unwrap(),
            AttachOutcome::Attached,
            "attach-only with a live server stays attached"
        );
    }

    /// The lifecycle lock is what makes a busy sample meaningful: the probe
    /// must not run until this pass owns the lock, or a turn that starts while
    /// the pass waits would be read as idle.
    #[tokio::test]
    async fn the_busy_probe_is_read_only_after_the_lifecycle_lock() {
        let backend = serverless_backend(crate::config::OpenCodeConfig::default());
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&called);
        let busy = move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            false
        };
        let request = EnsureAttached {
            allow_spawn: false,
            heal_when_busy: false,
            busy: &busy,
            boot: false,
        };

        let guard = backend.server_lock().lock().await;
        let mut pass = Box::pin(backend.ensure_attached(request));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut pass)
                .await
                .is_err(),
            "the pass must wait on the lifecycle lock"
        );
        assert!(
            !called.load(std::sync::atomic::Ordering::SeqCst),
            "the probe must not be read before the lock is acquired"
        );

        drop(guard);
        pass.await.expect("the pass completes once the lock is free");
        assert!(
            called.load(std::sync::atomic::Ordering::SeqCst),
            "the probe is read under the lock"
        );
    }

    #[test]
    fn want_to_spawn_message_path_always_spawns() {
        // Lazy Start (allow_spawn) spawns regardless of busy state.
        assert!(want_to_spawn(true, false, false));
        assert!(want_to_spawn(true, false, true));
        assert!(want_to_spawn(true, true, false));
        assert!(want_to_spawn(true, true, true));
    }

    #[test]
    fn want_to_spawn_poll_path_spawns_only_when_busy() {
        // Poll path (allow_spawn=false) spawns to heal a dead server only when
        // a turn is in flight; an idle poll stays serverless (no resource churn).
        assert!(!want_to_spawn(false, true, false));
        assert!(want_to_spawn(false, true, true));
        assert!(!want_to_spawn(false, false, false));
        assert!(!want_to_spawn(false, false, true));
    }
}
