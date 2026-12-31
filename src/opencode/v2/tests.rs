//! The V2 suite: wire tests driving the real adapter (with the V2 strategy
//! selected) against a local fake server, asserting both sides of every
//! exchange — the recorded request (method / path / query / body) and what the
//! client parsed back (ADR-0031). These pin the V2 wire contract: the `{data}`
//! envelopes and body cursor, the transcript decode and its pagination, the
//! 204 mutations, the run-state derivation, the admit-then-return prompt, the
//! session-scoped switches, and the permission/form surface.

use crate::backend::types::{McpServerState, ParentFilter, PromptFile, SessionListQuery, SessionStatus};
use crate::backend::{ChildEvidence, ChildRuntime, ShellEnd, ShellRuntime, TurnDiff, TurnDiffFile};
use crate::bridge::test_support::{assert_line_level, capture_logs, level_count};
use crate::error::BridgeError;
use crate::opencode::client::OpenCodeBackend;
use crate::opencode::strategy::Generation;
use crate::test_http::{DynamicResponse, MockResponse, RecordedRequest, TestHttpServer};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A client pointed at the fake server with both Basic-auth parts set, speaking
/// V2 — what attach detection hands production for a `/api` server. The
/// transport is swapped for a no-proxy one so a developer shell's `http_proxy`
/// cannot intercept the loopback fake server (ticket 09); construction itself
/// stays production's.
fn v2_wire_client(server: &TestHttpServer) -> OpenCodeBackend {
    let client = OpenCodeBackend::with_generation(
        None,
        server.base_url(),
        Some("opencode"),
        Some("secret"),
        Generation::V2,
        None,
    );
    client.disable_env_proxy(Some("opencode"), Some("secret"));
    client
}

/// The fake server's requests minus the live-progress event stream: the V2
/// strategy's reader task runs concurrently with every test call (issue #470),
/// so request-order and count assertions scope to the wire exchange under test.
fn wired_requests(server: &TestHttpServer) -> Vec<RecordedRequest> {
    server
        .requests()
        .into_iter()
        .filter(|request| request.path != "/api/event")
        .collect()
}

/// The request at `index` in arrival order.
fn request_at(server: &TestHttpServer, index: usize) -> RecordedRequest {
    wired_requests(server)
        .get(index)
        .cloned()
        .unwrap_or_else(|| panic!("request {index} should have been sent"))
}

fn last_request(server: &TestHttpServer) -> RecordedRequest {
    wired_requests(server)
        .pop()
        .expect("a request should have been sent")
}

fn body_json(request: &RecordedRequest) -> serde_json::Value {
    serde_json::from_str(&request.body).expect("request body should be JSON")
}

fn opencode_error(err: BridgeError) -> String {
    match err {
        BridgeError::OpenCode(message) => message,
        other => panic!("expected BridgeError::OpenCode, got: {other:?}"),
    }
}

/// One scripted job-list answer: status, extra response headers, JSON body.
type JobAnswer = (u16, Vec<(&'static str, &'static str)>, String);

/// A job-list answer as the route script stores it (owned).
type ScriptedJobAnswer = (u16, Vec<(String, String)>, String);

/// Mount the experimental job list as a script: one answer per read, the last
/// repeating — the shape a sequenced transcript read needs (a successful list,
/// then a list that stopped reporting a job, then a failure).
fn serve_job_script(server: &TestHttpServer, answers: Vec<JobAnswer>) {
    let answers: Vec<ScriptedJobAnswer> = answers
        .into_iter()
        .map(|(status, headers, body)| {
            (
                status,
                headers
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), value.to_string()))
                    .collect(),
                body,
            )
        })
        .collect();
    let served = Arc::new(AtomicUsize::new(0));
    server.route_dynamic("GET", "/api/experimental/job", move |_| {
        let index = served.fetch_add(1, Ordering::Relaxed).min(answers.len() - 1);
        let (status, headers, body) = &answers[index];
        let mut response = DynamicResponse::new(*status, "application/json", body.clone());
        response.headers = headers.clone();
        response
    });
}

/// A hand-authored v2.4.2 running-job list (`packages/schema/src/job.ts` on the
/// `v2.4.2` tag): one `codemode`, one `image` and one `video`, deliberately in
/// an order the merge must not keep. The live 2.4.2 recording replaces it when
/// the capture lands (spec #1220).
fn running_jobs_body() -> String {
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
        ]
    })
    .to_string()
}

/// The job-sourced task ids of a read, in row order.
fn job_task_ids(transcript: &crate::backend::SessionTranscript) -> Vec<&str> {
    transcript
        .background_tasks
        .iter()
        .filter(|task| task.is_job_sourced())
        .map(|task| task.tool.call_id.as_str())
        .collect()
}

/// The job rows a strategy's cache holds for one session. The tests are a
/// child module of `v2`, so they read the private cache directly — production
/// carries no test-only accessor.
fn cached_rows(strategy: &super::V2Strategy, session: &str) -> Vec<crate::backend::BackgroundTask> {
    strategy
        .jobs
        .lock()
        .expect("job row cache lock")
        .get(session)
        .map(|cached| cached.rows.clone())
        .unwrap_or_default()
}

/// Readiness is one lightweight `GET /api/info` request, not a session-list
/// walk: a large store cannot make the Lazy Start probe outlast its bound.
#[tokio::test]
async fn readiness_probe_uses_get_api_info() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/info",
        200,
        r#"{"version":"2.0.18","pid":7,"urls":["http://127.0.0.1:49374"],"paths":{}}"#,
    );
    let client = v2_wire_client(&server);

    client.readiness_probe().await.unwrap();

    let requests = wired_requests(&server);
    assert_eq!(requests.len(), 1, "one lightweight request only: {requests:?}");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/api/info");
}

/// The V2 list envelope: entries expose the directory in `location.directory`
/// (not V1's top-level field) and the cursor in the body. The follow-up loop
/// walks `cursor.next` to the first empty page, because the server emits `next`
/// for every non-empty page.
#[tokio::test]
async fn list_sessions_unwraps_the_data_envelope_and_follows_the_body_cursor() {
    let server = TestHttpServer::start().await;
    server.route_sequence(
        "GET",
        "/api/session",
        vec![
            MockResponse::json(
                serde_json::json!({
                    "data": [
                        {
                            "id": "ses_new",
                            "title": "新",
                            "parentID": "ses_parent",
                            "agent": "build",
                            "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go"},
                            "location": {"directory": "/work/cola"},
                            "time": {"created": 1700000000000i64, "updated": 1700000200000i64},
                        },
                        {
                            "id": "ses_child",
                            "title": "子会话",
                            "location": {"directory": "/work/cola"},
                            "time": {"created": 1700000000000i64, "updated": 1700000150000i64},
                        }
                    ],
                    "cursor": {"previous": "c_prev", "next": "c1"},
                })
                .to_string(),
            ),
            MockResponse::json(
                serde_json::json!({
                    "data": [{
                        "id": "ses_old",
                        "title": "旧",
                        "location": {"directory": "/work/other"},
                        "time": {"created": 1700000000000i64, "updated": 1700000100000i64},
                    }],
                    "cursor": {"previous": "c1", "next": "c2"},
                })
                .to_string(),
            ),
            MockResponse::json(serde_json::json!({"data": [], "cursor": {"previous": "c2"}}).to_string()),
        ],
    );
    let client = v2_wire_client(&server);

    let list = client.list_sessions(SessionListQuery::default()).await.unwrap();
    assert!(!list.truncated, "a terminating empty page is not truncated");
    let sessions = list.sessions;

    let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        ["ses_new", "ses_child", "ses_old"],
        "every page merged in order"
    );
    assert_eq!(
        sessions[0].directory, "/work/cola",
        "location.directory maps to directory"
    );
    assert_eq!(sessions[2].directory, "/work/other");
    assert_eq!(sessions[0].title, "新");
    assert_eq!(sessions[0].parent_id.as_deref(), Some("ses_parent"));
    assert!(sessions[0].is_child());
    assert_eq!(sessions[0].model.as_ref().unwrap()["providerID"], "opencode-go");
    assert_eq!(
        sessions[0].time.as_ref().unwrap().updated,
        1700000200000,
        "V2's epoch-millis time decodes into the neutral row"
    );
    assert_eq!(
        wired_requests(&server).len(),
        3,
        "two pages plus the terminating empty page"
    );
    assert_eq!(request_at(&server, 0).path, "/api/session");
    assert_eq!(
        request_at(&server, 0).query,
        "limit=200&order=desc",
        "the default query asks for the maximum page size and newest-first order, no filters"
    );
    assert_eq!(
        request_at(&server, 1).query_param("cursor").as_deref(),
        Some("c1"),
        "the follow-up sends the body cursor"
    );
    assert_eq!(
        request_at(&server, 1).query_param("limit").as_deref(),
        Some("200"),
        "cursor pages repeat the explicit page size"
    );
    assert_eq!(
        request_at(&server, 1).query_param("order").as_deref(),
        Some("desc"),
        "cursor pages repeat the ordering"
    );
    assert_eq!(
        request_at(&server, 2).query_param("cursor").as_deref(),
        Some("c2")
    );
    assert_eq!(
        request_at(&server, 2).query_param("limit").as_deref(),
        Some("200")
    );
}

