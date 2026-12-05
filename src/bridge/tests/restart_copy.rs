//! `/restart-runtime`'s copy (ADR-0128): the plan and outcome sentences, per
//! client, and the interruption count's rendering.

use crate::backend::{RestartOutcome, RestartPlan};
use crate::bridge::restart::{Interruption, plan_text, progress_lead};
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
fn the_plan_copy_names_the_manual_command_on_codex() {
    let text = plan_text(ClientKind::Codex, RestartPlan::NotOwned);
    assert!(text.contains("codex app-server daemon restart"), "{text}");
    assert!(
        !text.contains("OpenCode"),
        "Codex copy must not name OpenCode: {text}"
    );

    let text = plan_text(ClientKind::Opencode, RestartPlan::NotOwned);
    assert!(text.contains("OpenCode 服务器"), "{text}");
    assert!(!text.contains("codex"), "{text}");
}

#[test]
fn a_missing_runtime_points_at_the_start_policy() {
    for kind in [ClientKind::Opencode, ClientKind::Codex] {
        let spawns = plan_text(kind, RestartPlan::NoServer { may_start: true });
        assert!(spawns.contains("下一条消息"), "{spawns}");
        assert!(!spawns.contains("never"), "{spawns}");
        let never = plan_text(kind, RestartPlan::NoServer { may_start: false });
        assert!(never.contains("start_server = \"never\""), "{never}");
        assert!(
            never.contains(crate::feishu::card::restart::runtime_noun(kind)),
            "{never}"
        );
    }
}

#[test]
fn the_completed_restart_says_what_happened() {
    assert_eq!(
        crate::bridge::restart::outcome_text(ClientKind::Opencode, RestartOutcome::Restarted),
        "♻️ 已重启 OpenCode 服务器。"
    );
    let service =
        crate::bridge::restart::outcome_text(ClientKind::Opencode, RestartOutcome::RestartedService);
    assert!(service.contains("托管服务（Shared Service）"), "{service}");
    // The two non-acted outcomes fall back to the plan copy.
    assert_eq!(
        crate::bridge::restart::outcome_text(ClientKind::Codex, RestartOutcome::NotOwned),
        plan_text(ClientKind::Codex, RestartPlan::NotOwned)
    );
}

#[test]
fn no_codex_reply_names_opencode() {
    // Everything a `codex` client can actually produce: it never restarts, so
    // the two plan answers and the generic outcome are its whole surface.
    for plan in [
        RestartPlan::NotOwned,
        RestartPlan::NoServer { may_start: true },
        RestartPlan::NoServer { may_start: false },
    ] {
        let text = plan_text(ClientKind::Codex, plan);
        assert!(!text.contains("OpenCode"), "{text}");
    }
    assert!(
        !crate::bridge::restart::outcome_text(ClientKind::Codex, RestartOutcome::Restarted)
            .contains("OpenCode")
    );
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
