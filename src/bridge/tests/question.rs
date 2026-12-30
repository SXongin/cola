use crate::bridge::test_support::*;

/// A minimal one-question request for the state-lifecycle tests (#130).
fn question_request(id: &str) -> crate::backend::types::QuestionRequest {
    crate::backend::types::QuestionRequest {
        id: id.into(),
        session_id: "ses_1".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "选择目录".into(),
            header: "目录".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "/a".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Seed a session mapping so the poll sweep has one known directory (`/work`).
async fn seed_work_dir(app: &Arc<App>) {
    seed_entry(
        app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_1".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;
}

/// The question kind rides the same poll loop, so the recovery guarantee
/// must hold for it too: a hung `list_questions` (half-open connection
/// after a server restart) cannot freeze the question poller.
#[tokio::test]
async fn question_poller_recovers_when_a_list_call_hangs() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_questions(vec![crate::backend::types::QuestionRequest {
        id: "que_hung".into(),
        session_id: "ses_test".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "继续吗？".into(),
            header: "下一步".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "继续".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    }]);
    // The first list call hangs forever, like a request in flight when the
    // server was SIGTERM'd; later calls serve normally.
    backend.hang_question_lists(1);
    let (app, _platform) = build_app(cfg, backend).await;

    // Seed a session + accumulator so the poller has a reply target.
    seed_live_card(&app, "ses_test", "om_live").await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(20, std::sync::atomic::Ordering::Relaxed);
            app.question
                .list_timeout_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });

    // Without a bound on the list call the poller sits on the first hung
    // call forever and the question never surfaces.
    wait_for("the question poller recovers from the hung list call", || async {
        let surfaced = Turn::has_interaction_in(&app.cards_handle(), "ses_test", "que_hung").await;
        if surfaced { Some(()) } else { None }
    })
    .await
}

#[tokio::test]
async fn question_card_action_posts_answer_back() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    // The poll loop has surfaced a pending question request.
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_1".into(),
                session_id: "ses_1".into(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "选择目录".into(),
                    header: "目录".into(),
                    options: vec![
                        crate::backend::types::QuestionOption {
                            label: "/a".into(),
                            description: String::new(),
                            ..Default::default()
                        },
                        crate::backend::types::QuestionOption {
                            label: "/b".into(),
                            description: String::new(),
                            ..Default::default()
                        },
                    ],
                    kind: crate::backend::types::FormFieldKind::String,
                    custom: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            "/work",
        )
        .await;
    // Seed the session → directory mapping so the reply routes correctly.
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_1".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    // User clicks the "/a" option button.
    let value = serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "que_1",
        "session_id": "ses_1",
        "question_index": 0,
        "answer": "/a",
    });
    let result = app.host_action(value).await;
    assert!(result.is_some());
    assert!(
        result
            .unwrap()
            .card
            .as_ref()
            .unwrap()
            .to_string()
            .contains("已回答")
    );

    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "expected one reply_question call");
    assert_eq!(calls[0].0, "que_1");
    assert_eq!(calls[0].1, vec![vec!["/a".to_string()]]);
}

/// A V2 form submits KEYED answers: each field's key travels with its value, a
/// multi-select submits its option VALUES (not display labels), and a typed
/// custom answer is kept verbatim (newlines included).
#[tokio::test]
async fn form_reply_submits_keyed_answers_and_keeps_custom_verbatim() {
    use crate::backend::types::{FormAnswer, FormValue, QuestionInfo, QuestionOption};

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let keyed = backend.reply_question_keyed_calls.clone();
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    let field = |key: &str, kind| QuestionInfo {
        key: key.into(),
        question: format!("{key}?"),
        header: key.into(),
        kind,
        options: vec![QuestionOption {
            value: "v-x".into(),
            label: "显示 X".into(),
            description: String::new(),
        }],
        custom: None,
        ..Default::default()
    };
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "frm_1".into(),
                session_id: "ses_1".into(),
                title: "Questions".into(),
                questions: vec![
                    field("choice", crate::backend::types::FormFieldKind::String),
                    field("many", crate::backend::types::FormFieldKind::Multiselect),
                ],
                uncollectable: None,
                ..Default::default()
            },
            "/work",
        )
        .await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_1".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    // The single-select click carries the option VALUE; the multi-select
    // toggles a value, adds a raw custom answer, then confirms.
    let click = |reply: &str, index: u64, answer: Option<&str>| {
        let mut value = serde_json::json!({
            "action": "question",
            "reply": reply,
            "request_id": "frm_1",
            "session_id": "ses_1",
            "question_index": index,
        });
        if let Some(answer) = answer {
            value["answer"] = serde_json::json!(answer);
        }
        value
    };
    app.host_action(click("answer", 0, Some("v-x"))).await;
    app.host_action(click("answer", 1, Some("v-x"))).await;
    app.host_action(click("custom", 1, Some("自定\n答案"))).await;
    let result = app.host_action(click("confirm", 1, None)).await;
    assert!(result.is_some(), "confirming the last field submits the form");

    let calls = keyed.lock().await.clone();
    assert_eq!(calls.len(), 1, "one keyed reply expected: {calls:?}");
    assert_eq!(calls[0].0, "frm_1");
    assert_eq!(
        calls[0].1,
        vec![
            FormAnswer {
                key: "choice".into(),
                value: Some(FormValue::Text("v-x".into())),
            },
            FormAnswer {
                key: "many".into(),
                value: Some(FormValue::List(vec!["v-x".into(), "自定\n答案".into()])),
            },
        ],
        "the keyed answers must keep values verbatim"
    );
}

#[tokio::test]
async fn completing_last_question_replaces_card_with_full_qa_summary() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_1".into(),
                session_id: "ses_1".into(),
                questions: vec![
                    crate::backend::types::QuestionInfo {
                        question: "问题甲".into(),
                        header: String::new(),
                        options: vec![
                            crate::backend::types::QuestionOption {
                                label: "/a1".into(),
                                description: String::new(),
                                ..Default::default()
                            },
                            crate::backend::types::QuestionOption {
                                label: "/a2".into(),
                                description: String::new(),
                                ..Default::default()
                            },
                        ],
                        kind: crate::backend::types::FormFieldKind::String,
                        custom: None,
                        ..Default::default()
                    },
                    crate::backend::types::QuestionInfo {
                        question: "问题乙".into(),
                        header: String::new(),
                        options: vec![
                            crate::backend::types::QuestionOption {
                                label: "/b1".into(),
                                description: String::new(),
                                ..Default::default()
                            },
                            crate::backend::types::QuestionOption {
                                label: "/b2".into(),
                                description: String::new(),
                                ..Default::default()
                            },
                        ],
                        kind: crate::backend::types::FormFieldKind::String,
                        custom: None,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            "/work",
        )
        .await;
    seed_entry(
        &app,
        crate::config::SessionEntry {
            requester_open_id: None,
            is_group: false,
            client_id: crate::config::DEFAULT_CLIENT_ID.into(),
            thread_key: crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
            session_id: "ses_1".into(),
            directory: "/work".into(),
            agent: None,
            model: None,
            auto_accept: false,
            topic_anchor: None,
            topic_root: None,
            variant: None,

            origin: crate::config::ThreadOrigin::Unknown,
        },
    )
    .await;

    let value_for = |index: usize, answer: &str| {
        serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_1",
            "session_id": "ses_1",
            "question_index": index,
            "answer": answer,
        })
    };

    // Answering only the first question returns the card with the first
    // question collapsed (已选) and the second still open.
    let first = app.host_action(value_for(0, "/a1")).await.unwrap();
    let first_card = first.card.unwrap().to_string();
    assert!(
        first_card.contains("问题乙"),
        "second question still open: {first_card}"
    );

    // Answering the LAST question submits once and replaces the card with a
    // summary of EVERY question and answer — not a card that only echoes
    // the last answer under a bogus "AI 的问题是" label.
    let done = app.host_action(value_for(1, "/b1")).await.unwrap();
    let done_card = done.card.unwrap().to_string();
    assert!(
        done_card.contains("问题甲"),
        "first question missing: {done_card}"
    );
    assert!(done_card.contains("/a1"), "first answer missing: {done_card}");
    assert!(
        done_card.contains("问题乙"),
        "second question missing: {done_card}"
    );
    assert!(done_card.contains("/b1"), "second answer missing: {done_card}");
    assert!(
        !done_card.contains("AI 的问题是"),
        "bogus question label: {done_card}"
    );

    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "expected one reply_question call");
    assert_eq!(calls[0].0, "que_1");
    assert_eq!(calls[0].1, vec![vec!["/a1".to_string()], vec!["/b1".to_string()]]);
}

#[tokio::test]
async fn question_card_action_rejects() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    // The poll loop surfaced the request; its state is what a reject resolves.
    app.question
        .remember_question(&question_request("que_1"), "/work")
        .await;

    let value = serde_json::json!({
        "action": "question",
        "reply": "reject",
        "request_id": "que_1",
        "session_id": "ses_1",
        "directory": "/work",
    });
    let result = app.host_action(value).await;
    assert!(result.is_some());
    assert!(
        result
            .unwrap()
            .card
            .as_ref()
            .unwrap()
            .to_string()
            .contains("拒绝")
    );

    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "que_1");
    assert!(calls[0].1[0][0].contains("reject"));
}

#[tokio::test]
async fn double_click_on_same_request_replies_once() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    // A pending single-question request (the same one the card was built for).
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_1".into(),
                session_id: "ses_1".into(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "选择目录".into(),
                    header: "目录".into(),
                    options: vec![crate::backend::types::QuestionOption {
                        label: "/a".into(),
                        description: String::new(),
                        ..Default::default()
                    }],
                    kind: crate::backend::types::FormFieldKind::String,
                    custom: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let value = serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "que_1",
        "session_id": "ses_1",
        "directory": "/work",
        "question_index": 0,
        "answer": "/a",
    });

    // First click replies; second (a fast re-click before the result card
    // replaces the buttons) must NOT re-reply — same request, one answer —
    // and must re-serve the first click's completion card, not a generic
    // ack.
    let first = app.host_action(value.clone()).await;
    assert!(first.is_some());
    let first = first.unwrap();
    let second = app.host_action(value).await;
    assert!(second.is_some(), "second click still gets the result card");
    assert_eq!(
        first.card,
        second.unwrap().card,
        "second click re-serves the first result"
    );

    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "double click must not double-reply: {:?}", calls);
}

/// A FAILED reply (a dropped connection, not a 404) keeps the request and the
/// recorded answer, so the same click must be retryable. The retry reports no
/// state change — it must still reach `reply_question`, or the request could
/// never be settled.
#[tokio::test]
async fn a_failed_final_answer_is_retryable() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.fail_next_question_reply(1);
    let backend = Arc::new(backend);
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());

    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_retry".into(),
                session_id: "ses_1".into(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "选择目录".into(),
                    header: "目录".into(),
                    options: vec![crate::backend::types::QuestionOption {
                        label: "/a".into(),
                        ..Default::default()
                    }],
                    kind: crate::backend::types::FormFieldKind::String,
                    custom: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let click = serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "que_retry",
        "session_id": "ses_1",
        "directory": "/work",
        "question_index": 0,
        "answer": "/a",
    });
    let failed = app.host_action(click.clone()).await.expect("a result");
    assert!(
        failed
            .card
            .as_ref()
            .is_some_and(|c| c.to_string().contains("处理失败")),
        "the first attempt must report the failure"
    );
    // The second click carries the SAME answer: no state change, but it must
    // still be submitted.
    let retry = app.host_action(click).await.expect("a result");
    assert_eq!(
        backend.reply_question_calls.lock().await.len(),
        2,
        "the retry must reach reply_question again"
    );
    assert!(
        retry
            .card
            .as_ref()
            .is_some_and(|c| c.to_string().contains("已回答")),
        "and succeed"
    );
}

