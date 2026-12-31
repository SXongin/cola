//! ACP `usage_update` wire, Backend conformance and session-state tests
//! (ADR-0147 decision 6, ticket #1595): context tokens, reported window and
//! optional cost, with malformed/missing-cost tolerance and no cross-session
//! leakage or summation.

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::acp::session::{AcpSessionStore, StopReason};
use crate::backend::types::{CreateSessionInput, Location, SessionStatus};
use crate::backend::{
    AttachOutcome, Backend, MessageRole, SessionTranscript, TokenCost, TokenUsage, UsageMode,
};

use super::agent::{FakeAcpAgent, config_with_args, update};
use super::{ensure, wait_until};

fn usage_update(used: i64, size: i64, cost: Option<Value>) -> Value {
    let mut value = json!({
        "sessionUpdate": "usage_update",
        "used": used,
        "size": size,
    });
    if let Some(cost) = cost {
        value["cost"] = cost;
    }
    value
}

fn prompt_args(updates: &[Value]) -> Vec<String> {
    let mut args = Vec::new();
    for value in updates {
        args.push("--prompt-update".to_string());
        args.push(update(value.clone()));
    }
    args
}

async fn create_session(client: &AcpClient, directory: &str) -> String {
    client
        .create_session(&CreateSessionInput {
            id: None,
            agent: None,
            model: None,
            location: Some(Location {
                directory: directory.to_string(),
            }),
            origin: crate::config::ThreadOrigin::Unknown,
            origin_thread: None,
        })
        .await
        .expect("create_session")
        .id
}

async fn prompt(client: &AcpClient, session_id: &str, message_id: &str) {
    client
        .prompt(
            session_id,
            "do the work",
            &[],
            &[],
            None,
            None,
            None,
            Some(message_id),
        )
        .await
        .expect("prompt");
}

async fn wait_idle(client: &AcpClient, session_id: &str) {
    wait_until("session idle", || async {
        (client.session_status(session_id, None).await.ok().flatten() == Some(SessionStatus::Idle))
            .then_some(())
    })
    .await;
}

fn assistant_tokens(transcript: &SessionTranscript) -> Option<&TokenUsage> {
    transcript
        .messages
        .iter()
        .rev()
        .find(|message| message.role == MessageRole::Assistant)
        .and_then(|message| message.tokens.as_ref())
}

async fn run_updates(updates: &[Value]) -> (FakeAcpAgent, AcpClient, String, SessionTranscript) {
    let fake = FakeAcpAgent::new();
    let args = prompt_args(updates);
    let client = AcpClient::new(config_with_args(&fake, &args));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    prompt(&client, &session_id, "msg_anchor").await;
    wait_idle(&client, &session_id).await;
    let transcript = client.transcript(&session_id).await.expect("transcript");
    (fake, client, session_id, transcript)
}

fn ready_session(store: &AcpSessionStore, wire: &str, now_ms: i64) -> String {
    let id = store
        .insert(wire.to_string(), "/work".to_string(), 1, now_ms)
        .expect("insert session");
    let message_id = format!("msg_{wire}");
    let (turn, _cancel_rx) = store
        .begin_prompt(&id, 1, &message_id, "hi")
        .expect("begin prompt");
    store.complete_prompt(&id, 1, turn, StopReason::EndTurn);
    id
}

fn apply_store_update(store: &AcpSessionStore, wire: &str, update: Value) {
    store.apply_update(1, &json!({ "sessionId": wire, "update": update }));
}

fn store_tokens(store: &AcpSessionStore, session_id: &str) -> Option<TokenUsage> {
    let transcript = store.transcript_with_terminal(session_id, &|_| None)?;
    assistant_tokens(&transcript).cloned()
}

#[tokio::test]
async fn usage_update_maps_used_size_and_cost() {
    let updates = [usage_update(
        42_000,
        200_000,
        Some(json!({ "amount": 0.0123, "currency": "USD" })),
    )];
    let (_, _, _, transcript) = run_updates(&updates).await;

    let tokens = assistant_tokens(&transcript).expect("assistant carries the usage snapshot");
    assert_eq!(tokens.context_used(), 42_000);
    assert_eq!(tokens.total, 42_000);
    assert_eq!(tokens.context_window, Some(200_000));
    assert_eq!(
        tokens.cost,
        Some(TokenCost {
            amount: 0.0123,
            currency: "USD".to_string(),
        })
    );
}

