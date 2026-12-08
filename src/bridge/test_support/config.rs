//! Config, part and model-option fixtures.

use super::*;

/// The test Host every `test_config` app is claimed for (ADR-0035). Messages
/// built with [`incoming`] and no explicit requester act as this Principal.
pub(crate) const TEST_HOST: &str = "ou_test_host";

pub fn test_config(session_file: &std::path::Path) -> crate::config::Config {
    let cfg = crate::config::Config {
        opencode: crate::config::OpenCodeConfig {
            url: Some("http://localhost:1".into()),
            model: Some("test/model".into()),
            start_server: crate::config::ServerStartPolicy::Auto,
            generation: crate::config::GenerationOverride::Auto,
        },
        feishu: crate::config::FeishuConfig {
            app_id: "app".into(),
            app_secret: "secret".into(),
        },
        bridge: crate::config::BridgeConfig {
            session_file: session_file.to_path_buf(),
            access_file: crate::state::StateLayout::beside(session_file, "access.json"),
            work_dir: None,
            default_auto_accept: false,
            group_completion_notice: true,
            long_task_notice: false,
            instant_reminder: false,
            log_days: 14,
            default_client: None,
        },
        review: crate::config::ReviewConfig::default(),
        worktree: crate::config::WorktreeConfig::default(),
        clients: Default::default(),
    };
    // A test config comes claimed for TEST_HOST: the suite's apps are ready to
    // use. The gate tests build an unclaimed config explicitly.
    let mut access = crate::bridge::access::AccessList::load(&cfg.bridge.access_file);
    access.claim(TEST_HOST).unwrap();
    cfg
}

/// A config whose Access List does not exist — the bot is unclaimed.
pub fn test_config_unclaimed(session_file: &std::path::Path) -> crate::config::Config {
    let mut cfg = test_config(session_file);
    cfg.bridge.access_file = crate::state::StateLayout::beside(session_file, "access-unclaimed.json");
    cfg
}

/// The parts a real assistant turn produces: reasoning → tool → text.
pub fn realistic_parts() -> Vec<Part> {
    vec![
        Part::StepStart(StepStart),
        Part::Reasoning(ReasoningPart {
            text: "用户想让我分析目录。".into(),
            started_at: None,
        }),
        tool_part(
            "bash",
            "call_1",
            ToolStatus::Completed,
            serde_json::json!({ "command": "ls -la" }),
            "src/\nCargo.toml\n",
        ),
        Part::StepFinish(StepFinish {
            reason: FinishReason::ToolCalls,
        }),
        Part::StepStart(StepStart),
        Part::Text(TextPart {
            text: "当前目录有 src/ 和 Cargo.toml。".into(),
            started_at: None,
        }),
        Part::StepFinish(StepFinish {
            reason: FinishReason::Stop,
        }),
    ]
}

/// A prompt whose answer is far longer than one card's text budget, so it
/// must flow across continuation cards (no plain-text fallback anymore).
pub fn long_answer_parts() -> Vec<Part> {
    // 1200 × 6 chars = 7200 chars, above MAX_CARD_TEXT_CHARS (6000).
    let long_text = "很长的回答。".repeat(1200);
    vec![
        Part::StepStart(StepStart),
        Part::Text(TextPart {
            text: long_text,
            started_at: None,
        }),
        Part::StepFinish(StepFinish {
            reason: FinishReason::Stop,
        }),
    ]
}

/// Build a `ModelOption` with the given id and declared variants.
pub(crate) fn model_option(id: &str, variants: &[&str]) -> crate::backend::types::ModelOption {
    crate::backend::types::ModelOption {
        id: id.to_string(),
        variants: variants.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}
