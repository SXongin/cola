//! `/settings` Session Config Option card, callbacks, capability gates and
//! Session Card entry (ADR-0147 ticket #1597).

use crate::backend::Backend;
use crate::backend::types::{
    SessionConfigOption, SessionConfigOptionChoice, SessionConfigOptionGroup, SessionConfigOptionKind,
    SessionConfigOptionValue,
};
use crate::bridge::snapshot::SnapshotData;
use crate::bridge::test_support::*;

fn choice(value: &str, name: &str, description: Option<&str>) -> SessionConfigOptionChoice {
    SessionConfigOptionChoice {
        value: value.into(),
        name: name.into(),
        description: description.map(str::to_string),
    }
}

fn sample_options() -> Vec<SessionConfigOption> {
    vec![
        SessionConfigOption {
            id: "speed".into(),
            name: "Speed".into(),
            description: Some("Response speed".into()),
            category: Some("other".into()),
            kind: SessionConfigOptionKind::Select,
            current_value: SessionConfigOptionValue::Select("fast".into()),
            options: vec![
                choice("fast", "Fast", Some("Low latency")),
                choice("balanced", "Balanced", None),
            ],
            groups: Vec::new(),
        },
        SessionConfigOption {
            id: "reasoning".into(),
            name: "Reasoning".into(),
            description: Some("Thinking depth".into()),
            category: Some("other".into()),
            kind: SessionConfigOptionKind::GroupedSelect,
            current_value: SessionConfigOptionValue::Select("high".into()),
            options: Vec::new(),
            groups: vec![
                SessionConfigOptionGroup {
                    group: "standard".into(),
                    name: "Standard".into(),
                    description: Some("Normal".into()),
                    options: vec![choice("low", "Low", None), choice("high", "High", None)],
                },
                SessionConfigOptionGroup {
                    group: "extended".into(),
                    name: "Extended".into(),
                    description: None,
                    options: vec![choice("max", "Max", None)],
                },
            ],
        },
        SessionConfigOption {
            id: "auto_approve".into(),
            name: "Auto approve".into(),
            description: Some("Skip permission cards".into()),
            category: Some("other".into()),
            kind: SessionConfigOptionKind::Boolean,
            current_value: SessionConfigOptionValue::Bool(true),
            options: Vec::new(),
            groups: Vec::new(),
        },
    ]
}

async fn settings_fixture(
    capabilities: crate::backend::AgentCapabilities,
    options: Option<Vec<SessionConfigOption>>,
) -> (
    tempfile::TempDir,
    std::sync::Arc<crate::bridge::handler::App>,
    std::sync::Arc<RecordingPlatform>,
    MockBackendHandle,
) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.capabilities = capabilities;
    if let Some(options) = options {
        backend.with_session_config_options("ses_test", options);
    }
    let calls = backend.set_config_option_calls.clone();
    let fail = backend.fail_set_config_option.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    (dir, app, platform, MockBackendHandle { calls, fail })
}

struct MockBackendHandle {
    calls: std::sync::Arc<tokio::sync::Mutex<Vec<SetConfigOptionCall>>>,
    fail: std::sync::Arc<tokio::sync::Mutex<Option<String>>>,
}

async fn reply_card_after_command(
    app: &std::sync::Arc<crate::bridge::handler::App>,
    platform: &RecordingPlatform,
    command: &str,
    message_id: &str,
) -> serde_json::Value {
    send_command(app, command, message_id).await;
    platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .expect("command reply card")
}

#[tokio::test]
async fn settings_card_pins_json_callbacks_and_selection_write() {
    let (_dir, app, platform, handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(sample_options())).await;
    let card = reply_card_after_command(&app, &platform, "/settings", "msg_settings").await;
    assert_eq!(card_header(&card), "⚙️ 会话设置");
    let text = card_text(&card);
    assert!(text.contains("`ses_test`"), "names the active Session: {text}");
    let speed = text.find("Speed").unwrap();
    let reasoning = text.find("Reasoning").unwrap();
    let boolean = text.find("Auto approve").unwrap();
    assert!(speed < reasoning && reasoning < boolean, "agent order: {text}");
    for expected in [
        "Response speed",
        "Thinking depth",
        "Skip permission cards",
        "Standard",
        "Normal",
        "Extended",
        "Fast",
        "Low latency",
        "Balanced",
        "Low",
        "High",
        "Max",
        "开启",
        "关闭",
    ] {
        assert!(
            text.contains(expected),
            "missing {expected:?} in /settings card: {text}"
        );
    }

    let pick = card_button_by_label(&card, "Balanced").expect("select button");
    assert_eq!(
        value_keys(&pick["value"]),
        [
            "action",
            "chat_id",
            "choice",
            "op",
            "page",
            "page_token",
            "thread_id"
        ]
    );
    assert_eq!(pick["value"]["action"], "settings");
    assert_eq!(pick["value"]["op"], "select");
    assert_eq!(pick["value"]["chat_id"], "chat_1");
    assert_eq!(pick["value"]["thread_id"], "chat_1");
    assert!(
        pick["value"]["choice"]
            .as_str()
            .is_some_and(|choice| !choice.is_empty())
    );
    assert!(
        pick["value"]["page_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
    );

    let ack = app
        .host_action(pick["value"].clone())
        .await
        .expect("select click acks");
    let updated = ack.card.expect("the updated settings card replaces the click");
    assert!(card_text(&updated).contains("当前：Balanced"), "{updated}");
    let calls = handle.calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "ses_test");
    assert_eq!(calls[0].1, "speed");
    assert_eq!(calls[0].2, SessionConfigOptionValue::Select("balanced".into()));

    let false_button = card_button_by_label(&updated, "关闭").expect("boolean false button");
    let ack = app
        .host_action(false_button["value"].clone())
        .await
        .expect("boolean click acks");
    assert!(ack.card.is_some());
    let calls = handle.calls.lock().await.clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].1, "auto_approve");
    assert_eq!(calls[1].2, SessionConfigOptionValue::Bool(false));
}

#[tokio::test]
async fn settings_command_and_clicks_obey_the_settings_capability_gate() {
    let mut capabilities = crate::backend::AgentCapabilities::full();
    capabilities.settings = false;
    let (_dir, app, platform, _handle) = settings_fixture(capabilities, Some(sample_options())).await;
    send_command(&app, "/settings", "msg_settings_absent").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("不提供会话设置") && text.contains("`/settings` 不可用"),
        "the command reports the absent surface: {text}"
    );
    assert!(
        platform
            .calls
            .lock()
            .await
            .iter()
            .all(|call| !matches!(call, PlatformCall::ReplyCard { .. })),
        "no empty settings card is posted"
    );
    let token = app.core.settings_pages.allocate_token();
    app.core.settings_pages.set_pages(
        &token,
        crate::bridge::settings_pages::SettingsPageOwner::new(
            &crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            "ses_test",
        ),
        vec!["msg_settings_card".into()],
    );
    app.core.settings_pages.set_choices(
        &token,
        vec![(
            "choice_key".into(),
            "speed".into(),
            SessionConfigOptionValue::Select("balanced".into()),
        )],
    );
    let ack = app
        .host_action(serde_json::json!({
            "action": "settings",
            "op": "select",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
            "choice": "choice_key",
            "page_token": token,
        }))
        .await;
    assert!(ack.is_none(), "a settings click on an absent surface is refused");
}