#[tokio::test]
async fn model_context_window_never_reports_an_unresolved_session_window() {
    let updates = [usage_update(42_000, 200_000, None)];
    let (_, client, _, _) = run_updates(&updates).await;

    assert_eq!(
        client
            .model_context_window("acp", "acp")
            .await
            .expect("context window read"),
        None,
        "ACP has no model identity; a Session's size must not leak through the model-keyed read"
    );
}

#[tokio::test]
async fn usage_update_without_cost_maps_context_usage_only() {
    let updates = [usage_update(12_345, 128_000, None)];
    let (_, _, _, transcript) = run_updates(&updates).await;

    let tokens = assistant_tokens(&transcript).expect("assistant carries the usage snapshot");
    assert_eq!(tokens.context_used(), 12_345);
    assert_eq!(tokens.context_window, Some(128_000));
    assert_eq!(tokens.cost, None, "an absent cost is omitted, never zero-filled");
}

#[tokio::test]
async fn usage_update_with_non_usd_cost_keeps_the_reported_unit() {
    let updates = [usage_update(
        300,
        20_000,
        Some(json!({ "amount": 12.5, "currency": "credits" })),
    )];
    let (_, _, _, transcript) = run_updates(&updates).await;

    let tokens = assistant_tokens(&transcript).expect("usage lands");
    assert_eq!(
        tokens.cost,
        Some(TokenCost {
            amount: 12.5,
            currency: "credits".to_string(),
        })
    );
}

#[tokio::test]
async fn every_usage_update_replaces_context_and_cost() {
    let updates = [
        usage_update(100, 1_000, Some(json!({ "amount": 0.5, "currency": "USD" }))),
        usage_update(250, 2_000, Some(json!({ "amount": 0.75, "currency": "USD" }))),
    ];
    let (_, _, _, transcript) = run_updates(&updates).await;

    let tokens = assistant_tokens(&transcript).expect("assistant carries the latest snapshot");
    assert_eq!(
        tokens.context_used(),
        250,
        "the latest update replaces, never sums"
    );
    assert_eq!(tokens.context_window, Some(2_000));
    assert_eq!(
        tokens.cost,
        Some(TokenCost {
            amount: 0.75,
            currency: "USD".to_string(),
        }),
        "cost is the latest snapshot, never the sum"
    );
}

#[tokio::test]
async fn usage_update_with_zero_used_replaces_a_positive_snapshot() {
    let updates = [
        usage_update(50_000, 100_000, Some(json!({ "amount": 1.0, "currency": "USD" }))),
        usage_update(0, 200_000, Some(json!({ "amount": 2.0, "currency": "USD" }))),
    ];
    let (_, _, _, transcript) = run_updates(&updates).await;

    let tokens = assistant_tokens(&transcript).expect("latest zero snapshot lands");
    assert_eq!(tokens.context_used(), 0, "zero replaces the stale numerator");
    assert_eq!(tokens.context_window, Some(200_000));
    assert_eq!(
        tokens.cost,
        Some(TokenCost {
            amount: 2.0,
            currency: "USD".to_string(),
        })
    );
}

#[tokio::test]
async fn usage_update_with_zero_used_zero_size_and_no_cost_replaces_positive_snapshot() {
    let updates = [usage_update(50_000, 100_000, None), usage_update(0, 0, None)];
    let (_, _, _, transcript) = run_updates(&updates).await;

    let tokens = assistant_tokens(&transcript).expect("latest zero snapshot lands");
    assert_eq!(tokens.context_used(), 0, "zero replaces the positive numerator");
    assert_eq!(tokens.context_window, None, "size 0 reports no window");
    assert_eq!(tokens.cost, None);
    assert!(tokens.reported, "the snapshot is explicitly reported");
}