/// A 404 on a question reply means the question was already answered (or
/// rejected) elsewhere — a neutral "已处理" card, not the red failure card.
#[tokio::test]
async fn question_reply_404_renders_neutral_already_handled() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.question_resolved_elsewhere();
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_1".into(),
                session_id: "ses_1".into(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "选择目录".into(),
                    header: "目录".into(),
                    options: vec![crate::backend::types::QuestionOption {
                        label: "/a".into(),
                        description: String::new(),
                        ..Default::default()
                    }],
                    kind: crate::backend::types::FormFieldKind::String,
                    custom: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let value = serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "que_1",
        "session_id": "ses_1",
        "directory": "/work",
        "question_index": 0,
        "answer": "/a",
    });
    let result = app.host_action(value.clone()).await.expect("a result card");
    let card = result.card.expect("standalone card").to_string();
    assert!(card.contains("已处理"), "neutral card expected: {}", card);
    assert!(
        !card.contains("处理失败"),
        "a 404 must not render as a failure: {}",
        card
    );
}

#[tokio::test]
async fn question_with_multiple_parts_waits_for_all_answers() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    let mk_questions = || {
        vec![
            crate::backend::types::QuestionInfo {
                question: "选择目录".into(),
                header: "目录".into(),
                options: vec![crate::backend::types::QuestionOption {
                    label: "/a".into(),
                    description: String::new(),
                    ..Default::default()
                }],
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            },
            crate::backend::types::QuestionInfo {
                question: "选择分支".into(),
                header: "分支".into(),
                options: vec![crate::backend::types::QuestionOption {
                    label: "main".into(),
                    description: String::new(),
                    ..Default::default()
                }],
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            },
        ]
    };
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_2".into(),
                session_id: "ses_1".into(),
                questions: mk_questions(),
                ..Default::default()
            },
            "/work",
        )
        .await;

    let value = |index: u64, answer: &str| {
        serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_2",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": index,
            "answer": answer,
        })
    };

    // Answer the FIRST question only: must NOT submit (the second is open).
    let first = app.host_action(value(0, "/a")).await;
    assert!(first.is_some());
    let first = first.unwrap();
    assert_eq!(first.toast.as_deref(), Some("已记录答案，还有 1 题未答"));
    // The returned card is still a question card (not a result card).
    let first_card = first.card.as_ref().unwrap().to_string();
    assert!(first_card.contains("❓ AI 想问你"));
    assert!(first_card.contains("已选：/a"));
    assert!(
        !first_card.contains("已选：main"),
        "question 2 not answered yet: {}",
        first_card
    );
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Answer the SECOND question: now everything is answered → submits.
    let second = app.host_action(value(1, "main")).await;
    assert!(second.is_some());
    assert_eq!(second.unwrap().toast.as_deref(), Some("已回答"));
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "one reply_question call total");
    assert_eq!(calls[0].0, "que_2");
    assert_eq!(calls[0].1, vec![vec!["/a".to_string()], vec!["main".to_string()]]);
}

/// A multi-select question (`multiple: true`) never finalizes on an option
/// click: each click toggles the label in the answer set, the returned card
/// shows the running selection (已选) and a per-question 确定该题 button, and
/// only that confirm commits — once it does and every question is answered,
/// the request auto-submits with the accumulated set.
#[tokio::test]
async fn multi_select_question_toggles_until_submit() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());

    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_multi".into(),
                session_id: "ses_1".into(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "选择水果".into(),
                    header: "水果".into(),
                    options: vec![
                        crate::backend::types::QuestionOption {
                            label: "苹果".into(),
                            description: String::new(),
                            ..Default::default()
                        },
                        crate::backend::types::QuestionOption {
                            label: "香蕉".into(),
                            description: String::new(),
                            ..Default::default()
                        },
                        crate::backend::types::QuestionOption {
                            label: "橙子".into(),
                            description: String::new(),
                            ..Default::default()
                        },
                    ],
                    kind: crate::backend::types::FormFieldKind::Multiselect,
                    custom: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let value = |answer: &str| {
        serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_multi",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": answer,
        })
    };

    // Click 苹果 → NOT submitted (multi-select toggles, never auto-submits).
    let r1 = app.host_action(value("苹果")).await.expect("result");
    assert_eq!(r1.toast.as_deref(), Some("已添加选项"));
    let c1_card = r1.card.as_ref().expect("re-rendered card");
    let c1 = card_text(c1_card);
    assert!(c1.contains("已选：苹果"), "marker missing: {}", c1);
    assert!(c1.contains("可多选"), "multi hint missing: {}", c1);
    assert!(c1.contains("✅ 确定该题"), "confirm button missing: {}", c1);
    // The selected button shows its ✅/checked state in the card JSON.
    assert!(
        card_buttons(c1_card)
            .iter()
            .any(|b| b["value"]["answer"] == "苹果" && b["text"]["content"] == "✅ 苹果"),
        "selected button state missing: {}",
        c1
    );
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Click 香蕉 → accumulates a second label.
    let r2 = app.host_action(value("香蕉")).await.expect("result");
    let c2 = r2.card.as_ref().expect("re-rendered card").to_string();
    assert!(c2.contains("已选：苹果、香蕉"), "accumulate failed: {}", c2);
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Click 苹果 again → toggles it OFF, only 香蕉 remains.
    let r3 = app.host_action(value("苹果")).await.expect("result");
    assert_eq!(r3.toast.as_deref(), Some("已移除选项"));
    let c3 = r3.card.as_ref().expect("re-rendered card").to_string();
    assert!(c3.contains("已选：香蕉"), "toggle off failed: {}", c3);
    assert!(!c3.contains("已选：苹果、香蕉"), "toggle off kept 苹果: {}", c3);
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // 确定该题 → commits the toggled set; the single question is answered so
    // the request auto-submits with the accumulated set.
    let confirm = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "confirm",
            "request_id": "que_multi",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
        }))
        .await
        .expect("result");
    assert_eq!(confirm.toast.as_deref(), Some("已回答"));
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, vec![vec!["香蕉".to_string()]]);
}

/// A multi-select question can be confirmed with an EMPTY selection ("不选"):
/// the per-question 确定该题 button is always present, and confirming with
/// nothing toggled replies with an empty answer set.
#[tokio::test]
async fn multi_select_can_submit_empty_selection() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());

    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_empty".into(),
                session_id: "ses_1".into(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "选择水果".into(),
                    header: "水果".into(),
                    options: vec![crate::backend::types::QuestionOption {
                        label: "苹果".into(),
                        description: String::new(),
                        ..Default::default()
                    }],
                    kind: crate::backend::types::FormFieldKind::Multiselect,
                    custom: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            "/work",
        )
        .await;

    // Toggle 苹果 on, then off → back to an open question with NO selection.
    app.host_action(serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "que_empty",
        "session_id": "ses_1",
        "directory": "/work",
        "question_index": 0,
        "answer": "苹果",
    }))
    .await;
    let r2 = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_empty",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": "苹果",
        }))
        .await
        .expect("result");
    // The re-rendered card has NO selection but STILL shows the 确定该题
    // button, so "不选" is expressible.
    let c2 = r2.card.as_ref().expect("re-rendered card").to_string();
    assert!(!c2.contains("已选"), "selection must be cleared: {}", c2);
    assert!(c2.contains("✅ 确定该题"), "confirm must stay visible: {}", c2);
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Confirming with nothing selected replies with an empty set.
    let confirm = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "confirm",
            "request_id": "que_empty",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
        }))
        .await
        .expect("result");
    assert_eq!(confirm.toast.as_deref(), Some("已回答"));
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, vec![Vec::<String>::new()]);
}

/// A stale card may re-confirm an already-confirmed multi-select question
/// (the re-render hasn't removed the button yet, while other questions stay
/// open). That second confirm must be a no-op — it must NOT wipe the locked
/// answer by overwriting it with the now-empty toggles slot.
#[tokio::test]
async fn stale_confirm_on_done_multi_select_is_a_no_op() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());

    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_stale".into(),
                session_id: "ses_1".into(),
                questions: vec![
                    crate::backend::types::QuestionInfo {
                        question: "选择目录".into(),
                        header: "目录".into(),
                        options: vec![crate::backend::types::QuestionOption {
                            label: "/a".into(),
                            description: String::new(),
                            ..Default::default()
                        }],
                        kind: crate::backend::types::FormFieldKind::String,
                        custom: None,
                        ..Default::default()
                    },
                    crate::backend::types::QuestionInfo {
                        question: "选择水果".into(),
                        header: "水果".into(),
                        options: vec![crate::backend::types::QuestionOption {
                            label: "苹果".into(),
                            description: String::new(),
                            ..Default::default()
                        }],
                        kind: crate::backend::types::FormFieldKind::Multiselect,
                        custom: None,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let confirm = |index: u64| {
        serde_json::json!({
            "action": "question",
            "reply": "confirm",
            "request_id": "que_stale",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": index,
        })
    };

    // Toggle 苹果 on Q1 then confirm it → Q1 locked, Q0 still open.
    app.host_action(serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "que_stale",
        "session_id": "ses_1",
        "directory": "/work",
        "question_index": 1,
        "answer": "苹果",
    }))
    .await;
    let r1 = app.host_action(confirm(1)).await.expect("result");
    assert_eq!(r1.toast.as_deref(), Some("已确定该题，还有 1 题未答"));
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // A stale second confirm on Q1 must NOT wipe 苹果 with an empty set — and
    // must not repaint the card at all: Q0 is still open with a box the Host
    // may be typing into, and a rebuild would recreate it empty.
    let r2 = app.host_action(confirm(1)).await.expect("result");
    assert_eq!(r2.toast.as_deref(), Some("已确定该题，还有 1 题未答"));
    assert!(
        r2.card.is_none(),
        "a click that changed nothing must not replace the card"
    );
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Answer Q0 → both done → submits with 苹果 intact.
    let ans = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_stale",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": "/a",
        }))
        .await
        .expect("result");
    assert_eq!(ans.toast.as_deref(), Some("已回答"));
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, vec![vec!["/a".to_string()], vec!["苹果".to_string()]]);
}

/// A mixed request (one single-select + one multi-select) only submits once
/// EVERY question is finalized: toggling multi-select options or typing a
/// custom answer must never auto-submit, and confirming the multi-select
/// while the single-select is still open stays in-progress. Only when both
/// are done does the request reply.
#[tokio::test]
async fn mixed_single_and_multi_question_waits_for_all_confirmed() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());

    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_mix".into(),
                session_id: "ses_1".into(),
                questions: vec![
                    crate::backend::types::QuestionInfo {
                        question: "选择目录".into(),
                        header: "目录".into(),
                        options: vec![crate::backend::types::QuestionOption {
                            label: "/a".into(),
                            description: String::new(),
                            ..Default::default()
                        }],
                        kind: crate::backend::types::FormFieldKind::String,
                        custom: None,
                        ..Default::default()
                    },
                    crate::backend::types::QuestionInfo {
                        question: "选择水果".into(),
                        header: "水果".into(),
                        options: vec![crate::backend::types::QuestionOption {
                            label: "苹果".into(),
                            description: String::new(),
                            ..Default::default()
                        }],
                        kind: crate::backend::types::FormFieldKind::Multiselect,
                        custom: None,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let answer = |index: u64, a: &str| {
        serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_mix",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": index,
            "answer": a,
        })
    };

    // Answer the single-select (Q0) → Q1 still open, NO auto-submit yet.
    let r0 = app.host_action(answer(0, "/a")).await.expect("result");
    assert_eq!(r0.toast.as_deref(), Some("已记录答案，还有 1 题未答"));
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Toggle a multi-select option (Q1) → still no submit (not confirmed).
    let r1 = app.host_action(answer(1, "苹果")).await.expect("result");
    assert_eq!(r1.toast.as_deref(), Some("已添加选项"));
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Type a custom answer into the multi-select (reply "custom") → the
    // label is appended to the toggles, still no submit.
    let r2 = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "custom",
            "request_id": "que_mix",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 1,
            "answer": "自定义水果",
        }))
        .await
        .expect("result");
    assert_eq!(r2.toast.as_deref(), Some("已添加自定义答案"));
    // The displayed selection now holds the option + the custom label.
    let c2 = r2.card.as_ref().expect("re-rendered card").to_string();
    assert!(c2.contains("已选：苹果、自定义水果"), "append failed: {}", c2);
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Confirm Q1 → both questions done → auto-submits with both answers.
    let confirm = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "confirm",
            "request_id": "que_mix",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 1,
        }))
        .await
        .expect("result");
    assert_eq!(confirm.toast.as_deref(), Some("已回答"));
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].1,
        vec![
            vec!["/a".to_string()],
            vec!["苹果".to_string(), "自定义水果".to_string()]
        ]
    );
}