#[tokio::test]
async fn model_command_and_clicks_obey_the_models_capability_gate() {
    let mut capabilities = crate::backend::AgentCapabilities::full();
    capabilities.models = false;
    let (_dir, app, platform, _handle) = settings_fixture(capabilities, None).await;
    send_command(&app, "/model", "msg_model_absent").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("不提供模型选择") && text.contains("`/model` 不可用"),
        "the command reports the absent surface: {text}"
    );
    let ack = app
        .host_action(serde_json::json!({
            "action": "model",
            "level": "model",
            "chat_id": "chat_1",
            "thread_id": "chat_1",
            "value": "provider/model",
        }))
        .await;
    assert!(ack.is_none(), "a model click on an absent surface is refused");
}

#[tokio::test]
async fn dedicated_category_options_use_generic_seams_and_stay_out_of_settings() {
    let options = vec![
        SessionConfigOption {
            id: "mode".into(),
            name: "Mode".into(),
            description: Some("Session mode".into()),
            category: Some("mode".into()),
            kind: SessionConfigOptionKind::Select,
            current_value: SessionConfigOptionValue::Select("ask".into()),
            options: vec![choice("ask", "Ask", None), choice("plan", "Plan", None)],
            groups: Vec::new(),
        },
        SessionConfigOption {
            id: "reasoning".into(),
            name: "Reasoning".into(),
            description: Some("Thinking depth".into()),
            category: Some("thought_level".into()),
            kind: SessionConfigOptionKind::Select,
            current_value: SessionConfigOptionValue::Select("high".into()),
            options: vec![choice("low", "Low", None), choice("high", "High", None)],
            groups: Vec::new(),
        },
        SessionConfigOption {
            id: "speed".into(),
            name: "Speed".into(),
            description: Some("Response speed".into()),
            category: Some("other".into()),
            kind: SessionConfigOptionKind::Select,
            current_value: SessionConfigOptionValue::Select("fast".into()),
            options: vec![choice("fast", "Fast", None), choice("balanced", "Balanced", None)],
            groups: Vec::new(),
        },
    ];
    let mut backend = MockBackend::new(realistic_parts());
    backend.capabilities = crate::backend::AgentCapabilities::full();
    backend.with_session_config_options("ses_test", options);
    let calls = backend.set_config_option_calls.clone();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let mode = Backend::session_mode_option(&*app.client, "ses_test", None)
        .await
        .expect("mode read")
        .expect("mode option");
    assert_eq!(mode.id, "mode");
    let updated = Backend::set_session_mode(&*app.client, "ses_test", "plan", None)
        .await
        .expect("mode write")
        .expect("updated mode option");
    assert_eq!(
        updated.current_value,
        SessionConfigOptionValue::Select("plan".into())
    );
    let recorded = calls.lock().await.clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].1, "mode");
    assert_eq!(recorded[0].2, SessionConfigOptionValue::Select("plan".into()));

    let thought = Backend::session_thought_level_option(&*app.client, "ses_test", None)
        .await
        .expect("thought read")
        .expect("thought_level option");
    assert_eq!(thought.id, "reasoning");

    let card = reply_card_after_command(&app, &platform, "/settings", "msg_settings_categories").await;
    let text = card_text(&card);
    assert!(text.contains("Speed"), "settings keeps generic options: {text}");
    assert!(
        !text.contains("Mode") && !text.contains("Reasoning"),
        "settings excludes mode and thought_level options: {text}"
    );
}

#[tokio::test]
async fn session_card_shows_the_config_summary_entry_only_for_settings_options() {
    let make_read = |options: Option<Vec<SessionConfigOption>>| {
        let mut read = SnapshotData {
            session_id: "ses_test".into(),
            directory: "/work".into(),
            status: Some(crate::backend::types::SessionStatus::Idle),
            waiting: false,
            pending: Vec::new(),
            tail: Vec::new(),
            newest_user_anchor: None,
            newest_user_is_cola_authored: false,
            capabilities: None,
            thread_settings: None,
            config_options: options,
        };
        read.config_options = read.config_options.take();
        read
    };
    let read = make_read(Some(sample_options()));
    let card = crate::feishu::card::session::build_idle_card(&read);
    let text = card_text(&card);
    assert!(text.contains("**会话设置**"), "{text}");
    assert!(text.contains("Speed：Fast"), "{text}");
    assert!(text.contains("Auto approve：开启"), "{text}");
    assert!(
        text.contains("`/settings`"),
        "the entry points to /settings: {text}"
    );

    let model_only = vec![SessionConfigOption {
        id: "model".into(),
        name: "Model".into(),
        description: None,
        category: Some("model".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("m".into()),
        options: vec![choice("m", "M", None)],
        groups: Vec::new(),
    }];
    for absent in [make_read(None), make_read(Some(model_only))] {
        let text = card_text(&crate::feishu::card::session::build_idle_card(&absent));
        assert!(
            !text.contains("**会话设置**"),
            "no entry without /settings options: {text}"
        );
    }
}

#[tokio::test]
async fn card_read_summarizes_session_config_options() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", sample_options());
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    send_command(&app, "/card", "msg_card_settings").await;
    let cards = platform.replied_cards().await;
    let card = cards.last().expect("a Session Card is posted");
    let text = card_text(card);
    assert!(text.contains("**会话设置**：Speed：Fast"), "{text}");
    assert!(text.contains("Reasoning：High"), "{text}");
    assert!(text.contains("Auto approve：开启"), "{text}");
    assert!(text.contains("`/settings`"), "{text}");
}

fn bool_option(index: usize) -> SessionConfigOption {
    SessionConfigOption {
        id: format!("flag_{index}"),
        name: format!("Boolean option {index}"),
        description: Some(format!("Boolean description {index}")),
        category: Some("other".into()),
        kind: SessionConfigOptionKind::Boolean,
        current_value: SessionConfigOptionValue::Bool(index.is_multiple_of(2)),
        options: Vec::new(),
        groups: Vec::new(),
    }
}

