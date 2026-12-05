//! `/restart-runtime`'s copy (ADR-0128): the refusal sentences, per client,
//! and the interruption count's rendering.

use crate::backend::RestartOutcome;
use crate::bridge::restart::{Interruption, no_runtime_text, not_owned_text, progress_lead};
use crate::config::ClientKind;

#[test]
fn the_sentence_lists_only_the_non_zero_counts() {
    assert_eq!(
        Interruption {
            turns: 2,
            requests: 1,
            runs: 3
        }
        .sentence(),
        "将中断 2 个正在进行的回合、1 个待回答请求、3 个后台任务。"
    );
    assert_eq!(
        Interruption {
            turns: 0,
            requests: 1,
            runs: 0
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

#[test]
fn the_click_lead_names_whether_anything_was_running() {
    assert_eq!(
        progress_lead(Interruption::default()),
        "已无进行中的回合，正在重启…"
    );
    let busy = progress_lead(Interruption {
        turns: 1,
        requests: 0,
        runs: 0,
    });
    assert!(busy.starts_with("将中断 1 个正在进行的回合。"), "{busy}");
    assert!(busy.ends_with("正在重启…"), "{busy}");
}

/// The outcome copy for the two acted cases, through a real `FlowHandles` (the
/// `NoServer` arm re-plans, so the signature takes the flow).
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
