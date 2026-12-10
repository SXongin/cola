//! Gone Directory cleanup (#864): marking a dead row, refusing a dead pick,
//! the confirmation card's exact record set, confirm/cancel, the bounded
//! write, the pending topic cover, and the #450 prompt-path drop.
//!
//! The feature's tests turn the test-only gate on and use real temp
//! directories; every other fixture keeps its abstract `/work` paths. Retiring
//! that gate is #1341.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::bridge::test_support::*;
use crate::config::{ConversationKind, ThreadKey};
use crate::feishu::card::CardState;

fn key() -> ThreadKey {
    ThreadKey::new("chat_1".into(), "chat_1".into())
}

/// A live directory and a removed one, plus an app with the Gone Directory
/// gate on and the removed directory's session mapped. `release_calls` is the
/// backend's mirror teardown record.
struct GoneFixture {
    _root: tempfile::TempDir,
    app: Arc<App>,
    platform: Arc<RecordingPlatform>,
    release_calls: Arc<tokio::sync::Mutex<Vec<String>>>,
    live: String,
    gone: String,
}

async fn fixture() -> GoneFixture {
    let root = tempfile::tempdir().unwrap();
    let live = root.path().join("live");
    std::fs::create_dir_all(&live).unwrap();
    let gone = root.path().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let cfg = test_config(&root.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_live",
        "在线会话",
        &live.to_string_lossy(),
        100,
    )]);
    let release_calls = backend.release_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    app.sessions.lock().await.check_gone_directories = true;
    GoneFixture {
        _root: root,
        app,
        platform,
        release_calls,
        live: live.to_string_lossy().to_string(),
        gone: gone.to_string_lossy().to_string(),
    }
}

/// The first button carrying `op` anywhere in `value`.
fn button_with_op<'a>(value: &'a Value, op: &str) -> Option<&'a Value> {
    if value.get("tag").and_then(|tag| tag.as_str()) == Some("button")
        && value.pointer("/value/op").and_then(|op| op.as_str()) == Some(op)
    {
        return Some(value);
    }
    match value {
        Value::Object(map) => map.values().find_map(|child| button_with_op(child, op)),
        Value::Array(items) => items.iter().find_map(|child| button_with_op(child, op)),
        _ => None,
    }
}

fn button_value(card: &Value, op: &str) -> Value {
    button_with_op(card, op)
        .and_then(|button| button.get("value"))
        .cloned()
        .unwrap_or_else(|| panic!("card carries an op={op} button: {card}"))
}

/// Every button anywhere in `value`, in walk order.
fn all_buttons(value: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    fn walk<'a>(value: &'a Value, out: &mut Vec<&'a Value>) {
        if value.get("tag").and_then(|tag| tag.as_str()) == Some("button") {
            out.push(value);
        }
        match value {
            Value::Object(map) => {
                for child in map.values() {
                    walk(child, out);
                }
            }
            Value::Array(items) => {
                for child in items {
                    walk(child, out);
                }
            }
            _ => {}
        }
    }
    walk(value, &mut out);
    out
}

/// Open the cleanup's confirmation card through the Recent Directories card's
/// `clean` op.
async fn open_confirmation(fixture: &GoneFixture) -> Value {
    let result = fixture
        .app
        .host_action(json!({
            "action": "dir",
            "op": "clean",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        }))
        .await
        .expect("clean op answers");
    result.card.expect("the confirmation card")
}

/// The number of gone directories the confirmation showed (the confirm click
/// recomputes the set itself, so the payload carries only this count).
fn expected_dirs(card: &Value) -> u64 {
    button_value(card, "clean_confirm")["expected_dirs"]
        .as_u64()
        .expect("the payload carries the expected count")
}

/// `/dir` renders the dead row marked and the cleanup entry.
#[tokio::test]
async fn dir_card_marks_a_gone_row_and_offers_the_cleanup() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;

    send_command(&fixture.app, "/dir", "msg_dir").await;

    let cards = fixture.platform.replied_cards().await;
    let card = cards
        .iter()
        .rev()
        .find(|card| card_text(card).contains("最近目录"))
        .expect("the Recent Directories card");
    let text = card_text(card);
    assert!(
        text.contains(&fixture.gone) && text.contains("目录已不存在"),
        "the dead row is marked: {text}"
    );
    assert!(
        !text.contains(&format!("`{}`\n_(目录已不存在)_", fixture.live)),
        "a live directory is not marked: {text}"
    );
    assert!(text.contains("清理失效目录"), "the cleanup entry: {text}");
}

/// A live directory with no stored record gets no cleanup entry.
#[tokio::test]
async fn dir_card_hides_the_cleanup_without_a_dead_store_record() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_live", &fixture.live).await;

    send_command(&fixture.app, "/dir", "msg_dir").await;

    let cards = fixture.platform.replied_cards().await;
    let text = card_text(cards.last().expect("the Recent Directories card"));
    assert!(!text.contains("目录已不存在"), "nothing is dead: {text}");
    assert!(!text.contains("清理失效目录"), "no cleanup entry: {text}");
}

/// Picking a marked row re-stats and answers the #450 ending; no Pending is
/// declared.
#[tokio::test]
async fn picking_a_gone_row_never_declares_a_pending() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;

    send_command(&fixture.app, "/dir", "msg_dir").await;
    let cards = fixture.platform.replied_cards().await;
    let card = cards
        .iter()
        .rev()
        .find(|card| card_text(card).contains("最近目录"))
        .unwrap();
    let pick = card
        .pointer("/body/elements")
        .and_then(|elements| elements.as_array())
        .into_iter()
        .flatten()
        .filter_map(|element| button_with_op(element, "pick"))
        .find(|button| {
            button.pointer("/value/directory").and_then(|d| d.as_str()) == Some(fixture.gone.as_str())
        })
        .unwrap_or_else(|| panic!("the dead row's pick button: {card}"));
    let result = fixture
        .app
        .host_action_on_message(pick["value"].clone(), "om_dir_card")
        .await
        .expect("pick answers");
    let toast = result.toast.unwrap_or_default();
    assert!(
        toast.contains("目录已不存在"),
        "the short toast names the situation: {toast}"
    );
    let texts = fixture.platform.texts().await.join("\n");
    assert!(
        texts.contains("工作目录已不存在") && texts.contains(&fixture.gone),
        "the full #450 ending is sent: {texts}"
    );
    assert!(
        fixture.app.sessions.lock().await.pending_for(&key()).is_none(),
        "a dead pick declares no Pending"
    );
}