fn many_option() -> SessionConfigOption {
    SessionConfigOption {
        id: "big_choice".into(),
        name: "Big choice".into(),
        description: Some("Many choices".into()),
        category: Some("other".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("choice_0".into()),
        options: (0..250)
            .map(|index| choice(&format!("choice_{index}"), &format!("Choice {index}"), None))
            .collect(),
        groups: Vec::new(),
    }
}

async fn all_fit(cards: &[serde_json::Value]) {
    assert!(!cards.is_empty(), "at least one settings card");
    for (index, card) in cards.iter().enumerate() {
        assert!(
            crate::feishu::card::session::fits_card(card),
            "settings card {index} exceeds Feishu budget: {} bytes, {} components",
            card.to_string().len(),
            crate::feishu::card::session::card_components(card)
        );
        assert!(
            crate::feishu::card::session::card_components(card) <= crate::feishu::card::MAX_CARD_COMPONENTS,
            "card {index} exceeds component ceiling"
        );
    }
}

#[tokio::test]
async fn large_settings_cards_split_within_feishu_limits() {
    let mut options = (0..70).map(bool_option).collect::<Vec<_>>();
    options.push(many_option());
    let (_dir, app, platform, _handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(options)).await;
    for index in 0..20 {
        platform
            .reply_ids
            .lock()
            .unwrap()
            .push_back(format!("msg_page_{index}"));
    }
    send_command(&app, "/settings", "msg_large_settings").await;
    let cards: Vec<serde_json::Value> = platform
        .calls
        .lock()
        .await
        .iter()
        .filter_map(|call| match call {
            PlatformCall::ReplyCard { card, .. } => Some(card.clone()),
            _ => None,
        })
        .collect();
    assert!(cards.len() > 1, "large option set pages across multiple cards");
    all_fit(&cards).await;
    let joined = cards.iter().map(card_text).collect::<Vec<_>>().join("\n");
    for index in [0usize, 34, 69] {
        assert!(
            joined.contains(&format!("Boolean option {index}")),
            "option {index} missing across pages"
        );
    }
    for index in [0usize, 125, 249] {
        assert!(
            joined.contains(&format!("Choice {index}")),
            "choice {index} missing across pages"
        );
    }

    let page_two_card = cards
        .iter()
        .find(|card| card_text(card).contains("（第 2 /"))
        .cloned()
        .expect("a second page card");
    let page_two_button = card_buttons(&page_two_card)
        .into_iter()
        .find(|button| button["value"]["action"] == "settings" && button["value"]["page"] == 1)
        .expect("a settings control on the second page")
        .clone();
    let posts_before = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::ReplyCard { .. } | PlatformCall::SendCard { .. }
            )
        })
        .count();
    let sibling_updates_before = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::UpdateMessage { message_id, .. } if message_id == "msg_page_0"
            )
        })
        .count();
    let ack = app
        .host_action_on_message(page_two_button["value"].clone(), "msg_page_1")
        .await
        .expect("large settings click acks");
    let ack_card = ack.card.expect("clicked page returns its updated card");
    assert!(
        crate::feishu::card::session::fits_card(&ack_card),
        "rebuilt settings card must also fit"
    );
    let total_pages = cards.len();
    assert!(
        card_text(&ack_card).contains(&format!("（第 2 / {total_pages} 页）")),
        "clicking page 2 returns updated page 2: {}",
        card_text(&ack_card)
    );
    let posts_after = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::ReplyCard { .. } | PlatformCall::SendCard { .. }
            )
        })
        .count();
    assert_eq!(
        posts_before, posts_after,
        "a same-layout click must not repost pages"
    );
    wait_for("sibling settings page patched after click", || async {
        let updates = platform
            .calls
            .lock()
            .await
            .iter()
            .filter(|call| {
                matches!(
                    call,
                    PlatformCall::UpdateMessage { message_id, .. } if message_id == "msg_page_0"
                )
            })
            .count();
        (updates > sibling_updates_before).then_some(())
    })
    .await;
}

#[tokio::test]
async fn settings_click_reports_failure_and_refuses_stale_session() {
    let (_dir, app, platform, handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(sample_options())).await;
    let card = reply_card_after_command(&app, &platform, "/settings", "msg_settings").await;
    *handle.fail.lock().await = Some("write boom".to_string());
    let pick = card_button_by_label(&card, "Fast").expect("speed button").clone();
    let ack = app
        .host_action(pick["value"].clone())
        .await
        .expect("failed click still acks");
    assert!(ack.card.is_none());
    assert!(
        ack.toast
            .as_deref()
            .unwrap_or_default()
            .contains("修改会话设置失败"),
        "{:?}",
        ack.toast
    );
    assert_eq!(
        handle.calls.lock().await.len(),
        1,
        "the failed write was attempted"
    );

    let (_dir, app, platform, handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(sample_options())).await;
    let card = reply_card_after_command(&app, &platform, "/settings", "msg_settings_stale").await;
    let pick = card_button_by_label(&card, "Fast").expect("speed button").clone();
    let mut other = crate::config::SessionEntry::new(
        crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "ses_other",
        fixture_dir("work"),
    );
    other.origin = crate::config::ThreadOrigin::Unknown;
    seed_entry(&app, other).await;
    let ack = app
        .host_action(pick["value"].clone())
        .await
        .expect("stale click acks");
    assert!(ack.card.is_none());
    assert!(
        ack.toast
            .as_deref()
            .unwrap_or_default()
            .contains("当前会话已切换"),
        "{:?}",
        ack.toast
    );
    assert!(
        handle.calls.lock().await.is_empty(),
        "a stale click must not write the old session"
    );
}

#[tokio::test]
async fn slow_settings_and_model_config_picks_ack_early_and_patch_after_completion() {
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", sample_options());
    backend
        .set_config_option_delay_ms
        .store(1500, std::sync::atomic::Ordering::SeqCst);
    let surface = crate::backend::types::ModelSurface {
        current: None,
        scopes: vec![crate::backend::types::ModelScope {
            id: "model".into(),
            title: "Model".into(),
            changeable: crate::backend::types::ChangeScope::ThisTurn,
            pick: crate::backend::types::PickKind::ConfigOption,
            options: vec![{
                let mut option = crate::backend::types::ModelOption::new("model-a");
                option.value = Some("model-a".into());
                option
            }],
            note: None,
            free_text: None,
            intro: None,
        }],
    };
    backend.model_surface = Some(surface);
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let calls = backend.set_config_option_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let card = reply_card_after_command(&app, &platform, "/settings", "msg_settings_slow").await;
    let pick = card_button_by_label(&card, "Balanced")
        .expect("speed balanced button")
        .clone();
    let started = std::time::Instant::now();
    let ack = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        app.host_action_on_message(pick["value"].clone(), "msg_settings_slow_card"),
    )
    .await
    .expect("slow settings click must return within Feishu callback budget")
    .expect("click acks");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert!(
        card_text(ack.card.as_ref().expect("progress card")).contains("正在更新会话设置"),
        "slow click acks with a progress card"
    );
    wait_for("slow settings update patches clicked card", || async {
        let calls = platform.calls.lock().await;
        calls
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card }
                    if message_id == "msg_settings_slow_card" =>
                {
                    card_text(card).contains("当前：Balanced")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;

    let card = reply_card_after_command(&app, &platform, "/model", "msg_model_slow").await;
    let pick = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["action"] == "model")
        .expect("model option button")
        .clone();
    let started = std::time::Instant::now();
    let ack = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        app.host_action_on_message(pick["value"].clone(), "msg_model_slow_card"),
    )
    .await
    .expect("slow model click must return within Feishu callback budget")
    .expect("click acks");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert!(
        card_text(ack.card.as_ref().expect("progress card")).contains("正在更新模型"),
        "slow model click acks with a progress card"
    );
    wait_for("slow model update patches clicked card", || async {
        let calls = platform.calls.lock().await;
        calls
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_model_slow_card" => {
                    card_text(card).contains("Model")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
    assert_eq!(
        calls.lock().await.len(),
        2,
        "both slow writes completed without being dropped"
    );
}

#[tokio::test]
async fn settings_page_growth_tracks_new_pages_and_does_not_repost() {
    let initial = (0..40).map(bool_option).collect::<Vec<_>>();
    let grown = (0..100).map(bool_option).collect::<Vec<_>>();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", initial);
    *backend.set_config_option_result.lock().await = Some(grown);
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    for index in 0..8 {
        platform
            .reply_ids
            .lock()
            .unwrap()
            .push_back(format!("msg_g{index}"));
    }
    send_command(&app, "/settings", "msg_growth_start").await;
    let initial_cards = platform.replied_cards().await;
    let initial_pages = initial_cards.len();
    assert_eq!(initial_pages, 2, "fixture starts with two pages");

    let first_page = initial_cards[0].clone();
    let trigger = card_buttons(&first_page)
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("first page control")
        .clone();
    let ack = app
        .host_action_on_message(trigger["value"].clone(), "msg_g0")
        .await
        .expect("growth click acks");
    assert!(ack.card.is_some());
    wait_for("growth sends the new pages", || async {
        (platform.replied_cards().await.len() >= 4).then_some(())
    })
    .await;
    wait_for("growth page cards appear", || async {
        let cards = platform.replied_cards().await;
        cards
            .iter()
            .any(|card| card_text(card).contains("（第 3 / 4 页）"))
            .then_some(())
    })
    .await;

    let page_three_card = platform
        .replied_cards()
        .await
        .into_iter()
        .find(|card| card_text(card).contains("（第 3 / 4 页）"))
        .expect("page 3 card");
    let button = card_buttons(&page_three_card)
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("page 3 control")
        .clone();
    let posts_before = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::ReplyCard { .. } | PlatformCall::SendCard { .. }
            )
        })
        .count();
    let sibling_updates_before = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::UpdateMessage { message_id, .. } if message_id == "msg_g3"
            )
        })
        .count();
    let ack = app
        .host_action_on_message(button["value"].clone(), "msg_g2")
        .await
        .expect("page 3 click acks");
    let ack_card = ack.card.expect("updated page 3");
    assert!(
        card_text(&ack_card).contains("（第 3 / 4 页）"),
        "clicking a grown page returns that page updated: {}",
        card_text(&ack_card)
    );
    let posts_after = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| {
            matches!(
                call,
                PlatformCall::ReplyCard { .. } | PlatformCall::SendCard { .. }
            )
        })
        .count();
    assert_eq!(
        posts_before, posts_after,
        "clicking a tracked grown page must not repost pages"
    );
    wait_for("grown sibling page is tracked and patched", || async {
        let updates = platform
            .calls
            .lock()
            .await
            .iter()
            .filter(|call| {
                matches!(
                    call,
                    PlatformCall::UpdateMessage { message_id, .. } if message_id == "msg_g3"
                )
            })
            .count();
        (updates > sibling_updates_before).then_some(())
    })
    .await;
}

