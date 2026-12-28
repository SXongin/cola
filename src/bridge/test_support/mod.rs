#![cfg(test)]

//! The bridge's shared test harness, split by role (#1318): fixtures, the two
//! recording doubles (`RecordingPlatform`, `MockBackend`), the app harness,
//! and the small card-probe / wait / session-seed / log-capture helpers. The
//! `pub(crate)` surface below is the split's unchanged entry point: every
//! importer keeps writing `crate::bridge::test_support::<name>`.

pub(crate) use std::sync::Arc;

pub(crate) use crate::bridge::handler::App;

pub(crate) use crate::bridge::platform_context::with_platform_context;
pub(crate) use crate::bridge::turn::Turn;

pub(crate) use crate::feishu;

pub(crate) use crate::feishu::card::element::ElementTag;

use crate::backend::{
    BackgroundTask, ChildEvidence, Compaction, CompactionReason, CompactionStatus, ContentBlock, Execution,
    ExecutionOutcome, FinishReason, MessageId, MessageRole, MessageTime, Part, ReasoningPart,
    SessionTranscript, StepFinish, StepStart, TextPart, ToolCall, ToolIdentity, ToolOutput, ToolStatus,
    TranscriptMessage, TurnAnchor, Wake, WakeSource,
};

mod backend;
mod card;
mod config;
mod dirs;
mod fixtures;
mod git;
mod harness;
mod logs;
mod platform;
mod sessions;
mod wait;

pub(crate) use backend::*;
pub(crate) use card::*;
pub(crate) use config::*;
pub(crate) use dirs::*;
pub(crate) use fixtures::*;
pub(crate) use git::*;
pub(crate) use harness::*;
pub(crate) use logs::*;
pub(crate) use platform::*;
pub(crate) use sessions::*;
pub(crate) use wait::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::backend::{MessageRole, Part, SessionTranscript};

    /// The proof-of-pass wait counts from `baseline`, not from zero: one pass
    /// already on the counter does not satisfy a wait for two, and a wait set up
    /// for a later pass settles only when that later pass lands. Without this,
    /// `passes.load() >= count` (baseline ignored) would still pass every poll
    /// test that exists today (review, PR #1021).
    #[tokio::test]
    async fn a_poll_pass_wait_counts_from_its_baseline() {
        let passes = std::sync::atomic::AtomicUsize::new(1);
        // baseline 0, count 1: the pass already there satisfies it.
        wait_for_first_poll_pass(&passes, "a pass").await;
        // baseline 0, count 2: one pass is not enough, so it must still wait.
        let early = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            wait_for_poll_passes(&passes, 0, 2, "a second pass"),
        )
        .await;
        assert!(early.is_err(), "one of two passes must not settle the wait");
        // The second pass lands; the wait settles.
        passes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        wait_for_poll_passes(&passes, 0, 2, "a second pass").await;
        // A baseline at the current count asks for one MORE pass, not any.
        let early = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            wait_for_poll_passes(&passes, 2, 1, "the next pass"),
        )
        .await;
        assert!(early.is_err(), "a baseline must exclude the passes below it");
        passes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        wait_for_poll_passes(&passes, 2, 1, "the next pass").await;
    }

    /// A scripted transcript is served as-is, so a test can describe cola's
    /// domain instead of the backend's wire format (spec #332).
    #[tokio::test]
    async fn mock_serves_a_scripted_transcript_as_is() {
        let mut mock = MockBackend::new(Vec::new());
        mock.given_transcript(
            "ses_x",
            vec![SessionTranscript::new(vec![typed_message(
                "msg_u1",
                MessageRole::User,
                Some(1000),
                vec![text_part("脚本化的问题")],
            )])],
        );
        let transcript_calls = std::sync::Arc::clone(&mock.transcript_calls);
        let backend: std::sync::Arc<dyn Backend> = std::sync::Arc::new(mock);

        let transcript = backend.transcript("ses_x").await.unwrap();

        assert_eq!(transcript.messages.len(), 1);
        assert_eq!(transcript.messages[0].text(), "脚本化的问题");
        assert_eq!(
            transcript_calls.lock().await.as_slice(),
            &["ses_x".to_string()],
            "the transcript read must be recorded for polls that wait on it"
        );
    }

    /// Without a script, the mock serves the default typed shape built from the
    /// scenario's parts.
    #[tokio::test]
    async fn mock_serves_its_default_typed_shape_when_no_transcript_is_scripted() {
        let mock = MockBackend::new(realistic_parts());
        let transcript_calls = std::sync::Arc::clone(&mock.transcript_calls);
        let backend: std::sync::Arc<dyn Backend> = std::sync::Arc::new(mock);

        let transcript = backend.transcript("ses_test").await.unwrap();
        assert_eq!(transcript_calls.lock().await.len(), 1, "the read is recorded");

        assert_eq!(transcript.messages.len(), 1);
        let message = &transcript.messages[0];
        assert_eq!(message.role, MessageRole::Assistant);
        assert_eq!(message.text(), "当前目录有 src/ 和 Cargo.toml。");
        assert!(
            message
                .parts
                .iter()
                .any(|part| matches!(part, Part::Tool(tool) if tool.identity.name == "bash")),
            "the typed tool part must round-trip: {:?}",
            message.parts
        );
    }
}