/// The confirmation lists exactly the store records under gone directories:
/// no live directory and no record outside the store, and the payload carries
/// directories only.
#[tokio::test]
async fn cleanup_lists_exactly_the_dead_store_records() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_live", &fixture.live).await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    let other = ThreadKey::new("chat_2".into(), "chat_2".into());
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(other.clone(), fixture.live.clone()),
    )
    .await;
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(
            ThreadKey::new("chat_3".into(), "chat_3".into()),
            fixture.gone.clone(),
        ),
    )
    .await;

    let card = open_confirmation(&fixture).await;
    let text = card_text(&card);
    assert!(
        text.contains(&fixture.gone),
        "the dead directory is listed: {text}"
    );
    assert!(
        !text.contains(&fixture.live),
        "a live directory or its record is never listed: {text}"
    );
    assert_eq!(
        expected_dirs(&card),
        1,
        "the payload carries the affected-directory count"
    );
    let confirm = button_value(&card, "clean_confirm");
    assert!(
        confirm.get("directories").is_none() && !confirm.to_string().contains("ses_dead"),
        "the payload carries no directory list and no session id: {confirm}"
    );
}

/// Cancel changes nothing: the store file stays byte-for-byte identical and
/// the card ends in the cancelled terminal state.
#[tokio::test]
async fn cancel_leaves_the_store_byte_for_byte_unchanged() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    let path = fixture._root.path().join("sessions.json");
    let before = std::fs::read(&path).unwrap();

    let card = open_confirmation(&fixture).await;
    let cancel = button_value(&card, "clean_cancel");
    let result = fixture.app.host_action(cancel).await.expect("cancel answers");
    let after = std::fs::read(&path).unwrap();
    assert_eq!(before, after, "cancel writes nothing");
    let text = card_text(&result.card.expect("the terminal card"));
    assert!(text.contains("已取消，未做任何修改"), "{text}");
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_dead")
            .is_some(),
        "the cancelled mapping is still there"
    );
}

/// Confirm removes the dead mapping in one mutation: its waiting card is
/// collected, its mirror released, and the terminal card reports the counts.
#[tokio::test]
async fn confirm_removes_the_mapping_and_collects_its_waiting_card() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    Turn::seed_card(&fixture.app.cards_handle(), "ses_dead", Some("om_waiting")).await;
    Turn::set_card_state(&fixture.app.cards_handle(), "ses_dead", CardState::Waiting).await;

    let card = open_confirmation(&fixture).await;
    let result = fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");
    let text = card_text(&result.card.expect("the terminal card"));
    assert!(text.contains("已清理 1 条映射"), "{text}");

    {
        let store = fixture.app.sessions.lock().await;
        assert!(
            store.entry_for_session("ses_dead").is_none(),
            "the dead mapping is removed"
        );
    }
    let collected = wait_for("the waiting card collect", || async {
        let patches = patches_to(&fixture.platform, "om_waiting").await;
        (!patches.is_empty()).then_some(patches)
    })
    .await;
    assert_eq!(collected.len(), 1, "the waiting card is collected: {collected:?}");
    assert!(
        card_text(&collected[0]).contains("已切换会话"),
        "the collect names the switch: {}",
        collected[0]
    );
    wait_for("the mirror release", || async {
        fixture
            .release_calls
            .lock()
            .await
            .contains(&"ses_dead".to_string())
            .then_some(())
    })
    .await;
    let saved = std::fs::read_to_string(fixture._root.path().join("sessions.json")).unwrap();
    assert!(!saved.contains("ses_dead"), "the mapping left the file: {saved}");
}

/// A waiting-card collect PATCH the click budget cuts does not refuse the
/// confirmed removal; the post-write pass flushes the card so it matches the
/// removed mapping.
#[tokio::test]
async fn a_stalled_waiting_card_collect_still_removes_and_flushes_it() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    Turn::seed_card(&fixture.app.cards_handle(), "ses_dead", Some("om_waiting")).await;
    Turn::set_card_state(&fixture.app.cards_handle(), "ses_dead", CardState::Waiting).await;
    let card = open_confirmation(&fixture).await;
    // Park the collect's first card PATCH; the click budget cuts it.
    let (_entered, _release) = fixture.platform.pause("update", "om_waiting");

    let result = fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("the click still answers");
    assert!(
        card_text(&result.card.expect("the terminal card")).contains("已清理 1 条映射"),
        "the confirmed removal proceeds"
    );
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_dead")
            .is_none(),
        "the mapping is removed"
    );
    let patches = wait_for("the forced card flush", || async {
        let patches = patches_to(&fixture.platform, "om_waiting").await;
        (!patches.is_empty()).then_some(patches)
    })
    .await;
    assert!(
        card_text(&patches[0]).contains("已切换会话"),
        "the collected state reached the card: {}",
        patches[0]
    );
}

/// A dead Pending is removable; a live Pending is never listed or touched.
#[tokio::test]
async fn confirm_removes_a_dead_pending_and_keeps_a_live_one() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let live_key = ThreadKey::new("chat_2".into(), "chat_2".into());
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone()),
    )
    .await;
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(live_key.clone(), fixture.live.clone()),
    )
    .await;

    let card = open_confirmation(&fixture).await;
    assert!(
        !card_text(&card).contains(&fixture.live),
        "the live Pending is not listed: {}",
        card_text(&card)
    );
    let result = fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");
    let text = card_text(&result.card.expect("the terminal card"));
    assert!(text.contains("已清理 0 条映射、1 个 Pending"), "{text}");
    let store = fixture.app.sessions.lock().await;
    assert!(store.pending_for(&key()).is_none(), "the dead pending is removed");
    assert!(
        store.pending_for(&live_key).is_some(),
        "the live pending survives"
    );
}

/// A deadline that passed before the mutation refuses the batch with nothing
/// changed.
#[tokio::test]
async fn a_missed_deadline_refuses_the_cleanup_before_any_mutation() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    let gone = std::collections::BTreeSet::from([fixture.gone.clone()]);

    let outcome = fixture
        .app
        .core
        .command_handles()
        .flow
        .unmap_gone(&gone, tokio::time::Instant::now())
        .await
        .expect("a past deadline is not an error");
    assert!(outcome.is_none(), "a past deadline refuses the mutation");
    let store = fixture.app.sessions.lock().await;
    assert!(
        store.entry_for_session("ses_dead").is_some(),
        "nothing was removed"
    );
}