/// A Custom Answer in a multi-select: the submitted text is appended verbatim
/// (one entry per submission — newlines and punctuation are never split),
/// re-submitting the same text is a deduped no-op with its own toast, the card
/// renders the entry as a selected button, clicking that button removes it, and
/// a blank submission only hints.
#[tokio::test]
async fn multi_select_custom_answer_appends_dedupes_and_removes() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());

    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_custom".into(),
                session_id: "ses_1".into(),
                questions: vec![crate::backend::types::QuestionInfo {
                    question: "选择水果".into(),
                    header: "水果".into(),
                    options: vec![crate::backend::types::QuestionOption {
                        label: "苹果".into(),
                        description: String::new(),
                        ..Default::default()
                    }],
                    kind: crate::backend::types::FormFieldKind::Multiselect,
                    custom: None,
                    ..Default::default()
                }],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let custom = |answer: &str| {
        serde_json::json!({
            "action": "question",
            "reply": "custom",
            "request_id": "que_custom",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": answer,
        })
    };

    // Append raw text: the newline stays inside the single entry (no split).
    let r1 = app.host_action(custom("自定\n答案")).await.expect("result");
    assert_eq!(r1.toast.as_deref(), Some("已添加自定义答案"));
    let c1_card = r1.card.as_ref().expect("re-rendered card");
    let c1 = card_text(c1_card);
    assert!(c1.contains("已选：自定"), "custom not in selection: {}", c1);
    // The removable chip keeps the RAW answer in its value; only the display
    // label collapses the newline.
    assert!(
        card_buttons(c1_card)
            .iter()
            .any(|b| b["value"]["answer"] == "自定\n答案"),
        "raw answer lost: {}",
        c1
    );
    assert!(
        c1.contains("✅ 自定 答案"),
        "collapsed chip label missing: {}",
        c1
    );

    // Re-submitting the same text is deduped, with its own toast.
    let r2 = app.host_action(custom("自定\n答案")).await.expect("result");
    assert_eq!(r2.toast.as_deref(), Some("该选项已在已选中"));

    // Clicking the chip (reply "answer" with the raw text) removes it.
    let r3 = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_custom",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": "自定\n答案",
        }))
        .await
        .expect("result");
    assert_eq!(r3.toast.as_deref(), Some("已移除选项"));
    let c3 = r3.card.as_ref().expect("re-rendered card").to_string();
    assert!(!c3.contains("已选：自定"), "custom kept after removal: {}", c3);

    // A blank submission only hints and changes nothing.
    let r4 = app.host_action(custom("")).await.expect("result");
    assert_eq!(r4.toast.as_deref(), Some("请输入自定义答案"));
    assert!(r4.card.is_none());
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);
}

/// Issue #1023: the request sweep can see a pending question BEFORE the
/// session's render loop has written the assistant's pre-question explanation.
/// Inserting the block first freezes the card (issue #917 keeps any repaint
/// from wiping an unsubmitted answer), so the explanation would stay hidden
/// until after the answer — the Host is asked to choose blind.
///
/// The sweep now drains the session once before the block lands, so the
/// explanation is on the card when the question appears, and the block carries
/// the asking tool's server time. That cut keeps a LATER read's post-click
/// continuation below the receipt even when the server's clock runs behind
/// cola's (the #1024 receipt-anchor requirement).
#[tokio::test]
async fn a_surfaced_question_drains_the_explanation_before_it() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_questions(vec![crate::backend::types::QuestionRequest {
        id: "que_race".into(),
        session_id: "ses_test".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "选目录".into(),
            header: "目录".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "/a".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    }]);
    // The server has the explanation and the asking tool call; the render loop
    // has not read them yet.
    mock.given_transcript(
        "ses_test",
        vec![crate::backend::SessionTranscript::new(vec![
            typed_message(
                "msg_anchor_1000",
                crate::backend::MessageRole::User,
                Some(1_000),
                vec![text_part("帮我看看")],
            ),
            typed_message(
                "msg_a",
                crate::backend::MessageRole::Assistant,
                Some(1_100),
                vec![
                    text_part("先解释一下再问。"),
                    crate::backend::Part::Tool(crate::backend::ToolCall {
                        identity: crate::backend::ToolIdentity {
                            name: "question".into(),
                            call_id: "call_q".into(),
                        },
                        status: crate::backend::ToolStatus::Running,
                        started_at: Some(1_200),
                        input: Some(serde_json::json!({ "questions": [] })),
                        metadata: None,
                        output: Default::default(),
                        ..crate::backend::ToolCall::default()
                    }),
                ],
            ),
        ])],
    );
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    // The draining card renders the Turn the pending request belongs to: the
    // live card's own anchor (production captures it from the session's
    // prompt; `seed_live_card` seeds the card state only).
    Turn::set_turn_anchor(&app.cards_handle(), "ses_test", &turn_anchor(1_000)).await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.question.poll_passes, "the request sweep").await;

    let card = final_card(&platform).await;
    let text = card_text(&card);
    let explanation = text
        .find("先解释一下再问。")
        .unwrap_or_else(|| panic!("the explanation must be on the card before the question: {text}"));
    let controls = text
        .find("选目录")
        .unwrap_or_else(|| panic!("the question must be surfaced: {text}"));
    assert!(
        explanation < controls,
        "the explanation precedes the controls: {text}"
    );
    assert_eq!(
        Turn::live_questions(&app.cards_handle(), "ses_test").await.len(),
        1,
        "the question is inlined on the live card"
    );

    // Answer it: the receipt carries the asking tool's time (1_200) as its
    // cut. A continuation the server wrote after the click (1_300 — far below
    // cola's wall-clock receipt key) must still follow the receipt.
    let ack = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_race",
            "session_id": "ses_test",
            "question_index": 0,
            "answer": "/a",
        }))
        .await
        .expect("the answer is handled");
    assert_eq!(ack.toast.as_deref(), Some("已回答"));
    assert!(
        ack.card
            .as_ref()
            .expect("the final answer carries the receipt card")
            .to_string()
            .contains("✅ 已回答"),
        "the receipt lands in the click's ack"
    );
    // The server's post-answer continuation is a NEW message created after
    // the ask. Render it: its message floor puts it below the receipt even
    // though its server time (1_300) is far behind cola's receipt key.
    let continuation = crate::backend::SessionTranscript::new(vec![
        typed_message(
            "msg_anchor_1000",
            crate::backend::MessageRole::User,
            Some(1_000),
            vec![text_part("帮我看看")],
        ),
        typed_message(
            "msg_a",
            crate::backend::MessageRole::Assistant,
            Some(1_100),
            vec![
                text_part("先解释一下再问。"),
                crate::backend::Part::Tool(crate::backend::ToolCall {
                    identity: crate::backend::ToolIdentity {
                        name: "question".into(),
                        call_id: "call_q".into(),
                    },
                    status: crate::backend::ToolStatus::Completed,
                    started_at: Some(1_200),
                    input: Some(serde_json::json!({ "questions": [] })),
                    metadata: None,
                    output: Default::default(),
                    ..crate::backend::ToolCall::default()
                }),
            ],
        ),
        typed_message(
            "msg_b",
            crate::backend::MessageRole::Assistant,
            Some(1_300),
            // A server-timestamped part: without the message floor its own
            // key (1_300) sorts it above the receipt under clock skew.
            vec![crate::backend::Part::Text(crate::backend::TextPart {
                text: "作答后的继续".into(),
                started_at: Some(1_300),
            })],
        ),
    ]);
    let handles = app.flow_handles();
    Turn::render_and_flush(
        &handles.cards,
        &handles.sessions,
        &handles.backend,
        &handles.requests,
        "ses_test",
        &continuation,
    )
    .await;
    Turn::flush_card(&handles.cards, "ses_test").await;
    let card = final_card(&platform).await;
    let text = card_text(&card);
    assert!(
        text.find("作答后的继续").is_some(),
        "the continuation must render: {text}"
    );
    assert!(
        text.find("✅ 已回答").unwrap() < text.find("作答后的继续").unwrap(),
        "post-click content stays below the receipt under clock skew: {text}"
    );
}

/// Issue #1569: the surfacing drain renders a question's explanation into a
/// yielded card without taking ownership of it — the card keeps `Waiting` so
/// Session Sync's Wake step can resume it after the answer. The ordinary
/// render path's `mark_streaming` must not turn it into a render-owned card
/// with no render loop behind it.
#[tokio::test]
async fn a_surfaced_question_on_a_yielded_card_keeps_it_waiting() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_questions(vec![crate::backend::types::QuestionRequest {
        id: "que_yielded".into(),
        session_id: "ses_test".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "选目录".into(),
            header: "目录".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "/a".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    }]);
    mock.given_transcript(
        "ses_test",
        vec![crate::backend::SessionTranscript::new(vec![
            typed_message(
                "msg_anchor_1000",
                crate::backend::MessageRole::User,
                Some(1_000),
                vec![text_part("帮我看看")],
            ),
            typed_message(
                "msg_a",
                crate::backend::MessageRole::Assistant,
                Some(1_100),
                vec![
                    text_part("先解释一下再问。"),
                    crate::backend::Part::Tool(crate::backend::ToolCall {
                        identity: crate::backend::ToolIdentity {
                            name: "question".into(),
                            call_id: "call_q".into(),
                        },
                        status: crate::backend::ToolStatus::Running,
                        started_at: Some(1_200),
                        input: Some(serde_json::json!({ "questions": [] })),
                        metadata: None,
                        output: Default::default(),
                        ..crate::backend::ToolCall::default()
                    }),
                ],
            ),
        ])],
    );
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    let cards = app.cards_handle();
    Turn::set_turn_anchor(&cards, "ses_test", &turn_anchor(1_000)).await;
    Turn::set_card_state(&cards, "ses_test", crate::feishu::card::CardState::Waiting).await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.question.poll_passes, "the request sweep").await;

    let card = final_card(&platform).await;
    let text = card_text(&card);
    assert!(
        text.contains("先解释一下再问。"),
        "the explanation must be on the card: {text}"
    );
    assert!(text.contains("选目录"), "the question must be surfaced: {text}");
    assert_eq!(
        Turn::card_state(&cards, "ses_test").await,
        Some(crate::feishu::card::CardState::Waiting),
        "the drain must leave the yielded card waiting, not render-owned"
    );

    // The preserved yielded state is what Session Sync's Wake step reads after
    // an answer resumes the run: the continuation must take the in-place resume
    // arm, never fall through to the residual-card floor.
    let continuation = crate::backend::SessionTranscript::new(vec![
        typed_message(
            "msg_anchor_1000",
            crate::backend::MessageRole::User,
            Some(1_000),
            vec![text_part("帮我看看")],
        ),
        typed_message(
            "msg_a",
            crate::backend::MessageRole::Assistant,
            Some(1_100),
            vec![
                text_part("先解释一下再问。"),
                crate::backend::Part::Tool(crate::backend::ToolCall {
                    identity: crate::backend::ToolIdentity {
                        name: "question".into(),
                        call_id: "call_q".into(),
                    },
                    status: crate::backend::ToolStatus::Completed,
                    started_at: Some(1_200),
                    input: Some(serde_json::json!({ "questions": [] })),
                    metadata: None,
                    output: Default::default(),
                    ..crate::backend::ToolCall::default()
                }),
            ],
        ),
        typed_message(
            "msg_b",
            crate::backend::MessageRole::Assistant,
            Some(1_300),
            vec![text_part("作答后的继续")],
        ),
    ]);
    assert!(
        matches!(
            Turn::wake_continuation(
                &cards,
                "ses_test",
                &continuation,
                &turn_anchor(1_000),
                crate::backend::AgentCapabilities::full(),
            )
            .await,
            Some(crate::bridge::turn::WakeContinuation::ResumeInPlace { wake_id: None })
        ),
        "the yielded card stays resumable in place after the question drains"
    );
}

/// Issue #1023's bounded read: a failed transcript read changes nothing — the
/// request still surfaces, exactly as before the drain existed.
#[tokio::test]
async fn a_failed_surfacing_drain_still_surfaces_the_question() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_questions(vec![crate::backend::types::QuestionRequest {
        id: "que_drain_fail".into(),
        session_id: "ses_test".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "继续？".into(),
            header: "下一步".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "继续".into(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    }]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    backend.fail_transcript_for("ses_test").await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.question.poll_passes, "the request sweep").await;

    assert_eq!(
        Turn::live_questions(&app.cards_handle(), "ses_test").await.len(),
        1,
        "a failed drain must not block the request"
    );
    assert!(
        backend
            .transcript_calls
            .lock()
            .await
            .iter()
            .any(|session| session == "ses_test"),
        "the drain did attempt the read"
    );
}