#[tokio::test]
async fn usage_update_with_malformed_cost_keeps_usage_and_omits_cost() {
    let updates = [usage_update(
        500,
        4_096,
        Some(json!({ "amount": "not-a-number", "currency": "USD" })),
    )];
    let (_, _, _, transcript) = run_updates(&updates).await;

    let tokens = assistant_tokens(&transcript).expect("usage still lands");
    assert_eq!(tokens.context_used(), 500);
    assert_eq!(tokens.context_window, Some(4_096));
    assert_eq!(tokens.cost, None, "a malformed cost is omitted");
}

#[test]
fn malformed_cost_variants_are_omitted_without_dropping_usage() {
    let store = AcpSessionStore::new();
    let id = ready_session(&store, "wire", 1);
    apply_store_update(
        &store,
        "wire",
        usage_update(10, 100, Some(json!({ "amount": 1.25, "currency": "USD" }))),
    );
    assert_eq!(
        store_tokens(&store, &id).expect("initial usage").cost,
        Some(TokenCost {
            amount: 1.25,
            currency: "USD".to_string(),
        })
    );

    let malformed_costs = [
        json!(null),
        json!({ "amount": "1.0", "currency": "USD" }),
        json!({ "amount": 1.0 }),
        json!({ "amount": 1.0, "currency": "" }),
        json!({ "amount": 1.0, "currency": "  " }),
        json!({ "amount": 1.0, "currency": "USD\nX" }),
        json!({ "amount": -1.0, "currency": "USD" }),
        json!({ "currency": "USD" }),
        json!("USD"),
        json!([1.0, "USD"]),
    ];
    for (index, cost) in malformed_costs.into_iter().enumerate() {
        let used = 20 + index as i64;
        apply_store_update(&store, "wire", usage_update(used, 1_000, Some(cost)));
        let tokens = store_tokens(&store, &id).expect("usage still updates");
        assert_eq!(tokens.context_used(), used, "usage applies with malformed cost");
        assert_eq!(tokens.context_window, Some(1_000));
        assert_eq!(tokens.cost, None, "malformed cost is omitted");
    }
}

#[tokio::test]
async fn usage_update_accepts_i64_max_and_ignores_unrepresentable_counts() {
    let max_plus_one = 9_223_372_036_854_775_808u64;
    let updates = [
        usage_update(i64::MAX, i64::MAX, None),
        json!({
            "sessionUpdate": "usage_update",
            "used": max_plus_one,
            "size": 1_000
        }),
    ];
    let (_, _, _, transcript) = run_updates(&updates).await;

    let tokens = assistant_tokens(&transcript).expect("i64::MAX snapshot lands");
    assert_eq!(tokens.context_used(), i64::MAX);
    assert_eq!(tokens.context_window, Some(i64::MAX));
}

#[test]
fn malformed_usage_variants_are_ignored_without_replacing_previous_usage() {
    let store = AcpSessionStore::new();
    let id = ready_session(&store, "wire", 1);
    apply_store_update(
        &store,
        "wire",
        usage_update(300, 2_000, Some(json!({ "amount": 12.5, "currency": "credits" }))),
    );

    for malformed in [
        json!({ "sessionUpdate": "usage_update", "used": 400 }),
        json!({ "sessionUpdate": "usage_update", "size": 5_000 }),
        json!({ "sessionUpdate": "usage_update", "used": -1, "size": 5_000 }),
        json!({ "sessionUpdate": "usage_update", "used": 400, "size": -1 }),
        json!({ "sessionUpdate": "usage_update", "used": "400", "size": 5_000 }),
        json!({ "sessionUpdate": "usage_update", "used": 400, "size": 5_000.5 }),
        json!({ "sessionUpdate": "usage_update", "used": 400.5, "size": 5_000 }),
        json!({
            "sessionUpdate": "usage_update",
            "used": 9_223_372_036_854_775_808u64,
            "size": 5_000
        }),
        json!({
            "sessionUpdate": "usage_update",
            "used": 400,
            "size": 9_223_372_036_854_775_808u64
        }),
        json!({
            "sessionUpdate": "usage_update",
            "used": 9_223_372_036_854_775_808.0_f64,
            "size": 5_000
        }),
        json!({
            "sessionUpdate": "usage_update",
            "used": 400,
            "size": 9_223_372_036_854_775_808.0_f64
        }),
        json!({
            "sessionUpdate": "usage_update",
            "used": 9_223_372_036_854_775_808u64,
            "size": 9_223_372_036_854_775_808u64
        }),
    ] {
        apply_store_update(&store, "wire", malformed);
        let tokens = store_tokens(&store, &id).expect("previous usage is kept");
        assert_eq!(
            tokens.context_used(),
            300,
            "a malformed update never replaces state"
        );
        assert_eq!(tokens.context_window, Some(2_000));
        assert_eq!(
            tokens.cost,
            Some(TokenCost {
                amount: 12.5,
                currency: "credits".to_string(),
            })
        );
    }
}