/// Dropping a Pending that still had a pending topic cover PATCHes that cover
/// to the gone-directory copy.
#[tokio::test]
async fn confirm_patches_the_dead_pendings_topic_cover() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    pending.topic_root = Some("om_cover".into());
    seed_pending(&fixture.app, pending).await;
    fixture.app.core.cover_titles.lock().await.insert(
        "pending:chat_1:chat_1".into(),
        crate::bridge::core::CoverTitle {
            title: "gone".into(),
            model: None,
            pending: true,
        },
    );

    // Park the cover PATCH so the detached pass is still in flight when the
    // click answers.
    let (_entered, release) = fixture.platform.pause("update", "om_cover");
    let card = open_confirmation(&fixture).await;
    fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");
    assert!(
        !fixture.app.cleanup_tasks.lock().await.tasks.is_empty(),
        "the post-write pass is tracked for the stop drain"
    );
    release.notify_one();

    let patches = wait_for("the cover PATCH", || async {
        let patches = patches_to(&fixture.platform, "om_cover").await;
        (!patches.is_empty()).then_some(patches)
    })
    .await;
    assert_eq!(patches.len(), 1, "one cover PATCH: {patches:?}");
    assert!(
        card_text(&patches[0]).contains("目录已不存在") && card_text(&patches[0]).contains("/dir"),
        "the cover names the gone directory and the route out: {}",
        patches[0]
    );
    wait_for("the cover record is kept", || async {
        fixture
            .app
            .core
            .cover_titles
            .lock()
            .await
            .get("pending:chat_1:chat_1")
            .is_some()
            .then_some(())
    })
    .await;
}

/// Every pending-replacement path that preserves the topic facts must carry the
/// persisted cover id too, or the restart-safe patch regresses on the replacement.
#[tokio::test]
async fn a_replacement_pending_keeps_the_cover_root() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut original = crate::bridge::session::PendingEntry::new(key(), fixture.live.clone());
    original.topic_root = Some("om_root".into());
    original.cover_root = Some("om_cover".into());
    seed_pending(&fixture.app, original).await;
    let sessions = fixture.app.core.command_handles().flow.sessions;

    async fn cover_root(sessions: &crate::bridge::handles::SessionsHandle) -> Option<String> {
        sessions
            .pending_for(&key())
            .await
            .and_then(|pending| pending.cover_root.clone())
    }

    // `/dir` and the card pick replace the pending.
    sessions
        .declare_pending(&key(), fixture.live.clone(), None)
        .await
        .expect("the pending is replaced");
    assert_eq!(cover_root(&sessions).await.as_deref(), Some("om_cover"));
    sessions
        .declare_pending_until(
            &key(),
            fixture.live.clone(),
            None,
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await
        .expect("the pending is replaced");
    assert_eq!(cover_root(&sessions).await.as_deref(), Some("om_cover"));

    // A `/worktree` adjustment replaces it through the epoch-guarded path.
    let epoch = sessions.pending_epoch_for(&key()).await;
    let intent = crate::bridge::session::WorktreeIntent {
        base: "origin/main".into(),
        base_sha: "0123456789abcdef".into(),
        slug: "checkout".into(),
        branch: "feat/checkout".into(),
        target: format!("{}/checkout", fixture.live),
        path: None,
    };
    sessions
        .declare_pending_worktree_if_unchanged(&key(), epoch, fixture.live.clone(), None, intent)
        .await
        .expect("the pending is replaced");
    assert_eq!(
        cover_root(&sessions).await.as_deref(),
        Some("om_cover"),
        "the adjusted pending keeps the persisted cover id"
    );
}

/// The persisted cover id survives the store's own write/read round trip, which
/// is what makes the restart path real.
#[test]
fn a_pending_cover_root_survives_a_store_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sessions.json");
    let mut store = crate::bridge::session::SessionStore::new(path.clone()).unwrap();
    let mut pending = crate::bridge::session::PendingEntry::new(key(), "/gone");
    pending.cover_root = Some("om_cover".into());
    store.set_pending(pending).expect("the pending persists");
    let reloaded = crate::bridge::session::SessionStore::new(path).unwrap();
    assert_eq!(
        reloaded
            .pending_for(&key())
            .and_then(|pending| pending.cover_root.clone())
            .as_deref(),
        Some("om_cover"),
        "cover_root is in the file, not just in memory"
    );
}

/// After a restart the in-memory cover record is gone; the cover id persisted
/// on the Pending still lets the cleanup patch the root.
#[tokio::test]
async fn a_restarted_cleanup_still_patches_the_cover() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    pending.topic_root = Some("om_cover".into());
    pending.cover_root = Some("om_cover".into());
    seed_pending(&fixture.app, pending).await;
    // No cover_titles record: this is a fresh process after a restart.

    let card = open_confirmation(&fixture).await;
    fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");

    let patches = wait_for("the cover PATCH after a restart", || async {
        let patches = patches_to(&fixture.platform, "om_cover").await;
        (!patches.is_empty()).then_some(patches)
    })
    .await;
    assert!(
        card_text(&patches[0]).contains("目录已不存在"),
        "the persisted cover id is patched: {}",
        patches[0]
    );
}

/// A failed cover PATCH keeps the cover record for a later retry (the record
/// is the only evidence a cover card was sent).
#[tokio::test]
async fn a_failed_cover_patch_keeps_the_record() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    pending.topic_root = Some("om_cover".into());
    seed_pending(&fixture.app, pending).await;
    fixture.app.core.cover_titles.lock().await.insert(
        "pending:chat_1:chat_1".into(),
        crate::bridge::core::CoverTitle {
            title: "gone".into(),
            model: None,
            pending: true,
        },
    );
    fixture.platform.fail_update(UpdateFailure::Permanent, ALWAYS);

    let card = open_confirmation(&fixture).await;
    fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");

    wait_for("the failed cover PATCH attempts", || async {
        (patches_to(&fixture.platform, "om_cover").await.len() >= 3).then_some(())
    })
    .await;
    assert!(
        fixture
            .app
            .core
            .cover_titles
            .lock()
            .await
            .get("pending:chat_1:chat_1")
            .is_some(),
        "the cover record survives the failed attempts"
    );
}