#[tokio::test]
async fn realistic_long_message_ids_stay_within_card_budget() {
    let options = (0..70).map(bool_option).collect::<Vec<_>>();
    let (_dir, app, platform, _handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(options)).await;
    for index in 0..20 {
        platform
            .reply_ids
            .lock()
            .unwrap()
            .push_back(format!("om_{}x{index:03}", "0123456789abcdef".repeat(4)));
    }
    send_command(&app, "/settings", "msg_long_ids").await;
    let cards = platform.replied_cards().await;
    assert!(cards.len() > 1);
    all_fit(&cards).await;
    let button = card_buttons(&cards[0])
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("settings control")
        .clone();
    assert!(
        !button["value"].to_string().contains("page_messages"),
        "tracked page ids stay out of card payloads: {}",
        button["value"]
    );
    let ack = app
        .host_action_on_message(button["value"].clone(), "om_long_click")
        .await
        .expect("long-id click acks");
    if let Some(card) = ack.card {
        assert!(
            crate::feishu::card::session::fits_card(&card),
            "ack card with long tracked ids must fit"
        );
    }
}

#[tokio::test]
async fn slow_model_config_failure_patches_an_error_card() {
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", sample_options());
    backend
        .set_config_option_delay_ms
        .store(1500, std::sync::atomic::Ordering::SeqCst);
    *backend.fail_set_config_option.lock().await = Some("model write failed".to_string());
    backend.model_surface = Some(crate::backend::types::ModelSurface {
        current: None,
        scopes: vec![crate::backend::types::ModelScope {
            id: "model".into(),
            title: "Model".into(),
            changeable: crate::backend::types::ChangeScope::ThisTurn,
            pick: crate::backend::types::PickKind::ConfigOption,
            options: vec![{
                let mut option = crate::backend::types::ModelOption::new("model-a");
                option.value = Some("model-a".into());
                option
            }],
            note: None,
            free_text: None,
            intro: None,
        }],
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    let card = reply_card_after_command(&app, &platform, "/model", "msg_model_fail").await;
    let pick = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["action"] == "model")
        .expect("model option button")
        .clone();
    let started = std::time::Instant::now();
    let ack = app
        .host_action_on_message(pick["value"].clone(), "msg_model_fail_click")
        .await
        .expect("slow failing model click acks");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert!(
        card_text(ack.card.as_ref().expect("progress card")).contains("正在更新模型"),
        "progress card on slow failing pick"
    );
    wait_for("slow model failure patches error card", || async {
        platform
            .calls
            .lock()
            .await
            .iter()
            .any(|call| match call {
                PlatformCall::UpdateMessage { message_id, card } if message_id == "msg_model_fail_click" => {
                    card_text(card).contains("切换模型失败")
                }
                _ => false,
            })
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn unknown_token_after_restart_fails_closed_without_reposting() {
    let (_dir, app_one, platform_one, _handle_one) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(sample_options())).await;
    send_command(&app_one, "/settings", "msg_old_settings").await;
    let old_card = platform_one
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("old settings card");
    let old_button = card_buttons(&old_card)
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("old settings button")
        .clone();
    let old_token = old_button["value"]["page_token"]
        .as_str()
        .expect("page token")
        .to_string();

    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", sample_options());
    let calls = backend.set_config_option_calls.clone();
    let (app_two, platform_two) = build_app(cfg, backend).await;
    seed_session(&app_two, "ses_test", &fixture_dir("work")).await;
    let ack = app_two
        .host_action_on_message(old_button["value"].clone(), "msg_old_click")
        .await
        .expect("stale click still acks");
    let card = ack.card.expect("expired card result");
    assert!(
        card_text(&card).contains("过期"),
        "expired token shows a stale notice: {}",
        card_text(&card)
    );
    assert!(
        ack.toast.as_deref().unwrap_or_default().contains("过期"),
        "{:?}",
        ack.toast
    );
    assert!(
        calls.lock().await.is_empty(),
        "unknown token must not write the backend"
    );
    assert!(
        platform_two.calls.lock().await.iter().all(|call| !matches!(
            call,
            PlatformCall::ReplyCard { .. }
                | PlatformCall::SendCard { .. }
                | PlatformCall::UpdateMessage { .. }
        )),
        "unknown token must not repost or patch any card"
    );
    let owner = crate::bridge::settings_pages::SettingsPageOwner::new(
        &crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "ses_test",
    );
    assert!(
        app_two.core.settings_pages.lookup(&old_token, &owner).is_err(),
        "unknown token is not auto-created into the store"
    );
}

#[tokio::test]
async fn wrong_owner_page_token_is_rejected() {
    let (_dir, app, platform, handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(sample_options())).await;
    send_command(&app, "/settings", "msg_owner_settings").await;
    let card = platform
        .replied_cards()
        .await
        .into_iter()
        .next()
        .expect("settings card");
    let mut button = card_buttons(&card)
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("settings button")
        .clone();
    let mut value = button["value"].clone();
    value["chat_id"] = serde_json::json!("chat_other");
    button["value"] = value;
    let ack = app
        .host_action_on_message(button["value"].clone(), "msg_wrong_owner")
        .await
        .expect("wrong owner acks");
    let card = ack.card.expect("wrong owner card");
    assert!(
        card_text(&card).contains("其他会话"),
        "wrong owner is rejected: {}",
        card_text(&card)
    );
    assert!(
        handle.calls.lock().await.is_empty(),
        "wrong owner token must not write the backend"
    );
}

#[tokio::test]
async fn settings_page_token_eviction_fails_closed() {
    let (_dir, app, _platform, _handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(sample_options())).await;
    let store = Arc::clone(&app.core.settings_pages);
    let owner = crate::bridge::settings_pages::SettingsPageOwner::new(
        &crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "ses_test",
    );
    let first = store.allocate_token();
    store.set_pages(&first, owner.clone(), vec!["msg_first".into()]);
    for _ in 0..128 {
        let token = store.allocate_token();
        store.set_pages(&token, owner.clone(), vec!["msg_other".into()]);
    }
    assert_eq!(
        store.begin_action_click(
            &first,
            &crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            "choice_key"
        ),
        Err(crate::bridge::settings_pages::PageTokenError::Unknown),
        "an evicted token fails closed"
    );
}

async fn growth_fixture() -> (
    tempfile::TempDir,
    std::sync::Arc<App>,
    std::sync::Arc<RecordingPlatform>,
) {
    let initial = (0..40).map(bool_option).collect::<Vec<_>>();
    let grown = (0..100).map(bool_option).collect::<Vec<_>>();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", initial);
    *backend.set_config_option_result.lock().await = Some(grown);
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    for index in 0..8 {
        platform
            .reply_ids
            .lock()
            .unwrap()
            .push_back(format!("msg_g{index}"));
    }
    (dir, app, platform)
}

#[tokio::test]
async fn click_during_inflight_growth_send_does_not_duplicate_pages() {
    let (_dir, app, platform) = growth_fixture().await;
    send_command(&app, "/settings", "msg_growth_race_start").await;
    let initial_cards = platform.replied_cards().await;
    assert_eq!(initial_cards.len(), 2);
    let first_button = card_buttons(&initial_cards[0])
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("page 1 control")
        .clone();
    let second_card = platform
        .replied_cards()
        .await
        .into_iter()
        .find(|card| card_text(card).contains("（第 2 / 2 页）"))
        .expect("page 2 card");
    let second_button = card_buttons(&second_card)
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("page 2 control")
        .clone();
    let (entered, release) = platform.pause("reply", "msg_g0");
    let ack_a = app
        .host_action_on_message(first_button["value"].clone(), "msg_g0")
        .await
        .expect("click A acks");
    assert!(ack_a.card.is_some());
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("growth page send is in flight");
    let ack_b = app
        .host_action_on_message(second_button["value"].clone(), "msg_g1")
        .await
        .expect("click B acks");
    assert!(ack_b.card.is_some());
    release.notify_one();
    wait_for("both growth pages land once", || async {
        let cards = platform.replied_cards().await;
        let page3 = cards
            .iter()
            .filter(|card| card_text(card).contains("（第 3 / 4 页）"))
            .count();
        let page4 = cards
            .iter()
            .filter(|card| card_text(card).contains("（第 4 / 4 页）"))
            .count();
        (page3 == 1 && page4 == 1).then_some(())
    })
    .await;
    let cards = platform.replied_cards().await;
    assert_eq!(
        cards
            .iter()
            .filter(|card| card_text(card).contains("（第 3 / 4 页）"))
            .count(),
        1,
        "page 3 must be sent exactly once across concurrent clicks"
    );
    assert_eq!(
        cards
            .iter()
            .filter(|card| card_text(card).contains("（第 4 / 4 页）"))
            .count(),
        1,
        "page 4 must be sent exactly once across concurrent clicks"
    );
    let token = first_button["value"]["page_token"].as_str().unwrap().to_string();
    let owner = crate::bridge::settings_pages::SettingsPageOwner::new(
        &crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "ses_test",
    );
    let slots = app
        .core
        .settings_pages
        .lookup(&token, &owner)
        .expect("token tracked");
    assert_eq!(slots.len(), 4, "all grown pages are tracked");
    assert!(
        slots
            .iter()
            .all(|slot| matches!(slot, crate::bridge::settings_pages::PageSlot::Written(_))),
        "every page has a recorded message id: {slots:?}"
    );
    let calls = platform.calls.lock().await;
    for message_id in ["msg_g0", "msg_g1", "msg_g2"] {
        assert!(
            calls.iter().any(|call| matches!(
                call,
                PlatformCall::UpdateMessage { message_id: id, .. } if id == message_id
            )),
            "tracked page {message_id} must be patched after the concurrent clicks"
        );
    }
}

#[tokio::test]
async fn after_send_growth_page_is_marked_ambiguous_and_not_reposted() {
    let (_dir, app, platform) = growth_fixture().await;
    send_command(&app, "/settings", "msg_growth_after_send").await;
    let cards = platform.replied_cards().await;
    assert_eq!(cards.len(), 2);
    let button = card_buttons(&cards[0])
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("page 1 control")
        .clone();
    platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::AfterSend);
    let ack = app
        .host_action_on_message(button["value"].clone(), "msg_g0")
        .await
        .expect("first click acks");
    assert!(ack.card.is_some());
    wait_for("ambiguous growth page attempt recorded", || async {
        let count = platform
            .calls
            .lock()
            .await
            .iter()
            .filter(|call| matches!(call, PlatformCall::ReplyCard { .. }))
            .count();
        (count >= 3).then_some(())
    })
    .await;
    let token = button["value"]["page_token"].as_str().unwrap().to_string();
    let owner = crate::bridge::settings_pages::SettingsPageOwner::new(
        &crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "ses_test",
    );
    let slots = app
        .core
        .settings_pages
        .lookup(&token, &owner)
        .expect("token tracked");
    assert_eq!(
        slots.get(2),
        Some(&crate::bridge::settings_pages::PageSlot::Ambiguous),
        "accepted-but-lost create is tracked as ambiguous: {slots:?}"
    );

    let posts_before = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| matches!(call, PlatformCall::ReplyCard { .. }))
        .count();
    let next_button = card_buttons(&cards[0])
        .into_iter()
        .find(|button| button["value"]["action"] == "settings")
        .expect("page 1 control")
        .clone();
    let ack = app
        .host_action_on_message(next_button["value"].clone(), "msg_g0")
        .await
        .expect("second click acks");
    assert!(ack.card.is_some());
    wait_for("remaining growth page is sent once", || async {
        let count = platform
            .calls
            .lock()
            .await
            .iter()
            .filter(|call| matches!(call, PlatformCall::ReplyCard { .. }))
            .count();
        (count > posts_before).then_some(())
    })
    .await;
    let posts_after = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| matches!(call, PlatformCall::ReplyCard { .. }))
        .count();
    assert_eq!(
        posts_after - posts_before,
        1,
        "the ambiguous page is not retried; only the next missing page is sent"
    );
    let slots = app
        .core
        .settings_pages
        .lookup(&token, &owner)
        .expect("token tracked");
    assert_eq!(
        slots.get(2),
        Some(&crate::bridge::settings_pages::PageSlot::Ambiguous),
        "ambiguous slot stays suppressed: {slots:?}"
    );
    assert!(
        matches!(
            slots.get(3),
            Some(crate::bridge::settings_pages::PageSlot::Written(_))
        ),
        "page 4 is tracked after its send: {slots:?}"
    );
}