#[test]
fn sessions_keep_their_own_reported_context_window() {
    let store = AcpSessionStore::new();
    let first = ready_session(&store, "first-wire", 1);
    let second = ready_session(&store, "second-wire", 2);
    apply_store_update(&store, "first-wire", usage_update(100, 100_000, None));
    apply_store_update(&store, "second-wire", usage_update(200, 200_000, None));

    assert_eq!(
        store_tokens(&store, &first).unwrap().context_window,
        Some(100_000)
    );
    assert_eq!(
        store_tokens(&store, &second).unwrap().context_window,
        Some(200_000)
    );

    apply_store_update(&store, "second-wire", usage_update(250, 300_000, None));
    assert_eq!(
        store_tokens(&store, &first).unwrap().context_window,
        Some(100_000),
        "a later Session update never leaks into another Session"
    );
    assert_eq!(
        store_tokens(&store, &second).unwrap().context_window,
        Some(300_000)
    );
}

#[test]
fn child_session_usage_never_sums_into_the_ancestor_session() {
    let store = AcpSessionStore::new();
    let parent = ready_session(&store, "parent-wire", 1);
    let child = ready_session(&store, "child-wire", 2);
    apply_store_update(
        &store,
        "parent-wire",
        usage_update(100, 1_000, Some(json!({ "amount": 1.0, "currency": "USD" }))),
    );
    apply_store_update(
        &store,
        "child-wire",
        usage_update(300, 2_000, Some(json!({ "amount": 2.5, "currency": "USD" }))),
    );

    let parent_tokens = store_tokens(&store, &parent).expect("parent usage");
    assert_eq!(parent_tokens.context_used(), 100);
    assert_eq!(
        parent_tokens.cost,
        Some(TokenCost {
            amount: 1.0,
            currency: "USD".to_string(),
        }),
        "a child's cost is never added to the ancestor"
    );
    let child_tokens = store_tokens(&store, &child).expect("child usage");
    assert_eq!(child_tokens.context_used(), 300);
    assert_eq!(
        child_tokens.cost,
        Some(TokenCost {
            amount: 2.5,
            currency: "USD".to_string(),
        })
    );

    apply_store_update(
        &store,
        "child-wire",
        usage_update(350, 2_000, Some(json!({ "amount": 3.0, "currency": "USD" }))),
    );
    assert_eq!(store_tokens(&store, &parent).unwrap().cost.unwrap().amount, 1.0);
    assert_eq!(store_tokens(&store, &child).unwrap().cost.unwrap().amount, 3.0);
}

#[test]
fn idle_usage_update_creates_no_phantom_assistant_message() {
    let store = AcpSessionStore::new();
    let id = store
        .insert("wire".to_string(), "/work".to_string(), 1, 1)
        .expect("insert session");
    apply_store_update(&store, "wire", usage_update(50, 1_000, None));

    let transcript = store
        .transcript_with_terminal(&id, &|_| None)
        .expect("transcript");
    assert!(
        transcript.messages.is_empty(),
        "an idle Session usage_update must not invent an assistant message: {:?}",
        transcript.messages
    );
}

#[tokio::test]
async fn attached_capability_read_keeps_cumulative_usage() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(client.capabilities().usage, UsageMode::Cumulative);
}