/// A `topic` click whose store read outlives the deadline refuses rather than
/// letting the topic open run with no deadline of its own.
#[tokio::test]
async fn a_topic_click_refuses_when_the_store_lock_outlives_the_deadline() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let guard = fixture.app.sessions.lock().await;
    let result = fixture
        .app
        .host_action_on_message(
            json!({
                "action": "dir",
                "op": "topic",
                "chat_id": "chat_1",
                "thread_id": "chat_1",
                "directory": fixture.gone,
            }),
            "om_dir_card",
        )
        .await
        .expect("the click still answers");
    drop(guard);
    assert!(result.card.is_none(), "no card is built past the deadline");
    assert!(
        result.toast.unwrap_or_default().contains("处理超时"),
        "the refusal names the timeout"
    );
    assert!(
        fixture.app.sessions.lock().await.pending_for(&key()).is_none(),
        "no Pending is declared"
    );
}

/// A replacement Pending in the same thread owns the topic's cover: the old
/// pending's gone warning must not overwrite it.
#[tokio::test]
async fn a_replacement_pending_keeps_its_cover() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut removed = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    removed.topic_root = Some("om_cover".into());
    fixture.app.core.cover_titles.lock().await.insert(
        "pending:chat_1:chat_1".into(),
        crate::bridge::core::CoverTitle {
            title: "gone".into(),
            model: None,
            pending: true,
        },
    );
    // The cleanup removed the dead pending and a live `/dir` replaced it before
    // the cover PATCH ran.
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(key(), fixture.live.clone()),
    )
    .await;

    let flow = fixture.app.core.command_handles().flow;
    crate::bridge::topic::cover_pending_gone(&flow, &removed).await;

    assert!(
        patches_to(&fixture.platform, "om_cover").await.is_empty(),
        "the replacement pending's cover is not overwritten"
    );
    assert!(
        fixture
            .app
            .core
            .cover_titles
            .lock()
            .await
            .get("pending:chat_1:chat_1")
            .is_some(),
        "the cover record stays with the replacement"
    );
}

/// The gone-row ending's text reply rides the click deadline: a stalled Feishu
/// call must not keep the callback waiting past its ack budget.
#[tokio::test]
async fn a_gone_pick_with_a_stalled_text_reply_still_answers() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;

    // Park the ending's reply and never release it: the click must time it out
    // and answer the refusal on its own.
    let (_entered, _release) = fixture.platform.pause("reply_text", "om_dir_card");
    let result = fixture
        .app
        .host_action_on_message(
            json!({
                "action": "dir",
                "op": "pick",
                "chat_id": "chat_1",
                "thread_id": "chat_1",
                "directory": fixture.gone,
            }),
            "om_dir_card",
        )
        .await
        .expect("the click still answers");
    assert!(
        result.toast.unwrap_or_default().contains("目录已不存在"),
        "the refusal answers even with the text reply stalled"
    );
    assert!(
        fixture.app.sessions.lock().await.pending_for(&key()).is_none(),
        "no Pending is declared"
    );
}

/// A replacement that lands while the cover PATCH is in flight has its pending
/// cover restored, so the shared root never keeps the old warning.
#[tokio::test]
async fn a_replacement_landing_during_the_cover_patch_is_restored() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut removed = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    removed.topic_root = Some("om_cover".into());
    seed_pending(&fixture.app, removed.clone()).await;
    fixture.app.core.cover_titles.lock().await.insert(
        "pending:chat_1:chat_1".into(),
        crate::bridge::core::CoverTitle {
            title: "gone".into(),
            model: None,
            pending: true,
        },
    );
    // The cleanup removed the pending before the cover pass runs.
    {
        let mut store = fixture.app.sessions.lock().await;
        let epoch = store.pending_epoch_for(&key());
        store
            .remove_pending_if_epoch(&key(), epoch)
            .expect("the pending is removed");
    }

    let (entered, release) = fixture.platform.pause("update", "om_cover");
    let app = fixture.app.clone();
    let task = tokio::spawn(async move {
        let flow = app.core.command_handles().flow;
        crate::bridge::topic::cover_pending_gone(&flow, &removed).await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .expect("the cover PATCH is parked");
    // The replacement lands while the warning PATCH is parked.
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(key(), fixture.live.clone()),
    )
    .await;
    release.notify_one();
    task.await.expect("the cover task finishes");

    let patches = wait_for("the restored cover", || async {
        let patches = patches_to(&fixture.platform, "om_cover").await;
        (patches.len() >= 2).then_some(patches)
    })
    .await;
    let last = patches.last().expect("the correction PATCH");
    assert!(
        !card_text(last).contains("目录已不存在") && card_text(last).contains("下一条消息创建"),
        "the replacement's pending cover is restored: {}",
        patches[1]
    );
    assert!(
        fixture
            .app
            .core
            .cover_titles
            .lock()
            .await
            .get("pending:chat_1:chat_1")
            .is_some(),
        "the record stays with the replacement"
    );
}

/// The real topic-opening flow persists the sent cover's id (not just the
/// cleanup tests' hand-seeded field).
#[tokio::test]
async fn opening_a_topic_persists_the_cover_id() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    crate::bridge::topic::open_topic(
        &fixture.app.topic_handles(),
        "chat_1",
        "msg_topic_cmd",
        crate::bridge::topic::TopicOpening::Fresh {
            directory: fixture.live.clone(),
            name: None,
            worktree: None,
        },
    )
    .await
    .expect("the topic opens");
    let topic = ThreadKey::new("chat_1".into(), "omt_created_topic".into());
    let pending = fixture
        .app
        .sessions
        .lock()
        .await
        .pending_for(&topic)
        .cloned()
        .expect("a pending is declared");
    assert_eq!(
        pending.cover_root.as_deref(),
        Some("msg_sent"),
        "the sent cover id is persisted on the pending"
    );
}