#[tokio::test]
async fn overlapping_settings_clicks_serialize_writes_and_latest_wins() {
    use std::sync::atomic::Ordering;
    let options = vec![SessionConfigOption {
        id: "speed".into(),
        name: "Speed".into(),
        description: Some("Response speed".into()),
        category: Some("other".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("fast".into()),
        options: vec![
            choice("fast", "Fast", None),
            choice("balanced", "Balanced", None),
            choice("slow", "Slow", None),
        ],
        groups: Vec::new(),
    }];
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", options);
    let gate_slot = backend.session_supports_settings_gate.clone();
    let entered = backend.session_supports_settings_gate_entered.clone();
    let calls = backend.set_config_option_calls.clone();
    let stored = backend.session_config_options.clone();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    let card = reply_card_after_command(&app, &platform, "/settings", "msg_overlap").await;
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    *gate_slot.lock().unwrap() = Some(std::sync::Arc::clone(&gate));
    let older_button = card_button_by_label(&card, "Balanced")
        .expect("older speed button")
        .clone();
    let newer_button = card_button_by_label(&card, "Slow")
        .expect("newer speed button")
        .clone();

    let older = tokio::spawn({
        let app = std::sync::Arc::clone(&app);
        let value = older_button["value"].clone();
        async move { app.host_action_on_message(value, "msg_overlap").await }
    });
    wait_for("older settings click parked before write", || async {
        (entered.load(Ordering::SeqCst) == 1).then_some(())
    })
    .await;
    let newer = app
        .host_action_on_message(newer_button["value"].clone(), "msg_overlap")
        .await
        .expect("newer click acks");
    let newer_card = newer.card.expect("newer click returns its updated card");
    assert!(
        card_text(&newer_card).contains("当前：Slow"),
        "newer click's card reflects the newest value: {}",
        card_text(&newer_card)
    );
    gate.add_permits(1);
    let older = older
        .await
        .expect("older click joins")
        .expect("older click returns");
    assert!(older.card.is_none(), "superseded older click does not repaint");
    assert!(
        older.toast.as_deref().unwrap_or_default().contains("最新操作"),
        "older click reports it was superseded: {:?}",
        older.toast
    );

    let recorded = calls.lock().await.clone();
    assert_eq!(recorded.len(), 1, "only the newer click writes: {recorded:?}");
    assert_eq!(
        recorded[0].2,
        SessionConfigOptionValue::Select("slow".into()),
        "the last write equals the newer click"
    );
    let state = stored
        .lock()
        .await
        .get("ses_test")
        .cloned()
        .expect("options remain");
    let speed = state.iter().find(|option| option.id == "speed").expect("speed");
    assert_eq!(
        speed.current_value,
        SessionConfigOptionValue::Select("slow".into()),
        "agent state reflects the newer click, not the stale older value"
    );
}

#[tokio::test]
async fn model_text_config_read_error_refuses_without_legacy_override() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", sample_options());
    *backend.fail_session_config_options.lock().await = Some("config read failed".to_string());
    let calls = backend.set_config_option_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    send_command(
        &app,
        "/model opencode-go/deepseek-v4-flash",
        "msg_model_read_fail",
    )
    .await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("读取模型配置失败") && text.contains("config read failed"),
        "the read failure is surfaced clearly: {text}"
    );
    assert!(
        !text.contains("下一条消息开始生效") && !text.contains("Model:"),
        "read failure must not fall through to legacy success: {text}"
    );
    let key = crate::config::ThreadKey::new("chat_1".into(), "chat_1".into());
    let entry = app
        .sessions
        .lock()
        .await
        .get_active(&key)
        .cloned()
        .expect("session mapping remains");
    assert!(
        entry.model.is_none(),
        "no legacy mirror override is recorded: {:?}",
        entry.model
    );
    assert!(
        calls.lock().await.is_empty(),
        "no config-option write happens when the read failed"
    );
}

