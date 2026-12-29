//! `/restart-runtime`'s copy (ADR-0128): the refusal sentences, per client,
//! and the interruption count's rendering.

use crate::backend::{RestartOutcome, RestartPlan};
use crate::bridge::restart::{Interruption, no_runtime_text, not_owned_text};
use crate::config::ClientKind;

#[test]
fn the_sentence_lists_only_the_non_zero_counts() {
    assert_eq!(
        Interruption {
            turns: 2,
            requests: 1,
            runs: 3,
            submitting: 1,
        }
        .sentence(),
        "将中断 2 个正在进行的回合、1 个待回答请求、3 个后台任务、1 个正在提交的请求。"
    );
    assert_eq!(
        Interruption {
            turns: 0,
            requests: 1,
            runs: 0,
            submitting: 0,
        }
        .sentence(),
        "将中断 1 个待回答请求。"
    );
    assert!(Interruption::default().is_empty());
}

#[test]
fn the_not_owned_copy_names_the_manual_command_on_codex() {
    let text = not_owned_text(ClientKind::Codex);
    assert!(text.contains("codex app-server daemon restart"), "{text}");
    assert!(
        !text.contains("OpenCode"),
        "Codex copy must not name OpenCode: {text}"
    );

    let text = not_owned_text(ClientKind::Opencode);
    assert!(text.contains("OpenCode 服务器"), "{text}");
    assert!(!text.contains("codex"), "{text}");
}

#[test]
fn a_missing_runtime_points_at_the_start_policy() {
    for kind in [ClientKind::Opencode, ClientKind::Codex] {
        let spawns = no_runtime_text(kind, true);
        assert!(spawns.contains("下一条消息"), "{spawns}");
        assert!(!spawns.contains("never"), "{spawns}");
        let never = no_runtime_text(kind, false);
        assert!(never.contains("start_server = \"never\""), "{never}");
        assert!(
            never.contains(crate::feishu::card::restart::runtime_noun(kind)),
            "{never}"
        );
        assert!(
            !never.contains("OpenCode") || kind == ClientKind::Opencode,
            "{never}"
        );
    }
}

#[test]
fn no_codex_reply_names_opencode() {
    for may_start in [true, false] {
        let text = no_runtime_text(ClientKind::Codex, may_start);
        assert!(!text.contains("OpenCode"), "{text}");
    }
    assert!(!not_owned_text(ClientKind::Codex).contains("OpenCode"));
}

#[tokio::test]
async fn the_completed_restart_says_what_happened() {
    use crate::bridge::test_support::*;

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let flow = app.flow_handles();

    assert_eq!(
        crate::bridge::restart::outcome_text(&flow, ClientKind::Opencode, RestartOutcome::Restarted).await,
        "♻️ 已重启 OpenCode 服务器。"
    );
    let service =
        crate::bridge::restart::outcome_text(&flow, ClientKind::Opencode, RestartOutcome::RestartedService)
            .await;
    assert!(service.contains("托管服务（Shared Service）"), "{service}");
    assert_eq!(
        crate::bridge::restart::outcome_text(&flow, ClientKind::Codex, RestartOutcome::NotOwned).await,
        not_owned_text(ClientKind::Codex)
    );
}

#[test]
fn a_submission_the_claim_could_not_wait_for_is_counted() {
    let busy = Interruption {
        turns: 0,
        requests: 0,
        runs: 0,
        submitting: 1,
    };
    assert!(!busy.is_empty());
    assert!(busy.sentence().contains("1 个正在提交的请求"));
}

/// #965's reply table, every row: the outcome path must agree with the
/// refusal/recovery copy it answers with.
#[tokio::test]
async fn every_outcome_row_matches_the_table() {
    use crate::bridge::test_support::*;

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let mut backend = MockBackend::new(realistic_parts());
    backend.with_restart(
        RestartPlan::NoServer { may_start: true },
        RestartOutcome::NoServer,
    );
    let plan = std::sync::Arc::clone(&backend.restart_plan);
    let (app, _platform) = build_app(cfg, backend).await;
    let flow = app.flow_handles();

    // Restarted / RestartedService / NotOwned.
    assert_eq!(
        crate::bridge::restart::outcome_text(&flow, ClientKind::Opencode, RestartOutcome::Restarted).await,
        "♻️ 已重启 OpenCode 服务器。"
    );
    assert_eq!(
        crate::bridge::restart::outcome_text(&flow, ClientKind::Opencode, RestartOutcome::RestartedService)
            .await,
        "♻️ 已重启 OpenCode 托管服务（Shared Service）；cola 会在几秒内重新连接。"
    );
    for kind in [ClientKind::Opencode, ClientKind::Codex] {
        assert_eq!(
            crate::bridge::restart::outcome_text(&flow, kind, RestartOutcome::NotOwned).await,
            crate::bridge::restart::not_owned_text(kind)
        );
    }

    // NoServer, re-planned: first the spawning policy, then `never`.
    for may_start in [true, false] {
        *plan.lock().unwrap() = Some(RestartPlan::NoServer { may_start });
        for kind in [ClientKind::Opencode, ClientKind::Codex] {
            assert_eq!(
                crate::bridge::restart::outcome_text(&flow, kind, RestartOutcome::NoServer).await,
                crate::bridge::restart::no_runtime_text(kind, may_start)
            );
        }
    }
}

#[test]
fn acp_restart_copy_uses_the_neutral_process_noun() {
    let noun = crate::feishu::card::restart::runtime_noun(ClientKind::Acp);
    assert_eq!(noun, "ACP Agent 进程");
    for may_start in [true, false] {
        let text = no_runtime_text(ClientKind::Acp, may_start);
        assert!(text.contains(noun), "{text}");
        assert!(!text.contains("OpenCode"), "{text}");
        assert!(!text.contains("Codex"), "{text}");
    }
    let not_owned = not_owned_text(ClientKind::Acp);
    assert!(not_owned.contains(noun), "{not_owned}");
    assert!(!not_owned.contains("OpenCode"), "{not_owned}");
}

#[tokio::test]
async fn an_acp_restart_reports_the_neutral_restarted_outcome() {
    use crate::bridge::test_support::*;

    let _wd = test_work_dir();
    let dir = tempfile::tempdir().unwrap();
    let cfg = test_config(&dir.path().join("sessions.json"));
    let (app, _platform) = build_app(cfg, MockBackend::new(realistic_parts())).await;
    let flow = app.flow_handles();
    assert_eq!(
        crate::bridge::restart::outcome_text(&flow, ClientKind::Acp, RestartOutcome::Restarted).await,
        "♻️ 已重启 ACP Agent 进程。"
    );
}