/// A replacement that has MATERIALISED while the warning PATCH was in flight
/// gets the session's full brief re-rendered on the same root.
#[tokio::test]
async fn a_materialised_replacement_gets_its_brief_back() {
    let _wd = test_work_dir();
    let root = tempfile::tempdir().unwrap();
    let live = root.path().join("live");
    std::fs::create_dir_all(&live).unwrap();
    let gone = root.path().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let cfg = test_config(&root.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.given_sessions(vec![list_session(
        "ses_live",
        "在线会话",
        &live.to_string_lossy(),
        100,
    )]);
    backend.with_session_title("ses_live", "在线会话");
    let (app, platform) = build_app(cfg, backend).await;
    app.sessions.lock().await.check_gone_directories = true;

    let mut removed = crate::bridge::session::PendingEntry::new(key(), gone.to_string_lossy());
    removed.topic_root = Some("om_cover".into());
    removed.cover_root = Some("om_cover".into());
    let mut entry = crate::config::SessionEntry::new(key(), "ses_live", live.to_string_lossy());
    entry.topic_root = Some("om_cover".into());
    seed_entry(&app, entry).await;
    app.core.cover_titles.lock().await.insert(
        "ses_live".into(),
        crate::bridge::core::CoverTitle {
            title: "在线会话".into(),
            model: None,
            pending: true,
        },
    );

    let flow = app.core.command_handles().flow;
    crate::bridge::topic::cover_pending_gone(&flow, &removed).await;

    let patches = patches_to(&platform, "om_cover").await;
    assert!(
        patches.len() >= 2,
        "the warning and the restored brief are both patched: {patches:?}"
    );
    let last = patches.last().expect("the restored brief");
    assert!(
        !card_text(last).contains("目录已不存在") && card_text(last).contains("在线会话"),
        "the materialised session's brief replaces the warning: {}",
        patches[1]
    );
}

/// A same-size change (A recovered while C became gone) is still reported as a
/// changed list, and only the current dead set is removed.
#[tokio::test]
async fn confirm_reports_a_same_size_change() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    let card = open_confirmation(&fixture).await;

    // A comes back; C becomes a new dead directory.
    std::fs::create_dir_all(&fixture.gone).unwrap();
    let new_dead = fixture._root.path().join("new-dead");
    std::fs::create_dir_all(&new_dead).unwrap();
    std::fs::remove_dir_all(&new_dead).unwrap();
    seed_session(&fixture.app, "ses_c", &new_dead.to_string_lossy()).await;

    let result = fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");
    let text = card_text(&result.card.expect("the terminal card"));
    assert!(text.contains("清单已变化"), "the swap is reported: {text}");
    let store = fixture.app.sessions.lock().await;
    assert!(
        store.entry_for_session("ses_dead").is_some(),
        "the recovered directory's mapping survives"
    );
    assert!(
        store.entry_for_session("ses_c").is_none(),
        "the current dead mapping is removed"
    );
}

/// A worktree Pending's `directory` is the SOURCE checkout, which exists; its
/// not-yet-created checkout target is never stat'd, so it is neither listed nor
/// marked.
#[tokio::test]
async fn a_worktree_pending_with_a_live_source_is_never_marked() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let target = format!("{}/checkout", fixture.live);
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.live.clone());
    pending.worktree = Some(crate::bridge::session::WorktreeIntent {
        base: "origin/main".into(),
        base_sha: "0123456789abcdef".into(),
        slug: "checkout".into(),
        branch: "feat/checkout".into(),
        target: target.clone(),
        path: None,
    });
    seed_pending(&fixture.app, pending).await;

    send_command(&fixture.app, "/dir", "msg_dir").await;
    let cards = fixture.platform.replied_cards().await;
    let card = cards
        .iter()
        .rev()
        .find(|card| card_text(card).contains("最近目录"))
        .unwrap();
    let text = card_text(card);
    assert!(!text.contains("目录已不存在"), "the source is live: {text}");
    assert!(!text.contains("清理失效目录"), "no cleanup entry: {text}");

    let result = fixture
        .app
        .host_action(json!({
            "action": "dir",
            "op": "clean",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        }))
        .await
        .expect("clean op answers");
    assert!(result.card.is_none(), "there is nothing to clean");
    assert_eq!(
        result.toast.unwrap_or_default(),
        "没有需要清理的项",
        "the empty answer"
    );

    // Prove the sweep actually ran: a dead mapping is marked while the worktree
    // row (its live source) is not.
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    send_command(&fixture.app, "/dir", "msg_dir_again").await;
    let cards = fixture.platform.replied_cards().await;
    let card = cards
        .iter()
        .rev()
        .find(|card| card_text(card).contains("最近目录"))
        .expect("the Recent Directories card");
    let text = card_text(card);
    assert!(
        text.contains(&fixture.gone) && text.contains("目录已不存在"),
        "the dead row is marked, so the sweep ran: {text}"
    );
    assert!(
        !text.contains(&format!("`{}`\n_(目录已不存在)_", fixture.live)),
        "the worktree source stays unmarked: {text}"
    );
}

/// #450's exception: a refused prompt drops its dead Pending and patches its
/// cover, after the gone-directory ending was sent.
#[tokio::test]
async fn a_refused_prompt_drops_its_dead_pending_and_patches_the_cover() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    pending.topic_root = Some("om_cover".into());
    seed_pending(&fixture.app, pending).await;
    fixture.app.core.cover_titles.lock().await.insert(
        "pending:chat_1:chat_1".into(),
        crate::bridge::core::CoverTitle {
            title: "gone".into(),
            model: None,
            pending: true,
        },
    );
    fixture
        .app
        .check_missing_directories
        .store(true, std::sync::atomic::Ordering::Relaxed);

    fixture
        .app
        .handle_message(incoming(
            "msg_prompt".into(),
            "chat_1".into(),
            "p2p".into(),
            None,
            "继续".into(),
            None,
        ))
        .await;

    let texts = fixture.platform.texts().await.join("\n");
    assert!(
        texts.contains("工作目录已不存在") && texts.contains(&fixture.gone),
        "the gone ending is sent: {texts}"
    );
    assert!(
        fixture.app.sessions.lock().await.pending_for(&key()).is_none(),
        "the dead Pending is dropped"
    );
    let patches = patches_to(&fixture.platform, "om_cover").await;
    assert_eq!(patches.len(), 1, "the cover is patched: {patches:?}");
    assert!(card_text(&patches[0]).contains("目录已不存在"));
}