#[tokio::test]
async fn huge_choice_value_and_option_id_stay_within_card_budget_and_write_exact_value() {
    let limit = crate::feishu::card::MAX_CARD_JSON_CHARS;
    let huge_value = format!("value_{}", "v".repeat(limit + 256));
    let huge_id = format!("option_{}", "i".repeat(limit + 128));
    let huge_name = format!("OptionName_{}", "N".repeat(limit + 32));
    let huge_description = "D".repeat(limit + 64);
    let huge_choice_name = format!("HugeChoice_{}", "L".repeat(limit + 96));
    let huge_choice_description = "E".repeat(limit + 128);
    let options = vec![SessionConfigOption {
        id: huge_id.clone(),
        name: huge_name,
        description: Some(huge_description),
        category: Some("other".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("small".into()),
        options: vec![
            choice(&huge_value, &huge_choice_name, Some(&huge_choice_description)),
            choice("small", "Small", None),
        ],
        groups: Vec::new(),
    }];
    let (_dir, app, platform, handle) =
        settings_fixture(crate::backend::AgentCapabilities::full(), Some(options)).await;
    send_command(&app, "/settings", "msg_huge_settings").await;
    let cards = platform.replied_cards().await;
    assert!(!cards.is_empty());
    all_fit(&cards).await;
    for card in &cards {
        assert!(card.to_string().len() <= limit);
        for button in card_buttons(card) {
            let payload = button["value"].to_string();
            assert!(payload.len() < 512, "callback payload stays tiny: {payload}");
            assert!(!payload.contains("value_vv"), "huge value stays out of card");
        }
    }
    let huge_button = card_buttons(&cards[0])
        .into_iter()
        .find(|button| {
            button["value"]["action"] == "settings"
                && button["text"]["content"]
                    .as_str()
                    .is_some_and(|label| label.starts_with("HugeChoice_"))
        })
        .expect("huge choice button")
        .clone();
    let ack = app
        .host_action_on_message(huge_button["value"].clone(), "msg_huge_click")
        .await
        .expect("huge choice click acks");
    if let Some(card) = ack.card {
        assert!(crate::feishu::card::session::fits_card(&card));
        assert!(card.to_string().len() <= limit);
        for button in card_buttons(&card) {
            assert!(button["value"].to_string().len() < 512);
        }
    }
    let calls = handle.calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "exactly one config-option write: {calls:?}");
    assert_eq!(calls[0].0, "ses_test");
    assert_eq!(calls[0].1, huge_id);
    assert_eq!(calls[0].2, SessionConfigOptionValue::Select(huge_value));
}

#[test]
fn oversized_single_button_is_not_emitted() {
    let huge = "c".repeat(crate::feishu::card::MAX_CARD_JSON_CHARS + 256);
    let key = crate::config::ThreadKey::new(huge.clone(), huge);
    let built = crate::feishu::card::settings::build_settings_cards(
        &key,
        "ses_test",
        &sample_options(),
        "token1234567890",
    );
    assert!(!built.cards.is_empty());
    for (index, card) in built.cards.iter().enumerate() {
        assert!(
            crate::feishu::card::session::fits_card(card),
            "card {index} must fit even when a single button cannot: {} bytes",
            card.to_string().len()
        );
        assert!(card.to_string().len() <= crate::feishu::card::MAX_CARD_JSON_CHARS);
        for button in card_buttons(card) {
            assert!(
                button["value"].to_string().len() < 512,
                "no oversized callback payload is emitted"
            );
        }
    }
    assert!(
        built
            .cards
            .iter()
            .any(|card| card_text(card).contains("超出卡片大小限制")),
        "the impossible choices render a bounded refusal notice"
    );
}