/// The structural query maps onto V2's native parameters, in a fixed order,
/// and every cursor page repeats the same filters.
#[tokio::test]
async fn list_sessions_encodes_structural_filters_and_repeats_them_on_cursor_pages() {
    let server = TestHttpServer::start().await;
    server.route_sequence(
        "GET",
        "/api/session",
        vec![
            MockResponse::json(
                serde_json::json!({
                    "data": [
                        {
                            "id": "ses_a",
                            "location": {"directory": "/work/cola"},
                            "time": {"created": 1, "updated": 3},
                        },
                        {
                            "id": "ses_b",
                            "location": {"directory": "/work/cola"},
                            "time": {"created": 1, "updated": 2},
                        }
                    ],
                    "cursor": {"next": "c1"},
                })
                .to_string(),
            ),
            MockResponse::json(serde_json::json!({"data": [], "cursor": {}}).to_string()),
        ],
    );
    let client = v2_wire_client(&server);
    let query = SessionListQuery {
        parent: ParentFilter::RootsOnly,
        directory: Some("/work/cola".to_string()),
        limit: Some(5),
    };

    let list = client.list_sessions(query).await.unwrap();

    assert!(!list.truncated, "fewer rows than the limit terminate untruncated");
    assert_eq!(
        list.sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["ses_a", "ses_b"]
    );
    let requests = wired_requests(&server);
    assert_eq!(requests.len(), 2, "the first page plus the terminating page");
    assert_eq!(
        requests[0].query,
        "parentID=null&directory=%2Fwork%2Fcola&limit=200&order=desc"
    );
    assert_eq!(
        requests[1].query,
        "parentID=null&directory=%2Fwork%2Fcola&limit=200&order=desc&cursor=c1"
    );
    assert!(
        list.sessions.len() < 5,
        "the caller's row cap is applied after the full page arrives"
    );

    let child_server = TestHttpServer::start().await;
    child_server.route(
        "GET",
        "/api/session",
        200,
        serde_json::json!({"data": [], "cursor": {}}).to_string(),
    );
    let child_client = v2_wire_client(&child_server);
    child_client
        .list_sessions(SessionListQuery {
            parent: ParentFilter::ChildrenOf("ses_parent".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        last_request(&child_server).query,
        "parentID=ses_parent&limit=200&order=desc",
        "a children query sends the parent id directly"
    );
}

/// A limited query that keeps exactly `limit` rows is conservatively reported
/// as truncated: the server emits `cursor.next` for every non-empty page, so
/// more rows may exist beyond the cap.
#[tokio::test]
async fn list_sessions_limited_query_at_the_limit_is_truncated() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session",
        200,
        serde_json::json!({
            "data": [
                {"id": "ses_a", "location": {"directory": "/work/cola"}},
                {"id": "ses_b", "location": {"directory": "/work/cola"}},
            ],
            "cursor": {"next": "c1"},
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let list = client
        .list_sessions(SessionListQuery {
            limit: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(list.sessions.len(), 2);
    assert!(list.truncated, "rows.len() == limit is conservatively truncated");
    assert_eq!(
        wired_requests(&server).len(),
        1,
        "the client stops as soon as the limit is met"
    );
    assert_eq!(
        last_request(&server).query,
        "limit=200&order=desc",
        "the wire page size stays 200 even when the caller caps below it"
    );
}

/// A limited query that returns fewer rows than the limit and reaches the
/// terminating empty page is not truncated.
#[tokio::test]
async fn list_sessions_limited_query_below_the_limit_terminates_untruncated() {
    let server = TestHttpServer::start().await;
    server.route_sequence(
        "GET",
        "/api/session",
        vec![
            MockResponse::json(
                serde_json::json!({
                    "data": [
                        {"id": "ses_a", "location": {"directory": "/work/cola"}},
                        {"id": "ses_b", "location": {"directory": "/work/cola"}},
                    ],
                    "cursor": {"next": "c1"},
                })
                .to_string(),
            ),
            MockResponse::json(serde_json::json!({"data": [], "cursor": {}}).to_string()),
        ],
    );
    let client = v2_wire_client(&server);

    let list = client
        .list_sessions(SessionListQuery {
            limit: Some(5),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(list.sessions.len(), 2);
    assert!(!list.truncated, "fewer than the limit is not truncated");
    assert_eq!(
        wired_requests(&server).len(),
        2,
        "the cursor is followed until the terminating page"
    );
}

/// A caller cap above the 200-row wire page follows the cursor and enforces
/// the cap locally; every request still asks for the endpoint maximum.
#[tokio::test]
async fn list_sessions_limit_above_one_page_follows_the_cursor() {
    let server = TestHttpServer::start().await;
    let first_page: Vec<serde_json::Value> = (0..200)
        .map(|row| {
            serde_json::json!({
                "id": format!("ses_{row}"),
                "location": {"directory": "/work/cola"},
                "time": {"created": 1, "updated": 2},
            })
        })
        .collect();
    let second_page = serde_json::json!([{
        "id": "ses_200",
        "location": {"directory": "/work/cola"},
        "time": {"created": 1, "updated": 1},
    }]);
    server.route_sequence(
        "GET",
        "/api/session",
        vec![
            MockResponse::json(
                serde_json::json!({
                    "data": first_page,
                    "cursor": {"next": "c1"},
                })
                .to_string(),
            ),
            MockResponse::json(
                serde_json::json!({
                    "data": second_page,
                    "cursor": {},
                })
                .to_string(),
            ),
        ],
    );
    let client = v2_wire_client(&server);

    let list = client
        .list_sessions(SessionListQuery {
            limit: Some(201),
            ..Default::default()
        })
        .await
        .unwrap();

    assert_eq!(list.sessions.len(), 201);
    assert!(list.truncated, "keeping exactly the caller's limit is truncated");
    let requests = wired_requests(&server);
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].query, "limit=200&order=desc");
    assert_eq!(requests[1].query, "limit=200&order=desc&cursor=c1");
}

/// Issue #1392 / spec #1429: hitting `MAX_SESSION_PAGES` with a next cursor
/// still present is reported explicitly as a truncated list — exactly 100
/// requests, all 200 rows per page kept (the 20k-row stopgap cap).
#[tokio::test]
async fn list_sessions_reports_truncation_at_the_page_cap() {
    let server = TestHttpServer::start().await;
    let served = Arc::new(AtomicUsize::new(0));
    let counter = served.clone();
    server.route_dynamic("GET", "/api/session", move |_| {
        let page = counter.fetch_add(1, Ordering::SeqCst) + 1;
        let rows: Vec<serde_json::Value> = (0..200)
            .map(|row| {
                serde_json::json!({
                    "id": format!("ses_{page}_{row}"),
                    "title": format!("page {page} row {row}"),
                    "location": {"directory": "/work/cola"},
                    "time": {"created": 1, "updated": 2},
                })
            })
            .collect();
        let body = serde_json::json!({
            "data": rows,
            "cursor": {"next": format!("c{page}")},
        })
        .to_string();
        DynamicResponse::new(200, "application/json", body)
    });
    let client = v2_wire_client(&server);

    let list = client.list_sessions(SessionListQuery::default()).await.unwrap();

    assert!(list.truncated, "a next cursor after the page cap means truncated");
    assert_eq!(
        list.sessions.len(),
        20_000,
        "every fetched row across 100 pages of 200 is returned"
    );
    assert_eq!(list.sessions.first().unwrap().id, "ses_1_0");
    assert_eq!(list.sessions.last().unwrap().id, "ses_100_199");
    let requests = wired_requests(&server);
    assert_eq!(
        requests.len(),
        100,
        "the follow stops at exactly MAX_SESSION_PAGES requests"
    );
    assert_eq!(request_at(&server, 0).query, "limit=200&order=desc");
    assert_eq!(
        request_at(&server, 99).query,
        "limit=200&order=desc&cursor=c99",
        "every cursor page preserves limit=200 and the previous cursor"
    );
}

/// A full 200-row page whose cursor has no `next` terminates untruncated —
/// the stopgap page size itself is not a truncation signal.
#[tokio::test]
async fn list_sessions_terminating_page_with_rows_is_not_truncated() {
    let server = TestHttpServer::start().await;
    let rows: Vec<serde_json::Value> = (0..200)
        .map(|row| {
            serde_json::json!({
                "id": format!("ses_{row}"),
                "location": {"directory": "/work/cola"},
                "time": {"created": 1, "updated": 2},
            })
        })
        .collect();
    server.route(
        "GET",
        "/api/session",
        200,
        serde_json::json!({"data": rows, "cursor": {}}).to_string(),
    );
    let client = v2_wire_client(&server);

    let list = client.list_sessions(SessionListQuery::default()).await.unwrap();

    assert!(!list.truncated, "no next cursor means the list is complete");
    assert_eq!(list.sessions.len(), 200);
    assert_eq!(wired_requests(&server).len(), 1);
    assert_eq!(request_at(&server, 0).query, "limit=200&order=desc");
}

/// The V2 list read has no fallback: a missing route is a loud error, and a
/// bare array body (the V1 shape) is a decode error, not a silently empty
/// list.
#[tokio::test]
async fn list_sessions_does_not_fall_back_on_404_or_accept_a_bare_array() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session",
        404,
        r#"{"_tag":"NotFoundError","message":"no"}"#,
    );
    let client = v2_wire_client(&server);

    assert!(client.list_sessions(SessionListQuery::default()).await.is_err());
    assert_eq!(
        wired_requests(&server).len(),
        1,
        "a 404 must not fall back to another route"
    );

    let bare = TestHttpServer::start().await;
    bare.route("GET", "/api/session", 200, "[]");
    let client = v2_wire_client(&bare);
    assert!(
        client.list_sessions(SessionListQuery::default()).await.is_err(),
        "V2 wraps the list in {{data}}; a bare array is a decode error"
    );
}

/// `GET /api/session/{id}` unwraps `{data}` and carries the parent chain and
/// the server-recorded model the effective-model ladder reads. The session id
/// resolves globally on V2, so the directory handle is not sent on the wire.
#[tokio::test]
async fn session_info_unwraps_the_data_envelope_and_sends_no_directory_scope() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_child",
        200,
        serde_json::json!({
            "data": {
                "id": "ses_child",
                "parentID": "ses_parent",
                "title": "子会话",
                "agent": "build",
                "model": {"providerID": "opencode-go", "id": "deepseek-v4-flash", "variant": "high"},
                "location": {"directory": "/work/cola"},
                "time": {"created": 1, "updated": 2},
            },
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let info = client
        .session_info("ses_child", Some("/work/cola"))
        .await
        .unwrap();

    assert_eq!(info.id, "ses_child");
    assert_eq!(info.parent_id.as_deref(), Some("ses_parent"));
    assert_eq!(
        info.directory, "/work/cola",
        "location.directory decodes onto SessionInfo"
    );
    assert_eq!(info.title.as_deref(), Some("子会话"));
    assert_eq!(info.agent.as_deref(), Some("build"));
    assert_eq!(info.time.as_ref().map(|time| time.updated), Some(2));
    let model = info.model.as_ref().expect("model should parse");
    assert_eq!(model.provider_id, "opencode-go");
    assert_eq!(model.id, "deepseek-v4-flash");
    assert_eq!(model.variant.as_deref(), Some("high"));

    let request = last_request(&server);
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/api/session/ses_child");
    assert_eq!(
        request.query, "",
        "V2 resolves the session id globally; no directory scope is sent"
    );
}

/// The transcript read: `order=asc` on the first page, then `cursor.next`
/// follow-ups that MUST NOT repeat `order` (V2 answers `InvalidCursorError`
/// otherwise), decoded through the strategy into the neutral transcript. The
/// server mints `next` for every non-empty page, so the follow ends on the
/// first empty one.
#[tokio::test]
async fn transcript_follows_the_body_cursor_in_ascending_order() {
    let server = TestHttpServer::start().await;
    server.route_sequence(
        "GET",
        "/api/session/ses_1/message",
        vec![
            MockResponse::json(
                serde_json::json!({
                    "data": [
                        {
                            "id": "msg_u1",
                            "type": "user",
                            "time": {"created": 1700000000000i64},
                            "text": "问题",
                        },
                        {
                            "id": "msg_a1",
                            "type": "assistant",
                            "time": {"created": 1700000000100i64, "completed": 1700000000200i64},
                            "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go"},
                            "tokens": {"input": 11, "output": 7, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                            "content": [
                                {"type": "reasoning", "text": "想想", "time": {"created": 1700000000120i64}},
                                {"type": "tool", "id": "call_1", "name": "shell",
                                 "state": {"status": "completed", "input": {"command": "echo hi"},
                                           "content": [{"type": "text", "text": "hi\n"}]},
                                 "time": {"created": 1700000000130i64, "completed": 1700000000190i64}},
                                {"type": "text", "text": "答案"},
                            ],
                            "finish": "stop",
                        },
                    ],
                    "cursor": {"next": "c1"},
                })
                .to_string(),
            ),
            MockResponse::json(
                serde_json::json!({
                    "data": [{"id": "msg_i1", "type": "idle", "time": {"created": 1700000000300i64}, "outcome": "succeeded"}],
                    "cursor": {"next": "c2"},
                })
                .to_string(),
            ),
            MockResponse::json(serde_json::json!({"data": [], "cursor": {"previous": "c2"}}).to_string()),
        ],
    );
    let client = v2_wire_client(&server);

    let transcript = client.transcript("ses_1").await.unwrap();
    let ids: Vec<&str> = transcript.messages.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(
        ids,
        ["msg_u1", "msg_a1", "msg_i1"],
        "every page merged in server order"
    );
    let user = transcript
        .newest_user()
        .expect("the user message anchors the turn");
    assert_eq!(user.text(), "问题");
    let anchor = user.anchor().expect("the user message carries a server time");
    assert_eq!(anchor.created_ms, 1700000000000);
    let turn = transcript.turn_for_user(&anchor);
    assert!(turn.complete, "the terminal finish ends the turn");
    assert_eq!(turn.messages.len(), 1, "only the assistant message belongs");
    let tool_part = turn.messages[0]
        .parts
        .iter()
        .find_map(|part| match part {
            crate::backend::Part::Tool(tool) => Some(tool),
            _ => None,
        })
        .expect("the tool content decodes into a typed call");
    assert_eq!(tool_part.identity.name, "shell");
    assert_eq!(tool_part.identity.call_id, "call_1");
    assert_eq!(tool_part.status, crate::backend::ToolStatus::Completed);
    assert_eq!(tool_part.input.as_ref().unwrap()["command"], "echo hi");
    assert_eq!(
        tool_part.output.blocks,
        vec![crate::backend::ContentBlock::Text("hi\n".into())]
    );

    assert_eq!(
        wired_requests(&server).len(),
        4,
        "two message pages, the terminating empty page, then the job read"
    );
    let first = request_at(&server, 0);
    assert_eq!(first.path, "/api/session/ses_1/message");
    assert_eq!(first.query_param("order").as_deref(), Some("asc"));
    assert_eq!(first.query_param("limit").as_deref(), Some("200"));
    assert_eq!(first.query_param("cursor"), None, "the first page has no cursor");
    for (index, cursor) in [(1, "c1"), (2, "c2")] {
        let request = request_at(&server, index);
        assert_eq!(request.query_param("cursor").as_deref(), Some(cursor));
        assert_eq!(request.query_param("limit").as_deref(), Some("200"));
        assert_eq!(
            request.query_param("order"),
            None,
            "a cursor must never be combined with order (V2 answers InvalidCursorError)"
        );
    }
    let jobs = request_at(&server, 3);
    assert_eq!(
        jobs.path, "/api/experimental/job",
        "the job read follows the transcript decode"
    );
    assert_eq!(jobs.query_param("sessionID").as_deref(), Some("ses_1"));
}

/// A failed transcript read names itself and carries the body preview; a
/// garbled body is a parse error, never a silently empty transcript.
#[tokio::test]
async fn transcript_surfaces_read_failures() {
    let failed = TestHttpServer::start().await;
    failed.route("GET", "/api/session/ses_1/message", 500, r#"{"message":"boom"}"#);
    let client = v2_wire_client(&failed);
    let message = opencode_error(client.transcript("ses_1").await.unwrap_err());
    assert!(
        message.contains("transcript read failed"),
        "unexpected: {message}"
    );
    assert!(
        message.contains("500") && message.contains("boom"),
        "unexpected: {message}"
    );

    let garbled = TestHttpServer::start().await;
    garbled.route_raw(
        "GET",
        "/api/session/ses_1/message",
        200,
        "text/html",
        "<html>nope</html>",
    );
    let client = v2_wire_client(&garbled);
    let message = opencode_error(client.transcript("ses_1").await.unwrap_err());
    assert!(message.contains("transcript read parse"), "unexpected: {message}");
    assert!(message.contains("nope"), "unexpected: {message}");
}

/// The 204 mutations: V2's PATCH and DELETE answer no content, so the client
/// must not expect (or attempt to parse) a success body.
#[tokio::test]
async fn update_title_and_delete_accept_204_without_a_success_body() {
    let server = TestHttpServer::start().await;
    server.route("PATCH", "/api/session/ses_1", 204, "");
    server.route("DELETE", "/api/session/ses_1", 204, "");
    let client = v2_wire_client(&server);

    client.update_session_title("ses_1", "新标题").await.unwrap();
    let patch = last_request(&server);
    assert_eq!(patch.method, "PATCH");
    assert_eq!(patch.path, "/api/session/ses_1");
    assert_eq!(body_json(&patch), serde_json::json!({"title": "新标题"}));

    client.delete_session("ses_1").await.unwrap();
    let delete = last_request(&server);
    assert_eq!(delete.method, "DELETE");
    assert_eq!(delete.path, "/api/session/ses_1");
    assert_eq!(delete.query, "", "delete carries no scope");
    assert_eq!(delete.body, "", "delete carries no body");
}

/// The run-state read: `session.active` says only `{type:"running"}`; absence
/// is idle; an active session's newest assistant message's `retry` field maps
/// to Retry ahead of Running. The retry read is paid only for active sessions.
#[tokio::test]
async fn session_status_derives_retry_from_the_newest_assistant_message() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/active",
        200,
        serde_json::json!({
            "data": {
                "ses_busy": {"type": "running"},
                "ses_retry": {"type": "running"},
                "ses_weird": {"type": "zombie"},
            },
        })
        .to_string(),
    );
    server.route(
        "GET",
        "/api/session/ses_retry/message",
        200,
        serde_json::json!({
            "data": [{"type": "assistant", "retry": {"attempt": 2, "at": 5000, "error": {"message": "boom"}}}],
            "cursor": {},
        })
        .to_string(),
    );
    // Every other session's message read: an assistant with the retry field
    // cleared (V2 serializes it as null).
    server.route(
        "GET",
        "/api/session/",
        200,
        serde_json::json!({"data": [{"type": "assistant", "retry": null}], "cursor": {}}).to_string(),
    );
    let client = v2_wire_client(&server);

    assert_eq!(
        client
            .session_status("ses_retry", Some("/work/cola"))
            .await
            .unwrap(),
        Some(SessionStatus::Retry),
        "a scheduled retry is Retry while the session is active"
    );
    assert_eq!(
        client.session_status("ses_busy", None).await.unwrap(),
        Some(SessionStatus::Busy)
    );
    assert_eq!(
        client.session_status("ses_idle", None).await.unwrap(),
        Some(SessionStatus::Idle),
        "absence from the active map is idle"
    );
    assert_eq!(
        client.session_status("ses_weird", None).await.unwrap(),
        None,
        "an unrecognised active type is never guessed"
    );

    // The active map is the first and only read for idle/unknown sessions; an
    // active one pays one more request for the newest assistant message.
    let active = request_at(&server, 0);
    assert_eq!(active.path, "/api/session/active");
    assert_eq!(active.query, "", "the active map is global; no directory scope");
    let retry_read = request_at(&server, 1);
    assert_eq!(retry_read.path, "/api/session/ses_retry/message");
    assert_eq!(retry_read.query_param("type").as_deref(), Some("assistant"));
    assert_eq!(retry_read.query_param("order").as_deref(), Some("desc"));
    assert_eq!(retry_read.query_param("limit").as_deref(), Some("1"));
    assert_eq!(request_at(&server, 2).path, "/api/session/active");
    assert_eq!(request_at(&server, 3).path, "/api/session/ses_busy/message");
    assert_eq!(request_at(&server, 4).path, "/api/session/active");
    assert_eq!(request_at(&server, 5).path, "/api/session/active");
    assert_eq!(
        wired_requests(&server).len(),
        6,
        "retry=2, busy=2, idle=1 (no retry read), weird=1 (no retry read)"
    );
}

/// Both status reads surface their failures: the active map's non-success and
/// garbled body hard-fail, while a failed retry read degrades to Running with
/// a warning (the active map already answered the primary question).
#[tokio::test]
async fn session_status_surfaces_failures() {
    let failed = TestHttpServer::start().await;
    failed.route("GET", "/api/session/active", 500, r#"{"message":"boom"}"#);
    let client = v2_wire_client(&failed);
    let message = opencode_error(client.session_status("ses_1", None).await.unwrap_err());
    assert!(message.contains("session status failed"), "unexpected: {message}");
    assert!(message.contains("500"), "unexpected: {message}");

    let garbled = TestHttpServer::start().await;
    garbled.route_raw(
        "GET",
        "/api/session/active",
        200,
        "text/html",
        "<html>nope</html>",
    );
    let client = v2_wire_client(&garbled);
    let message = opencode_error(client.session_status("ses_1", None).await.unwrap_err());
    assert!(message.contains("session status parse"), "unexpected: {message}");
    assert!(message.contains("nope"), "unexpected: {message}");

    // A failed retry read never fails the status: the active map said running.
    let retry_down = TestHttpServer::start().await;
    retry_down.route(
        "GET",
        "/api/session/active",
        200,
        serde_json::json!({"data": {"ses_1": {"type": "running"}}}).to_string(),
    );
    retry_down.route("GET", "/api/session/ses_1/message", 500, r#"{"message":"boom"}"#);
    let client = v2_wire_client(&retry_down);
    let (status, logs) = capture_logs(async { client.session_status("ses_1", None).await }).await;
    assert_eq!(
        status.unwrap(),
        Some(SessionStatus::Busy),
        "the failed retry read degrades to Running"
    );
    let warning = assert_line_level(&logs, "session retry read failed", "WARN");
    assert!(
        warning.contains("session ses_1") && warning.contains("500"),
        "the warning names the session and the status: {warning}"
    );

    // The same applies to a garbled retry read.
    let retry_garbled = TestHttpServer::start().await;
    retry_garbled.route(
        "GET",
        "/api/session/active",
        200,
        serde_json::json!({"data": {"ses_1": {"type": "running"}}}).to_string(),
    );
    retry_garbled.route_raw(
        "GET",
        "/api/session/ses_1/message",
        200,
        "text/html",
        "<html>nope</html>",
    );
    let client = v2_wire_client(&retry_garbled);
    let (status, logs) = capture_logs(async { client.session_status("ses_1", None).await }).await;
    assert_eq!(status.unwrap(), Some(SessionStatus::Busy));
    let warning = assert_line_level(&logs, "session retry read parse", "WARN");
    assert!(
        warning.contains("nope"),
        "the warning carries the body: {warning}"
    );
}

/// The Background Task runtime reconciliation (issue #454): one location-scoped
/// shell list, a per-shell read for every shell it does not list (a terminal
/// record becomes its `Ended` verdict, a 404 the runtime's own `Missing`), and
/// the global active map for the children (absent → `Inactive`, an
/// unrecognised type → no verdict, never guessed).
#[tokio::test]
async fn task_runtime_reads_the_shell_registry_and_the_active_map() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/shell",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": [
                {"id": "sh_run", "status": "running", "time": {"started": 100}},
                {"id": "sh_race", "status": "exited", "time": {"started": 100, "completed": 250}},
            ],
        })
        .to_string(),
    );
    server.route(
        "GET",
        "/api/shell/sh_race",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": {"id": "sh_race", "status": "exited", "time": {"started": 100, "completed": 250}},
        })
        .to_string(),
    );
    server.route(
        "GET",
        "/api/shell/sh_done",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": {"id": "sh_done", "status": "killed", "time": {"started": 100, "completed": 300}},
        })
        .to_string(),
    );
    server.route(
        "GET",
        "/api/shell/sh_gone",
        404,
        r#"{"_tag":"ShellNotFoundError","message":"Shell command not found: sh_gone"}"#,
    );
    server.route(
        "GET",
        "/api/session/active",
        200,
        serde_json::json!({
            "data": {"ses_child_run": {"type": "running"}, "ses_child_weird": {"type": "zombie"}},
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let runtime = client
        .task_runtime(
            "ses_1",
            Some("/work/cola"),
            &[
                "sh_run".into(),
                "sh_race".into(),
                "sh_done".into(),
                "sh_gone".into(),
            ],
            &[
                "ses_child_run".into(),
                "ses_child_idle".into(),
                "ses_child_weird".into(),
            ],
        )
        .await
        .unwrap();

    assert_eq!(runtime.shell("sh_run"), Some(&ShellRuntime::Running));
    assert_eq!(
        runtime.shell("sh_race"),
        Some(&ShellRuntime::Ended {
            end: ShellEnd::Exited,
            completed_at: Some(250),
        }),
        "a listed non-running entry falls through to the per-shell read"
    );
    assert_eq!(
        runtime.shell("sh_done"),
        Some(&ShellRuntime::Ended {
            end: ShellEnd::Killed,
            completed_at: Some(300),
        })
    );
    assert_eq!(runtime.shell("sh_gone"), Some(&ShellRuntime::Missing));
    assert_eq!(runtime.child("ses_child_run"), Some(ChildRuntime::Running));
    assert_eq!(runtime.child("ses_child_idle"), Some(ChildRuntime::Inactive));
    assert_eq!(
        runtime.child("ses_child_weird"),
        None,
        "an unrecognised active type is never guessed"
    );

    // The reads: one location-scoped list, one per-shell read for the shells
    // it did not list (in ask order; the 404 shell still pays its read), then
    // the global active map.
    let list = request_at(&server, 0);
    assert_eq!(list.path, "/api/shell");
    assert_eq!(
        list.query_param("location[directory]").as_deref(),
        Some("/work/cola")
    );
    assert_eq!(request_at(&server, 1).path, "/api/shell/sh_race");
    assert_eq!(request_at(&server, 2).path, "/api/shell/sh_done");
    assert_eq!(request_at(&server, 3).path, "/api/shell/sh_gone");
    assert_eq!(request_at(&server, 4).path, "/api/session/active");
    assert_eq!(wired_requests(&server).len(), 5);
}

/// A failed shell list fails the whole read (the caller keeps the transcript
/// as read); a failed per-shell read only drops that shell's verdict, never
/// the other verdicts and never a guess.
#[tokio::test]
async fn task_runtime_degrades_one_bad_shell_read() {
    let failed = TestHttpServer::start().await;
    failed.route("GET", "/api/shell", 500, r#"{"message":"boom"}"#);
    let client = v2_wire_client(&failed);
    let message = opencode_error(
        client
            .task_runtime("ses_1", None, &["sh_1".into()], &[])
            .await
            .unwrap_err(),
    );
    assert!(message.contains("shell list failed"), "unexpected: {message}");
    assert!(message.contains("500"), "unexpected: {message}");

    let one_bad = TestHttpServer::start().await;
    one_bad.route(
        "GET",
        "/api/shell",
        200,
        serde_json::json!({"data": [{"id": "sh_run", "status": "running", "time": {}}]}).to_string(),
    );
    one_bad.route("GET", "/api/shell/sh_bad", 500, r#"{"message":"boom"}"#);
    one_bad.route(
        "GET",
        "/api/shell/sh_done",
        200,
        serde_json::json!({"data": {"id": "sh_done", "status": "exited", "time": {"completed": 400}}})
            .to_string(),
    );
    let client = v2_wire_client(&one_bad);
    let (runtime, logs) = capture_logs(async {
        client
            .task_runtime(
                "ses_1",
                None,
                &["sh_run".into(), "sh_bad".into(), "sh_done".into()],
                &[],
            )
            .await
    })
    .await;
    let runtime = runtime.unwrap();
    assert_eq!(runtime.shell("sh_run"), Some(&ShellRuntime::Running));
    assert_eq!(runtime.shell("sh_bad"), None, "a failed read leaves no verdict");
    assert_eq!(
        runtime.shell("sh_done"),
        Some(&ShellRuntime::Ended {
            end: ShellEnd::Exited,
            completed_at: Some(400),
        })
    );
    let debug = assert_line_level(&logs, "shell sh_bad", "DEBUG");
    assert!(
        debug.contains("500"),
        "the debug line carries the status: {debug}"
    );
}

/// Serve a shell's captured bytes the way `GET /api/shell/{id}/output` does:
/// the requested byte range decoded UTF-8 — a range that begins inside a
/// character decodes its leading bytes to U+FFFD, exactly Node's
/// `Buffer.toString` — answered with the page's cursor after the range and the
/// capture's total size. The client's own requests drive the answer, so one
/// server model pins both the request shape and the rendered window.
fn serve_shell_output(server: &TestHttpServer, path: &str, capture: Vec<u8>) {
    let capture = std::sync::Arc::new(capture);
    server.route_dynamic("GET", path, move |request| {
        let cursor: u64 = request
            .query_param("cursor")
            .expect("an output page always carries a cursor")
            .parse()
            .expect("the cursor is a non-negative integer");
        let limit: u64 = request
            .query_param("limit")
            .map(|limit| limit.parse().expect("the limit is a non-negative integer"))
            .unwrap_or(65536);
        let size = capture.len() as u64;
        let start = cursor.min(size);
        let end = start.saturating_add(limit).min(size);
        DynamicResponse::new(
            200,
            "application/json",
            serde_json::json!({
                "data": {
                    "output": String::from_utf8_lossy(&capture[start as usize..end as usize]),
                    "cursor": end,
                    "size": size,
                    "truncated": false,
                },
            })
            .to_string(),
        )
    });
}

/// Spec #588 / #592: a shell's output window is the server's own tail idiom —
/// a probe page with a cursor past any real capture answers the record's size,
/// then one tail page reads its last bounded bytes plus one character of
/// run-up. The client trims the run-up back to the window by whole characters,
/// keeps the last bounded lines, and flags the window clipped because the read
/// started inside the record.
#[tokio::test]
async fn shell_output_reads_the_size_then_the_tail_window() {
    let server = TestHttpServer::start().await;
    let capture = (1..=600).map(|i| format!("line {i}\n")).collect::<String>();
    serve_shell_output(&server, "/api/shell/sh_out/output", capture.into_bytes());
    let client = v2_wire_client(&server);

    let window = client
        .shell_output("sh_out", Some("/work/cola"))
        .await
        .unwrap()
        .expect("a capture with bytes answers a window");

    // The probe: the location query plus a cursor past any real capture, no
    // limit. The tail: the window plus the boundary run-up, from one character
    // before it.
    let probe = request_at(&server, 0);
    assert_eq!(probe.path, "/api/shell/sh_out/output");
    assert_eq!(
        probe.query_param("location[directory]").as_deref(),
        Some("/work/cola")
    );
    assert_eq!(
        probe.query_param("cursor").as_deref(),
        Some("9007199254740991"),
        "the probe cursor sits past any real capture"
    );
    assert_eq!(probe.query_param("limit"), None);
    let tail = request_at(&server, 1);
    assert_eq!(
        tail.query_param("location[directory]").as_deref(),
        Some("/work/cola")
    );
    assert_eq!(
        tail.query_param("cursor").as_deref(),
        Some("1192"),
        "the tail read starts one character before the window"
    );
    assert_eq!(tail.query_param("limit").as_deref(), Some("4100"));
    assert_eq!(wired_requests(&server).len(), 2, "exactly the two-call tail read");

    assert!(window.clipped, "the window starts inside the record");
    let lines: Vec<&str> = window.text.lines().collect();
    assert_eq!(lines.len(), 15, "the window keeps the last lines");
    assert_eq!(lines[0], "line 586");
    assert_eq!(lines[14], "line 600");
    assert!(window.captured_ms > 0, "the cutoff is stamped at the read");
}

/// A capture at or under the window is the whole record: the tail call starts
/// at byte zero and the window is not clipped.
#[tokio::test]
async fn a_short_capture_reads_unclipped_from_zero() {
    let server = TestHttpServer::start().await;
    serve_shell_output(&server, "/api/shell/sh_short/output", b"hello\nworld".to_vec());
    let client = v2_wire_client(&server);

    let window = client.shell_output("sh_short", None).await.unwrap().unwrap();
    assert_eq!(
        request_at(&server, 1).query_param("cursor").as_deref(),
        Some("0"),
        "a capture under the window reads from its start"
    );
    assert_eq!(
        request_at(&server, 1).query_param("limit").as_deref(),
        Some("4100"),
        "the read still carries the boundary run-up"
    );
    assert!(!window.clipped, "the whole record fits the window");
    assert_eq!(window.text, "hello\nworld");
}

/// A successful read of an EMPTY capture answers a window with no text (spec
/// #588, review): the record exists and holds nothing, so the row and the
/// entry omit it — never the 「输出已不可用」 copy, which belongs to a record
/// that is gone or unreadable. The empty capture spends no tail call.
#[tokio::test]
async fn an_empty_capture_reads_as_an_empty_window() {
    let empty = TestHttpServer::start().await;
    empty.route(
        "GET",
        "/api/shell/sh_empty/output",
        200,
        serde_json::json!({"data": {"output": "", "cursor": 0, "size": 0, "truncated": false}}).to_string(),
    );
    let client = v2_wire_client(&empty);
    let window = client
        .shell_output("sh_empty", None)
        .await
        .unwrap()
        .expect("an empty capture is a readable window, not a missing record");
    assert!(window.text.is_empty(), "nothing was captured: {window:?}");
    assert!(
        !window.clipped,
        "an empty capture shows nothing, not a clip: {window:?}"
    );
    assert_eq!(
        wired_requests(&empty).len(),
        1,
        "an empty capture needs no tail call"
    );
}

/// A vanished record is the no-record case: `Ok(None)`, which the entry maps
/// to 「输出已不可用」. One probe, not a retry loop.
#[tokio::test]
async fn a_vanished_record_answers_no_window() {
    let vanished = TestHttpServer::start().await;
    vanished.route(
        "GET",
        "/api/shell/sh_gone/output",
        404,
        r#"{"_tag":"ShellNotFoundError","message":"Shell command not found: sh_gone"}"#,
    );
    let client = v2_wire_client(&vanished);
    assert_eq!(client.shell_output("sh_gone", None).await.unwrap(), None);
    assert_eq!(
        wired_requests(&vanished).len(),
        1,
        "a vanished record is one probe, not a retry loop"
    );
}

/// A record that vanishes between the two calls is the same no-output case —
/// the tail page's 404 answers `Ok(None)`; any other failed page is a real
/// error the caller omits the window for, never a guess.
#[tokio::test]
async fn a_tail_page_degrades_like_the_probe() {
    let vanished = TestHttpServer::start().await;
    let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    vanished.route_dynamic("GET", "/api/shell/sh_race/output", move |_| {
        if served.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            DynamicResponse::new(
                200,
                "application/json",
                serde_json::json!({"data": {"output": "", "cursor": 9000, "size": 9000}}).to_string(),
            )
        } else {
            DynamicResponse::new(
                404,
                "application/json",
                r#"{"_tag":"ShellNotFoundError","message":"gone"}"#,
            )
        }
    });
    let client = v2_wire_client(&vanished);
    assert_eq!(client.shell_output("sh_race", None).await.unwrap(), None);
    assert_eq!(wired_requests(&vanished).len(), 2);

    let failed = TestHttpServer::start().await;
    let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    failed.route_dynamic("GET", "/api/shell/sh_boom/output", move |_| {
        if served.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            DynamicResponse::new(
                200,
                "application/json",
                serde_json::json!({"data": {"output": "", "cursor": 9000, "size": 9000}}).to_string(),
            )
        } else {
            DynamicResponse::new(500, "application/json", r#"{"message":"boom"}"#)
        }
    });
    let client = v2_wire_client(&failed);
    let message = opencode_error(client.shell_output("sh_boom", None).await.unwrap_err());
    assert!(message.contains("shell output failed"), "unexpected: {message}");
    assert!(message.contains("500"), "unexpected: {message}");
}

/// The byte cursor can split a multi-byte character: the server decodes the
/// split bytes to replacement characters at the window's head, which are the
/// read's own artifact and are trimmed. A replacement character that is the
/// command's own bytes stays, and multibyte text survives whole wherever the
/// read starts.
#[tokio::test]
async fn a_window_boundary_never_leaks_a_split_character() {
    let server = TestHttpServer::start().await;
    // The record is 8192 bytes, so the window starts at byte 4096 — the last
    // byte of 构 (4094..4097); a decode from the window start would open with
    // its split artifact.
    let mut capture = vec![b'a'; 4094];
    capture.extend_from_slice("构\n好\u{FFFD}的\n".as_bytes());
    capture.resize(8192, b'b');
    serve_shell_output(&server, "/api/shell/sh_cjk/output", capture);
    let client = v2_wire_client(&server);

    let window = client.shell_output("sh_cjk", None).await.unwrap().unwrap();
    assert!(
        !window.text.starts_with('\u{FFFD}'),
        "the split character's artifact must not leak: {:?}",
        window.text
    );
    assert!(
        window.text.starts_with("\n好\u{FFFD}的\n"),
        "the window starts at the first whole character at or after its byte boundary: {:?}",
        window.text
    );
    assert_eq!(
        window.text.matches('\u{FFFD}').count(),
        1,
        "the command's own replacement character stays: {:?}",
        window.text
    );
    assert!(window.clipped, "the window starts inside the record");
    assert_eq!(
        request_at(&server, 1).query_param("cursor").as_deref(),
        Some("4092"),
        "the read starts one character before the window"
    );

    // The same replacement character at the record's head (cursor 0) is not a
    // boundary split either: the whole capture reads from zero and keeps it.
    let whole = TestHttpServer::start().await;
    whole.route(
        "GET",
        "/api/shell/sh_cjk/output",
        200,
        serde_json::json!({
            "data": {"output": "\u{FFFD}构建", "size": 9, "cursor": 9},
        })
        .to_string(),
    );
    let client = v2_wire_client(&whole);
    let window = client.shell_output("sh_cjk", None).await.unwrap().unwrap();
    assert_eq!(window.text, "\u{FFFD}构建");
    assert!(!window.clipped, "the whole capture fits");
}

/// A 4-byte character split by the window start decodes to THREE replacement
/// characters, one per continuation byte; none may leak into the rendered tail
/// (review, PR #595). The read starts before the window, so the character is
/// decoded whole and dropped whole.
#[tokio::test]
async fn a_four_byte_character_split_at_the_window_boundary_leaks_no_artifacts() {
    let server = TestHttpServer::start().await;
    // The window starts at byte 4096 — the second byte of 😀 (4095..4099).
    let mut capture = vec![b'a'; 4095];
    capture.extend_from_slice("😀\nok\n".as_bytes());
    capture.resize(8192, b'b');
    serve_shell_output(&server, "/api/shell/sh_emoji/output", capture);
    let client = v2_wire_client(&server);

    let window = client.shell_output("sh_emoji", None).await.unwrap().unwrap();
    assert!(
        !window.text.contains('\u{FFFD}'),
        "no split artifact may leak: {:?}",
        window.text
    );
    assert!(
        window.text.starts_with("\nok\n"),
        "the window starts after the character its boundary splits: {:?}",
        window.text
    );
    assert!(window.clipped, "the window starts inside the record");
}

/// A 4-byte character split by the READ's own start decodes to three
/// replacement characters before the window; they are the run-up's artifact and
/// are dropped with the rest of the run-up, never rendered.
#[tokio::test]
async fn a_character_split_by_the_read_start_does_not_reach_the_window() {
    let server = TestHttpServer::start().await;
    // 😀 occupies 4091..4095, so the read starts at 4092 (inside it) while the
    // window starts at 4096, on the newline after it.
    let mut capture = vec![b'a'; 4091];
    capture.extend_from_slice("😀\nok\n".as_bytes());
    capture.resize(8192, b'b');
    serve_shell_output(&server, "/api/shell/sh_runup/output", capture);
    let client = v2_wire_client(&server);

    let window = client.shell_output("sh_runup", None).await.unwrap().unwrap();
    assert!(
        !window.text.contains('\u{FFFD}'),
        "no run-up artifact may leak: {:?}",
        window.text
    );
    assert!(
        window.text.starts_with("ok\n"),
        "the window starts at its byte boundary: {:?}",
        window.text
    );
    assert!(window.clipped, "the window starts inside the record");
    assert_eq!(
        request_at(&server, 1).query_param("cursor").as_deref(),
        Some("4092"),
        "the tail read starts one character before the window"
    );
    assert_eq!(
        request_at(&server, 1).query_param("limit").as_deref(),
        Some("4100"),
        "the read covers the window plus the boundary run-up"
    );
}

/// A clipped tail whose byte boundary lands exactly on a genuine U+FFFD's
/// first byte keeps that character (review, PR #595): the record's own bytes
/// must never be mistaken for a split artifact. The tail read starts a few
/// bytes before the window and trims back by whole characters, so only a
/// character the boundary actually splits is dropped.
#[tokio::test]
async fn a_genuine_replacement_character_at_the_window_boundary_stays() {
    let server = TestHttpServer::start().await;
    // The record is 8192 bytes; its last 4096 — the window — begin with a
    // genuine U+FFFD followed by a short known tail.
    let mut capture = vec![b'a'; 4096];
    capture.extend_from_slice("\u{FFFD}\nkept\n".as_bytes());
    capture.resize(8192, b'b');
    serve_shell_output(&server, "/api/shell/sh_fffd/output", capture);
    let client = v2_wire_client(&server);

    let window = client.shell_output("sh_fffd", None).await.unwrap().unwrap();
    assert!(
        window.text.starts_with("\u{FFFD}\nkept\n"),
        "the U+FFFD at the window's first byte is the record's own: {:?}",
        window.text
    );
    assert_eq!(
        window.text.matches('\u{FFFD}').count(),
        1,
        "the boundary introduces no artifact: {:?}",
        window.text
    );
    assert!(window.clipped, "the window is a clipped tail");

    let tail = request_at(&server, 1);
    assert_eq!(
        tail.query_param("cursor").as_deref(),
        Some("4092"),
        "the tail read starts one character before the window"
    );
    assert_eq!(
        tail.query_param("limit").as_deref(),
        Some("4100"),
        "the read covers the window plus the boundary bytes"
    );
}

/// The child-evidence read (#591, issue #464): ONE page of the child session's
/// projected messages, newest assistant first
/// (`type=assistant&order=desc&limit=1`), decoded to the neutral evidence. A
/// terminal step finish together with the message's own completion stamp is
/// terminal evidence, and the read never follows a cursor.
#[tokio::test]
async fn child_evidence_reads_one_page_newest_assistant_first() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_child/message",
        200,
        serde_json::json!({
            "data": [{
                "id": "msg_child",
                "type": "assistant",
                "time": {"created": 1_000, "completed": 2_500},
                "finish": "stop",
            }],
            "cursor": {},
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let evidence = client.child_evidence("ses_child").await.unwrap();
    assert_eq!(
        evidence,
        ChildEvidence::Terminal {
            completed_at: 2_500,
            started_at: None
        },
        "a terminal finish with its completion stamp is the evidence"
    );

    let requests = wired_requests(&server);
    assert_eq!(requests.len(), 1, "one page, never a cursor follow: {requests:?}");
    let request = request_at(&server, 0);
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/api/session/ses_child/message");
    assert_eq!(request.query_param("type").as_deref(), Some("assistant"));
    assert_eq!(request.query_param("order").as_deref(), Some("desc"));
    assert_eq!(request.query_param("limit").as_deref(), Some("1"));
}

/// No evidence is never a guess (#591): a non-terminal finish, a terminal
/// finish the server has not stamped complete yet, and a page with no assistant
/// message each answer [`ChildEvidence::Unfinished`] — the caller keeps the row
/// exactly as the runtime marked it.
#[tokio::test]
async fn child_evidence_keeps_every_inconclusive_read_unfinished() {
    let message = |finish: &str, completed: Option<i64>| {
        let mut body = serde_json::json!({
            "data": [{
                "id": "msg_child",
                "type": "assistant",
                "time": {"created": 1_000},
                "finish": finish,
            }],
            "cursor": {},
        });
        if let Some(completed) = completed {
            body["data"][0]["time"]["completed"] = serde_json::json!(completed);
        }
        body.to_string()
    };

    let still_working = TestHttpServer::start().await;
    still_working.route(
        "GET",
        "/api/session/ses_child/message",
        200,
        message("tool-calls", Some(2_500)),
    );
    still_working.route("GET", "/api/session/ses_child", 200, busy_session("succeeded"));
    assert_eq!(
        v2_wire_client(&still_working)
            .child_evidence("ses_child")
            .await
            .unwrap(),
        ChildEvidence::Unfinished,
        "a pause to run tools is not an ending"
    );

    let unstamped = TestHttpServer::start().await;
    unstamped.route(
        "GET",
        "/api/session/ses_child/message",
        200,
        message("stop", None),
    );
    unstamped.route("GET", "/api/session/ses_child", 200, busy_session("succeeded"));
    assert_eq!(
        v2_wire_client(&unstamped)
            .child_evidence("ses_child")
            .await
            .unwrap(),
        ChildEvidence::Unfinished,
        "a terminal reason without the completion stamp is not conclusive"
    );

    let empty = TestHttpServer::start().await;
    empty.route(
        "GET",
        "/api/session/ses_child/message",
        200,
        serde_json::json!({"data": [], "cursor": {}}).to_string(),
    );
    empty.route("GET", "/api/session/ses_child", 200, busy_session("succeeded"));
    assert_eq!(
        v2_wire_client(&empty).child_evidence("ses_child").await.unwrap(),
        ChildEvidence::Unfinished,
        "no assistant message is no evidence"
    );
}

/// A child session that is idle with a terminal outcome has ended even when
/// its newest assistant message carries no terminal finish (an abrupt
/// failure). This is the read that retires a failed subagent.
fn busy_session(outcome: &str) -> String {
    serde_json::json!({
        "data": {
            "id": "ses_child",
            "outcome": outcome,
            "time": {"created": 1_000, "updated": 3_000, "busy": 2_900, "idle": 2_000}
        }
    })
    .to_string()
}

#[tokio::test]
async fn child_evidence_reads_an_idle_session_outcome_as_terminal() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_child/message",
        200,
        serde_json::json!({"data": [], "cursor": {}}).to_string(),
    );
    server.route(
        "GET",
        "/api/session/ses_child",
        200,
        serde_json::json!({
            "data": {
                "id": "ses_child",
                "outcome": "failed",
                "time": {"created": 1_000, "updated": 3_000, "busy": 2_000, "idle": 3_000}
            }
        })
        .to_string(),
    );
    assert_eq!(
        v2_wire_client(&server).child_evidence("ses_child").await.unwrap(),
        ChildEvidence::Terminal {
            completed_at: 3_000,
            started_at: None
        },
        "an idle session with a terminal outcome is terminal evidence"
    );
}

/// A child session the server no longer knows (404) is the `Gone` evidence —
/// the caller retires the subagent as lost, identity-only. One request, no
/// retry and no error.
#[tokio::test]
async fn child_evidence_maps_a_gone_child_to_gone() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_child/message",
        404,
        r#"{"_tag":"SessionNotFoundError","message":"Session not found: ses_child"}"#,
    );
    let client = v2_wire_client(&server);

    assert_eq!(
        client.child_evidence("ses_child").await.unwrap(),
        ChildEvidence::Gone,
        "a 404 is positive evidence the session is gone"
    );
    assert_eq!(wired_requests(&server).len(), 1);
}