/// Issue #1023's bounded read: a WEDGED transcript read cannot park the sweep
/// either — the drain gives up at its bound and the request still surfaces.
#[tokio::test]
async fn a_timed_out_surfacing_drain_still_surfaces_the_question() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_questions(vec![crate::backend::types::QuestionRequest {
        id: "que_drain_hang".into(),
        session_id: "ses_test".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "继续？".into(),
            header: "下一步".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "继续".into(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    }]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    // A wedged transcript read parks inside the drain: the drain's own deadline
    // must abandon it and let the request surface.
    backend.hang_transcript_for("ses_test").await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            // Keep the drain's own bound short so the test does not sleep the
            // production five seconds.
            app.question
                .list_timeout_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    // A wedged drain that is NOT bounded would never complete the pass.
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        wait_for_first_poll_pass(&app.question.poll_passes, "the request sweep"),
    )
    .await
    .expect("the sweep must complete despite the wedged drain read");

    assert_eq!(
        Turn::live_questions(&app.cards_handle(), "ses_test").await.len(),
        1,
        "a wedged drain must not block the request"
    );
}

/// The mode change (Auto-Accept) resolves blocks with ONE receipt; that
/// receipt must still carry a server-time cut (issue #1023), so content the
/// server writes after the click stays below it.
#[tokio::test]
async fn a_mode_change_receipt_cuts_at_the_latest_ask() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    let cards = app.cards_handle();
    // Two PERMISSIONS (the Auto-Accept toggle's kind), asked at 1000 and 2000.
    assert!(
        Turn::add_permission_with_companion_locked(
            &cards,
            "ses_test",
            &perm_request("per_auto", "ses_test", "ls -la"),
            "/work",
            None,
            Some(1_000),
        )
        .await
    );
    assert!(
        Turn::add_permission_with_companion_locked(
            &cards,
            "ses_test",
            &perm_request("per_auto_2", "ses_test", "pwd"),
            "/work",
            None,
            Some(2_000),
        )
        .await
    );
    // A SIBLING session's permission on the same card, asked much later: the
    // toggle does not resolve it, so its ask must not raise the cut.
    assert!(
        Turn::add_permission_with_companion_locked(
            &cards,
            "ses_test",
            &perm_request("per_sibling", "ses_child", "pwd"),
            "/work",
            None,
            Some(5_000),
        )
        .await
    );
    Turn::flush_card(&cards, "ses_test").await;

    // The toggle's click reserves the mode receipt's position BEFORE its
    // reply; a message rendered while the reply is in flight follows it.
    assert!(
        Turn::reserve_interaction_cut_for_session(&cards, "ses_test", "per_auto")
            .await
            .is_some()
    );
    // A message written between the clicked ask (1_000) and the later ask the
    // toggle also resolves (2_000): the in-flight cut must already be the
    // LATEST ask, or this content is floored below the receipt.
    Turn::set_message_floor(&cards, "ses_test", Some(1_500)).await;
    Turn::push_text_at(&cards, "ses_test", 1_500, "两次提问之间").await;
    Turn::set_message_floor(&cards, "ses_test", None).await;
    Turn::set_message_floor(&cards, "ses_test", Some(2_300)).await;
    Turn::push_text_at(&cards, "ses_test", 2_300, "点击后到达的继续").await;
    Turn::set_message_floor(&cards, "ses_test", None).await;
    let resolved = Turn::resolve_interactions(
        &cards,
        "ses_test",
        &["per_auto".into(), "per_auto_2".into()],
        &crate::bridge::turn::InlineResidue::Single("♻️ 已设为自动允许"),
        true,
    )
    .await;
    assert!(resolved.is_some(), "the mode change resolves the blocks");
    // Content written between the two asks predates the click: it stays above
    // the receipt. Content after the later ask follows it.
    Turn::set_message_floor(&cards, "ses_test", Some(2_500)).await;
    Turn::push_text_at(&cards, "ses_test", 2_500, "自动之后的内容").await;
    Turn::set_message_floor(&cards, "ses_test", None).await;
    // A message after the resolved asks but BEFORE the unresolved sibling's
    // ask (4_000 < 5_000) is still post-click for THIS receipt.
    Turn::set_message_floor(&cards, "ses_test", Some(4_000)).await;
    Turn::push_text_at(&cards, "ses_test", 4_000, "兄弟会话的提问之前").await;
    Turn::set_message_floor(&cards, "ses_test", None).await;
    Turn::flush_card(&cards, "ses_test").await;

    let text = card_text(&final_card(&platform).await);
    let receipt = text.find("♻️ 已设为自动允许").unwrap();
    assert!(
        text.find("两次提问之间").unwrap() < receipt,
        "content visible before the click stays above the receipt: {text}"
    );
    assert!(
        receipt < text.find("点击后到达的继续").unwrap()
            && receipt < text.find("自动之后的内容").unwrap()
            && receipt < text.find("兄弟会话的提问之前").unwrap(),
        "post-click content follows the receipt, the sibling ask aside: {text}"
    );
}

/// The surfacing drain's flush stands down while the card renders an
/// unanswered typed answer (issue #917): the applied content waits for the
/// form's own resolution flush, and the drain never wipes what the Host typed.
#[tokio::test]
async fn the_drain_flush_stands_down_for_an_unanswered_typed_answer() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    let cards = app.cards_handle();
    let request = crate::backend::types::QuestionRequest {
        id: "que_typed".into(),
        session_id: "ses_test".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "补充说明".into(),
            header: "说明".into(),
            options: Vec::new(),
            kind: crate::backend::types::FormFieldKind::String,
            custom: Some(true),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(
        Turn::add_question(
            &cards,
            "ses_test",
            &request,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            Some(1_000),
        )
        .await
    );
    Turn::flush_card(&cards, "ses_test").await;
    let before = platform.updated_cards().await.len();

    Turn::flush_card_unless_typed_answer(&cards, "ses_test").await;
    assert_eq!(
        platform.updated_cards().await.len(),
        before,
        "a card holding an unanswered typed answer is not repainted"
    );

    // The resolution drops the input; the next flush writes (the receipt).
    let receipt = |_: &str| "✅ 已回答".to_string();
    Turn::resolve_interactions(
        &cards,
        "ses_test",
        &["que_typed".into()],
        &crate::bridge::turn::InlineResidue::PerBlock(&receipt),
        true,
    )
    .await;
    let resolved = platform.updated_cards().await.len();
    Turn::flush_card_unless_typed_answer(&cards, "ses_test").await;
    assert!(
        platform.updated_cards().await.len() > resolved,
        "once the form is gone the deferred content is written"
    );
}

/// Issue #1103: a live question block's arrival write is its only writer.
/// When Feishu refuses it with its per-message frequency limit, the block must
/// still reach the card — the retry rides the next render pass, which the
/// typed-answer freeze would otherwise stand down for good, leaving a card
/// that says 「等待你的回答」 with only the question text on it.
#[tokio::test]
async fn a_rate_limited_question_arrival_is_retried_until_it_lands() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    let cards = app.cards_handle();
    let mut request = question_request("que_rated");
    request.session_id = "ses_test".into();

    // The arrival write is refused with `230429`: nothing was written, so the
    // card keeps the body it had (no controls, no box).
    platform.fail_update(UpdateFailure::RateLimited, 1);
    assert!(
        Turn::add_question(
            &cards,
            "ses_test",
            &request,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            Some(1_000),
        )
        .await
    );
    let before = platform.updated_cards().await.len();
    Turn::flush_card(&cards, "ses_test").await;
    assert_eq!(
        platform.updated_cards().await.len(),
        before + 1,
        "the arrival was attempted and refused"
    );

    // The next pass must write it: the block is owed, so the freeze stands
    // aside instead of guarding a box the card does not show.
    Turn::flush_card_unless_typed_answer(&cards, "ses_test").await;
    let delivered = platform.updated_cards().await;
    assert_eq!(
        delivered.len(),
        before + 2,
        "the owed arrival is retried on the next pass"
    );
    let text = delivered.last().expect("the retried body").to_string();
    assert!(
        text.contains("form_que_rated"),
        "the retried arrival carries the block's form: {text}"
    );
    assert!(
        text.contains("\"answer\":\"/a\""),
        "the retried arrival carries the option control the card was missing: {text}"
    );

    // The retry delivered, so the obligation is settled and the typed-answer
    // freeze is back: another pass writes nothing.
    Turn::flush_card_unless_typed_answer(&cards, "ses_test").await;
    assert_eq!(
        platform.updated_cards().await.len(),
        before + 2,
        "a delivered arrival settles the retry; the card is frozen again"
    );
}

/// A refused arrival is still retried (issue #1103): while the window is open the
/// next pass writes the block the pre-fix card never re-sent. The window's
/// expiry and the refusal/ambiguity split are the flush's own unit tests
/// (`a_definite_refusal_reopens_the_arrival_window`,
/// `an_ambiguous_failure_leaves_the_arrival_window_closed`,
/// `an_expired_arrival_window_warns_once_and_names_the_block`).
#[tokio::test]
async fn a_refused_question_arrival_is_retried_by_the_next_pass() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    let cards = app.cards_handle();
    let mut request = question_request("que_refused");
    request.session_id = "ses_test".into();

    platform.fail_update(UpdateFailure::Permanent, ALWAYS);
    assert!(
        Turn::add_question(
            &cards,
            "ses_test",
            &request,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            Some(1_000),
        )
        .await
    );
    Turn::flush_card(&cards, "ses_test").await;

    // While the window is open every pass retries: the arrival write is the
    // block's only writer, and a storm can outlast a tick or two.
    let before = platform.updated_cards().await.len();
    Turn::flush_card_unless_typed_answer(&cards, "ses_test").await;
    assert!(
        platform.updated_cards().await.len() > before,
        "the open window retries the arrival"
    );
}

/// The arrival carve-out is only for a block that is **not** on the card
/// (issue #1103): a second question arriving while the card already guards the
/// Host's typed box must not lift the freeze, or the retry would repaint the
/// box being typed into (#917).
#[tokio::test]
async fn a_second_question_arrival_keeps_the_freeze_for_a_live_typed_box() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend, platform.clone()).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    let cards = app.cards_handle();

    let mut first = question_request("que_first");
    first.session_id = "ses_test".into();
    assert!(
        Turn::add_question(
            &cards,
            "ses_test",
            &first,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            Some(1_000),
        )
        .await
    );
    // The first arrival lands, so its box is now the one the Host may be typing
    // into.
    Turn::flush_card(&cards, "ses_test").await;

    // The second question arrives while that box is shown, and it gets no
    // out-of-band flush of its own: only an armed retry would write it, which is
    // exactly what must not happen here.
    let mut second = question_request("que_second");
    second.session_id = "ses_test".into();
    assert!(
        Turn::add_question(
            &cards,
            "ses_test",
            &second,
            "/work",
            &crate::bridge::question::QuestionPaint::blank(1),
            Some(1_000),
        )
        .await
    );
    let before = platform.updated_cards().await.len();
    Turn::flush_card_unless_typed_answer(&cards, "ses_test").await;
    assert_eq!(
        platform.updated_cards().await.len(),
        before,
        "the second arrival arms no retry: the first question's box is being typed into"
    );
}