#[tokio::test]
async fn removed_choice_key_fails_closed_as_stale_while_unchanged_choice_stays_valid() {
    let options = vec![SessionConfigOption {
        id: "speed".into(),
        name: "Speed".into(),
        description: None,
        category: Some("other".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("fast".into()),
        options: vec![choice("fast", "Fast", None), choice("balanced", "Balanced", None)],
        groups: Vec::new(),
    }];
    let replacement = vec![SessionConfigOption {
        id: "speed".into(),
        name: "Speed".into(),
        description: None,
        category: Some("other".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("fast".into()),
        options: vec![choice("fast", "Fast", None)],
        groups: Vec::new(),
    }];
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", options);
    *backend.set_config_option_result.lock().await = Some(replacement);
    let calls = backend.set_config_option_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    let card = reply_card_after_command(&app, &platform, "/settings", "msg_stale_choice").await;
    let fast = card_button_by_label(&card, "Fast").expect("fast button").clone();
    let balanced = card_button_by_label(&card, "Balanced")
        .expect("balanced button")
        .clone();

    let ack = app
        .host_action_on_message(fast["value"].clone(), "msg_stale_choice_click")
        .await
        .expect("fast click acks");
    assert!(ack.card.is_some());
    assert_eq!(calls.lock().await.len(), 1);

    let ack = app
        .host_action_on_message(balanced["value"].clone(), "msg_stale_choice_click")
        .await
        .expect("removed choice still acks with a stale notice");
    let card = ack.card.expect("stale notice card");
    assert!(card_text(&card).contains("过期"), "{}", card_text(&card));
    assert_eq!(
        calls.lock().await.len(),
        1,
        "a removed choice key must not write the backend"
    );

    let ack = app
        .host_action_on_message(fast["value"].clone(), "msg_stale_choice_click")
        .await
        .expect("unchanged choice key remains valid");
    assert!(ack.card.is_some());
    assert_eq!(calls.lock().await.len(), 2);
}

#[tokio::test]
async fn older_card_click_loses_to_newer_card_selection_for_same_session() {
    use std::sync::atomic::Ordering;
    let options = vec![SessionConfigOption {
        id: "speed".into(),
        name: "Speed".into(),
        description: Some("Response speed".into()),
        category: Some("other".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("fast".into()),
        options: vec![
            choice("fast", "Fast", None),
            choice("balanced", "Balanced", None),
            choice("slow", "Slow", None),
        ],
        groups: Vec::new(),
    }];
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", options);
    let gate_slot = backend.session_supports_settings_gate.clone();
    let entered = backend.session_supports_settings_gate_entered.clone();
    let calls = backend.set_config_option_calls.clone();
    let stored = backend.session_config_options.clone();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    platform
        .reply_ids
        .lock()
        .unwrap()
        .extend(["msg_overlap_old".to_string(), "msg_overlap_new".to_string()]);

    send_command(&app, "/settings", "msg_overlap_old_cmd").await;
    send_command(&app, "/settings", "msg_overlap_new_cmd").await;
    let cards = platform.replied_cards().await;
    assert_eq!(cards.len(), 2, "two distinct /settings cards");
    let old_token = cards[0]["body"]["elements"]
        .as_array()
        .and_then(|elements| {
            elements
                .iter()
                .find_map(|element| element.get("value"))
                .and_then(|value| value["page_token"].as_str())
        })
        .unwrap_or_default()
        .to_string();
    let new_token = card_buttons(&cards[1])[0]["value"]["page_token"]
        .as_str()
        .expect("new token")
        .to_string();
    assert_ne!(old_token, new_token, "the two cards carry distinct page tokens");
    let older_button = card_button_by_label(&cards[0], "Balanced")
        .expect("older card balanced button")
        .clone();
    let newer_button = card_button_by_label(&cards[1], "Slow")
        .expect("newer card slow button")
        .clone();
    let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(0));
    *gate_slot.lock().unwrap() = Some(std::sync::Arc::clone(&gate));

    let older = tokio::spawn({
        let app = std::sync::Arc::clone(&app);
        let value = older_button["value"].clone();
        async move { app.host_action_on_message(value, "msg_overlap_old").await }
    });
    wait_for("older cross-token settings click parked before write", || async {
        (entered.load(Ordering::SeqCst) == 1).then_some(())
    })
    .await;
    let newer = app
        .host_action_on_message(newer_button["value"].clone(), "msg_overlap_new")
        .await
        .expect("newer card click acks");
    let newer_card = newer.card.expect("newer card click returns updated card");
    assert!(
        card_text(&newer_card).contains("当前：Slow"),
        "newer card reflects the newest selection: {}",
        card_text(&newer_card)
    );
    gate.add_permits(1);
    let older = older
        .await
        .expect("older cross-token click joins")
        .expect("older cross-token click returns");
    assert!(
        older.card.is_none(),
        "superseded older card click does not repaint"
    );

    let recorded = calls.lock().await.clone();
    assert_eq!(recorded.len(), 1, "only the newer card writes: {recorded:?}");
    assert_eq!(
        recorded[0].2,
        SessionConfigOptionValue::Select("slow".into()),
        "the final write equals the newer card's selection"
    );
    let state = stored
        .lock()
        .await
        .get("ses_test")
        .cloned()
        .expect("options remain");
    let speed = state.iter().find(|option| option.id == "speed").expect("speed");
    assert_eq!(
        speed.current_value,
        SessionConfigOptionValue::Select("slow".into()),
        "agent state matches the newer card, not the older selection"
    );
}

#[tokio::test]
async fn model_surface_restore_failure_after_support_check_is_error_not_empty_picker() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    *backend.fail_model_surface.lock().await = Some("process exited before surface read".to_string());
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    send_command(&app, "/model", "msg_model_surface_lost").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("was lost") && text.contains("/new"),
        "model surface restore failure carries the /new remedy: {text}"
    );
    assert!(
        platform
            .calls
            .lock()
            .await
            .iter()
            .all(|call| !matches!(call, PlatformCall::ReplyCard { .. })),
        "a failed restore must not render an empty model picker card"
    );
}

#[tokio::test]
async fn agent_read_restore_failure_after_support_check_is_error_not_stale_card() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    *backend.fail_agent_read.lock().await = Some("process exited before agents read".to_string());
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;

    send_command(&app, "/agent", "msg_agent_read_lost").await;
    let text = platform.texts().await.join("\n");
    assert!(
        text.contains("was lost") && text.contains("/new"),
        "agent list restore failure carries the /new remedy: {text}"
    );
    assert!(
        platform
            .calls
            .lock()
            .await
            .iter()
            .all(|call| !matches!(call, PlatformCall::ReplyCard { .. })),
        "a failed restore must not render a stale agent picker card"
    );
}

#[tokio::test]
async fn click_first_settings_page_while_later_page_is_still_sending() {
    let options = vec![SessionConfigOption {
        id: "many".into(),
        name: "Many choices".into(),
        description: None,
        category: Some("other".into()),
        kind: SessionConfigOptionKind::Select,
        current_value: SessionConfigOptionValue::Select("choice_0".into()),
        options: (0..70)
            .map(|index| choice(&format!("choice_{index}"), &format!("Choice {index}"), None))
            .collect(),
        groups: Vec::new(),
    }];
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", options);
    let calls = backend.set_config_option_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    platform.reply_ids.lock().unwrap().extend([
        "msg_settings_race_page_0".to_string(),
        "msg_settings_race_page_1".to_string(),
    ]);
    let (entered, release) =
        platform.pause_card_containing("reply", "msg_settings_race_start", "（第 2 / 2 页）");
    let command_app = std::sync::Arc::clone(&app);
    let command = tokio::spawn(async move {
        send_command(&command_app, "/settings", "msg_settings_race_start").await;
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .expect("second settings page send is in flight");
    let sent_cards = platform.replied_cards().await;
    assert_eq!(sent_cards.len(), 1, "only page 1 has landed so far");
    let click = card_button_by_label(&sent_cards[0], "Choice 1")
        .expect("choice on already-sent first page")
        .clone();
    let ack = app
        .host_action_on_message(click["value"].clone(), "msg_settings_race_page_0")
        .await
        .expect("first page click while later page sends acks");
    let ack_card = ack.card.expect("first page click returns its updated card");
    assert!(
        card_text(&ack_card).contains("当前：Choice 1"),
        "first page ack reflects the selection: {}",
        card_text(&ack_card)
    );
    assert!(crate::feishu::card::session::fits_card(&ack_card));
    let recorded = calls.lock().await.clone();
    assert_eq!(recorded.len(), 1, "the click wrote the setting: {recorded:?}");
    assert_eq!(recorded[0].2, SessionConfigOptionValue::Select("choice_1".into()));

    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(2), command)
        .await
        .expect("settings command finishes")
        .expect("settings command joins");
    wait_for(
        "later settings page reconciled with updated current value",
        || async {
            platform
                .calls
                .lock()
                .await
                .iter()
                .any(|call| match call {
                    PlatformCall::UpdateMessage { message_id, card }
                        if message_id == "msg_settings_race_page_1" =>
                    {
                        card_text(card).contains("当前：Choice 1")
                    }
                    _ => false,
                })
                .then_some(())
        },
    )
    .await;
    let reply_cards = platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| matches!(call, PlatformCall::ReplyCard { reply_to, .. } if reply_to == "msg_settings_race_start"))
        .count();
    assert_eq!(reply_cards, 2, "both initial pages sent exactly once");
    let token = click["value"]["page_token"].as_str().unwrap().to_string();
    let owner = crate::bridge::settings_pages::SettingsPageOwner::new(
        &crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "ses_test",
    );
    let slots = app
        .core
        .settings_pages
        .lookup(&token, &owner)
        .expect("token tracked");
    assert_eq!(slots.len(), 2);
    assert!(
        slots
            .iter()
            .all(|slot| matches!(slot, crate::bridge::settings_pages::PageSlot::Written(_))),
        "both pages are tracked after initial send: {slots:?}"
    );
}