/// A failed child-evidence read is an error, not a verdict: the caller
/// degrades to "no evidence" and the row stays unconfirmed (#591).
#[tokio::test]
async fn child_evidence_surfaces_a_failed_read() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_child/message",
        500,
        r#"{"message":"boom"}"#,
    );
    let client = v2_wire_client(&server);

    let message = opencode_error(client.child_evidence("ses_child").await.unwrap_err());
    assert!(message.contains("child evidence failed"), "unexpected: {message}");
    assert!(message.contains("500"), "unexpected: {message}");
}

/// The admitted-prompt response body (`{data: SessionInbox.User}`); the write
/// path reads only `data.id`.
fn admitted_body(id: &str) -> String {
    serde_json::json!({
        "data": {
            "id": id,
            "sessionID": "ses_1",
            "type": "user",
            "delivery": "steer",
            "time": {"created": 1},
            "payload": {"text": "hi"},
        },
    })
    .to_string()
}

/// The prompt submit is V2's native admit-then-return: one POST durably
/// admits the message (cola's id, text + files, explicit `steer` delivery) and
/// returns immediately — no wait endpoint, no transcript read, no polling. The
/// Turn observes the turn it scheduled from the transcript + run state
/// (ADR-0056).
#[tokio::test]
async fn prompt_admits_the_text_files_and_id_then_returns_without_waiting() {
    let server = TestHttpServer::start().await;
    server.route(
        "POST",
        "/api/session/ses_1/prompt",
        200,
        admitted_body("msg_cola_1"),
    );
    let client = v2_wire_client(&server);

    client
        .prompt(
            "ses_1",
            "hi",
            &[PromptFile {
                mime: "image/png".into(),
                data_base64: "AAAA".into(),
                name: None,
            }],
            &[],
            None,
            None,
            None,
            Some("msg_cola_1"),
        )
        .await
        .unwrap();

    assert_eq!(
        wired_requests(&server).len(),
        1,
        "admit only: the submit must not wait or read the transcript"
    );
    let prompt = request_at(&server, 0);
    assert_eq!(prompt.method, "POST");
    assert_eq!(prompt.path, "/api/session/ses_1/prompt");
    assert_eq!(
        body_json(&prompt),
        serde_json::json!({
            "id": "msg_cola_1",
            "text": "hi",
            "files": [{"uri": "data:image/png;base64,AAAA"}],
            "delivery": "steer",
        }),
        "V2's prompt payload: text + files + the durable id + explicit steer; no model/agent axes"
    );
}