/// `/dir clean`'s text form: the same confirmation card, and the explicit
/// empty answer when nothing is dead.
#[tokio::test]
async fn dir_clean_text_form_answers_empty() {
    let _wd = test_work_dir();
    let fixture = fixture().await;

    send_command(&fixture.app, "/dir clean", "msg_clean_empty").await;
    assert!(
        fixture
            .platform
            .texts()
            .await
            .iter()
            .any(|text| text == "没有需要清理的项"),
        "nothing dead answers the empty copy"
    );
}

/// `/dir clean` with a dead record opens the confirmation card.
#[tokio::test]
async fn dir_clean_text_form_opens_the_confirmation() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;

    send_command(&fixture.app, "/dir clean", "msg_clean").await;
    let cards = fixture.platform.replied_cards().await;
    assert!(
        cards.iter().any(|card| card_text(card).contains("清理失效目录")),
        "the text form opens the confirmation card"
    );
}

/// A directory that came back between opening and confirming is skipped, not
/// removed.
#[tokio::test]
async fn confirm_after_a_directory_came_back_removes_nothing() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;

    let card = open_confirmation(&fixture).await;
    std::fs::create_dir_all(&fixture.gone).unwrap();
    let result = fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");
    let text = card_text(&result.card.expect("the terminal card"));
    assert!(
        text.contains("没有需要清理的项") && text.contains("清单已变化"),
        "a changed list is reported neutrally: {text}"
    );
    assert!(
        !text.contains("已跳过") && !text.contains("已恢复"),
        "a recovered (or forgotten) directory is never called recovered: {text}"
    );
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_dead")
            .is_some(),
        "the mapping survives a recovered directory"
    );
}

/// The confirmation is paginated and stays inside the card's component and
/// byte ceilings even for a large store; confirm from a later page still
/// removes the whole set (the payload carries every gone directory).
#[tokio::test]
async fn a_large_cleanup_card_is_paginated_and_fits_the_card_budget() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    {
        let mut store = fixture.app.sessions.lock().await;
        for index in 0..12 {
            let thread = ThreadKey::new(format!("chat_{index}"), format!("chat_{index}"));
            store.set_active(crate::config::SessionEntry::new(
                thread,
                format!("ses_dead_{index}"),
                fixture.gone.clone(),
            ));
        }
        store.persist().expect("the seeded store persists");
    }

    let card = open_confirmation(&fixture).await;
    let text = card_text(&card);
    assert_eq!(
        text.matches(&format!("`{}`", fixture.gone)).count(),
        6,
        "one page holds six records: {text}"
    );
    assert!(
        crate::feishu::card::session::fits_card(&card),
        "the confirmation card fits the platform budgets"
    );

    // Page 2 keeps the same gone directory set on the confirm button.
    let next = all_buttons(&card)
        .into_iter()
        .find(|button| {
            button.pointer("/value/op").and_then(|op| op.as_str()) == Some("clean")
                && button.pointer("/value/clean_page").and_then(|page| page.as_u64()) == Some(2)
        })
        .expect("the next-page button");
    let page_two = fixture
        .app
        .host_action(next["value"].clone())
        .await
        .expect("the page flip answers")
        .card
        .expect("the second page");
    assert_eq!(
        card_text(&page_two)
            .matches(&format!("`{}`", fixture.gone))
            .count(),
        6,
        "the second page holds the remaining six"
    );
    let confirm = button_value(&page_two, "clean_confirm");
    assert_eq!(
        confirm["expected_dirs"].as_u64(),
        Some(1),
        "the payload carries the affected-directory count, not the page's rows: {confirm}"
    );

    let result = fixture.app.host_action(confirm).await.expect("confirm answers");
    assert!(
        card_text(&result.card.expect("the terminal card")).contains("已清理 12 条映射"),
        "the whole set is removed from a later page"
    );
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_dead_0")
            .is_none(),
        "page-one records are gone too"
    );
}

/// The terminal card bounds the removed-directory list so a huge cleanup stays
/// inside the platform budgets.
#[test]
fn the_cleanup_result_card_bounds_a_large_directory_list() {
    let directories: Vec<String> = (0..300)
        .map(|index| format!("/gone/{index}/{}", "x".repeat(200)))
        .collect();
    let card = crate::feishu::card::dir_clean::build_dir_clean_result_card(
        &key(),
        "已清理 300 条映射、0 个 Pending。",
        &directories,
        false,
        false,
        "",
        1,
    );
    assert!(
        crate::feishu::card::session::fits_card(&card),
        "the terminal card fits the platform budgets"
    );
    let text = card_text(&card);
    assert!(
        text.contains("及其余 280 个目录"),
        "the remainder is counted: {text}"
    );
}

/// A failed deferred save is reported by the terminal card; the removal still
/// leads in memory.
#[tokio::test]
async fn a_failed_cleanup_write_is_reported() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;
    let card = open_confirmation(&fixture).await;
    // A directory squatting on the store path makes the atomic rename fail —
    // the shape the pick and session-store failure tests use.
    let path = fixture._root.path().join("sessions.json");
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();

    let result = fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");
    let text = card_text(&result.card.expect("the terminal card"));
    assert!(text.contains("保存失败"), "the failed save is named: {text}");
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_dead")
            .is_none(),
        "the removal leads in memory"
    );
}

/// A cleanup cancelled while a materialisation is in flight must not let that
/// creation promote a session under the gone directory when it finishes.
#[tokio::test]
async fn a_cleanup_cancels_an_in_flight_creation_claim() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_pending(
        &fixture.app,
        crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone()),
    )
    .await;
    let generation = {
        let mut store = fixture.app.sessions.lock().await;
        match store.claim_pending_for_creation(&key()) {
            crate::bridge::session::PendingClaim::Claimed(_, generation) => generation,
            _ => panic!("the seeded pending is claimable"),
        }
    };
    let gone = std::collections::BTreeSet::from([fixture.gone.clone()]);
    fixture
        .app
        .core
        .command_handles()
        .flow
        .unmap_gone(
            &gone,
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
        )
        .await
        .expect("the cleanup answers");
    let promoted = fixture
        .app
        .sessions
        .lock()
        .await
        .activate_created(
            crate::config::SessionEntry::new(key(), "ses_created", fixture.gone.clone()),
            generation,
        )
        .expect("a stale creation is a clean no-op");
    assert!(!promoted, "the cleanup cancelled the stale claim");
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_created")
            .is_none(),
        "no mapping under the gone directory"
    );
}

