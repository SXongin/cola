//! Attach-time generation resolution (spec #364 §2, ADR-0055).
//!
//! Discovery produces candidate servers; this module is the one place that
//! turns a candidate into an attachment: probe `GET /api/info` with the
//! credentials discovery resolved, apply the `[opencode] generation` override
//! (the adapter's generation probe), log the evidence, and carry the resolved
//! generation on the [`ResolvedServer`].
//!
//! An inconclusive probe returns its evidence as an error: the caller stays
//! serverless and Lazy Start / the reconnect scan retries later. A generation
//! is never guessed (spec #364 §2).
//!
//! One retry precedes that conclusion: when an inconclusive probe was
//! authenticated with an environment-derived username, it is repeated once as
//! `opencode` (#763), because V2 ignores `OPENCODE_SERVER_USERNAME` entirely and
//! answers 401 to anything else.
use crate::config::GenerationOverride;
use crate::opencode::generation::{self, ProbeOutcome};
use crate::opencode::strategy::Generation;
use crate::opencode::transport::Transport;

use super::discovery::{DEFAULT_SERVER_USERNAME, ResolvedServer, ServerCandidate};

/// The transport for a candidate's credentials — the one construction shared
/// by the attach path and by a spawn's own resolution.
pub(crate) fn candidate_transport(candidate: &ServerCandidate) -> Transport {
    Transport::new(
        Some(&candidate.username),
        Some(&candidate.password),
        candidate.url(),
    )
}

/// Probe a discovered candidate and build the attachment, or return the probe
/// evidence when the generation could not be resolved.
pub(crate) async fn resolve_candidate(
    candidate: &ServerCandidate,
    generation_override: GenerationOverride,
) -> Result<ResolvedServer, String> {
    let transport = candidate_transport(candidate);
    resolve_candidate_over(&transport, candidate, generation_override).await
}

/// [`resolve_candidate`] over a caller-built transport, so tests can point the
/// whole attach path at the fake HTTP server without a developer shell's
/// `http_proxy` intercepting loopback (the wire-test pattern, ADR-0031).
pub(crate) async fn resolve_candidate_over(
    transport: &Transport,
    candidate: &ServerCandidate,
    generation_override: GenerationOverride,
) -> Result<ResolvedServer, String> {
    let probe = probe_candidate(transport, candidate).await;
    resolve_probe(candidate, generation_override, probe)
}

/// Probe the candidate, retrying once as the default username when the
/// environment-derived one may be the reason the answer was inconclusive
/// (#763). Only a *reachable* but unclassified server is retried: an unreachable
/// one would just cost a second timeout, and a classified one already named its
/// generation.
async fn probe_candidate(transport: &Transport, candidate: &ServerCandidate) -> ProbeOutcome {
    let probe = generation::probe_transport(transport).await;
    if !needs_default_username_retry(candidate, &probe) {
        return probe;
    }
    tracing::debug!(
        "probing {} again as `{DEFAULT_SERVER_USERNAME}`: the discovered username `{}` may be V1-only ({})",
        candidate.url(),
        candidate.username,
        probe.evidence
    );
    let retry = generation::probe_transport_as(transport, DEFAULT_SERVER_USERNAME, &candidate.password).await;
    // The retry is evidence only when it classifies. Otherwise the first probe's
    // line is what the attach actually saw, and it stays the one reported.
    if retry.generation.is_some() { retry } else { probe }
}

/// Whether the probe is worth repeating as [`DEFAULT_SERVER_USERNAME`]: an
/// inconclusive answer from a server that did answer, over a username discovery
/// took from the environment.
fn needs_default_username_retry(candidate: &ServerCandidate, probe: &ProbeOutcome) -> bool {
    probe.generation.is_none() && probe.reachable && candidate.username != DEFAULT_SERVER_USERNAME
}