/// A question raised during an active turn is surfaced INLINE on the
/// streaming card; answering one of several only toasts and returns the
/// re-rendered streaming card (markers/已选 in the callback response — the
/// mechanism Feishu actually refreshes the clicked card with), while the
/// final answer finalizes the request and drops the inline section.
#[tokio::test]
async fn inline_question_answered_on_streaming_card() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_questions(vec![crate::backend::types::QuestionRequest {
        id: "que_inline".into(),
        session_id: "ses_test".into(),
        questions: vec![
            crate::backend::types::QuestionInfo {
                question: "选目录".into(),
                header: "目录".into(),
                options: vec![crate::backend::types::QuestionOption {
                    label: "/a".into(),
                    description: String::new(),
                    ..Default::default()
                }],
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            },
            crate::backend::types::QuestionInfo {
                question: "选分支".into(),
                header: "分支".into(),
                options: vec![crate::backend::types::QuestionOption {
                    label: "main".into(),
                    description: String::new(),
                    ..Default::default()
                }],
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            },
        ],
        ..Default::default()
    }]);
    let backend = Arc::new(mock);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    // Seed a session + active accumulator (an in-flight turn).
    seed_live_card(&app, "ses_test", "om_live").await;
    assert!(
        Turn::has_card(&app.cards_handle(), "ses_test").await,
        "accumulator expected"
    );

    // Run the question poller → the question is inlined on the accumulator.
    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.question.poll_passes, "the request sweep").await;

    let pending = Turn::live_questions(&app.cards_handle(), "ses_test").await;
    assert_eq!(pending.len(), 1, "question should be inlined");
    assert_eq!(pending[0].0, "que_inline");

    // Answer the first question → toast only, no card replacement.
    let value = serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "que_inline",
        "session_id": "ses_test",
        "question_index": 0,
        "answer": "/a",
    });
    let r1 = app.host_action(value).await.expect("result");
    assert_eq!(r1.toast.as_deref(), Some("已记录答案，还有 1 题未答"));
    // The returned card is the RE-RENDERED streaming card (markers in the
    // callback response — the reliable card-update mechanism). Feishu's
    // PATCH alone leaves the clicked card on its pre-answer state.
    let r1_card = r1
        .card
        .as_ref()
        .expect("inline answer must return the rebuilt card");
    let r1_text = r1_card.to_string();
    assert!(r1_text.contains("已选：/a"), "marker missing: {}", r1_text);
    assert!(!r1_text.contains("已选：main"), "q2 must stay open: {}", r1_text);
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);
    // The accumulator's inline question reflects the partial answer.
    let pending = Turn::live_questions(&app.cards_handle(), "ses_test").await;
    assert_eq!(pending[0].1[0], Some(vec!["/a".to_string()]));
    assert_eq!(pending[0].1[1], None);

    // Answer the second → finalized, reply called, inline section removed.
    let value = serde_json::json!({
        "action": "question",
        "reply": "answer",
        "request_id": "que_inline",
        "session_id": "ses_test",
        "question_index": 1,
        "answer": "main",
    });
    let r2 = app.host_action(value).await.expect("result");
    assert_eq!(r2.toast.as_deref(), Some("已回答"));
    // The ack carries the clicked card with the resolved block replaced by
    // its Interaction Receipt (ADR-0038) — the final answer is as instant as
    // the partial ones.
    let ack = r2
        .card
        .as_ref()
        .expect("inline final answer must carry the updated card in the ack")
        .to_string();
    assert!(
        ack.contains("✅ 已回答：选目录 /a；选分支 main"),
        "receipt missing: {}",
        ack
    );
    assert!(
        !ack.contains("无法回答") && !ack.contains("已选："),
        "the resolved block (and its controls) must be gone: {}",
        ack
    );
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, vec![vec!["/a".to_string()], vec!["main".to_string()]]);
    assert!(
        Turn::live_questions(&app.cards_handle(), "ses_test")
            .await
            .is_empty()
    );
}

/// A partial answer opens the next question with a control for every option —
/// including a single-select with more than the old three-option limit. The
/// old renderer folded those into an `overflow`, which Feishu does not paint
/// when it sits inside the block's root-level form (#917 part 3), so the next
/// question appeared as its heading and input with nothing to click.
#[tokio::test]
async fn a_partial_answer_opens_the_next_questions_option_buttons() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let option = |label: &str| crate::backend::types::QuestionOption {
        label: label.into(),
        description: String::new(),
        ..Default::default()
    };
    let question = |header: &str, options: Vec<&str>| crate::backend::types::QuestionInfo {
        question: format!("{header}？"),
        header: header.into(),
        options: options.into_iter().map(option).collect(),
        kind: crate::backend::types::FormFieldKind::String,
        custom: None,
        ..Default::default()
    };
    let mut mock = MockBackend::new(realistic_parts());
    mock.ask_questions(vec![crate::backend::types::QuestionRequest {
        id: "que_many".into(),
        session_id: "ses_test".into(),
        questions: vec![
            question("第一题", vec!["/a", "/b", "/c"]),
            question("第二题", vec!["/a", "/b", "/c", "/d"]),
        ],
        ..Default::default()
    }]);
    let app = Arc::new(App::new(cfg, Arc::new(mock), Arc::new(RecordingPlatform::new())).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;

    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.question.poll_passes, "the request sweep").await;

    let r = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_many",
            "session_id": "ses_test",
            "question_index": 0,
            "answer": "/a",
        }))
        .await
        .expect("result");
    assert_eq!(r.toast.as_deref(), Some("已记录答案，还有 1 题未答"));
    let card = r.card.expect("the inline answer returns the rebuilt card");
    let mut buttons = Vec::new();
    collect_buttons(&card, &mut buttons);
    let second: Vec<_> = buttons
        .into_iter()
        .filter(|b| b["value"]["question_index"] == 1 && b["value"]["answer"].is_string())
        .collect();
    assert_eq!(
        second.len(),
        4,
        "the next question keeps one button per option: {card}"
    );
    assert_eq!(second[3]["value"]["answer"], "/d");
    assert!(
        !card.to_string().contains("\"tag\":\"overflow\""),
        "no folding control Feishu drops inside the form: {card}"
    );
}

/// Every `button` object anywhere in a card, in document order.
fn collect_buttons<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            if map.get("tag").and_then(|tag| tag.as_str()) == Some("button") {
                out.push(value);
            }
            for child in map.values() {
                collect_buttons(child, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_buttons(item, out);
            }
        }
        _ => {}
    }
}

/// #130: a question resolved by another client leaves the pending list. The
/// sweep must drop its remembered state, while a still-pending request's state
/// survives so its card keeps resolving.
#[tokio::test]
async fn sweep_prunes_state_of_requests_resolved_elsewhere() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    // que_live is still pending; que_gone was resolved elsewhere meanwhile.
    backend.ask_question(question_request("que_live"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_work_dir(&app).await;

    app.question
        .remember_question(&question_request("que_gone"), "/work")
        .await;
    app.question
        .remember_question(&question_request("que_live"), "/work")
        .await;

    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        !app.question.has_question("que_gone").await,
        "state of a request that left pending must be pruned"
    );
    assert!(
        app.question.has_question("que_live").await,
        "state of a pending request must survive the sweep"
    );
}

/// A zero-mapping card recorded with directory "" must still be reconciled by
/// the unscoped lane after a Session mapping is added, and a failed unscoped
/// list must keep that card live until a sweep can speak for it.
#[tokio::test]
async fn unscoped_lane_reconciles_zero_mapping_cards_and_holds_on_list_failure() {
    use crate::bridge::request::flow::SentCard;
    use crate::bridge::request::kind::InteractionKind;
    use crate::bridge::surfaces::StandaloneSurface;

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    app.question.sent_cards.lock().await.insert(
        "que_zero".into(),
        SentCard {
            message_id: "om_zero".into(),
            summary: "未映射问题".into(),
            directory: String::new(),
            session_id: String::new(),
            session_title: String::new(),
        },
    );
    app.question.surfaces.set_standalone(
        "que_zero",
        StandaloneSurface {
            client_id: String::new(),
            kind: InteractionKind::Question,
            message_id: "om_zero".into(),
            summary: "未映射问题".into(),
            directory: String::new(),
            session_id: String::new(),
            session_title: String::new(),
        },
    );

    // A mapped directory does not by itself provide the unscoped lane; the
    // tracked empty-directory card keeps that lane active for reconciliation.
    seed_work_dir(&app).await;
    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        !app.question.sent_cards.lock().await.contains_key("que_zero"),
        "the empty-directory card is stale even with directories mapped"
    );
    assert!(
        app.question.surfaces.standalone("que_zero").is_none(),
        "its persisted standalone surface is pruned"
    );
    let stale = platform
        .calls
        .lock()
        .await
        .iter()
        .rev()
        .find_map(|call| match call {
            PlatformCall::UpdateMessage { message_id, card } if message_id == "om_zero" => Some(card.clone()),
            _ => None,
        })
        .expect("the stale card is repainted");
    assert!(
        card_buttons(&stale).is_empty(),
        "the stale card must not retain live controls: {stale}"
    );

    // Fresh card for the failure path, now with zero mapped Sessions: clear
    // the mapping actually added above so the unscoped lane is the only list
    // scope, then make that list fail and verify the card stays live.
    app.flow_handles()
        .sessions
        .store
        .lock()
        .await
        .remove_persist("ses_1")
        .expect("clear the seeded mapping");
    assert!(
        app.flow_handles()
            .sessions
            .store
            .lock()
            .await
            .directories()
            .is_empty(),
        "the failure phase must have zero mapped Sessions"
    );
    app.question.sent_cards.lock().await.insert(
        "que_fail".into(),
        SentCard {
            message_id: "om_fail".into(),
            summary: "未映射失败".into(),
            directory: String::new(),
            session_id: String::new(),
            session_title: String::new(),
        },
    );
    app.question.surfaces.set_standalone(
        "que_fail",
        StandaloneSurface {
            client_id: String::new(),
            kind: InteractionKind::Question,
            message_id: "om_fail".into(),
            summary: "未映射失败".into(),
            directory: String::new(),
            session_id: String::new(),
            session_title: String::new(),
        },
    );
    backend
        .fail_list_questions
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        app.question.sent_cards.lock().await.contains_key("que_fail"),
        "a failed unscoped list must not mark the empty-directory card stale"
    );
    assert!(
        app.question.surfaces.standalone("que_fail").is_some(),
        "a failed unscoped list must keep the standalone surface"
    );
    assert!(
        !platform.calls.lock().await.iter().any(
            |call| matches!(call, PlatformCall::UpdateMessage { message_id, .. } if message_id == "om_fail")
        ),
        "no stale repaint is emitted while the unscoped list is unknown"
    );
}

/// #130: a directory whose list call fails or times out this sweep says
/// nothing about its requests — their state must survive (unknown ≠ resolved).
#[tokio::test]
async fn sweep_keeps_state_when_the_directory_list_fails() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = MockBackend::new(realistic_parts());
    // The first list call hangs (half-open connection after a restart); later
    // calls would serve normally.
    backend.hang_question_lists(1);
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    app.question
        .list_timeout_ms
        .store(30, std::sync::atomic::Ordering::Relaxed);
    seed_work_dir(&app).await;

    app.question
        .remember_question(&question_request("que_1"), "/work")
        .await;

    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;

    assert!(
        app.question.has_question("que_1").await,
        "a failed list must not be read as 'resolved'"
    );
}

/// #144: a directory whose list call fails must not clear its live question
/// surfaces — the standalone card and the inline section both survive until a
/// SUCCESSFUL list proves the request gone.
#[tokio::test]
async fn failed_directory_list_keeps_question_surfaces() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    // The requests are resolved elsewhere while the run stays live, so the
    // healed directory's cleanup leaves the neutral receipt.
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_session_status("ses_1", Some(crate::backend::types::SessionStatus::Busy));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform.clone()).unwrap());
    seed_work_dir(&app).await;

    assert_failed_dir_keeps_surfaces(
        &app,
        &app.question,
        &backend.hang_list_questions,
        &platform,
        FailedDirSurfaces {
            card_id: "que_card",
            card_message_id: "om_card",
            inline_id: "que_inline",
            inline_request: crate::bridge::request::kind::PendingRequest::Question(question_request(
                "que_inline",
            )),
        },
    )
    .await;
}