/// A dead mapping is found even when the server list alone fills the sweep cap:
/// store directories are swept first, so a flood of server-only rows cannot
/// hide the cleanup entry (#864).
#[tokio::test]
async fn a_dead_mapping_is_found_beyond_the_server_list_cap() {
    let _wd = test_work_dir();
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let cfg = test_config(&root.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    let sessions: Vec<_> = (0..256)
        .map(|index| {
            list_session(
                &format!("ses_{index}"),
                &format!("会话 {index}"),
                &format!("/live/{index}"),
                index,
            )
        })
        .collect();
    backend.given_sessions(sessions);
    let (app, platform) = build_app(cfg, backend).await;
    app.sessions.lock().await.check_gone_directories = true;
    seed_session(&app, "ses_dead", &gone.to_string_lossy()).await;

    send_command(&app, "/dir", "msg_dir").await;
    let cards = platform.replied_cards().await;
    let card = cards
        .iter()
        .rev()
        .find(|card| card_text(card).contains("最近目录"))
        .expect("the Recent Directories card");
    assert!(
        card_text(card).contains("清理失效目录"),
        "the cleanup entry survives the server-list cap: {}",
        card_text(card)
    );

    send_command(&app, "/dir clean", "msg_clean").await;
    let cards = platform.replied_cards().await;
    assert!(
        cards
            .iter()
            .any(|card| card_text(card).contains(&gone.to_string_lossy().to_string())),
        "the dead store directory is still listed: {}",
        cards.last().map(card_text).unwrap_or_default()
    );
}

/// A cleanup click whose store lock outlives the ack budget refuses with no
/// mutation instead of answering late (ADR-0089).
#[tokio::test]
async fn a_cleanup_click_refuses_when_the_store_lock_outlives_the_deadline() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;

    let guard = fixture.app.sessions.lock().await;
    let result = fixture
        .app
        .host_action(json!({
            "action": "dir",
            "op": "clean",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
        }))
        .await
        .expect("the click still answers");
    drop(guard);
    assert!(result.card.is_none(), "no card is built past the deadline");
    assert!(
        result.toast.unwrap_or_default().contains("处理超时"),
        "the refusal names the timeout"
    );
    assert!(
        fixture
            .app
            .sessions
            .lock()
            .await
            .entry_for_session("ses_dead")
            .is_some(),
        "nothing was mutated"
    );
}

/// A record removed elsewhere between opening and confirming is reported as a
/// changed list, never as a "recovered" directory.
#[tokio::test]
async fn confirm_after_the_record_was_forgotten_is_neutral() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;

    let card = open_confirmation(&fixture).await;
    fixture
        .app
        .sessions
        .lock()
        .await
        .remove_persist("ses_dead")
        .expect("the mapping is removed");

    let result = fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("confirm answers");
    let text = card_text(&result.card.expect("the terminal card"));
    assert!(text.contains("没有需要清理的项"), "{text}");
    assert!(text.contains("清单已变化"), "{text}");
    assert!(
        !text.contains("已跳过") && !text.contains("已恢复"),
        "a forgotten record is not called recovered: {text}"
    );
}

/// Every STORED directory is swept even past `SWEEP_CAP`: only the server-only
/// rows are capped, so a dead mapping at position 261 is still found.
#[tokio::test]
async fn a_dead_stored_directory_beyond_the_sweep_cap_is_still_listed() {
    let _wd = test_work_dir();
    let root = tempfile::tempdir().unwrap();
    let live_root = root.path().join("live");
    std::fs::create_dir_all(&live_root).unwrap();
    let gone = root.path().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let cfg = test_config(&root.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    {
        let mut store = app.sessions.lock().await;
        for index in 0..260 {
            let directory = live_root.join(format!("d{index}"));
            std::fs::create_dir_all(&directory).unwrap();
            let thread = ThreadKey::new(format!("chat_{index}"), format!("chat_{index}"));
            store.set_active(crate::config::SessionEntry::new(
                thread,
                format!("ses_{index}"),
                directory.to_string_lossy().to_string(),
            ));
        }
        store.set_active(crate::config::SessionEntry::new(
            key(),
            "ses_dead",
            gone.to_string_lossy().to_string(),
        ));
        store.persist().expect("the seeded store persists");
        store.check_gone_directories = true;
    }

    send_command(&app, "/dir", "msg_dir").await;
    let cards = platform.replied_cards().await;
    let card = cards
        .iter()
        .rev()
        .find(|card| card_text(card).contains("最近目录"))
        .expect("the Recent Directories card");
    assert!(
        card_text(card).contains("清理失效目录"),
        "the cleanup entry survives 260 stored directories: {}",
        card_text(card)
    );

    send_command(&app, "/dir clean", "msg_clean").await;
    let cards = platform.replied_cards().await;
    let confirmation = cards
        .iter()
        .rev()
        .find(|card| card_text(card).contains("清理失效目录"))
        .expect("the confirmation card");
    assert!(
        card_text(confirmation).contains(&gone.to_string_lossy().to_string()),
        "the dead stored directory at position 261 is listed"
    );
    assert_eq!(expected_dirs(confirmation), 1);
}

/// A cleanup click that starts after the stop has begun is refused with
/// nothing mutated, so the drain can never miss an unregistered handler.
#[tokio::test]
async fn a_cleanup_that_starts_after_the_stop_is_refused() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    pending.topic_root = Some("om_cover".into());
    seed_pending(&fixture.app, pending).await;
    fixture.app.core.cover_titles.lock().await.insert(
        "pending:chat_1:chat_1".into(),
        crate::bridge::core::CoverTitle {
            title: "gone".into(),
            model: None,
            pending: true,
        },
    );
    let card = open_confirmation(&fixture).await;
    fixture.app.cleanup_tasks.lock().await.stopping = true;

    let result = fixture
        .app
        .host_action(button_value(&card, "clean_confirm"))
        .await
        .expect("the click still answers");
    assert!(result.card.is_none(), "no terminal card past the stop");
    assert!(
        result.toast.unwrap_or_default().contains("处理超时"),
        "the refusal names the timeout"
    );
    assert!(
        fixture.app.sessions.lock().await.pending_for(&key()).is_some(),
        "the pending is untouched"
    );
    assert!(
        patches_to(&fixture.platform, "om_cover").await.is_empty(),
        "the cover was not patched"
    );
}

