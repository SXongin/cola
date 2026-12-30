//! ACP `usage_update` wire, Backend conformance and session-state tests
//! (ADR-0147 decision 6, ticket #1595): context tokens, reported window and
//! optional cost, with malformed/missing-cost tolerance and no cross-session
//! summation.

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::acp::session::AcpSessionStore;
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

#[tokio::test]
async fn usage_update_maps_used_size_and_cost_and_declares_cumulative_usage() {
    let updates = [usage_update(
        42_000,
        200_000,
        Some(json!({ "amount": 0.0123, "currency": "USD" })),
    )];
    let (fake, client, _, transcript) = run_updates(&updates).await;

    assert_eq!(client.capabilities().usage, UsageMode::Cumulative);
    assert_eq!(fake.starts().len(), 1, "one shared agent process");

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
    assert_eq!(
        client
            .model_context_window("acp", "acp")
            .await
            .expect("context window read"),
        Some(200_000),
        "the reported usage_update.size feeds the context-window read"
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
async fn every_usage_update_replaces_context_and_cost() {
    let updates = [
        usage_update(100, 1_000, Some(json!({ "amount": 0.5, "currency": "USD" }))),
        usage_update(250, 2_000, Some(json!({ "amount": 0.75, "currency": "USD" }))),
    ];
    let (_, client, _, transcript) = run_updates(&updates).await;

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
    assert_eq!(
        client
            .model_context_window("acp", "acp")
            .await
            .expect("context window read"),
        Some(2_000)
    );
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

fn store_tokens(store: &AcpSessionStore, session_id: &str) -> Option<TokenUsage> {
    let transcript = store.transcript_with_terminal(session_id, &|_| None)?;
    assistant_tokens(&transcript).cloned()
}

#[test]
fn store_usage_update_tolerates_malformed_usage_and_cost_variants() {
    let store = AcpSessionStore::new();
    let id = store
        .insert("wire".to_string(), "/work".to_string(), 1, 1)
        .expect("insert session");
    let apply = |update: Value| {
        store.apply_update(1, &json!({ "sessionId": "wire", "update": update }));
    };

    apply(usage_update(
        10,
        100,
        Some(json!({ "amount": 1.25, "currency": "USD" })),
    ));
    let initial = store_tokens(&store, &id).expect("initial usage");
    assert_eq!(initial.context_used(), 10);
    assert_eq!(initial.context_window, Some(100));
    assert_eq!(
        initial.cost,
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
        apply(usage_update(used, 1_000, Some(cost)));
        let tokens = store_tokens(&store, &id).expect("usage still updates");
        assert_eq!(tokens.context_used(), used, "usage applies with malformed cost");
        assert_eq!(tokens.context_window, Some(1_000));
        assert_eq!(tokens.cost, None, "malformed cost is omitted");
    }

    let non_usd = TokenCost {
        amount: 12.5,
        currency: "credits".to_string(),
    };
    apply(usage_update(
        300,
        2_000,
        Some(json!({ "amount": non_usd.amount, "currency": non_usd.currency })),
    ));
    let tokens = store_tokens(&store, &id).expect("non-USD usage");
    assert_eq!(tokens.cost, Some(non_usd));

    for malformed in [
        json!({ "sessionUpdate": "usage_update", "used": 400 }),
        json!({ "sessionUpdate": "usage_update", "size": 5_000 }),
        json!({ "sessionUpdate": "usage_update", "used": -1, "size": 5_000 }),
        json!({ "sessionUpdate": "usage_update", "used": 400, "size": -1 }),
        json!({ "sessionUpdate": "usage_update", "used": "400", "size": 5_000 }),
        json!({ "sessionUpdate": "usage_update", "used": 400, "size": 5_000.5 }),
        json!({ "sessionUpdate": "usage_update", "used": 400.5, "size": 5_000 }),
    ] {
        apply(malformed);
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
fn child_session_usage_never_sums_into_the_ancestor_session() {
    let store = AcpSessionStore::new();
    let parent = store
        .insert("parent-wire".to_string(), "/work".to_string(), 1, 1)
        .expect("parent");
    let child = store
        .insert("child-wire".to_string(), "/work".to_string(), 1, 2)
        .expect("child");
    let apply = |wire: &str, update: Value| {
        store.apply_update(1, &json!({ "sessionId": wire, "update": update }));
    };

    apply(
        "parent-wire",
        usage_update(100, 1_000, Some(json!({ "amount": 1.0, "currency": "USD" }))),
    );
    apply(
        "child-wire",
        usage_update(300, 2_000, Some(json!({ "amount": 2.5, "currency": "USD" }))),
    );
    let parent_tokens = store_tokens(&store, &parent).expect("parent usage");
    assert_eq!(parent_tokens.context_used(), 100);
    assert_eq!(parent_tokens.context_window, Some(1_000));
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

    apply(
        "child-wire",
        usage_update(350, 2_000, Some(json!({ "amount": 3.0, "currency": "USD" }))),
    );
    assert_eq!(store_tokens(&store, &parent).unwrap().cost.unwrap().amount, 1.0);
    assert_eq!(store_tokens(&store, &child).unwrap().cost.unwrap().amount, 3.0);
}

#[tokio::test]
async fn attached_capability_read_keeps_cumulative_usage() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    assert_eq!(ensure(&client, true, false).await, AttachOutcome::Attached);
    assert_eq!(client.capabilities().usage, UsageMode::Cumulative);
}