/// #130: the sweep must not wipe an in-progress multi-select. A refresh keeps
/// the live toggles, and the prune keeps the entry while it is pending.
#[tokio::test]
async fn sweep_keeps_partial_multi_select_toggles() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let multi = crate::backend::types::QuestionRequest {
        id: "que_multi".into(),
        session_id: "ses_1".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "选择水果".into(),
            header: "水果".into(),
            options: vec![
                crate::backend::types::QuestionOption {
                    label: "苹果".into(),
                    description: String::new(),
                    ..Default::default()
                },
                crate::backend::types::QuestionOption {
                    label: "香蕉".into(),
                    description: String::new(),
                    ..Default::default()
                },
            ],
            kind: crate::backend::types::FormFieldKind::Multiselect,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut backend = MockBackend::new(realistic_parts());
    // The request is still pending, so the sweep refreshes instead of pruning.
    backend.ask_question(multi.clone());
    let backend = Arc::new(backend);
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());
    seed_work_dir(&app).await;
    app.question.remember_question(&multi, "/work").await;

    let value = |reply: &str, answer: &str| {
        serde_json::json!({
            "action": "question",
            "reply": reply,
            "request_id": "que_multi",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": answer,
        })
    };

    let toggled = app
        .host_action(value("answer", "苹果"))
        .await
        .expect("toggle result");
    assert!(
        card_text(&toggled.card.unwrap()).contains("已选：苹果"),
        "toggle must be live before the sweep"
    );

    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;

    // The live selection survived: confirming locks it and submits with it.
    app.host_action(value("confirm", ""))
        .await
        .expect("confirm result");
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "confirming the surviving toggle must submit");
    assert_eq!(calls[0].1, vec![vec!["苹果".to_string()]]);
}

/// #130: a directory that leaves the session store stops being polled, so its
/// pruned state must not be classified as resolved later — the click gets the
/// truthful stale-card hint instead of a false "已处理".
#[tokio::test]
async fn vanished_directory_is_no_longer_treated_as_known() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_question(question_request("que_1"));
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_work_dir(&app).await;

    app.question
        .remember_question(&question_request("que_1"), "/work")
        .await;

    // First sweep: the request is pending → state kept, /work known.
    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    assert!(app.question.has_question("que_1").await);

    // The session mapping is forgotten: /work is no longer polled, so the
    // sweep has no evidence the request resolved — it only drops the state.
    app.core.sessions.lock().await.remove_persist("ses_1").unwrap();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    assert!(
        !app.question.has_question("que_1").await,
        "state of an unpolled directory is dropped"
    );

    let result = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_1",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": "/a",
        }))
        .await
        .expect("a late click must get a result");
    let card = result.card.expect("standalone card").to_string();
    assert!(card.contains("失效"), "stale-card hint expected: {card}");
    assert!(
        !card.contains("已处理"),
        "an unpolled directory must not be read as resolved: {card}"
    );
}

/// #130: an inline late click never replaces the streaming card — it gets a
/// card-less ack with the classified toast (neutral when the directory is
/// known, truthful stale otherwise).
#[tokio::test]
async fn late_inline_click_is_cardless_and_classified() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_work_dir(&app).await;
    Turn::seed_card(&app.cards_handle(), "ses_1", None).await;

    // A pruned sweep marks /work as a known directory.
    app.question
        .remember_question(&question_request("que_1"), "/work")
        .await;
    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;

    let value = |id: &str, directory: &str| {
        serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": id,
            "session_id": "ses_1",
            "directory": directory,
            "question_index": 0,
            "answer": "/a",
        })
    };

    // Known directory, state gone → neutral toast, no card replacement.
    let neutral = app.host_action(value("que_1", "/work")).await.expect("result");
    assert!(
        neutral.card.is_none(),
        "an inline answer must not replace the streaming card"
    );
    assert_eq!(neutral.toast.as_deref(), Some("该问题已处理"));

    // Unknown directory → truthful stale toast, still card-less.
    let stale = app.host_action(value("que_1", "/other")).await.expect("result");
    assert!(
        stale.card.is_none(),
        "an inline answer must not replace the streaming card"
    );
    assert_eq!(stale.toast.as_deref(), Some("此卡片已失效"));
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);
}

/// #130: after the sweep pruned a request resolved elsewhere, a late click on
/// its card gets the neutral result — no backend call, no silent no-op, and no
/// revived per-request state.
#[tokio::test]
async fn late_click_on_pruned_request_is_neutral_and_stateless() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_work_dir(&app).await;

    app.question
        .remember_question(&question_request("que_1"), "/work")
        .await;

    // A successful sweep with nothing pending prunes the state.
    let mut seen = std::collections::HashSet::new();
    app.question.sweep(&app.flow_handles(), &mut seen).await;
    assert!(!app.question.has_question("que_1").await);

    let result = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_1",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": "/a",
        }))
        .await
        .expect("a late click must get a result, never a silent no-op");
    let card = result.card.expect("standalone card").to_string();
    assert!(card.contains("已处理"), "neutral card expected: {}", card);
    assert!(!card.contains("处理失败"), "must not be a failure: {}", card);
    assert_eq!(
        backend.reply_question_calls.lock().await.len(),
        0,
        "a pruned request must not be replied to"
    );
    assert!(
        !app.question.has_question("que_1").await,
        "the neutral response must not revive state"
    );
}

/// #130: missing state + a directory this process never listed successfully
/// (fresh restart before the first sweep, unknown directory) proves nothing —
/// the click must not claim the request was handled. Same truth without a
/// payload directory.
#[tokio::test]
async fn late_click_without_directory_knowledge_is_truthful_not_handled() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    let value = |directory: Option<&str>| {
        let mut v = serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_1",
            "session_id": "ses_1",
            "question_index": 0,
            "answer": "/a",
        });
        if let Some(d) = directory {
            v["directory"] = serde_json::Value::String(d.to_string());
        }
        v
    };

    for directory in [Some("/work"), None] {
        let result = app
            .host_action(value(directory))
            .await
            .expect("a late click must get a result, never a silent no-op");
        let card = result.card.expect("standalone card").to_string();
        assert!(
            card.contains("失效"),
            "stale-card hint expected (directory={directory:?}): {card}"
        );
        assert!(
            !card.contains("已处理"),
            "must not claim handled without knowledge (directory={directory:?}): {card}"
        );
        assert!(
            !card.contains("处理失败"),
            "must not be a failure (directory={directory:?}): {card}"
        );
    }
    assert_eq!(
        backend.reply_question_calls.lock().await.len(),
        0,
        "an unverifiable click must not be replied to"
    );
    assert!(
        !app.question.has_question("que_1").await,
        "the stale-card response must not create state"
    );
}

/// #130: submit/reject ride the same gate, and a gated click must leave no
/// claim behind — a later legitimate click still replies, and once answered a
/// double click still re-serves the winning result.
#[tokio::test]
async fn gated_submit_leaves_no_claim_and_preserves_replays() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());

    let value = |id: &str, reply: &str| {
        serde_json::json!({
            "action": "question",
            "reply": reply,
            "request_id": id,
            "session_id": "ses_1",
            "directory": "/work",
        })
    };

    // Gated: no state, unknown directory — no reply, no state revived.
    app.host_action(value("que_submit", "submit"))
        .await
        .expect("gated submit still answers");
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);
    assert!(!app.question.has_question("que_submit").await);

    // The request is re-listed and remembered: submit replies exactly once.
    app.question
        .remember_question(&question_request("que_submit"), "/work")
        .await;
    let first = app
        .host_action(value("que_submit", "submit"))
        .await
        .expect("submit result");
    assert_eq!(backend.reply_question_calls.lock().await.len(), 1);
    // A fast re-click re-serves the winning result, never a second reply.
    let second = app
        .host_action(value("que_submit", "submit"))
        .await
        .expect("replay result");
    assert_eq!(first.card, second.card, "double click replays the first result");
    assert_eq!(backend.reply_question_calls.lock().await.len(), 1);

    // Same composition for reject.
    app.host_action(value("que_reject", "reject"))
        .await
        .expect("gated reject still answers");
    assert_eq!(backend.reply_question_calls.lock().await.len(), 1);
    app.question
        .remember_question(&question_request("que_reject"), "/work")
        .await;
    let first = app
        .host_action(value("que_reject", "reject"))
        .await
        .expect("reject result");
    assert_eq!(backend.reply_question_calls.lock().await.len(), 2);
    let second = app
        .host_action(value("que_reject", "reject"))
        .await
        .expect("replay result");
    assert_eq!(first.card, second.card, "double click replays the first result");
    assert_eq!(backend.reply_question_calls.lock().await.len(), 2);
}

// ===== Interaction Receipts (ADR-0038) =====

/// Final submit ("跳过剩余") and reject both replace the inline block with
/// their Interaction Receipt in the same ack — the click's OWN card, updated
/// atomically, not a PATCH behind a toast.
#[tokio::test]
async fn inline_question_submit_and_reject_leave_receipts() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_questions(vec![
        crate::backend::types::QuestionRequest {
            id: "que_submit".into(),
            session_id: "ses_test".into(),
            questions: vec![
                crate::backend::types::QuestionInfo {
                    question: "选目录".into(),
                    header: "目录".into(),
                    options: vec![crate::backend::types::QuestionOption {
                        label: "/a".into(),
                        description: String::new(),
                        ..Default::default()
                    }],
                    kind: crate::backend::types::FormFieldKind::String,
                    custom: None,
                    ..Default::default()
                },
                crate::backend::types::QuestionInfo {
                    question: "选分支".into(),
                    header: "分支".into(),
                    options: vec![crate::backend::types::QuestionOption {
                        label: "main".into(),
                        description: String::new(),
                        ..Default::default()
                    }],
                    kind: crate::backend::types::FormFieldKind::String,
                    custom: None,
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
        crate::backend::types::QuestionRequest {
            id: "que_reject".into(),
            session_id: "ses_test".into(),
            questions: vec![crate::backend::types::QuestionInfo {
                question: "继续吗？".into(),
                header: "下一步".into(),
                options: vec![crate::backend::types::QuestionOption {
                    label: "继续".into(),
                    description: String::new(),
                    ..Default::default()
                }],
                kind: crate::backend::types::FormFieldKind::String,
                custom: None,
                ..Default::default()
            }],
            ..Default::default()
        },
    ]);
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.question.poll_passes, "the request sweep").await;
    assert_eq!(
        Turn::live_questions(&app.cards_handle(), "ses_test").await.len(),
        2,
        "both questions inlined"
    );

    // Partially answer que_submit, then submit ("跳过剩余").
    let partial = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_submit",
            "session_id": "ses_test",
            "question_index": 0,
            "answer": "/a",
        }))
        .await
        .expect("a card-action result");
    assert!(
        card_text(partial.card.as_ref().expect("partial answers carry the card")).contains("已选：/a"),
        "partial markers must stay live"
    );
    let submitted = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "submit",
            "request_id": "que_submit",
            "session_id": "ses_test",
        }))
        .await
        .expect("a card-action result");
    assert_eq!(submitted.toast.as_deref(), Some("已提交"));
    let ack_card = submitted
        .card
        .as_ref()
        .expect("submit must carry the updated card in the ack");
    let ack = card_text(ack_card);
    assert!(
        ack.contains("✅ 已回答：选目录 /a；选分支 （未作答）"),
        "submit receipt missing: {}",
        ack
    );
    assert!(
        !card_buttons(ack_card)
            .iter()
            .any(|b| b["value"]["request_id"] == "que_submit")
            && !ack.contains("已选："),
        "the submitted block (and its controls) is gone: {}",
        ack
    );
    // The other request's block is still live.
    assert!(ack.contains("继续吗？"), "que_reject must stay: {}", ack);

    // Reject the other request: a second receipt, no live block left.
    let rejected = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "reject",
            "request_id": "que_reject",
            "session_id": "ses_test",
        }))
        .await
        .expect("a card-action result");
    assert_eq!(rejected.toast.as_deref(), Some("已拒绝回答"));
    let ack_card = rejected
        .card
        .as_ref()
        .expect("reject must carry the updated card in the ack");
    let ack = card_text(ack_card);
    assert!(
        ack.contains("🚫 已拒绝：继续吗？"),
        "reject receipt missing: {}",
        ack
    );
    assert!(
        !card_buttons(ack_card)
            .iter()
            .any(|b| b["value"]["request_id"] == "que_reject")
            && !ack.contains("已选："),
        "the rejected block (and its controls) is gone: {}",
        ack
    );
    // Both receipts are rendered from the accumulator.
    let cards = app.cards_handle();
    assert!(Turn::live_questions(&cards, "ses_test").await.is_empty());
    let rendered = Turn::rendered_card(&cards, "ses_test").await.unwrap().to_string();
    assert!(
        rendered.contains("✅ 已回答：选目录 /a；选分支 （未作答）"),
        "{}",
        rendered
    );
    assert!(rendered.contains("🚫 已拒绝：继续吗？"), "{}", rendered);

    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 2, "one submit + one reject: {:?}", calls);
    assert_eq!(
        calls[0].1,
        vec![vec!["/a".to_string()], Vec::<String>::new()],
        "submit carries the answered slots and the skipped one empty"
    );
}