/// The decision half of [`resolve_candidate_over`], split out so the override
/// precedence and the logging are unit-testable without HTTP.
fn resolve_probe(
    candidate: &ServerCandidate,
    generation_override: GenerationOverride,
    probe: ProbeOutcome,
) -> Result<ResolvedServer, String> {
    match generation::decide(generation_override, &probe) {
        Some(generation) => {
            generation::log_attached(&candidate.url(), generation_override, &probe, generation);
            Ok(ResolvedServer {
                url: candidate.url(),
                // V2 hardcodes the username `opencode` and ignores
                // `OPENCODE_SERVER_USERNAME` (spec #364 §2): never hand a V2
                // server an env-derived username, not even when the override
                // forced the generation past an inconclusive probe.
                username: match generation {
                    Generation::V2 => DEFAULT_SERVER_USERNAME.to_string(),
                    Generation::V1 => candidate.username.clone(),
                },
                password: candidate.password.clone(),
                pid: Some(candidate.pid),
                generation,
            })
        }
        None => Err(probe.evidence),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::test_support::{assert_line_level, capture_logs, level_count};
    use crate::opencode::discovery::ServerClass;
    use crate::opencode::strategy::Generation;
    use crate::test_http::{DynamicResponse, TestHttpServer};

    fn candidate(port: u16, username: &str, password: &str) -> ServerCandidate {
        ServerCandidate {
            pid: 4242,
            port,
            username: username.to_string(),
            password: password.to_string(),
            uses_default_store: true,
            class: ServerClass::Coexistent,
        }
    }

    fn v2_probe() -> ProbeOutcome {
        ProbeOutcome {
            generation: Some(Generation::V2),
            reachable: true,
            evidence: "GET http://localhost:49374/api/info -> 200 application/json (V2 info envelope, version 2.0.18)".into(),
        }
    }

    fn v1_html_probe() -> ProbeOutcome {
        ProbeOutcome {
            generation: Some(Generation::V1),
            reachable: true,
            evidence: "GET http://localhost:4096/api/info -> 200 text/html (V1 web UI catch-all, not a V2 info envelope)".into(),
        }
    }

    #[test]
    fn a_classified_probe_builds_the_attachment_with_its_generation() {
        let resolved = resolve_probe(
            &candidate(49374, "opencode", "pw"),
            GenerationOverride::Auto,
            v2_probe(),
        )
        .expect("a classified probe attaches");

        assert_eq!(resolved.url, "http://localhost:49374");
        assert_eq!(resolved.username, "opencode");
        assert_eq!(resolved.password, "pw");
        assert_eq!(resolved.pid, Some(4242), "the attachment carries its identity");
        assert_eq!(resolved.generation, Generation::V2);
    }

    #[test]
    fn a_v2_attachment_never_keeps_an_env_derived_username() {
        // The override can force V2 past an inconclusive probe; V2 hardcodes
        // `opencode`, so an env-derived username must not survive the attach.
        let probe = ProbeOutcome {
            generation: None,
            reachable: true,
            evidence: "GET http://localhost:49374/api/info -> 401 (credentials rejected)".into(),
        };
        let resolved = resolve_probe(&candidate(49374, "poison", "pw"), GenerationOverride::V2, probe)
            .expect("the override forces the attach");
        assert_eq!(resolved.username, DEFAULT_SERVER_USERNAME);

        // V1 keeps the server's own effective username (auth.ts honors it).
        let resolved = resolve_probe(
            &candidate(4096, "admin", "pw"),
            GenerationOverride::Auto,
            v1_html_probe(),
        )
        .expect("a classified V1 probe attaches");
        assert_eq!(resolved.username, "admin");
    }

    #[test]
    fn an_inconclusive_probe_under_auto_returns_the_evidence_and_no_attachment() {
        let probe = ProbeOutcome {
            generation: None,
            reachable: true,
            evidence: "GET http://localhost:49374/api/info -> 503 (server not ready; possibly migrating)"
                .into(),
        };
        let error = resolve_probe(
            &candidate(49374, "opencode", "pw"),
            GenerationOverride::Auto,
            probe,
        )
        .expect_err("an inconclusive probe must not attach");
        assert!(error.contains("503"), "evidence must travel: {error}");
        assert!(!error.contains("pw"), "the credential must not: {error}");
    }

    #[test]
    fn an_unreachable_server_is_never_attached_even_when_forced() {
        let probe = ProbeOutcome {
            generation: None,
            reachable: false,
            evidence: "GET http://localhost:49374/api/info failed: connection refused".into(),
        };
        assert!(resolve_probe(&candidate(49374, "opencode", "pw"), GenerationOverride::V2, probe).is_err());
    }

    #[tokio::test]
    async fn a_contradicting_override_still_attaches_as_the_forced_generation() {
        let (resolved, logs) = capture_logs(async {
            resolve_probe(
                &candidate(49374, "opencode", "pw"),
                GenerationOverride::V1,
                v2_probe(),
            )
        })
        .await;
        let resolved = resolved.expect("the override forces the attach");

        assert_eq!(resolved.generation, Generation::V1);
        assert_line_level(&logs, "contradicts the probe", "WARN");
        assert_eq!(level_count(&logs, "Attached to OpenCode server", "INFO"), 1);
    }

    /// A forced V2 against the measured V1 signature (200 `text/html` from the
    /// UI catch-all): the override wins, the contradiction is logged, and the
    /// V2 username normalization applies even though discovery read the env.
    #[tokio::test]
    async fn a_forced_v2_override_on_a_v1_html_probe_warns_and_attaches_v2() {
        let (resolved, logs) = capture_logs(async {
            resolve_probe(
                &candidate(49374, "poison", "pw"),
                GenerationOverride::V2,
                v1_html_probe(),
            )
        })
        .await;
        let resolved = resolved.expect("the override forces the attach");

        assert_eq!(resolved.generation, Generation::V2);
        assert_eq!(resolved.username, DEFAULT_SERVER_USERNAME);
        let warning = assert_line_level(&logs, "contradicts the probe", "WARN");
        assert!(warning.contains("V1 web UI catch-all"), "line: {warning}");
        assert!(
            assert_line_level(&logs, "Attached to OpenCode server", "INFO").contains("generation=v2"),
            "the attach must record the forced generation"
        );
    }

    /// The whole attach path against the fake server: V1's 200 `text/html`
    /// catch-all must resolve `v1`, not be mistaken for V2.
    #[tokio::test]
    async fn a_200_html_catch_all_resolves_v1_through_the_whole_attach_path() {
        let server = TestHttpServer::start().await;
        server.route_raw(
            "GET",
            "/api/info",
            200,
            "text/html",
            "<!doctype html><title>OpenCode</title>",
        );
        let candidate = candidate(server_port(&server), "opencode", "attach-secret");
        let transport = no_proxy_transport(&server, "opencode", "attach-secret");

        let (resolved, logs) = capture_logs(async {
            resolve_candidate_over(&transport, &candidate, GenerationOverride::Auto).await
        })
        .await;
        let resolved = resolved.expect("the V1 catch-all attaches");

        assert_eq!(resolved.generation, Generation::V1);
        assert_eq!(resolved.username, "opencode");
        assert_eq!(resolved.pid, Some(4242));
        assert_line_level(&logs, "Attached to OpenCode server", "INFO");
        assert!(
            !logs.contains("attach-secret"),
            "the credential must never reach the log: {logs}"
        );
    }

    /// The failure path of the whole attach path: the returned evidence must
    /// never carry the password (it flows into `BridgeError` and a card).
    #[tokio::test]
    async fn an_inconclusive_probe_error_never_carries_the_password() {
        let server = TestHttpServer::start().await;
        server.route_raw("GET", "/api/info", 503, "text/plain", "migrating");
        let candidate = candidate(server_port(&server), "opencode", "attach-secret");
        let transport = no_proxy_transport(&server, "opencode", "attach-secret");

        let error = resolve_candidate_over(&transport, &candidate, GenerationOverride::Auto)
            .await
            .expect_err("503 is inconclusive");

        assert!(error.contains("503"), "unexpected: {error}");
        assert!(!error.contains("attach-secret"), "the credential leaked: {error}");
    }

    /// #763: discovery takes a foreground V2 server's `OPENCODE_SERVER_USERNAME`
    /// from the process environment, but V2 ignores it and answers 401 to any
    /// username but `opencode`. The probe retries once as the default username,
    /// so the server attaches instead of being reported as unreachable.
    #[tokio::test]
    async fn a_poisoned_username_still_attaches_to_a_v2_foreground_server() {
        let server = TestHttpServer::start().await;
        server.route_dynamic("GET", "/api/info", |request| {
            if basic_auth_username(request.header("authorization")).as_deref()
                == Some(DEFAULT_SERVER_USERNAME)
            {
                DynamicResponse::new(200, "application/json", v2_info_body())
            } else {
                DynamicResponse::new(401, "application/json", r#"{"error":"Unauthorized"}"#)
            }
        });
        let candidate = candidate(server_port(&server), "admin", "attach-secret");
        let transport = no_proxy_transport(&server, "admin", "attach-secret");

        let (resolved, logs) = capture_logs(async {
            resolve_candidate_over(&transport, &candidate, GenerationOverride::Auto).await
        })
        .await;
        let resolved = resolved.expect("a poisoned environment must not defeat the attach");

        assert_eq!(resolved.generation, Generation::V2);
        assert_eq!(resolved.username, DEFAULT_SERVER_USERNAME);
        assert_eq!(
            server.request_count(),
            2,
            "one probe as the env username, one as opencode"
        );
        assert_eq!(
            basic_auth_username(server.requests()[1].header("authorization")).as_deref(),
            Some(DEFAULT_SERVER_USERNAME),
            "the retry must authenticate as the username V2 actually accepts"
        );
        assert!(
            assert_line_level(&logs, "Attached to OpenCode server", "INFO").contains("generation=v2"),
            "the retry's classification is the attach evidence"
        );
        assert!(
            !logs.contains("attach-secret"),
            "the credential must never reach the log: {logs}"
        );
    }

    /// A V1 server honours `OPENCODE_SERVER_USERNAME`, so its first probe
    /// classifies and there is no second one: the retry costs nothing on the
    /// path that never needed it.
    #[tokio::test]
    async fn a_v1_custom_username_classifies_on_the_first_probe_with_no_retry() {
        let server = TestHttpServer::start().await;
        server.route_dynamic("GET", "/api/info", |request| {
            if basic_auth_username(request.header("authorization")).as_deref() == Some("admin") {
                DynamicResponse::new(200, "text/html", "<!doctype html><title>OpenCode</title>")
            } else {
                DynamicResponse::new(401, "application/json", r#"{"error":"Unauthorized"}"#)
            }
        });
        let candidate = candidate(server_port(&server), "admin", "attach-secret");
        let transport = no_proxy_transport(&server, "admin", "attach-secret");

        let resolved = resolve_candidate_over(&transport, &candidate, GenerationOverride::Auto)
            .await
            .expect("a classified V1 probe attaches");

        assert_eq!(resolved.generation, Generation::V1);
        assert_eq!(resolved.username, "admin", "V1 keeps the server's own username");
        assert_eq!(server.request_count(), 1, "a classified probe is not repeated");
    }

    /// The retry is evidence only when it classifies: when both probes stay
    /// inconclusive, the attach reports the FIRST one — what the discovered
    /// credentials actually saw.
    #[tokio::test]
    async fn an_inconclusive_retry_keeps_the_first_probes_evidence() {
        let server = TestHttpServer::start().await;
        server.route_dynamic("GET", "/api/info", |request| {
            if basic_auth_username(request.header("authorization")).as_deref()
                == Some(DEFAULT_SERVER_USERNAME)
            {
                DynamicResponse::new(200, "application/json", r#"{"ok":true}"#)
            } else {
                DynamicResponse::new(503, "text/plain", "migrating")
            }
        });
        let candidate = candidate(server_port(&server), "admin", "attach-secret");
        let transport = no_proxy_transport(&server, "admin", "attach-secret");

        let error = resolve_candidate_over(&transport, &candidate, GenerationOverride::Auto)
            .await
            .expect_err("neither probe classifies");

        assert!(
            error.contains("503"),
            "the first probe's evidence must survive: {error}"
        );
        assert!(
            !error.contains("not a V2 info envelope"),
            "the retry's inconclusive line is not evidence: {error}"
        );
        assert_eq!(server.request_count(), 2);
    }

    /// The gate in front of the retry: only a reachable, unclassified probe
    /// over an env-derived username is worth a second request.
    #[test]
    fn only_an_inconclusive_probe_over_an_env_username_is_retried() {
        let inconclusive = ProbeOutcome {
            generation: None,
            reachable: true,
            evidence: "GET http://localhost:49374/api/info -> 401 (credentials rejected)".into(),
        };
        assert!(needs_default_username_retry(
            &candidate(49374, "admin", "pw"),
            &inconclusive
        ));

        assert!(
            !needs_default_username_retry(&candidate(49374, DEFAULT_SERVER_USERNAME, "pw"), &inconclusive),
            "the default username has no alternative to try"
        );

        let unreachable = ProbeOutcome {
            generation: None,
            reachable: false,
            evidence: "GET http://localhost:49374/api/info failed: connection refused".into(),
        };
        assert!(
            !needs_default_username_retry(&candidate(49374, "admin", "pw"), &unreachable),
            "an unreachable server would only cost a second timeout"
        );

        let classified = v2_probe();
        assert!(
            !needs_default_username_retry(&candidate(49374, "admin", "pw"), &classified),
            "a classified probe already named its generation"
        );
    }

    /// The fake server's listening port, as the scan would report it.
    fn server_port(server: &TestHttpServer) -> u16 {
        crate::config::port_from_url(&server.base_url()).expect("the fake server URL has a port")
    }

    /// V2's info envelope, as `GET /api/info` serves it.
    fn v2_info_body() -> &'static str {
        r#"{"version":"2.0.18","pid":4242,"urls":["http://localhost:4096"]}"#
    }

    /// The username half of a Basic `Authorization` header value.
    fn basic_auth_username(header: Option<&str>) -> Option<String> {
        use base64::Engine;
        let encoded = header?.strip_prefix("Basic ")?;
        let decoded = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
        let text = String::from_utf8(decoded).ok()?;
        text.split_once(':').map(|(username, _)| username.to_string())
    }

    /// A transport pointing at the fake server with the env proxy disabled, so
    /// a developer shell's `http_proxy` cannot intercept loopback.
    fn no_proxy_transport(server: &TestHttpServer, username: &str, password: &str) -> Transport {
        let transport = Transport::new(Some(username), Some(password), server.base_url());
        transport.disable_env_proxy(Some(username), Some(password));
        transport
    }
}