/// A named Prompt Attachment carries its display name in the `files[]` entry,
/// and an image (no name) omits it (ADR-0076's inbound amendment).
#[tokio::test]
async fn prompt_carries_a_named_files_name_and_omits_it_for_an_image() {
    let server = TestHttpServer::start().await;
    server.route(
        "POST",
        "/api/session/ses_1/prompt",
        200,
        admitted_body("msg_cola_1"),
    );
    let client = v2_wire_client(&server);

    client
        .prompt(
            "ses_1",
            "read it",
            &[
                PromptFile {
                    mime: "application/pdf".into(),
                    data_base64: "QUJD".into(),
                    name: Some("P3173R0.pdf".into()),
                },
                PromptFile {
                    mime: "image/png".into(),
                    data_base64: "QUJD".into(),
                    name: None,
                },
            ],
            &[],
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    let body = body_json(&request_at(&server, 0));
    assert_eq!(
        body["files"][0],
        serde_json::json!({
            "uri": "data:application/pdf;base64,QUJD",
            "name": "P3173R0.pdf",
        })
    );
    assert_eq!(
        body["files"][1],
        serde_json::json!({"uri": "data:image/png;base64,QUJD"}),
        "an image has no name"
    );
}

/// A prompt without images carries no `files` key at all (never an empty
/// array), and a prompt without a cola id omits `id` so the server mints one.
#[tokio::test]
async fn prompt_omits_empty_files_and_an_absent_message_id() {
    let server = TestHttpServer::start().await;
    server.route("POST", "/api/session/ses_1/prompt", 200, admitted_body("msg_srv"));
    let client = v2_wire_client(&server);

    client
        .prompt("ses_1", "hi", &[], &[], None, None, None, None)
        .await
        .unwrap();

    assert_eq!(
        body_json(&request_at(&server, 0)),
        serde_json::json!({"text": "hi", "delivery": "steer"}),
        "no files, no id"
    );
}

/// A 404 is the bridge's recreate-the-mapping signal only when its `_tag` says
/// the session is missing: an untagged proxy 404 stays a plain failure.
#[tokio::test]
async fn prompt_maps_only_a_tagged_session_not_found() {
    let tagged = TestHttpServer::start().await;
    tagged.route(
        "POST",
        "/api/session/ses_gone/prompt",
        404,
        r#"{"_tag":"SessionNotFoundError","message":"gone"}"#,
    );
    let client = v2_wire_client(&tagged);
    let error = client
        .prompt("ses_gone", "hi", &[], &[], None, None, None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, BridgeError::SessionNotFound(_)),
        "a tagged 404 is SessionNotFound: {error:?}"
    );

    let untagged = TestHttpServer::start().await;
    untagged.route(
        "POST",
        "/api/session/ses_1/prompt",
        404,
        r#"{"message":"no route"}"#,
    );
    let client = v2_wire_client(&untagged);
    let error = client
        .prompt("ses_1", "hi", &[], &[], None, None, None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(error, BridgeError::OpenCode(_)),
        "an untagged 404 must not trigger the recreate heal: {error:?}"
    );
}

/// Interrupt (`{interrupted:bool}`, false = idle no-op = success) and compact
/// (V2 declares an all-optional payload, so `{}` is sent; the `{data}` body is
/// ignored).
#[tokio::test]
async fn interrupt_accepts_the_idle_no_op_and_compact_sends_an_empty_payload() {
    let server = TestHttpServer::start().await;
    server.route(
        "POST",
        "/api/session/ses_1/interrupt",
        200,
        r#"{"interrupted":false}"#,
    );
    server.route(
        "POST",
        "/api/session/ses_1/compact",
        200,
        r#"{"data":{"id":"msg_c","type":"compaction","delivery":"steer"}}"#,
    );
    server.route(
        "POST",
        "/api/session/ses_gone/interrupt",
        404,
        r#"{"_tag":"SessionNotFoundError","message":"gone"}"#,
    );
    server.route(
        "POST",
        "/api/session/ses_gone/compact",
        404,
        r#"{"_tag":"SessionNotFoundError","message":"gone"}"#,
    );
    server.route(
        "POST",
        "/api/session/ses_proxy/compact",
        404,
        r#"{"message":"proxy has no such route"}"#,
    );
    let client = v2_wire_client(&server);

    client.interrupt("ses_1").await.unwrap();
    let interrupt = request_at(&server, 0);
    assert_eq!(interrupt.method, "POST");
    assert_eq!(interrupt.path, "/api/session/ses_1/interrupt");
    assert_eq!(interrupt.body, "", "interrupt carries no body");

    client.compact("ses_1").await.unwrap();
    let compact = request_at(&server, 1);
    assert_eq!(compact.method, "POST");
    assert_eq!(compact.path, "/api/session/ses_1/compact");
    assert_eq!(
        body_json(&compact),
        serde_json::json!({}),
        "V2's all-optional compact payload still needs a JSON body"
    );

    let error = client.interrupt("ses_gone").await.unwrap_err();
    assert!(matches!(error, BridgeError::SessionNotFound(_)), "{error:?}");
    // Compact gets the same mapping as the other write calls: a tagged 404 is
    // the missing session, an untagged one is not (a raw error_for_status()
    // would leak it as an Http 404, which reads as missing regardless of tag).
    let error = client.compact("ses_gone").await.unwrap_err();
    assert!(
        matches!(error, BridgeError::SessionNotFound(_)),
        "a tagged compact 404 is SessionNotFound: {error:?}"
    );
    let error = client.compact("ses_proxy").await.unwrap_err();
    assert!(
        matches!(error, BridgeError::OpenCode(_)),
        "an untagged compact 404 must not trigger the recreate heal: {error:?}"
    );
}

/// Resume (`POST /api/session/{id}/resume`, 204): the durable write that
/// promotes a queued steer at a new run's start — the second half of the
/// Unreceived card's 重新发起 action (#437). It carries no body, and its
/// failure mapping is the interrupt route's: a tagged 404 is the missing
/// session (the recreate heal), an untagged proxy 404 is a plain error.
#[tokio::test]
async fn resume_posts_the_durable_route_and_maps_failures_like_interrupt() {
    let server = TestHttpServer::start().await;
    server.route("POST", "/api/session/ses_1/resume", 204, "");
    server.route(
        "POST",
        "/api/session/ses_gone/resume",
        404,
        r#"{"_tag":"SessionNotFoundError","message":"gone"}"#,
    );
    server.route(
        "POST",
        "/api/session/ses_proxy/resume",
        404,
        r#"{"message":"proxy has no such route"}"#,
    );
    let client = v2_wire_client(&server);

    client.resume("ses_1").await.unwrap();
    let resume = request_at(&server, 0);
    assert_eq!(resume.method, "POST");
    assert_eq!(resume.path, "/api/session/ses_1/resume");
    assert_eq!(resume.body, "", "resume carries no body");

    let error = client.resume("ses_gone").await.unwrap_err();
    assert!(
        matches!(error, BridgeError::SessionNotFound(_)),
        "a tagged resume 404 is SessionNotFound: {error:?}"
    );
    let error = client.resume("ses_proxy").await.unwrap_err();
    assert!(
        matches!(error, BridgeError::OpenCode(_)),
        "an untagged resume 404 must not trigger the recreate heal: {error:?}"
    );
}