/// A click that finds the question already resolved by another client gets the
/// neutral "handled elsewhere" receipt on the clicked card, carried in the
/// same ack.
#[tokio::test]
async fn inline_question_click_after_remote_resolution_gets_receipt() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.ask_questions(vec![crate::backend::types::QuestionRequest {
        id: "que_gone".into(),
        session_id: "ses_test".into(),
        questions: vec![crate::backend::types::QuestionInfo {
            question: "选目录".into(),
            header: "目录".into(),
            options: vec![crate::backend::types::QuestionOption {
                label: "/a".into(),
                description: String::new(),
                ..Default::default()
            }],
            kind: crate::backend::types::FormFieldKind::String,
            custom: None,
            ..Default::default()
        }],
        ..Default::default()
    }]);
    backend.question_resolved_elsewhere();
    let backend = Arc::new(backend);
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_live_card(&app, "ses_test", "om_live").await;
    tokio::spawn({
        let app = app.clone();
        async move {
            app.question
                .poll_interval_ms
                .store(50, std::sync::atomic::Ordering::Relaxed);
            let _ = app.question.poll_loop(&app.flow_handles()).await;
        }
    });
    wait_for_first_poll_pass(&app.question.poll_passes, "the request sweep").await;

    let result = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_gone",
            "session_id": "ses_test",
            "question_index": 0,
            "answer": "/a",
        }))
        .await
        .expect("a card-action result");
    assert_eq!(result.toast.as_deref(), Some("该问题已处理"));
    let ack = result
        .card
        .expect("the ack must carry the clicked card")
        .to_string();
    assert!(
        ack.contains("⏱ 已由其他客户端处理：选目录"),
        "neutral receipt missing: {}",
        ack
    );
    assert!(
        !ack.contains("无法回答"),
        "the resolved block must be gone: {}",
        ack
    );
    assert!(
        Turn::live_questions(&app.cards_handle(), "ses_test")
            .await
            .is_empty()
    );
}

/// Issue #917 part 3 — lossless switching: the folded question's 作答这道题 is a
/// form submit, so the text typed into the open question's box travels with it.
/// Switching must never answer anything, and the next card seeds each box from
/// the draft the switch carried.
#[tokio::test]
async fn switching_questions_carries_the_typed_draft() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());

    let typed = |n: usize| crate::backend::types::QuestionInfo {
        question: format!("问题 {n}"),
        header: format!("h{n}"),
        options: vec![crate::backend::types::QuestionOption {
            label: format!("/a{n}"),
            description: String::new(),
            ..Default::default()
        }],
        kind: crate::backend::types::FormFieldKind::String,
        custom: None,
        ..Default::default()
    };
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_switch".into(),
                session_id: "ses_1".into(),
                questions: vec![typed(1), typed(2)],
                ..Default::default()
            },
            "/work",
        )
        .await;

    // The REAL callback: a form submit carries no `value` (the probe in ADR-0094
    // measured that), so the routing rides the button `name` and ws.rs rebuilds
    // it — including the directory re-resolution the handler does when the name
    // cannot carry one.
    let switch = |target: u64, from: u64, draft: &str| {
        let payload = serde_json::json!({
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": format!("open|que_switch|ses_1|{target}|{from}"),
                    "form_value": { format!("custom_{from}"): draft },
                }
            }
        });
        crate::feishu::ws::extract_card_action_value(payload.to_string().as_bytes())
            .expect("the name-only switch decodes")
    };

    // Switch to question 2 while question 1 holds typed text.
    let first = app
        .host_action(switch(1, 0, "打到一半"))
        .await
        .expect("the switch returns a card");
    assert_eq!(first.toast.as_deref(), Some("已切到第 2 题"));
    let card = first.card.expect("a repainted card");
    let text = card_text(&card);
    assert!(text.contains("**2. h2**"), "question 2 is open: {text}");
    // Question 2's box is the card's only input, and it starts empty.
    let inputs: Vec<_> = card_inputs(&card);
    assert_eq!(inputs.len(), 1, "one box at a time: {text}");
    assert_eq!(inputs[0]["name"], "custom_1");
    assert!(inputs[0].get("default_value").is_none(), "{text}");
    // No answer was recorded and no reply was sent.
    assert_eq!(backend.reply_question_calls.lock().await.len(), 0);

    // Switch back: the text typed into question 1 comes back with it.
    let second = app.host_action(switch(0, 1, "")).await.expect("a card");
    assert_eq!(second.toast.as_deref(), Some("已切到第 1 题"));
    let card = second.card.expect("a repainted card");
    let inputs = card_inputs(&card);
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0]["name"], "custom_0");
    assert_eq!(
        inputs[0]["default_value"], "打到一半",
        "the draft is seeded back: {}",
        card
    );
    assert_eq!(
        backend.reply_question_calls.lock().await.len(),
        0,
        "switching must never answer the request"
    );

    // Clearing the box and switching away must CLEAR the draft, not leave the
    // old text to be seeded back: a client may send no `form_value` at all for
    // an empty box.
    // The measured client sends `custom_0: ""` for an empty box (pinned in
    // `ws.rs`); this is the defensive shape — a form payload without the box.
    let cleared = serde_json::json!({
        "schema": "2.0",
        "event": { "action": { "tag": "button", "name": "open|que_switch|ses_1|1|0", "form_value": {} } }
    });
    let cleared = crate::feishu::ws::extract_card_action_value(cleared.to_string().as_bytes())
        .expect("a name-only switch decodes");
    let away = app.host_action(cleared).await.expect("an ack");
    assert_eq!(away.toast.as_deref(), Some("已切到第 2 题"));
    let back = app.host_action(switch(0, 1, "")).await.expect("an ack");
    let card = back.card.expect("a repaint");
    let inputs = card_inputs(&card);
    assert!(
        inputs[0].get("default_value").is_none(),
        "an emptied box stays empty after switching back: {}",
        card
    );
}

/// #1428: a request past the 8-question page size is answerable from Feishu
/// across pages inside the same card. A page turn carries the typed draft and
/// returns it; answering the first eight questions advances the card to page 2
/// on its own, and the last answer submits all nine together.
#[tokio::test]
async fn a_nine_question_request_is_answerable_across_pages() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());
    let typed = |n: usize| crate::backend::types::QuestionInfo {
        question: format!("问题 {n}"),
        header: format!("h{n}"),
        options: vec![crate::backend::types::QuestionOption {
            label: format!("/a{n}"),
            ..Default::default()
        }],
        kind: crate::backend::types::FormFieldKind::String,
        custom: None,
        ..Default::default()
    };
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_pages".into(),
                session_id: "ses_1".into(),
                questions: (1..=9).map(typed).collect(),
                ..Default::default()
            },
            "/work",
        )
        .await;

    let page_turn = |target: u64, from: u64, draft: &str| {
        let payload = serde_json::json!({
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": format!("open|que_pages|ses_1|{target}|{from}"),
                    "form_value": { format!("custom_{from}"): draft },
                }
            }
        });
        crate::feishu::ws::extract_card_action_value(payload.to_string().as_bytes())
            .expect("the page-turn submit decodes")
    };

    // Page 1 -> page 2: question 9 opens, question 1 leaves the card.
    let turned = app
        .host_action(page_turn(8, 0, "九题草稿"))
        .await
        .expect("a card");
    assert_eq!(turned.toast.as_deref(), Some("已切到第 9 题"));
    let card = turned.card.expect("a repainted card");
    let text = card_text(&card);
    assert!(text.contains("第 2/2 页 · 共 9 题"), "page 2 indicator: {text}");
    assert!(text.contains("**9. h9**"), "question 9 is visible: {text}");
    assert!(!text.contains("**1. h1**"), "question 1 is on page 1: {text}");
    assert_eq!(card_inputs(&card)[0]["name"], "custom_8");
    assert!(
        backend.reply_question_calls.lock().await.is_empty(),
        "turning a page must not answer anything"
    );

    // A stale turn from the old page is refused without repainting the open box.
    let stale = app.host_action(page_turn(8, 0, "过期")).await.expect("an ack");
    assert_eq!(stale.toast.as_deref(), Some("已按最新的选择更新"));
    assert!(
        stale.card.is_none(),
        "a stale page turn must not repaint the open box"
    );

    // Page 2 -> page 1 brings question 1's draft back.
    let back = app.host_action(page_turn(0, 8, "")).await.expect("a card");
    let card = back.card.expect("a repainted card");
    let inputs = card_inputs(&card);
    assert_eq!(inputs[0]["name"], "custom_0");
    assert_eq!(
        inputs[0]["default_value"], "九题草稿",
        "the page turn preserved the draft: {}",
        card
    );

    // Answer questions 1..8; after the eighth, the card advances to page 2.
    let answer = |index: u64| {
        serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_pages",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": index,
            "answer": format!("/a{}", index + 1),
        })
    };
    for index in 0..8u64 {
        let result = app.host_action(answer(index)).await.expect("an ack");
        assert!(
            backend.reply_question_calls.lock().await.is_empty(),
            "questions remain open after {index}"
        );
        if index == 7 {
            let card = result.card.expect("the eighth answer repaints");
            let text = card_text(&card);
            assert!(text.contains("第 2/2 页 · 共 9 题"), "advanced to page 2: {text}");
            assert!(text.contains("**9. h9**"), "question 9 is open: {text}");
            assert_eq!(card_inputs(&card)[0]["name"], "custom_8");
        }
    }

    // The ninth answer submits every question's answer once.
    let done = app.host_action(answer(8)).await.expect("the completion ack");
    let text = card_text(done.card.as_ref().expect("a completion card"));
    assert!(text.contains("已回答"), "the request completed: {text}");
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1, "one reply for the whole request");
    let expected: Vec<Vec<String>> = (1..=9).map(|n| vec![format!("/a{n}")]).collect();
    assert_eq!(calls[0].1, expected, "all nine answers landed");
}

fn options_question(n: usize, custom: Option<bool>) -> crate::backend::types::QuestionInfo {
    crate::backend::types::QuestionInfo {
        question: "选一个目录".into(),
        header: "目录".into(),
        options: (0..n)
            .map(|i| crate::backend::types::QuestionOption {
                label: format!("/a{i}"),
                description: String::new(),
                ..Default::default()
            })
            .collect(),
        kind: crate::backend::types::FormFieldKind::String,
        custom,
        ..Default::default()
    }
}

/// #1283: a 200-option question is answerable from Feishu across option
/// pages; a later page's option submits like any other answer.
#[tokio::test]
async fn a_200_option_question_answers_from_a_later_option_page() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_opts".into(),
                session_id: "ses_1".into(),
                questions: vec![options_question(200, Some(false))],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let turn = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "option_page",
            "request_id": "que_opts",
            "session_id": "ses_1",
            "question_index": 0,
            "option_page": 1,
            "from_index": 0,
        }))
        .await
        .expect("an option page turn");
    assert_eq!(turn.toast.as_deref(), Some("已切到第 2 页选项"));
    let card = turn.card.expect("page 2 repaints");
    let text = card_text(&card);
    assert!(text.contains("选项 13–24 / 200"), "page 2 indicator: {text}");
    assert!(text.contains("- /a12"), "page 2 starts at /a12: {text}");
    assert!(text.contains("- /a23"), "page 2 reaches /a23: {text}");
    assert!(!text.contains("- /a0\n"), "page 1 is off the card: {text}");
    assert!(
        backend.reply_question_calls.lock().await.is_empty(),
        "turning an option page must not answer"
    );

    let answered = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "answer",
            "request_id": "que_opts",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": 0,
            "answer": "/a23",
        }))
        .await
        .expect("the page-2 option answers");
    assert!(card_text(answered.card.as_ref().expect("completion card")).contains("已回答"));
    let calls = backend.reply_question_calls.lock().await.clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, vec![vec!["/a23".to_string()]]);
}