fn settings_page_total(card: &serde_json::Value) -> usize {
    let text = card_text(card);
    let rest = text
        .split("（第 1 / ")
        .nth(1)
        .expect("page 1 card carries a page hint")
        .split(" 页）")
        .next()
        .expect("page hint closes");
    rest.parse().expect("total page count")
}

fn settings_page_hint(page: usize, total: usize) -> String {
    format!("（第 {} / {} 页）", page + 1, total)
}

async fn count_settings_reply_pages(platform: &RecordingPlatform, hint: &str) -> usize {
    platform
        .calls
        .lock()
        .await
        .iter()
        .filter(|call| match call {
            PlatformCall::ReplyCard { card, .. } => card_text(card).contains(hint),
            _ => false,
        })
        .count()
}

async fn initial_settings_fixture() -> (
    tempfile::TempDir,
    std::sync::Arc<crate::bridge::handler::App>,
    std::sync::Arc<RecordingPlatform>,
    std::sync::Arc<tokio::sync::Mutex<Vec<SetConfigOptionCall>>>,
) {
    let options = (0..100).map(bool_option).collect::<Vec<_>>();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_config_options("ses_test", options);
    let calls = backend.set_config_option_calls.clone();
    let (app, platform) = build_app(cfg, backend).await;
    seed_session(&app, "ses_test", &fixture_dir("work")).await;
    for index in 0..12 {
        platform
            .reply_ids
            .lock()
            .unwrap()
            .push_back(format!("msg_initial_settings_{index}"));
    }
    (dir, app, platform, calls)
}

#[tokio::test]
async fn initial_settings_page_failures_are_ambiguous_or_retryable_not_missing_after_accept() {
    let owner = crate::bridge::settings_pages::SettingsPageOwner::new(
        &crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        "ses_test",
    );

    // Accepted-but-lost page 2: Ambiguous, later click retries only Missing pages.
    {
        let (_dir, app, platform, _calls) = initial_settings_fixture().await;
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::Lands);
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::AfterSend);
        send_command(&app, "/settings", "msg_initial_settings_after_send").await;
        let cards = platform.replied_cards().await;
        assert!(cards.len() >= 2, "page 1 and the accepted page 2 are recorded");
        let total = settings_page_total(&cards[0]);
        assert!(total >= 3, "100 options page across several cards");
        let token = card_buttons(&cards[0])
            .into_iter()
            .find_map(|button| button["value"]["page_token"].as_str().map(str::to_string))
            .expect("settings page token");
        let slots = app
            .core
            .settings_pages
            .lookup(&token, &owner)
            .expect("token tracked");
        assert!(matches!(
            slots.first(),
            Some(crate::bridge::settings_pages::PageSlot::Written(id))
                if id == "msg_initial_settings_0"
        ));
        assert_eq!(
            slots.get(1),
            Some(&crate::bridge::settings_pages::PageSlot::Ambiguous),
            "accepted-but-lost initial page stays Ambiguous: {slots:?}"
        );
        assert!(
            slots
                .iter()
                .skip(2)
                .all(|slot| matches!(slot, crate::bridge::settings_pages::PageSlot::Missing)),
            "unsent later pages are Missing, never InFlight: {slots:?}"
        );
        let page2_hint = settings_page_hint(1, total);
        assert_eq!(count_settings_reply_pages(&platform, &page2_hint).await, 1);

        let button = card_buttons(&cards[0])
            .into_iter()
            .find(|button| button["value"]["action"] == "settings")
            .expect("page 1 control")
            .clone();
        let ack = app
            .host_action_on_message(button["value"].clone(), "msg_initial_settings_0")
            .await
            .expect("later click acks");
        assert!(ack.card.is_some());
        wait_for("later Missing settings pages retried", || async {
            let slots = app
                .core
                .settings_pages
                .lookup(&token, &owner)
                .expect("token tracked");
            (slots.len() == total
                && matches!(
                    slots.get(1),
                    Some(crate::bridge::settings_pages::PageSlot::Ambiguous)
                )
                && slots
                    .iter()
                    .skip(2)
                    .all(|slot| matches!(slot, crate::bridge::settings_pages::PageSlot::Written(_))))
            .then_some(())
        })
        .await;
        assert_eq!(
            count_settings_reply_pages(&platform, &page2_hint).await,
            1,
            "the ambiguous initial page 2 is never reposted"
        );
        for page in 2..total {
            let hint = settings_page_hint(page, total);
            assert_eq!(
                count_settings_reply_pages(&platform, &hint).await,
                1,
                "Missing page {} is retried exactly once",
                page + 1
            );
        }
    }

    // Definite page-2 refusal: Missing, later click retries every missing page once.
    {
        let (_dir, app, platform, _calls) = initial_settings_fixture().await;
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::Lands);
        platform.given_reply_card_outcome(crate::bridge::test_support::ReplyOutcome::Refused(429));
        send_command(&app, "/settings", "msg_initial_settings_refused").await;
        let cards = platform.replied_cards().await;
        assert_eq!(cards.len(), 1, "only page 1 of the initial settings deck lands");
        let total = settings_page_total(&cards[0]);
        assert!(total >= 2);
        let token = card_buttons(&cards[0])
            .into_iter()
            .find_map(|button| button["value"]["page_token"].as_str().map(str::to_string))
            .expect("settings page token");
        let slots = app
            .core
            .settings_pages
            .lookup(&token, &owner)
            .expect("token tracked");
        assert!(
            slots
                .iter()
                .skip(1)
                .all(|slot| matches!(slot, crate::bridge::settings_pages::PageSlot::Missing)),
            "definite failure and unsent pages are Missing, never InFlight: {slots:?}"
        );

        let button = card_buttons(&cards[0])
            .into_iter()
            .find(|button| button["value"]["action"] == "settings")
            .expect("page 1 control")
            .clone();
        let ack = app
            .host_action_on_message(button["value"].clone(), "msg_initial_settings_0")
            .await
            .expect("retry click acks");
        assert!(ack.card.is_some());
        wait_for("definite failed settings pages retried", || async {
            let slots = app
                .core
                .settings_pages
                .lookup(&token, &owner)
                .expect("token tracked");
            (slots.len() == total
                && slots
                    .iter()
                    .skip(1)
                    .all(|slot| matches!(slot, crate::bridge::settings_pages::PageSlot::Written(_))))
            .then_some(())
        })
        .await;
        for page in 1..total {
            let hint = settings_page_hint(page, total);
            assert_eq!(
                count_settings_reply_pages(&platform, &hint).await,
                1,
                "Missing page {} is retried exactly once",
                page + 1
            );
        }
    }
}