/// Background (`POST /api/session/{id}/background`, 204): moves active
/// blocking foreground shell/subagent work into the background (the idle
/// no-op is 204 too). It carries no body, and non-success maps through the
/// same write failure as interrupt/resume: a server 500 is an Err, and a
/// tagged 404 is the missing session.
#[tokio::test]
async fn background_posts_the_route_and_reports_non_success() {
    let server = TestHttpServer::start().await;
    server.route("POST", "/api/session/ses_1/background", 204, "");
    server.route(
        "POST",
        "/api/session/ses_broken/background",
        500,
        r#"{"message":"boom"}"#,
    );
    server.route(
        "POST",
        "/api/session/ses_gone/background",
        404,
        r#"{"_tag":"SessionNotFoundError","message":"gone"}"#,
    );
    let client = v2_wire_client(&server);

    client.background("ses_1").await.unwrap();
    let background = request_at(&server, 0);
    assert_eq!(background.method, "POST");
    assert_eq!(background.path, "/api/session/ses_1/background");
    assert_eq!(background.body, "", "background carries no body");

    let error = client.background("ses_broken").await.unwrap_err();
    assert!(
        matches!(error, BridgeError::OpenCode(_)),
        "a 500 background write is an error: {error:?}"
    );
    let error = client.background("ses_gone").await.unwrap_err();
    assert!(
        matches!(error, BridgeError::SessionNotFound(_)),
        "a tagged background 404 is SessionNotFound: {error:?}"
    );
}

/// The durable-selection read: `GET /api/session/{id}`'s `{data}` envelope
/// carries the model ref (variant inside it) and the selected agent — the
/// state the effective-model ladder and the footer read.
#[tokio::test]
async fn session_selection_reads_the_model_ref_with_its_variant_and_the_agent() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_1",
        200,
        serde_json::json!({
            "data": {
                "id": "ses_1",
                "agent": "live-agent",
                "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go", "variant": "high"},
                "location": {"directory": "/work/cola"},
                "time": {"created": 1, "updated": 2},
            },
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let selection = client
        .session_selection("ses_1", None)
        .await
        .unwrap()
        .expect("a V2 session has a durable selection");
    let model = selection.model.expect("the model ref survives");
    assert_eq!(model.provider_id, "opencode-go");
    assert_eq!(model.id, "deepseek-v4-flash");
    assert_eq!(model.variant.as_deref(), Some("high"));
    assert_eq!(selection.agent.as_deref(), Some("live-agent"));

    // A selection without a model (a session the create left bare) still
    // reports, so the caller can tell "durable, nothing selected" from V1.
    server.route(
        "GET",
        "/api/session/ses_bare",
        200,
        serde_json::json!({"data": {"id": "ses_bare"}}).to_string(),
    );
    let bare = client.session_selection("ses_bare", None).await.unwrap().unwrap();
    assert!(bare.model.is_none());
    assert!(bare.agent.is_none());

    // V2 spells "no variant" as the literal `"default"` on the session read;
    // the neutral ref must not surface it as a real thinking level.
    server.route(
        "GET",
        "/api/session/ses_default",
        200,
        serde_json::json!({
            "data": {
                "id": "ses_default",
                "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go", "variant": "default"},
            },
        })
        .to_string(),
    );
    let defaulted = client
        .session_selection("ses_default", None)
        .await
        .unwrap()
        .unwrap();
    assert!(
        defaulted.model.expect("a model").variant.is_none(),
        "the reserved `default` spelling is no variant"
    );
}

/// The last-run model read: the adapter asks for the newest assistant message
/// (`type=assistant&order=desc&limit=1`) and decodes its model ref, variant
/// included; a session with no assistant message answers `None`, never an
/// error.
#[tokio::test]
async fn session_last_run_model_reads_the_newest_assistant_ref() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_ran/message",
        200,
        serde_json::json!({
            "data": [{
                "id": "msg_a",
                "type": "assistant",
                "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go", "variant": "high"},
            }],
            "cursor": {},
        })
        .to_string(),
    );
    server.route(
        "GET",
        "/api/session/ses_empty/message",
        200,
        serde_json::json!({"data": [], "cursor": {}}).to_string(),
    );
    server.route(
        "GET",
        "/api/session/ses_defaulted/message",
        200,
        serde_json::json!({
            "data": [{
                "id": "msg_b",
                "type": "assistant",
                "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go", "variant": "default"},
            }],
            "cursor": {},
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let model = client
        .session_last_run_model("ses_ran", Some("/work/cola"))
        .await
        .unwrap()
        .expect("the newest assistant message names a model");
    assert_eq!(model.provider_id, "opencode-go");
    assert_eq!(model.id, "deepseek-v4-flash");
    assert_eq!(model.variant.as_deref(), Some("high"));

    let read = request_at(&server, 0);
    assert_eq!(read.path, "/api/session/ses_ran/message");
    assert_eq!(read.query_param("type").as_deref(), Some("assistant"));
    assert_eq!(read.query_param("order").as_deref(), Some("desc"));
    assert_eq!(read.query_param("limit").as_deref(), Some("1"));

    assert!(
        client
            .session_last_run_model("ses_empty", None)
            .await
            .unwrap()
            .is_none(),
        "no assistant message means no last-run model"
    );

    // The reserved `default` sentinel is unset, not a thinking level
    // (ADR-0020), so the message ref normalizes it exactly like the session
    // read does.
    let defaulted = client
        .session_last_run_model("ses_defaulted", None)
        .await
        .unwrap()
        .expect("the defaulted message names a model");
    assert!(
        defaulted.variant.is_none(),
        "the reserved `default` spelling is no variant"
    );
}

/// The session-scoped switches: V2's `POST /api/session/{id}/model` carries the
/// whole `Model.Ref` (variant inside it) and `/agent` the agent id, both
/// answering 204. A tagged 404 is session-not-found, not a bare proxy 404.
#[tokio::test]
async fn switch_model_and_agent_post_the_durable_selection_and_accept_204() {
    use crate::backend::types::ModelInfo;

    let server = TestHttpServer::start().await;
    server.route("POST", "/api/session/ses_1/model", 204, "");
    server.route("POST", "/api/session/ses_1/agent", 204, "");
    server.route(
        "POST",
        "/api/session/ses_gone/model",
        404,
        serde_json::json!({"_tag": "SessionNotFoundError", "message": "gone"}).to_string(),
    );
    let client = v2_wire_client(&server);

    client
        .switch_session_model(
            "ses_1",
            &ModelInfo {
                id: "deepseek-v4-flash".into(),
                provider_id: "opencode-go".into(),
                variant: Some("high".into()),
            },
        )
        .await
        .unwrap();
    let model = last_request(&server);
    assert_eq!(model.method, "POST");
    assert_eq!(model.path, "/api/session/ses_1/model");
    assert_eq!(
        body_json(&model),
        serde_json::json!({
            "model": {"id": "deepseek-v4-flash", "providerID": "opencode-go", "variant": "high"},
        })
    );

    client.switch_session_agent("ses_1", "live-agent").await.unwrap();
    let agent = last_request(&server);
    assert_eq!(agent.path, "/api/session/ses_1/agent");
    assert_eq!(body_json(&agent), serde_json::json!({"agent": "live-agent"}));

    let error = client
        .switch_session_model(
            "ses_gone",
            &ModelInfo {
                id: "m".into(),
                provider_id: "p".into(),
                variant: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, BridgeError::SessionNotFound(ref id) if id == "ses_gone"),
        "a tagged 404 is the bridge's session-gone taxonomy: {error:?}"
    );
}

/// The agent catalog: `GET /api/agent`'s `{location, data}` envelope. The wire
/// `id` is the selectable identity (what a switch takes); the display `name`
/// is not cola's pick value, so the neutral view carries the id as its name.
#[tokio::test]
async fn list_agents_maps_the_wire_id_to_the_selectable_name() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/agent",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": [
                {
                    "id": "build",
                    "name": "Build",
                    "description": "The default agent.",
                    "mode": "primary",
                    "hidden": false,
                    "permissions": [],
                },
                {
                    "id": "explore",
                    "name": "Explore",
                    "mode": "subagent",
                    "hidden": false,
                    "permissions": [],
                },
            ],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let agents = client.list_agents().await;
    assert_eq!(agents.len(), 2);
    assert_eq!(agents[0].name, "build", "the id is the selectable value");
    assert_eq!(agents[0].description.as_deref(), Some("The default agent."));
    assert_eq!(agents[0].mode.as_deref(), Some("primary"));
    assert_eq!(agents[0].hidden, Some(false));
    assert_eq!(agents[1].name, "explore");
    assert_eq!(agents[1].mode.as_deref(), Some("subagent"));
    assert_eq!(
        crate::backend::types::AgentInfo::default_agent(&agents).as_deref(),
        Some("build"),
        "the server's first primary visible agent is its default"
    );
}

/// The model catalog: `GET /api/model`'s `{location, data}` envelope groups
/// into the picker's `provider → models` view, with each model's declared
/// variants; the same read answers the footer's context-window lookup.
#[tokio::test]
async fn list_models_groups_the_catalog_and_reports_variants_and_context_windows() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/model",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": [
                {
                    "id": "deepseek-v4-flash",
                    "providerID": "opencode-go",
                    "name": "DeepSeek V4 Flash",
                    "variants": [{"id": "low"}, {"id": "high"}],
                    "limit": {"context": 128000, "output": 4096},
                    "status": "active",
                    "enabled": true,
                    "capabilities": {"tools": true, "input": ["text"], "output": ["text"]},
                    "cost": [],
                    "time": {"released": 1},
                },
                {
                    "id": "gpt-4o",
                    "providerID": "opencode-go",
                    "variants": [],
                    "limit": {"context": 200000},
                    "status": "active",
                    "enabled": true,
                    "capabilities": {"tools": true, "input": ["text"], "output": ["text"]},
                    "cost": [],
                    "time": {"released": 2},
                },
                {
                    "id": "other-model",
                    "providerID": "openrouter",
                    "variants": [{"id": "medium"}],
                    "status": "active",
                    "enabled": true,
                    "capabilities": {"tools": true, "input": ["text"], "output": ["text"]},
                    "cost": [],
                    "time": {"released": 3},
                },
            ],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let grouped = client.list_models().await;
    assert_eq!(grouped.len(), 2, "one group per provider");
    assert_eq!(grouped[0].provider, "opencode-go");
    assert_eq!(
        grouped[0]
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["deepseek-v4-flash", "gpt-4o"]
    );
    assert_eq!(grouped[0].models[0].variants, ["low", "high"]);
    assert!(grouped[0].models[1].variants.is_empty());
    assert_eq!(grouped[1].provider, "openrouter");
    assert_eq!(grouped[1].models[0].variants, ["medium"]);

    assert_eq!(
        client
            .model_context_window("opencode-go", "deepseek-v4-flash")
            .await
            .unwrap(),
        Some(128_000)
    );
    assert_eq!(
        client
            .model_context_window("opencode-go", "gpt-4o")
            .await
            .unwrap(),
        Some(200_000)
    );
    // An unknown model, or a server without the route, degrades to None: the
    // footer omits the ratio rather than failing the read.
    assert_eq!(
        client.model_context_window("opencode-go", "nope").await.unwrap(),
        None
    );
    server.route("GET", "/api/model", 500, "boom");
    assert_eq!(
        client
            .model_context_window("opencode-go", "gpt-4o")
            .await
            .unwrap(),
        None
    );
}

/// The location-scoped pending-permission read: `GET /api/permission/request`
/// with V2's deepObject `location[directory]` query, the `{location, data}`
/// envelope, and the renamed request fields (`action`/`resources`/`save`).
#[tokio::test]
async fn list_permissions_reads_the_location_scoped_envelope_and_renamed_fields() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/permission/request",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": [{
                "id": "per_1",
                "sessionID": "ses_1",
                "action": "shell",
                "resources": ["rm -rf *"],
                "save": ["rm *"],
                "metadata": {"command": "rm"},
            }],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let permissions = client.list_permissions(Some("/work/cola")).await.unwrap();

    assert_eq!(permissions.len(), 1);
    assert_eq!(permissions[0].request_id, "per_1");
    assert_eq!(permissions[0].session_id.as_deref(), Some("ses_1"));
    assert_eq!(permissions[0].permission.as_deref(), Some("shell"));
    assert_eq!(permissions[0].patterns, vec!["rm -rf *"]);
    assert_eq!(permissions[0].always, vec!["rm *"]);

    let request = last_request(&server);
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/api/permission/request");
    assert_eq!(
        request.query_param("location[directory]").as_deref(),
        Some("/work/cola"),
        "V2 scopes the list with the deepObject location query: {}",
        request.query
    );
}

/// The session-scoped permission reply: `POST
/// /api/session/{id}/permission/{requestID}/reply` with V2's `decision` body
/// and 204. A 404 (gone) and a 409 (settled) are both the benign "already
/// handled" taxonomy, never a failure card.
#[tokio::test]
async fn reply_permission_posts_the_session_scoped_decision_body() {
    let server = TestHttpServer::start().await;
    server.route("POST", "/api/session/ses_1/permission/per_1/reply", 204, "");
    server.route(
        "POST",
        "/api/session/ses_1/permission/per_gone/reply",
        404,
        serde_json::json!({"_tag": "PermissionNotFoundError", "requestID": "per_gone", "message": "gone"})
            .to_string(),
    );
    server.route(
        "POST",
        "/api/session/ses_1/permission/per_settled/reply",
        409,
        serde_json::json!({"_tag": "ConflictError", "message": "settled"}).to_string(),
    );
    let client = v2_wire_client(&server);

    client
        .reply_permission("ses_1", "per_1", "always", None)
        .await
        .unwrap();

    let request = last_request(&server);
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/session/ses_1/permission/per_1/reply");
    assert_eq!(body_json(&request), serde_json::json!({"decision": "always"}));

    for (id, label) in [("per_gone", "404"), ("per_settled", "409")] {
        let error = client
            .reply_permission("ses_1", id, "once", None)
            .await
            .unwrap_err();
        assert!(
            error.is_not_found(),
            "{label} must read as already handled: {error:?}"
        );
    }
}

#[tokio::test]
async fn cancel_permission_posts_the_fixed_reject_decision() {
    let server = TestHttpServer::start().await;
    server.route("POST", "/api/session/ses_1/permission/per_cancel/reply", 204, "");
    let client = v2_wire_client(&server);

    client
        .cancel_permission("ses_1", "per_cancel", None)
        .await
        .unwrap();

    let request = last_request(&server);
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/session/ses_1/permission/per_cancel/reply");
    assert_eq!(body_json(&request), serde_json::json!({"decision": "reject"}));
}

/// The location-scoped pending-form read: one `GET /api/form` per known
/// directory, never one per session, with V2's typed `Form.Field` union decoded
/// into the neutral fields — keys, kinds, option values vs display labels.
#[tokio::test]
async fn list_questions_decodes_typed_form_fields_from_the_location_list() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/form",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": [{
                "id": "frm_1",
                "sessionID": "ses_1",
                "title": "Questions",
                "fields": [
                    {
                        "key": "q0",
                        "title": "目录",
                        "description": "选哪个目录？",
                        "type": "string",
                        "required": true,
                        "custom": true,
                        "options": [
                            {"value": "/a", "label": "目录 A", "description": "第一个"},
                            {"value": "/b", "label": "目录 B"},
                        ],
                    },
                    {
                        "key": "q1",
                        "title": "水果",
                        "description": "选水果",
                        "type": "multiselect",
                        "options": [{"value": "apple", "label": "苹果"}],
                    },
                    {"key": "q2", "title": "确认", "description": "确定吗", "type": "boolean"},
                    {"key": "q3", "title": "数量", "description": "几个", "type": "integer"},
                    {"key": "q4", "title": "链接", "description": "打开", "type": "external", "url": "https://example.com/x"},
                ],
            }],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let forms = client.list_questions(Some("/work/cola")).await.unwrap();

    assert_eq!(forms.len(), 1);
    let form = &forms[0];
    assert_eq!(form.id, "frm_1");
    assert_eq!(form.session_id, "ses_1");
    assert_eq!(form.title, "Questions");
    let fields = &form.questions;
    assert_eq!(fields.len(), 5);
    assert_eq!(fields[0].key, "q0");
    assert_eq!(fields[0].header, "目录");
    assert_eq!(fields[0].question, "选哪个目录？");
    assert!(fields[0].required);
    assert!(fields[0].custom_allowed());
    assert_eq!(fields[0].kind, crate::backend::types::FormFieldKind::String);
    // The submitted value and the display label are distinct.
    assert_eq!(fields[0].options[0].answer_value(), "/a");
    assert_eq!(fields[0].options[0].label, "目录 A");
    assert_eq!(fields[0].display_values(&["/a".into()]), vec!["目录 A"]);
    assert!(fields[1].is_multi());
    assert_eq!(fields[2].kind, crate::backend::types::FormFieldKind::Boolean);
    assert_eq!(fields[3].kind, crate::backend::types::FormFieldKind::Integer);
    assert_eq!(fields[4].kind, crate::backend::types::FormFieldKind::External);
    assert_eq!(fields[4].url.as_deref(), Some("https://example.com/x"));

    let request = last_request(&server);
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/api/form");
    assert_eq!(
        request.query_param("location[directory]").as_deref(),
        Some("/work/cola")
    );
}