/// A slow mirror release must not delay a later waiting card's collect: every
/// collect happens before any release, so a bounded stop cannot strand one.
#[tokio::test]
async fn a_slow_release_never_delays_the_waiting_card_collects() {
    let _wd = test_work_dir();
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("gone");
    std::fs::create_dir_all(&gone).unwrap();
    std::fs::remove_dir_all(&gone).unwrap();
    let cfg = test_config(&root.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    backend.hang_release.store(4, std::sync::atomic::Ordering::SeqCst);
    let (app, platform) = build_app(cfg, backend).await;

    let mut entries = Vec::new();
    for index in 0..4 {
        let thread = ThreadKey::new(format!("chat_{index}"), format!("chat_{index}"));
        let entry = crate::config::SessionEntry::new(thread, format!("ses_{index}"), gone.to_string_lossy());
        seed_entry(&app, entry.clone()).await;
        let card_id = format!("om_waiting_{index}");
        Turn::seed_card(&app.cards_handle(), &format!("ses_{index}"), Some(&card_id)).await;
        Turn::set_card_state(&app.cards_handle(), &format!("ses_{index}"), CardState::Waiting).await;
        entries.push(entry);
    }
    let flow = app.core.command_handles().flow;
    let handle = tokio::spawn(async move {
        flow.finish_gone(entries, Vec::new(), Vec::new()).await;
    });

    // All four collect before the first 2 s release can block the next collect.
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        for index in 0..4 {
            wait_for("the waiting card collect", || async {
                (!patches_to(&platform, &format!("om_waiting_{index}"))
                    .await
                    .is_empty())
                .then_some(())
            })
            .await;
        }
    })
    .await
    .expect("every waiting card is collected before any slow release");
    handle.abort();
}

/// The stop drain waits for a cleanup pass already registered and in flight.
#[tokio::test]
async fn a_stop_drain_waits_for_a_cleanup_pass() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let mut pending = crate::bridge::session::PendingEntry::new(key(), fixture.gone.clone());
    pending.topic_root = Some("om_cover".into());
    seed_pending(&fixture.app, pending).await;
    fixture.app.core.cover_titles.lock().await.insert(
        "pending:chat_1:chat_1".into(),
        crate::bridge::core::CoverTitle {
            title: "gone".into(),
            model: None,
            pending: true,
        },
    );
    let card = open_confirmation(&fixture).await;
    let confirm = button_value(&card, "clean_confirm");
    let (_entered, release) = fixture.platform.pause("update", "om_cover");

    let app = fixture.app.clone();
    let confirm_task = tokio::spawn(async move { app.host_action(confirm).await });
    // The click registers its post-write pass, which parks on the cover PATCH.
    wait_for("the cleanup pass", || async {
        (!fixture.app.cleanup_tasks.lock().await.tasks.is_empty()).then_some(())
    })
    .await;
    let drain_app = fixture.app.clone();
    let drain = tokio::spawn(async move {
        drain_app
            .drain_cleanup_tasks(std::time::Duration::from_secs(5))
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        !drain.is_finished(),
        "the drain waits for the in-flight cleanup pass"
    );
    release.notify_one();
    confirm_task
        .await
        .expect("the confirm task joins")
        .expect("the confirm answers");
    drain.await.expect("the drain joins");
}

/// A stop request drains the tracked cleanup passes before exit (#864).
#[tokio::test]
async fn a_stop_request_drains_the_cleanup_tasks() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = done.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    fixture.app.cleanup_tasks.lock().await.tasks.push(handle);
    fixture
        .app
        .drain_cleanup_tasks(std::time::Duration::from_secs(2))
        .await;
    assert!(
        done.load(std::sync::atomic::Ordering::SeqCst),
        "the post-write pass completed before the drain returned"
    );
}

/// The Gone predicate's non-directory branch: a regular file is gone, a live
/// directory is not.
#[test]
fn the_predicate_treats_a_file_as_gone_and_a_directory_as_live() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!crate::bridge::gone::is_gone(&dir.path().to_string_lossy()));
    let file = dir.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(
        crate::bridge::gone::is_gone(&file.to_string_lossy()),
        "a file in the path's place is a Gone Directory"
    );
}

/// A `topic` click on a gone row answers the #450 ending too, not just `pick`.
#[tokio::test]
async fn a_gone_topic_click_answers_the_ending() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    seed_session(&fixture.app, "ses_dead", &fixture.gone).await;

    send_command(&fixture.app, "/dir", "msg_dir").await;
    let cards = fixture.platform.replied_cards().await;
    let card = cards
        .iter()
        .rev()
        .find(|card| card_text(card).contains("最近目录"))
        .unwrap();
    let topic = all_buttons(card)
        .into_iter()
        .find(|button| {
            button.pointer("/value/op").and_then(|op| op.as_str()) == Some("topic")
                && button.pointer("/value/directory").and_then(|dir| dir.as_str())
                    == Some(fixture.gone.as_str())
        })
        .expect("the dead row's topic button");
    let result = fixture
        .app
        .host_action_on_message(topic["value"].clone(), "om_dir_card")
        .await
        .expect("topic answers");
    assert!(result.card.is_some(), "the card is refreshed");
    let texts = fixture.platform.texts().await.join("\n");
    assert!(
        texts.contains("工作目录已不存在") && texts.contains(&fixture.gone),
        "the ending is sent: {texts}"
    );
    assert!(
        fixture.app.sessions.lock().await.pending_for(&key()).is_none(),
        "no Pending or topic is declared"
    );
}

/// `/dir clean` is refused inside a bound topic, like `/dir` (ADR-0007).
#[tokio::test]
async fn dir_clean_is_refused_in_a_bound_topic() {
    let _wd = test_work_dir();
    let fixture = fixture().await;
    let topic = ThreadKey::new("chat_1".into(), "omt_1".into());
    seed_entry(
        &fixture.app,
        crate::config::SessionEntry::new(topic.clone(), "ses_topic", fixture.live.clone()),
    )
    .await;

    send_command_in(
        &fixture.app,
        "/dir clean",
        topic,
        "msg_clean",
        ConversationKind::Topic,
    )
    .await;

    let texts = fixture.platform.texts().await.join("\n");
    assert!(
        texts.contains("话题已绑定会话"),
        "the bound-topic refusal: {texts}"
    );
}