/// #1283: an option-page turn on the open question rides the form submit so
/// the typed draft returns; a stale turn or an unavailable page is refused
/// without repainting an open typed box or answering.
#[tokio::test]
async fn an_option_page_turn_carries_the_typed_draft_and_refuses_stale_turns() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_opt_draft".into(),
                session_id: "ses_1".into(),
                questions: vec![options_question(200, None), options_question(1, None)],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let turn = |question: u64, page: u64, from: u64, draft: &str| {
        let payload = serde_json::json!({
            "schema": "2.0",
            "event": {
                "action": {
                    "tag": "button",
                    "name": format!("opage|que_opt_draft|ses_1|{question}|{page}|{from}"),
                    "form_value": { format!("custom_{from}"): draft },
                }
            }
        });
        crate::feishu::ws::extract_card_action_value(payload.to_string().as_bytes())
            .expect("the option page submit decodes")
    };

    let turned = app
        .host_action(turn(0, 1, 0, "选项草稿"))
        .await
        .expect("a repainted card");
    let card = turned.card.expect("page 2 repaints");
    let text = card_text(&card);
    assert!(text.contains("选项 13–24 / 200"), "page 2 indicator: {text}");
    let inputs = card_inputs(&card);
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0]["name"], "custom_0");
    assert_eq!(
        inputs[0]["default_value"], "选项草稿",
        "the option page turn preserved the draft: {card}"
    );
    assert!(backend.reply_question_calls.lock().await.is_empty());

    // Open question 2; an option turn still claiming to ride question 1's box
    // is stale and must not repaint question 2's open input.
    let switched = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "open",
            "request_id": "que_opt_draft",
            "session_id": "ses_1",
            "question_index": 1,
            "from_index": 0,
            "form_value": { "custom_0": "" },
        }))
        .await
        .expect("question 2 opens");
    assert!(card_text(switched.card.as_ref().expect("a card")).contains("**2. 目录**"));
    let stale = app.host_action(turn(0, 0, 0, "过期")).await.expect("an ack");
    assert_eq!(stale.toast.as_deref(), Some("已按最新的选择更新"));
    assert!(stale.card.is_none(), "a stale turn must not repaint the open box");
    let unavailable = app.host_action(turn(0, 99, 1, "保留")).await.expect("an ack");
    assert_eq!(unavailable.toast.as_deref(), Some("该选项页已失效"));
    assert!(
        unavailable.card.is_none(),
        "an unavailable page must not repaint the open box"
    );
    assert!(backend.reply_question_calls.lock().await.is_empty());
}

/// The same switch, but on the STREAMING card: the clicked card's ack is the
/// repaint, and the block in the accumulator must carry the new open question
/// and the drafts — otherwise the next render tick reverts the card.
/// The no-form shape: two Boolean questions, no typed box, so the folded
/// switch is an ordinary action carrying its `value` (no `name`, no
/// `form_value`). It must still open the target and repaint.
#[tokio::test]
async fn a_switch_without_a_form_opens_the_target_from_its_value() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());
    let boolean = |n: usize| crate::backend::types::QuestionInfo {
        question: format!("确认 {n}"),
        header: format!("h{n}"),
        kind: crate::backend::types::FormFieldKind::Boolean,
        ..Default::default()
    };
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_bool".into(),
                session_id: "ses_1".into(),
                questions: vec![boolean(1), boolean(2)],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let payload = serde_json::json!({
        "schema": "2.0",
        "event": { "action": { "tag": "button", "value": {
            "action": "question",
            "reply": "open",
            "request_id": "que_bool",
            "session_id": "ses_1",
            "question_index": 1,
            "from_index": 0,
        }}}
    });
    let switch = crate::feishu::ws::extract_card_action_value(payload.to_string().as_bytes())
        .expect("the value-only switch decodes");
    let result = app.host_action(switch).await.expect("a repainted card");
    assert_eq!(result.toast.as_deref(), Some("已切到第 2 题"));
    let card = result.card.expect("a repainted card");
    let text = card_text(&card);
    assert!(text.contains("**2. h2**"), "question 2 is open: {text}");
    assert!(
        !text.contains("\"tag\":\"form\""),
        "the no-submit block stays unwrapped on repaint: {text}"
    );
    assert_eq!(
        backend.reply_question_calls.lock().await.len(),
        0,
        "switching must never answer the request"
    );
}

#[tokio::test]
async fn an_inline_switch_repaints_the_clicked_card_and_moves_the_block() {
    use crate::bridge::test_support::*;
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_session(&app, "ses_q", "/work").await;

    let typed = |n: usize| crate::backend::types::QuestionInfo {
        question: format!("问题 {n}"),
        header: format!("h{n}"),
        options: vec![crate::backend::types::QuestionOption {
            label: format!("/a{n}"),
            description: String::new(),
            ..Default::default()
        }],
        kind: crate::backend::types::FormFieldKind::String,
        custom: None,
        ..Default::default()
    };
    let request = crate::backend::types::QuestionRequest {
        id: "que_inline".into(),
        session_id: "ses_q".into(),
        questions: vec![typed(1), typed(2)],
        ..Default::default()
    };

    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_q", Some("om_q")).await;
    Turn::set_title(&cards, "ses_q", "问题回合").await;
    Turn::set_card_state(&cards, "ses_q", crate::feishu::card::CardState::Done).await;
    Turn::push_text(&cards, "ses_q", "回合的内容。").await;
    Turn::set_reply_target(&cards, "ses_q", "msg_1").await;
    Turn::add_question(
        &cards,
        "ses_q",
        &request,
        "/work",
        &crate::bridge::question::QuestionPaint {
            display: vec![None, None],
            done: vec![false, false],
            open: 0,
            drafts: vec!["打到一半".to_string(), String::new()],
            option_pages: vec![0, 0],
        },
        None,
    )
    .await;
    Turn::flush_card(&app.cards_handle(), "ses_q").await;
    app.question.remember_question(&request, "/work").await;

    let switch = |target: u64, from: u64, draft: &str| {
        let mut value = serde_json::json!({
            "action": "question",
            "reply": "open",
            "request_id": "que_inline",
            "session_id": "ses_q",
            "directory": "/work",
            "question_index": target,
            "open_message_id": "om_q",
        });
        value["form_value"] = serde_json::Value::Object(serde_json::Map::from_iter([(
            format!("custom_{from}"),
            serde_json::json!(draft),
        )]));
        value
    };

    let first = app.host_action(switch(1, 0, "打到一半")).await.expect("a card");
    let card = first.card.as_ref().expect("the ack carries the repaint");
    let text = card_text(card);
    assert!(text.contains("**2. h2**"), "question 2 opened: {text}");
    assert!(
        card_inputs(card).iter().all(|i| i["name"] == "custom_1"),
        "the ack shows the new open question's box: {text}"
    );
    assert_eq!(
        backend.reply_question_calls.lock().await.len(),
        0,
        "an inline switch never replies"
    );

    // The accumulator moved with it: a fresh build of the card (the next render
    // tick) still shows question 2 open and question 1's draft.
    let card = Turn::ack_card(&app.cards_handle(), "ses_q")
        .await
        .expect("the accumulator still carries the block");
    let text = card_text(&card);
    assert!(
        card_inputs(&card).iter().all(|i| i["name"] == "custom_1"),
        "the block kept the switch: {text}"
    );

    // Switch back: the draft returns with it, from the state, not the ack.
    let second = app.host_action(switch(0, 1, "")).await.expect("a card");
    let card = second.card.expect("the ack carries the repaint");
    let inputs = card_inputs(&card);
    assert_eq!(inputs.len(), 1, "one box at a time: {card}");
    assert_eq!(inputs[0]["name"], "custom_0", "question 1 is open again: {card}");
    assert_eq!(
        inputs[0]["default_value"], "打到一半",
        "the draft came back on the inline card: {card}"
    );
}

/// #1283: the option page the Host turns to is carried into the live inline
/// card's block, so the next render tick keeps the chosen page.
#[tokio::test]
async fn an_inline_option_page_turn_repaints_the_clicked_card_and_moves_the_block() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let platform = Arc::new(RecordingPlatform::new());
    let app = Arc::new(App::new(cfg, backend.clone(), platform).unwrap());
    seed_session(&app, "ses_q", "/work").await;

    let request = crate::backend::types::QuestionRequest {
        id: "que_inline_opt".into(),
        session_id: "ses_q".into(),
        questions: vec![options_question(200, None)],
        ..Default::default()
    };
    let cards = app.cards_handle();
    Turn::seed_card(&cards, "ses_q", Some("om_q")).await;
    Turn::set_title(&cards, "ses_q", "选项回合").await;
    Turn::set_card_state(&cards, "ses_q", crate::feishu::card::CardState::Done).await;
    Turn::push_text(&cards, "ses_q", "回合的内容。").await;
    Turn::set_reply_target(&cards, "ses_q", "msg_1").await;
    Turn::add_question(
        &cards,
        "ses_q",
        &request,
        "/work",
        &crate::bridge::question::QuestionPaint::blank(1),
        None,
    )
    .await;
    Turn::flush_card(&app.cards_handle(), "ses_q").await;
    app.question.remember_question(&request, "/work").await;

    let result = app
        .host_action(serde_json::json!({
            "action": "question",
            "reply": "option_page",
            "request_id": "que_inline_opt",
            "session_id": "ses_q",
            "directory": "/work",
            "question_index": 0,
            "option_page": 1,
            "from_index": 0,
            "open_message_id": "om_q",
        }))
        .await
        .expect("a card");
    let card = result.card.as_ref().expect("the ack carries the repaint");
    assert!(
        card_text(card).contains("选项 13–24 / 200"),
        "the clicked card shows page 2: {}",
        card_text(card)
    );
    assert!(backend.reply_question_calls.lock().await.is_empty());

    let card = Turn::ack_card(&app.cards_handle(), "ses_q")
        .await
        .expect("the accumulator still carries the block");
    assert!(
        card_text(&card).contains("选项 13–24 / 200"),
        "the block kept the option page: {}",
        card_text(&card)
    );
}

/// Two taps can race: a reader expands two panels on the same pre-switch card
/// and taps both, so the OLDER submit can land last. A switch is honoured only
/// from the question that is open when it lands, so the loser is dropped and
/// neither the newer choice nor its draft is overwritten.
#[tokio::test]
async fn a_late_switch_from_a_question_that_is_no_longer_open_is_dropped() {
    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let backend = Arc::new(MockBackend::new(realistic_parts()));
    let app = Arc::new(App::new(cfg, backend.clone(), Arc::new(RecordingPlatform::new())).unwrap());

    let typed = |n: usize| crate::backend::types::QuestionInfo {
        question: format!("问题 {n}"),
        header: format!("h{n}"),
        options: vec![crate::backend::types::QuestionOption {
            label: format!("/a{n}"),
            ..Default::default()
        }],
        kind: crate::backend::types::FormFieldKind::String,
        custom: None,
        ..Default::default()
    };
    app.question
        .remember_question(
            &crate::backend::types::QuestionRequest {
                id: "que_race".into(),
                session_id: "ses_1".into(),
                questions: vec![typed(1), typed(2), typed(3)],
                ..Default::default()
            },
            "/work",
        )
        .await;

    let switch = |target: u64, from: u64, draft: &str| {
        let mut value = serde_json::json!({
            "action": "question",
            "reply": "open",
            "request_id": "que_race",
            "session_id": "ses_1",
            "directory": "/work",
            "question_index": target,
        });
        value["form_value"] = serde_json::Value::Object(serde_json::Map::from_iter([(
            format!("custom_{from}"),
            serde_json::json!(draft),
        )]));
        value
    };

    // The newer tap (Q0 → Q3) lands first.
    let first = app.host_action(switch(2, 0, "最新")).await.expect("a card");
    assert_eq!(first.toast.as_deref(), Some("已切到第 3 题"));
    assert!(
        first.card.is_some(),
        "a switch that opened a question repaints the card"
    );
    // The older tap (Q0 → Q2), still carrying Q0's box, lands late.
    let late = app.host_action(switch(1, 0, "旧的")).await.expect("a card");
    assert_eq!(
        late.toast.as_deref(),
        Some("已按最新的选择更新"),
        "the late submit is refused"
    );
    assert!(
        late.card.is_none(),
        "a dropped switch must not replace the card: the reader may be typing \
         into the box that is open now"
    );
    // The state itself is untouched: a fresh repaint still shows question 3.
    let repaint = app.host_action(switch(0, 2, "")).await.expect("a card");
    let card = repaint.card.expect("a repaint");
    assert_eq!(
        card_inputs(&card)[0]["name"],
        "custom_0",
        "back on question 1: {card}"
    );
    assert_eq!(
        card_inputs(&card)[0]["default_value"],
        "最新",
        "the newer draft stands, the stale text never reached a box: {card}"
    );
}