/// Both V2 pending-list reads (permissions and forms) keep their body
/// diagnostics at DEBUG: the request sweep's per-directory latch owns the one
/// WARN for the condition (#421), so a failed list must not add a second.
/// The returned errors stay card-safe and status-only.
#[tokio::test]
async fn pending_list_reads_keep_their_body_diagnostics_at_debug() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/permission/request", 500, r#"{"message":"ENOENT"}"#);
    server.route("GET", "/api/form", 500, r#"{"message":"ENOENT form"}"#);
    let client = v2_wire_client(&server);

    let (results, logs) = capture_logs(async {
        let permission = client.list_permissions(None).await;
        let form = client.list_questions(None).await;
        (permission, form)
    })
    .await;

    let permission = opencode_error(results.0.unwrap_err());
    assert!(
        permission.contains("permission list failed"),
        "unexpected: {permission}"
    );
    assert!(!permission.contains("ENOENT"), "body-free: {permission}");
    let form = opencode_error(results.1.unwrap_err());
    assert!(form.contains("form list failed"), "unexpected: {form}");
    assert!(!form.contains("ENOENT form"), "body-free: {form}");

    let permission = assert_line_level(&logs, "permission list failed", "DEBUG");
    assert!(
        permission.contains("ENOENT"),
        "the DEBUG diagnostic carries the body: {permission}"
    );
    let form = assert_line_level(&logs, "form list failed", "DEBUG");
    assert!(
        form.contains("ENOENT form"),
        "the DEBUG diagnostic carries the body: {form}"
    );
    for needle in ["permission list failed", "form list failed"] {
        assert_eq!(
            level_count(&logs, needle, "WARN"),
            0,
            "the sweep's latch owns the WARN; {needle} must not add one:\n{logs}"
        );
    }
}

/// The session-scoped form reply: `POST /api/session/{id}/form/{formID}/reply`
/// with the keyed `{answer: {key: value}}` object whose values keep the field
/// types (string / array / boolean / number / integer — the integer stays a
/// JSON integer, never `3.0`). A settled form (409) is the same benign
/// "already handled" outcome as a missing one (404).
#[tokio::test]
async fn reply_question_posts_the_keyed_typed_answer_object() {
    use crate::backend::types::{FormAnswer, FormValue};

    let server = TestHttpServer::start().await;
    server.route("POST", "/api/session/ses_1/form/frm_1/reply", 204, "");
    server.route(
        "POST",
        "/api/session/ses_1/form/frm_settled/reply",
        409,
        serde_json::json!({"_tag": "FormAlreadySettledError", "id": "frm_settled", "message": "settled"})
            .to_string(),
    );
    let client = v2_wire_client(&server);

    let answers = vec![
        FormAnswer {
            key: "q0".into(),
            value: Some(FormValue::Text("/a".into())),
        },
        FormAnswer {
            key: "q1".into(),
            value: Some(FormValue::List(vec!["apple".into(), "梨".into()])),
        },
        FormAnswer {
            key: "q2".into(),
            value: Some(FormValue::Bool(true)),
        },
        FormAnswer {
            key: "q3".into(),
            value: Some(FormValue::Number(3.5)),
        },
        FormAnswer {
            key: "q4".into(),
            value: Some(FormValue::Integer(4)),
        },
    ];
    client
        .reply_question("ses_1", "frm_1", &answers, Some("/work/cola"))
        .await
        .unwrap();

    let request = last_request(&server);
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/session/ses_1/form/frm_1/reply");
    let body = body_json(&request);
    assert_eq!(
        body,
        serde_json::json!({"answer": {
            "q0": "/a",
            "q1": ["apple", "梨"],
            "q2": true,
            "q3": 3.5,
            "q4": 4,
        }})
    );
    assert!(
        body["answer"]["q4"].is_i64(),
        "an integer field must reach the wire as a JSON integer: {body}"
    );
    assert!(
        body["answer"]["q3"].is_f64(),
        "a number field keeps its fractional value: {body}"
    );

    let error = client
        .reply_question("ses_1", "frm_settled", &answers, None)
        .await
        .unwrap_err();
    assert!(error.is_not_found(), "a settled form reads as handled: {error:?}");
}

/// Cancelling a V2 form is `DELETE /api/session/{id}/form/{formID}` (there is
/// no reject endpoint); a gone or settled form is the benign NotFound taxonomy.
#[tokio::test]
async fn reject_question_deletes_the_session_scoped_form() {
    let server = TestHttpServer::start().await;
    server.route("DELETE", "/api/session/ses_1/form/frm_1", 204, "");
    server.route(
        "DELETE",
        "/api/session/ses_1/form/frm_gone",
        404,
        serde_json::json!({"_tag": "FormNotFoundError", "id": "frm_gone", "message": "gone"}).to_string(),
    );
    server.route(
        "DELETE",
        "/api/session/ses_1/form/frm_settled",
        409,
        serde_json::json!({"_tag": "FormAlreadySettledError", "id": "frm_settled", "message": "settled"})
            .to_string(),
    );
    let client = v2_wire_client(&server);

    client.reject_question("ses_1", "frm_1", None).await.unwrap();

    let request = last_request(&server);
    assert_eq!(request.method, "DELETE");
    assert_eq!(request.path, "/api/session/ses_1/form/frm_1");
    assert_eq!(request.body, "", "cancel carries no body");

    for id in ["frm_gone", "frm_settled"] {
        let error = client.reject_question("ses_1", id, None).await.unwrap_err();
        assert!(error.is_not_found(), "{id} must read as handled: {error:?}");
    }
}

/// ADR-0103: the V2 decoder maps the `global` sentinel + `mcp-elicitation`
/// metadata to the neutral `Location` owner, carries the asking server and
/// message, and leaves every other form on its Session path — including an
/// unmarked session-less one, which #489 still skips.
#[tokio::test]
async fn list_questions_maps_the_global_elicitation_to_a_location_owner() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/form",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": [
                {
                    "id": "frm_location",
                    "sessionID": "global",
                    "title": "登录",
                    "metadata": {
                        "kind": "mcp-elicitation",
                        "server": "context7",
                        "message": "请先登录 Context7",
                    },
                    "fields": [{"key": "q0", "type": "string", "title": "账号", "required": true}],
                },
                {
                    "id": "frm_unmarked",
                    "sessionID": "global",
                    "title": "Unmarked",
                    "fields": [],
                },
                {
                    "id": "frm_session",
                    "sessionID": "ses_1",
                    "title": "Session-backed",
                    "metadata": {
                        "kind": "mcp-elicitation",
                        "server": "context7",
                        "message": "session owns this",
                    },
                    "fields": [],
                },
            ],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let forms = client.list_questions(Some("/work/cola")).await.unwrap();

    use crate::backend::types::RequestScope;
    let location = forms.iter().find(|form| form.id == "frm_location").unwrap();
    assert_eq!(location.scope, RequestScope::Location);
    assert!(location.is_location());
    assert_eq!(
        location.session_id, "",
        "the wire sentinel must never reach the bridge as a session id"
    );
    assert_eq!(location.server.as_deref(), Some("context7"));
    assert_eq!(location.message.as_deref(), Some("请先登录 Context7"));
    let required = &location.questions[0];
    assert!(required.required);
    assert!(
        !required.allow_empty_required,
        "V2 MCP required strings keep the legacy empty-means-unanswered rule"
    );
    let empty = crate::backend::types::build_form_answers(&location.questions, &[Some(vec![String::new()])]);
    assert_eq!(
        empty[0].value, None,
        "an empty V2 required string remains unanswered"
    );

    let unmarked = forms.iter().find(|form| form.id == "frm_unmarked").unwrap();
    assert_eq!(
        unmarked.scope,
        RequestScope::Session,
        "only a MARKED elicitation takes the location path"
    );
    assert_eq!(
        unmarked.session_id, "global",
        "the unmarked form stays session-less for #489 to skip"
    );

    let session_backed = forms.iter().find(|form| form.id == "frm_session").unwrap();
    assert_eq!(session_backed.scope, RequestScope::Session);
    assert_eq!(session_backed.session_id, "ses_1");
    assert_eq!(session_backed.server.as_deref(), Some("context7"));
    assert_eq!(session_backed.message.as_deref(), Some("session owns this"));
}

/// ADR-0103: a secret-format field can never be collected on a shared card —
/// the whole request is uncollectable with the existing secret-input reason and
/// the field is marked secret.
#[tokio::test]
async fn a_secret_format_field_makes_the_form_uncollectable() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/form",
        200,
        serde_json::json!({
            "data": [{
                "id": "frm_secret",
                "sessionID": "global",
                "title": "Token",
                "metadata": {"kind": "mcp-elicitation", "server": "example"},
                "fields": [{
                    "key": "token",
                    "type": "string",
                    "title": "API token",
                    "format": "password",
                }],
            }],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let forms = client.list_questions(None).await.unwrap();
    let form = &forms[0];
    assert_eq!(
        form.uncollectable,
        Some(crate::backend::types::UncollectableReason::SecretInput)
    );
    assert!(form.questions[0].secret);
}

/// A session-backed form with a secret-format field is uncollectable too: the
/// card is shared whichever owner the form has. The `"secret"` spelling is the
/// second format marker this guard recognises.
#[tokio::test]
async fn a_session_backed_secret_form_is_uncollectable_not_collected() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/form",
        200,
        serde_json::json!({
            "data": [{
                "id": "frm_session_secret",
                "sessionID": "ses_1",
                "title": "Token",
                "fields": [{
                    "key": "token",
                    "type": "string",
                    "title": "API token",
                    "format": "secret",
                }],
            }],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let forms = client.list_questions(None).await.unwrap();
    let form = &forms[0];
    assert_eq!(
        form.uncollectable,
        Some(crate::backend::types::UncollectableReason::SecretInput),
        "a secret field is never collected on a shared card"
    );
    assert!(form.questions[0].secret);
}

/// An ordinary session-backed form (no secret field) keeps the ordinary
/// Question path: the secret refusal does not widen to every form.
#[tokio::test]
async fn an_ordinary_session_backed_form_keeps_the_ordinary_question_shape() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/form",
        200,
        serde_json::json!({
            "data": [{
                "id": "frm_session_plain",
                "sessionID": "ses_1",
                "title": "Questions",
                "fields": [{
                    "key": "choice",
                    "type": "string",
                    "title": "Pick",
                    "options": [{"value": "a", "label": "A"}],
                }],
            }],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let forms = client.list_questions(None).await.unwrap();
    let form = &forms[0];
    assert_eq!(
        form.uncollectable, None,
        "a session-backed form without secrets is unchanged"
    );
    assert!(!form.questions[0].secret);
}

/// ADR-0103's reply-error split: a session-backed form keeps 404/409 as
/// handled, while a Location Form maps only 409 to handled and treats 404 as a
/// retryable refusal (never `NotFound`).
#[tokio::test]
async fn location_form_reply_splits_404_from_409_by_owner() {
    use crate::backend::types::{FormAnswer, FormValue};

    let server = TestHttpServer::start().await;
    server.route("POST", "/api/session/global/form/frm_1/reply", 204, "");
    server.route(
        "POST",
        "/api/session/global/form/frm_wrong/reply",
        404,
        serde_json::json!({"_tag": "FormNotFoundError", "id": "frm_wrong", "message": "wrong location"})
            .to_string(),
    );
    server.route(
        "POST",
        "/api/session/global/form/frm_settled/reply",
        409,
        serde_json::json!({"_tag": "FormAlreadySettledError", "id": "frm_settled", "message": "settled"})
            .to_string(),
    );
    let client = v2_wire_client(&server);
    let answers = vec![FormAnswer {
        key: "q0".into(),
        value: Some(FormValue::Text("value".into())),
    }];

    client
        .reply_location_form("frm_1", &answers, Some("/work/cola"))
        .await
        .unwrap();
    let request = last_request(&server);
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/session/global/form/frm_1/reply");
    assert_eq!(
        request.query_param("location[directory]").as_deref(),
        Some("/work/cola"),
        "the reply must carry the directory whose list produced the form"
    );

    let wrong = client
        .reply_location_form("frm_wrong", &answers, Some("/work/cola"))
        .await
        .unwrap_err();
    assert!(
        !wrong.is_not_found(),
        "a Location Form's 404 is always retryable: {wrong:?}"
    );

    let settled = client
        .reply_location_form("frm_settled", &answers, Some("/work/cola"))
        .await
        .unwrap_err();
    assert!(
        settled.is_not_found(),
        "a Location Form's 409 is the benign handled path: {settled:?}"
    );

    // The session-backed mapping is unchanged: both statuses stay handled.
    server.route(
        "POST",
        "/api/session/ses_1/form/frm_gone/reply",
        404,
        serde_json::json!({"_tag": "FormNotFoundError", "id": "frm_gone"}).to_string(),
    );
    let gone = client
        .reply_question("ses_1", "frm_gone", &answers, None)
        .await
        .unwrap_err();
    assert!(
        gone.is_not_found(),
        "a session-backed form keeps 404 as handled: {gone:?}"
    );
}

/// The Location Form cancel routes through the same `global` session route and
/// the owning directory, with the 404/409 split of a reply.
#[tokio::test]
async fn reject_location_form_deletes_the_global_route_with_the_directory() {
    let server = TestHttpServer::start().await;
    server.route("DELETE", "/api/session/global/form/frm_1", 204, "");
    server.route(
        "DELETE",
        "/api/session/global/form/frm_gone",
        404,
        serde_json::json!({"_tag": "FormNotFoundError", "id": "frm_gone"}).to_string(),
    );
    server.route(
        "DELETE",
        "/api/session/global/form/frm_settled",
        409,
        serde_json::json!({"_tag": "FormAlreadySettledError", "id": "frm_settled"}).to_string(),
    );
    let client = v2_wire_client(&server);

    client
        .reject_location_form("frm_1", Some("/work/cola"))
        .await
        .unwrap();
    let request = last_request(&server);
    assert_eq!(request.method, "DELETE");
    assert_eq!(request.path, "/api/session/global/form/frm_1");
    assert_eq!(
        request.query_param("location[directory]").as_deref(),
        Some("/work/cola")
    );
    assert_eq!(request.body, "", "cancel carries no body");

    let gone = client
        .reject_location_form("frm_gone", Some("/work/cola"))
        .await
        .unwrap_err();
    assert!(!gone.is_not_found(), "a Location Form 404 is retryable: {gone:?}");
    let settled = client
        .reject_location_form("frm_settled", Some("/work/cola"))
        .await
        .unwrap_err();
    assert!(
        settled.is_not_found(),
        "a Location Form 409 is handled: {settled:?}"
    );
}

/// `/mcp`'s status read (`GET /api/mcp`): the location-scoped envelope decodes
/// every wire state, keeps `needs_auth` distinguishable from `failed`, and an
/// unknown future tag is never mistaken for connected.
#[tokio::test]
async fn mcp_server_statuses_decode_the_location_scoped_statuses() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/mcp",
        200,
        serde_json::json!({
            "location": {"directory": "/work/cola"},
            "data": [
                {"name": "codegraph", "status": {"status": "connected"}},
                {"name": "context7", "status": {"status": "needs_auth", "error": "no credential"}},
                {"name": "broken", "status": {"status": "failed", "error": "spawn failed"}},
                {"name": "future", "status": {"status": "hibernating"}},
            ],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let statuses = client
        .mcp_server_statuses(Some("/work/cola"))
        .await
        .unwrap()
        .expect("V2 serves the MCP pull surface");

    assert_eq!(statuses.len(), 4);
    assert_eq!(statuses[0].name, "codegraph");
    assert_eq!(statuses[0].state, McpServerState::Connected);
    assert!(statuses[1].needs_auth(), "needs_auth stays its own state");
    assert_eq!(statuses[1].error.as_deref(), Some("no credential"));
    assert_eq!(statuses[2].state, McpServerState::Failed);
    assert_eq!(statuses[2].error.as_deref(), Some("spawn failed"));
    assert_eq!(statuses[3].state, McpServerState::Unknown);
    let request = last_request(&server);
    assert_eq!(
        request.query_param("location[directory]").as_deref(),
        Some("/work/cola"),
        "the status read is scoped by the current directory"
    );
}

/// A Turn's file diff (`GET /api/session/{id}/diff`): every query axis the
/// caller set rides the URL, and the `{data: FileDiff.Info[]}` envelope decodes
/// into the neutral model — the wire's `file` becomes `path`, while the counts
/// and status stay verbatim.
#[tokio::test]
async fn session_diff_encodes_the_query_and_decodes_the_files() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_1/diff",
        200,
        serde_json::json!({
            "data": [
                {
                    "file": "src/main.rs",
                    "patch": "@@ -1,2 +1,3 @@\n a\n+b\n c\n",
                    "additions": 1,
                    "deletions": 0,
                    "status": "modified",
                },
                {
                    "file": "src/new.rs",
                    "patch": "@@ -0,0 +1,2 @@\n+x\n+y\n",
                    "additions": 2,
                    "deletions": 0,
                    "status": "added",
                },
            ],
        })
        .to_string(),
    );
    let client = v2_wire_client(&server);

    let diff = client
        .session_diff("ses_1", Some("msg_user"), Some("msg_to"), Some(3))
        .await
        .unwrap()
        .expect("V2 serves the session diff read");
    assert_eq!(
        diff,
        TurnDiff(vec![
            TurnDiffFile {
                path: "src/main.rs".into(),
                patch: "@@ -1,2 +1,3 @@\n a\n+b\n c\n".into(),
                additions: 1,
                deletions: 0,
                status: "modified".into(),
            },
            TurnDiffFile {
                path: "src/new.rs".into(),
                patch: "@@ -0,0 +1,2 @@\n+x\n+y\n".into(),
                additions: 2,
                deletions: 0,
                status: "added".into(),
            },
        ])
    );

    let request = last_request(&server);
    assert_eq!(request.method, "GET");
    assert_eq!(request.path, "/api/session/ses_1/diff");
    assert_eq!(request.query_param("from").as_deref(), Some("msg_user"));
    assert_eq!(request.query_param("to").as_deref(), Some("msg_to"));
    assert_eq!(request.query_param("context").as_deref(), Some("3"));
}

/// An unset query axis is omitted, not sent empty: the server's defaults then
/// apply (`from` defaults to the latest user message's turn).
#[tokio::test]
async fn session_diff_omits_an_unset_query_axis() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/diff", 200, r#"{"data":[]}"#);
    let client = v2_wire_client(&server);

    client.session_diff("ses_1", None, None, None).await.unwrap();

    let request = last_request(&server);
    assert_eq!(request.path, "/api/session/ses_1/diff");
    assert_eq!(request.query, "", "unset axes must not reach the query");
}

/// An empty `data: []` is a successful read of a turn with no file changes —
/// an empty diff, never an error.
#[tokio::test]
async fn session_diff_decodes_an_empty_data_array_as_an_empty_diff() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/diff", 200, r#"{"data":[]}"#);
    let client = v2_wire_client(&server);

    let diff = client
        .session_diff("ses_1", Some("msg_user"), None, Some(3))
        .await
        .unwrap()
        .expect("V2 serves the session diff read");

    assert_eq!(diff, TurnDiff(Vec::new()));
}

/// A rejected read (a missing session, a message that is not a user message,
/// a location change that invalidates the turn range) is the shared readable
/// error mapping, naming the read and its status.
#[tokio::test]
async fn session_diff_surfaces_a_failed_read() {
    let server = TestHttpServer::start().await;
    server.route(
        "GET",
        "/api/session/ses_1/diff",
        409,
        r#"{"_tag":"InvalidTurnRangeError","message":"from is not a user message"}"#,
    );
    let client = v2_wire_client(&server);

    let message = opencode_error(
        client
            .session_diff("ses_1", Some("msg_assistant"), None, Some(3))
            .await
            .unwrap_err(),
    );
    assert!(message.contains("session diff failed"), "unexpected: {message}");
    assert!(message.contains("409"), "unexpected: {message}");
}

/// `FileDiff.Info` requires all five fields, so an incomplete entry is a decode
/// error naming what is missing — never an empty/zero value that would present
/// a misleading diff (spec #797, ticket #799).
#[tokio::test]
async fn session_diff_rejects_an_entry_missing_a_required_field() {
    for field in ["file", "patch", "additions", "deletions", "status"] {
        let server = TestHttpServer::start().await;
        let mut entry = serde_json::json!({
            "file": "src/main.rs",
            "patch": "@@ -1 +1 @@\n-a\n+b\n",
            "additions": 1,
            "deletions": 1,
            "status": "modified",
        });
        entry
            .as_object_mut()
            .expect("the entry is a JSON object")
            .remove(field);
        server.route(
            "GET",
            "/api/session/ses_1/diff",
            200,
            serde_json::json!({"data": [entry]}).to_string(),
        );

        let message = opencode_error(
            v2_wire_client(&server)
                .session_diff("ses_1", Some("msg_user"), None, Some(3))
                .await
                .unwrap_err(),
        );
        assert!(
            message.contains("session diff parse") && message.contains(field),
            "a missing `{field}` must fail the decode: {message}"
        );
    }
}

/// ADR-0118: the transcript read also reads the running job list — one request,
/// running-only and descendant-inclusive — and appends its jobs after the
/// transcript-derived rows. A successful read whose list no longer reports a
/// job retires it, and a Wake naming one retires it in the same read even while
/// the list still reports it.
#[tokio::test]
async fn transcript_appends_running_jobs_and_retires_them_on_later_reads() {
    let server = TestHttpServer::start().await;
    server.route_sequence(
        "GET",
        "/api/session/ses_1/message",
        vec![
            MockResponse::json(r#"{"data":[]}"#),
            MockResponse::json(r#"{"data":[]}"#),
            MockResponse::json(
                serde_json::json!({
                    "data": [{
                        "id": "msg_wake",
                        "type": "synthetic",
                        "text": "wake",
                        "time": {"created": 5000},
                        "metadata": {"source": "codemode", "jobID": "job_img"},
                    }]
                })
                .to_string(),
            ),
        ],
    );
    serve_job_script(
        &server,
        vec![
            (200, vec![], running_jobs_body()),
            (200, vec![], r#"{"data":[]}"#.to_string()),
            (200, vec![], running_jobs_body()),
        ],
    );
    let client = v2_wire_client(&server);

    let first = client.transcript("ses_1").await.unwrap();
    assert_eq!(
        job_task_ids(&first),
        ["job_img", "job_vid", "job_cc"],
        "job rows append sorted by time.started"
    );
    assert_eq!(first.background_tasks[0].started_at, Some(1000));
    assert_eq!(
        first
            .background_tasks
            .iter()
            .map(|task| task.tool.name.as_str())
            .collect::<Vec<_>>(),
        ["image", "video", "codemode"],
        "the job's own kind is the row's type word"
    );

    let job_request = wired_requests(&server)
        .into_iter()
        .find(|request| request.path == "/api/experimental/job")
        .expect("the transcript read pays the job read");
    assert_eq!(
        job_request.query_param("sessionID").as_deref(),
        Some("ses_1"),
        "the read is the session's own"
    );
    assert_eq!(
        job_request.query_param("status").as_deref(),
        Some("running"),
        "the list is read running-only"
    );
    assert_eq!(
        job_request.query_param("descendants").as_deref(),
        Some("true"),
        "a Child Job rides the same read"
    );

    let second = client.transcript("ses_1").await.unwrap();
    assert!(
        second.background_tasks.is_empty(),
        "a successful list that no longer reports them retires the rows: {:#?}",
        second.background_tasks
    );
    let anchor = crate::backend::TurnAnchor {
        message_id: crate::backend::MessageId::new("msg_u1"),
        created_ms: 1_000,
    };
    assert_eq!(
        second.settle_with(Some(&anchor), true),
        crate::backend::TurnSettle::Complete,
        "a successful list without the job ends the wait"
    );
    assert!(
        second.unconfirmed_tasks.is_empty(),
        "the retired job row leaves no ⚠️ marker: {:?}",
        second.unconfirmed_tasks
    );

    let third = client.transcript("ses_1").await.unwrap();
    assert_eq!(
        job_task_ids(&third),
        ["job_vid", "job_cc"],
        "the Wake retires job_img even though the list still reports it"
    );
}

/// A failed job read never fails the transcript: it re-attaches the last
/// successful rows unchanged, and a later success corroborates them. The
/// re-attached rows still hold the Turn — no `⚠️` marker, no settle — so a
/// transient list failure can neither end nor wedge a live job (ticket #1223).
#[tokio::test]
async fn a_failed_job_read_keeps_the_last_rows_and_still_returns_ok() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/message", 200, r#"{"data":[]}"#);
    serve_job_script(
        &server,
        vec![
            (200, vec![], running_jobs_body()),
            (500, vec![], r#"{"message":"boom"}"#.to_string()),
        ],
    );
    let client = v2_wire_client(&server);

    let first = client.transcript("ses_1").await.unwrap();
    assert_eq!(job_task_ids(&first), ["job_img", "job_vid", "job_cc"]);

    let second = client
        .transcript("ses_1")
        .await
        .expect("a failed job read must never fail the transcript read");
    assert_eq!(
        second.background_tasks, first.background_tasks,
        "the last successful rows come back unchanged and unmarked"
    );
    assert!(
        second.busy_sessions.is_empty(),
        "a failed job read proves no liveness: the busy set is dropped, so \
         the row's cleanup exit is available: {:?}",
        second.busy_sessions
    );
    let anchor = crate::backend::TurnAnchor {
        message_id: crate::backend::MessageId::new("msg_u1"),
        created_ms: 1_000,
    };
    assert_eq!(
        second.settle_with(Some(&anchor), true),
        crate::backend::TurnSettle::Waiting,
        "the re-attached job rows still hold the Turn"
    );
    assert!(
        second.unconfirmed_tasks.is_empty(),
        "a failed job read never marks a live job: {:?}",
        second.unconfirmed_tasks
    );
}

/// A 200 whose body is valid JSON but not the `{data: Job.Info[]}` envelope is
/// a FAILED read, not an empty list: a gateway answering `{"error":…}` with
/// 200 must not clear live rows. The transcript stays `Ok`, the last rows come
/// back, and the cache survives for the next failure.
#[tokio::test]
async fn a_200_non_envelope_job_body_keeps_the_last_rows() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/message", 200, r#"{"data":[]}"#);
    serve_job_script(
        &server,
        vec![
            (200, vec![], running_jobs_body()),
            (200, vec![], r#"{"error":"gateway"}"#.to_string()),
            (200, vec![], r#"{"data":{}}"#.to_string()),
        ],
    );
    let client = v2_wire_client(&server);

    let first = client.transcript("ses_1").await.unwrap();
    assert_eq!(job_task_ids(&first), ["job_img", "job_vid", "job_cc"]);

    let gateway = client
        .transcript("ses_1")
        .await
        .expect("a non-envelope 200 must never fail the transcript read");
    assert_eq!(
        gateway.background_tasks, first.background_tasks,
        "a gateway error object is a failed read: the rows stand"
    );

    let malformed = client.transcript("ses_1").await.unwrap();
    assert_eq!(
        malformed.background_tasks, first.background_tasks,
        "a `data` that is not an array is the same failed read, and the cache survived it"
    );
}

/// A job deduped against a tool-part task must still enter the failed-read
/// cache (ADR-0118): the tool-part marker never flips, so the launch part can
/// leave a later read (compaction, the ascending page cap) and the job list is
/// then the run's only representation. Read 1 has the launch plus the matching
/// running job (one row, the job deduped); read 2 has no launch and a failed
/// job read — the cached job row must re-attach, so the run stays live and
/// `settle_with` keeps the Turn `Waiting`.
#[tokio::test]
async fn a_job_deduped_against_a_tool_part_survives_a_failed_read() {
    let server = TestHttpServer::start().await;
    server.route_sequence(
        "GET",
        "/api/session/ses_1/message",
        vec![
            MockResponse::json(
                serde_json::json!({
                    "data": [{
                        "id": "msg_a1",
                        "type": "assistant",
                        "time": {"created": 900, "completed": 950},
                        "content": [{
                            "type": "tool",
                            "id": "call_shell",
                            "name": "shell",
                            "state": {
                                "status": "completed",
                                "input": {"command": "npm run build", "background": true},
                                "content": [{"type": "text", "text": "Command moved to the background"}],
                                "metadata": {"status": "running", "truncated": false, "shellID": "sh_job"},
                            },
                            "time": {"created": 900, "completed": 940},
                        }],
                        "finish": "stop",
                    }]
                })
                .to_string(),
            ),
            MockResponse::json(r#"{"data":[]}"#),
        ],
    );
    serve_job_script(
        &server,
        vec![
            (
                200,
                vec![],
                serde_json::json!({
                    "data": [{
                        "id": "sh_job", "kind": "shell", "sessionID": "ses_1",
                        "status": "running", "time": {"started": 1000},
                        "shellID": "sh_job", "command": "npm run build",
                    }]
                })
                .to_string(),
            ),
            (500, vec![], r#"{"message":"boom"}"#.to_string()),
        ],
    );
    let client = v2_wire_client(&server);

    let launched = client.transcript("ses_1").await.unwrap();
    assert_eq!(
        launched.background_tasks.len(),
        1,
        "the tool-part derivation wins: {:#?}",
        launched.background_tasks
    );
    assert_eq!(launched.background_tasks[0].tool.call_id, "call_shell");
    assert_eq!(
        launched.background_tasks[0].job_id.as_deref(),
        Some("sh_job"),
        "the deduped job adds no row, but associates its id with the tool task"
    );
    assert!(
        !launched.background_tasks[0].is_job_sourced(),
        "the associated row is still the tool-part task for the lifecycle"
    );

    // The launch part left the read (the read is now head-less); the job list
    // fails. The run must stay live from the cached job task.
    let orphaned = client
        .transcript("ses_1")
        .await
        .expect("a failed job read must never fail the transcript");
    assert_eq!(
        orphaned.background_tasks.len(),
        1,
        "the cached job row re-attaches: {:#?}",
        orphaned.background_tasks
    );
    let row = &orphaned.background_tasks[0];
    assert_eq!(
        row.job_id.as_deref(),
        Some("sh_job"),
        "the job task is the row now, not the departed launch"
    );
    assert_eq!(row.tool.name, "shell");
    assert_eq!(row.shell_id.as_deref(), Some("sh_job"));
    assert_eq!(row.started_at, Some(1000));

    let anchor = crate::backend::TurnAnchor {
        message_id: crate::backend::MessageId::new("msg_user"),
        created_ms: 800,
    };
    assert_eq!(
        orphaned.settle_with(Some(&anchor), true),
        crate::backend::TurnSettle::Waiting,
        "a live job row keeps the Turn waiting"
    );
}

/// Overlapping transcript reads finish out of order in production (the render
/// loops and Session Sync share the strategy). A cache verdict applies by
/// JOB-REQUEST order, not completion: an older job request that saw a running
/// job must never overwrite a newer request's empty list (spec #1220 AC3 — the
/// row disappears on the first successful read whose list no longer reports it
/// running). The stale read returns the NEWER verdict too — its own retired row
/// is never re-rendered — and a later failed read re-attaches nothing.
#[tokio::test]
async fn a_stale_successful_read_never_overwrites_a_newer_job_verdict() {
    use std::time::Duration;
    use tokio::sync::Notify;

    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/message", 200, r#"{"data":[]}"#);
    let served = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    {
        let served = Arc::clone(&served);
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        server.route_async_dynamic("GET", "/api/experimental/job", move |_| {
            let index = served.fetch_add(1, Ordering::SeqCst);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            async move {
                match index {
                    // The older read: report a running job, held open until
                    // the newer read has recorded its verdict.
                    0 => {
                        entered.notify_one();
                        release.notified().await;
                        DynamicResponse::new(200, "application/json", running_jobs_body())
                    }
                    // The newer read: the list no longer reports the job.
                    1 => DynamicResponse::new(200, "application/json", r#"{"data":[]}"#),
                    // The follow-up read after both: a failing list, so only
                    // the cache decides whether the job comes back.
                    _ => DynamicResponse::new(500, "application/json", r#"{"message":"boom"}"#),
                }
            }
        });
    }
    let client = v2_wire_client(&server);

    let older = tokio::spawn({
        let client = client.clone();
        async move { client.transcript("ses_1").await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("the older read reaches the job list");
    assert_eq!(served.load(Ordering::SeqCst), 1);

    // The newer read starts after the older one and finishes first.
    let newer = client.transcript("ses_1").await.expect("the newer read succeeds");
    assert!(
        newer.background_tasks.is_empty(),
        "the newer list reports no running job: {:#?}",
        newer.background_tasks
    );

    release.notify_one();
    let older = tokio::time::timeout(Duration::from_secs(5), older)
        .await
        .expect("the released older read completes")
        .expect("the spawned read task")
        .expect("the older read succeeds");
    assert!(
        older.background_tasks.is_empty(),
        "the stale read returns the newer verdict, not its own retired row: {:#?}",
        older.background_tasks
    );

    // The failed read is newer than both: it must re-attach nothing, because
    // the newer empty verdict owns the cache.
    let after = client
        .transcript("ses_1")
        .await
        .expect("the failed job read never fails the transcript");
    assert!(
        after.background_tasks.is_empty(),
        "the older success must not resurrect the retired job: {:#?}",
        after.background_tasks
    );
}

/// A verdict's truth-time is its JOB-LIST request, not its transcript entry:
/// with message-page duration inversion a later-started read can issue its job
/// request first. Here A enters first but is held on its message page; B starts
/// later, issues its job request first and sees the job running; A's job
/// request then sees it gone. A's empty verdict is the newer observation and
/// must own the cache, so a following failed read re-attaches nothing.
#[tokio::test]
async fn job_verdicts_are_ordered_by_job_request_not_read_entry() {
    use std::time::Duration;
    use tokio::sync::Notify;

    let server = TestHttpServer::start().await;
    let message_served = Arc::new(AtomicUsize::new(0));
    let message_entered = Arc::new(Notify::new());
    let release_message = Arc::new(Notify::new());
    {
        let served = Arc::clone(&message_served);
        let entered = Arc::clone(&message_entered);
        let release = Arc::clone(&release_message);
        server.route_async_dynamic("GET", "/api/session/ses_1/message", move |_| {
            let index = served.fetch_add(1, Ordering::SeqCst);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            async move {
                if index == 0 {
                    entered.notify_one();
                    release.notified().await;
                }
                DynamicResponse::new(200, "application/json", r#"{"data":[]}"#)
            }
        });
    }
    let job_served = Arc::new(AtomicUsize::new(0));
    {
        let served = Arc::clone(&job_served);
        server.route_dynamic("GET", "/api/experimental/job", move |_| {
            match served.fetch_add(1, Ordering::SeqCst) {
                // B's job request: the job is still running.
                0 => DynamicResponse::new(200, "application/json", running_jobs_body()),
                // A's later job request: the job is gone.
                1 => DynamicResponse::new(200, "application/json", r#"{"data":[]}"#),
                // The follow-up read: a failed list, so only the cache decides.
                _ => DynamicResponse::new(500, "application/json", r#"{"message":"boom"}"#),
            }
        });
    }
    let client = v2_wire_client(&server);

    let slow = tokio::spawn({
        let client = client.clone();
        async move { client.transcript("ses_1").await }
    });
    tokio::time::timeout(Duration::from_secs(5), message_entered.notified())
        .await
        .expect("the slow read reaches its message page");

    // The later-started read reaches its job request first.
    let earlier_job = client
        .transcript("ses_1")
        .await
        .expect("the later-started read succeeds");
    assert_eq!(
        job_task_ids(&earlier_job),
        ["job_img", "job_vid", "job_cc"],
        "the first job request sees the job running"
    );

    release_message.notify_one();
    let slow = tokio::time::timeout(Duration::from_secs(5), slow)
        .await
        .expect("the released slow read completes")
        .expect("the spawned read task")
        .expect("the slow read succeeds");
    assert!(
        slow.background_tasks.is_empty(),
        "the later job request sees the job gone: {:#?}",
        slow.background_tasks
    );

    let after = client
        .transcript("ses_1")
        .await
        .expect("the failed job read never fails the transcript");
    assert!(
        after.background_tasks.is_empty(),
        "the newer JOB REQUEST's verdict owns the cache: {:#?}",
        after.background_tasks
    );
}

/// A 404 or 405 is the server's "no job surface": the read carries no job rows
/// and blocks nothing, even after rows were seen — and it clears the cache, so
/// a later failure invents nothing.
#[tokio::test]
async fn a_404_or_405_means_no_job_surface_and_drops_the_last_rows() {
    for status in [404_u16, 405] {
        let server = TestHttpServer::start().await;
        server.route("GET", "/api/session/ses_1/message", 200, r#"{"data":[]}"#);
        serve_job_script(
            &server,
            vec![
                (200, vec![], running_jobs_body()),
                (status, vec![], r#"{"message":"no job surface"}"#.to_string()),
                (500, vec![], r#"{"message":"boom"}"#.to_string()),
            ],
        );
        let client = v2_wire_client(&server);

        assert_eq!(
            client.transcript("ses_1").await.unwrap().background_tasks.len(),
            3
        );
        let gone = client.transcript("ses_1").await.unwrap();
        assert!(
            gone.background_tasks.is_empty(),
            "HTTP {status} means no job surface: {:#?}",
            gone.background_tasks
        );
        let anchor = crate::backend::TurnAnchor {
            message_id: crate::backend::MessageId::new("msg_u1"),
            created_ms: 1_000,
        };
        assert_eq!(
            gone.settle_with(Some(&anchor), true),
            crate::backend::TurnSettle::Complete,
            "HTTP {status} blocks nothing"
        );
        assert!(
            gone.unconfirmed_tasks.is_empty(),
            "HTTP {status} marks nothing: {:?}",
            gone.unconfirmed_tasks
        );
        let later = client.transcript("ses_1").await.unwrap();
        assert!(
            later.background_tasks.is_empty(),
            "HTTP {status} cleared the cache, so a later failure invents nothing: {:#?}",
            later.background_tasks
        );
    }
}

/// A transport error on the job request is the same failure arm as a 5xx: the
/// transcript read returns Ok and keeps the last rows. The fake server answers
/// a redirect to a closed port, so the message page succeeds and the job
/// request fails below HTTP.
#[tokio::test]
async fn a_transport_error_on_the_job_read_keeps_the_last_rows() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/message", 200, r#"{"data":[]}"#);
    serve_job_script(
        &server,
        vec![
            (200, vec![], running_jobs_body()),
            (302, vec![("location", "http://127.0.0.1:1/")], String::new()),
        ],
    );
    let client = v2_wire_client(&server);

    let first = client.transcript("ses_1").await.unwrap();
    let second = client
        .transcript("ses_1")
        .await
        .expect("a transport failure on the job read must never fail the transcript");
    assert_eq!(
        second.background_tasks, first.background_tasks,
        "the last successful job rows stand"
    );
}

/// A job request that never answers must time out into the failure arm — cache
/// re-attach, transcript `Ok` — rather than hang the transcript read until the
/// bridge's own per-read bound cancels the whole future and skips the
/// re-attach. The delayed answer would retire the rows if it were waited out,
/// so a passing run proves the timeout fired first.
#[tokio::test(start_paused = true)]
async fn a_stalled_job_request_times_out_into_the_failure_arm() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/message", 200, r#"{"data":[]}"#);
    let served = Arc::new(AtomicUsize::new(0));
    {
        let served = Arc::clone(&served);
        server.route_async_dynamic("GET", "/api/experimental/job", move |_| {
            let index = served.fetch_add(1, Ordering::SeqCst);
            async move {
                if index == 0 {
                    return DynamicResponse::new(200, "application/json", running_jobs_body());
                }
                // Far past the job request's own total budget. If the client
                // waits it out, this empty list retires the rows and the
                // assertion below fails.
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                DynamicResponse::new(200, "application/json", r#"{"data":[]}"#)
            }
        });
    }
    let client = v2_wire_client(&server);

    let first = client.transcript("ses_1").await.unwrap();
    assert_eq!(job_task_ids(&first), ["job_img", "job_vid", "job_cc"]);

    let stalled = client
        .transcript("ses_1")
        .await
        .expect("a stalled job request must never fail the transcript");
    assert_eq!(
        stalled.background_tasks, first.background_tasks,
        "the timeout took the failure arm and re-attached the last rows"
    );
}

/// A later list that still contains a cached job but carries a malformed
/// required field is NOT evidence that the job ended: it must take the failed
/// read's arm, keep the cached rows, and leave the Turn waiting.
#[tokio::test]
async fn a_malformed_job_entry_keeps_the_last_rows_and_the_turn_waiting() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/message", 200, r#"{"data":[]}"#);
    serve_job_script(
        &server,
        vec![
            (200, vec![], running_jobs_body()),
            (
                200,
                vec![],
                serde_json::json!({
                    "data": [{
                        // A cached job with a non-string id: undecodable, so
                        // the read cannot say the job ended.
                        "id": 42, "kind": "image", "sessionID": "ses_1",
                        "status": "running", "time": {"started": 1000},
                        "path": "/tmp/cover.png", "model": "img-model",
                    }]
                })
                .to_string(),
            ),
        ],
    );
    let client = v2_wire_client(&server);

    let first = client.transcript("ses_1").await.unwrap();
    assert_eq!(job_task_ids(&first).len(), 3, "the running jobs are cached");

    let malformed = client
        .transcript("ses_1")
        .await
        .expect("a malformed job entry must never fail the transcript");
    assert_eq!(
        malformed.background_tasks, first.background_tasks,
        "the cached rows stand: the read gave no valid evidence the job ended"
    );
    let anchor = crate::backend::TurnAnchor {
        message_id: crate::backend::MessageId::new("msg_user"),
        created_ms: 800,
    };
    assert_eq!(
        malformed.settle_with(Some(&anchor), true),
        crate::backend::TurnSettle::Waiting,
        "the Turn must not settle on an incomplete job read"
    );
}

/// The cache is per session: another session's failed read has no rows of its
/// own, so it must not borrow the first session's.
#[tokio::test]
async fn the_job_cache_is_per_session() {
    let server = TestHttpServer::start().await;
    server.route("GET", "/api/session/ses_1/message", 200, r#"{"data":[]}"#);
    server.route("GET", "/api/session/ses_2/message", 200, r#"{"data":[]}"#);
    serve_job_script(
        &server,
        vec![
            (200, vec![], running_jobs_body()),
            (500, vec![], r#"{"message":"boom"}"#.to_string()),
        ],
    );
    let client = v2_wire_client(&server);

    assert_eq!(job_task_ids(&client.transcript("ses_1").await.unwrap()).len(), 3);
    let other = client.transcript("ses_2").await.unwrap();
    assert!(
        other.background_tasks.is_empty(),
        "the cache is per V2Strategy attachment and per session: {:#?}",
        other.background_tasks
    );
}

/// The failure arm renders the NEWEST verdict, never the rows it could have
/// cloned: a stale transcript row is replaced by the current cache. This is
/// the state the old three-acquisition arm handed back when a newer read
/// recorded an empty list between its clone and its transcript write. A unit
/// test rather than a fake-server sequence: the failure arm has no await, so
/// no deterministic interleaving can hold a read mid-arm without an artificial
/// seam — the assertion targets exactly the row that arm used to leave behind.
#[test]
fn a_failed_read_renders_the_newest_verdict_and_never_a_stale_row() {
    let strategy = super::V2Strategy::with_epoch(Arc::new(std::sync::atomic::AtomicU64::new(0)));
    // A newer job request already recorded "nothing running".
    strategy.remember_job_rows("ses_1", 5, Vec::new(), Default::default());
    // The older read is about to return a job row it cloned before the newer
    // verdict landed.
    let stale = crate::backend::BackgroundTask {
        tool: crate::backend::ToolIdentity {
            name: "codemode".into(),
            call_id: "job_1".into(),
        },
        job_id: Some("job_1".into()),
        job_sourced: true,
        started_at: Some(1_000),
        ..Default::default()
    };
    let mut transcript =
        crate::backend::SessionTranscript::new(vec![]).with_background_tasks(vec![stale.clone()]);

    strategy.sync_failed_job_rows(&mut transcript, "ses_1", 3);

    assert!(
        transcript.background_tasks.is_empty(),
        "the stale clone must be replaced by the newer (empty) verdict: {:#?}",
        transcript.background_tasks
    );
    assert!(
        cached_rows(&strategy, "ses_1").is_empty(),
        "and the newer verdict's sequence is untouched"
    );

    // The same rule with newer rows: the stale row is replaced, not joined.
    let newer = crate::backend::BackgroundTask {
        tool: crate::backend::ToolIdentity {
            name: "image".into(),
            call_id: "job_2".into(),
        },
        job_id: Some("job_2".into()),
        job_sourced: true,
        started_at: Some(2_000),
        ..Default::default()
    };
    strategy.remember_job_rows("ses_1", 7, vec![newer.clone()], Default::default());
    let mut transcript = crate::backend::SessionTranscript::new(vec![]).with_background_tasks(vec![stale]);
    strategy.sync_failed_job_rows(&mut transcript, "ses_1", 6);
    assert_eq!(
        transcript.background_tasks,
        vec![newer],
        "the current cache is what renders, not the stale clone"
    );
}

/// The success arm's sync reads the cache and mutates the transcript under ONE
/// lock, so a newer verdict can never slip between the read and the attach: a
/// stale transcript row is replaced by the current cache, never joined by it.
/// The gated ordering test pins this end to end; this pins the render step.
#[test]
fn a_successful_read_sync_renders_the_current_cache_not_a_stale_row() {
    let strategy = super::V2Strategy::with_epoch(Arc::new(std::sync::atomic::AtomicU64::new(0)));
    let newer = crate::backend::BackgroundTask {
        tool: crate::backend::ToolIdentity {
            name: "image".into(),
            call_id: "job_2".into(),
        },
        job_id: Some("job_2".into()),
        job_sourced: true,
        started_at: Some(2_000),
        ..Default::default()
    };
    strategy.remember_job_rows("ses_1", 5, vec![newer.clone()], Default::default());
    let stale = crate::backend::BackgroundTask {
        tool: crate::backend::ToolIdentity {
            name: "codemode".into(),
            call_id: "job_1".into(),
        },
        job_id: Some("job_1".into()),
        job_sourced: true,
        started_at: Some(1_000),
        ..Default::default()
    };
    let mut transcript = crate::backend::SessionTranscript::new(vec![]).with_background_tasks(vec![stale]);

    strategy.sync_job_rows(&mut transcript, "ses_1");

    assert_eq!(
        transcript.background_tasks,
        vec![newer],
        "the current cache renders; the stale row is dropped, not joined"
    );
}

/// The failed-read render shares the merge's association/retire step
/// (ADR-0118): a cached job row, this read's freshly decoded launch part and a
/// Wake naming only the job id leave no live row — and the cache holds no job
/// row for it, so a later failed read invents none.
#[tokio::test]
async fn a_failed_read_retires_the_cached_job_its_wake_names() {
    let server = TestHttpServer::start().await;
    server.route_sequence(
        "GET",
        "/api/session/ses_1/message",
        vec![
            MockResponse::json(r#"{"data":[]}"#),
            MockResponse::json(
                serde_json::json!({
                    "data": [
                        {
                            "id": "msg_a",
                            "type": "assistant",
                            "time": {"created": 900, "completed": 950},
                            "content": [{
                                "type": "tool",
                                "id": "call_shell",
                                "name": "shell",
                                "state": {
                                    "status": "completed",
                                    "input": {"command": "sleep 2", "background": true},
                                    "content": [{"type": "text", "text": "Command moved to the background"}],
                                    "metadata": {"status": "running", "truncated": false, "shellID": "sh1"},
                                },
                                "time": {"created": 900, "completed": 940},
                            }],
                            "finish": "stop",
                        },
                        {
                            "id": "msg_w",
                            "type": "synthetic",
                            "text": "wake",
                            "time": {"created": 5000},
                            "metadata": {"source": "shell", "jobID": "job1"},
                        }
                    ]
                })
                .to_string(),
            ),
            MockResponse::json(r#"{"data":[]}"#),
        ],
    );
    serve_job_script(
        &server,
        vec![
            (
                200,
                vec![],
                serde_json::json!({
                    "data": [{
                        "id": "job1", "kind": "shell", "sessionID": "ses_1",
                        "status": "running", "time": {"started": 1000},
                        "shellID": "sh1", "command": "sleep 2",
                    }]
                })
                .to_string(),
            ),
            (500, vec![], r#"{"message":"boom"}"#.to_string()),
        ],
    );
    let client = v2_wire_client(&server);

    let first = client.transcript("ses_1").await.unwrap();
    assert_eq!(job_task_ids(&first), ["job1"], "the running job is cached");

    // The launch part is back and the list fails; the Wake names the job only.
    let failed = client
        .transcript("ses_1")
        .await
        .expect("a failed job read never fails the transcript");
    assert!(
        failed.background_tasks.is_empty(),
        "the Wake removes the cached job's matched tool task: {:#?}",
        failed.background_tasks
    );

    // The cache holds no row for the retired job either.
    let later = client.transcript("ses_1").await.unwrap();
    assert!(
        later.background_tasks.is_empty(),
        "a later failed read invents no row: {:#?}",
        later.background_tasks
    );
}
