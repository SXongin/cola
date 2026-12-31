//! ACP prompt attachment wire and Backend tests (ADR-0147 decision 5, ticket
//! #1599): capability-gated ContentBlock mapping, baseline degradation, audio
//! omission and the shared prompt/steer mapping.

use serde_json::{Value, json};

use crate::acp::client::AcpClient;
use crate::backend::types::{CreateSessionInput, Location, PromptFile, SessionStatus};
use crate::backend::{Backend, SteerOutcome};

use super::agent::{FakeAcpAgent, config_with_args};
use super::wait_until;

fn image_file() -> PromptFile {
    PromptFile {
        mime: "image/png".into(),
        data_base64: "cG5n".into(),
        name: None,
    }
}

fn text_file() -> PromptFile {
    PromptFile {
        mime: "text/plain".into(),
        data_base64: "aGVsbG8=".into(),
        name: Some("notes.md".into()),
    }
}

fn pdf_file() -> PromptFile {
    PromptFile {
        mime: "application/pdf".into(),
        data_base64: "JVBERi0=".into(),
        name: Some("report.pdf".into()),
    }
}

fn audio_file() -> PromptFile {
    PromptFile {
        mime: "audio/wav".into(),
        data_base64: "d2F2".into(),
        name: Some("clip.wav".into()),
    }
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

async fn wait_idle(client: &AcpClient, session_id: &str) {
    wait_until("session idle", || async {
        (client.session_status(session_id, None).await.ok().flatten() == Some(SessionStatus::Idle))
            .then_some(())
    })
    .await;
}

fn prompt_blocks(fake: &FakeAcpAgent) -> Vec<Value> {
    fake.requests()
        .into_iter()
        .filter(|(method, _)| method == "session/prompt")
        .map(|(_, request)| request["params"]["prompt"].clone())
        .collect()
}

fn block_types(blocks: &[Value]) -> Vec<&str> {
    blocks.iter().filter_map(|block| block["type"].as_str()).collect()
}

fn assert_only_blocks(blocks: &Value, allowed: &[&str]) {
    let types = block_types(blocks.as_array().expect("prompt blocks array"));
    for block_type in &types {
        assert!(
            allowed.contains(block_type),
            "unadvertised block type `{block_type}` observed on the wire: {blocks}"
        );
    }
}

#[tokio::test]
async fn image_and_embedded_context_agent_receives_image_and_resource_blocks() {
    let fake = FakeAcpAgent::new();
    let args = ["--prompt-image", "--prompt-embedded-context"];
    let client = AcpClient::new(config_with_args(&fake, &args.map(str::to_string)));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    client
        .prompt(
            &session_id,
            "请看附件",
            &[image_file(), text_file(), pdf_file()],
            &[],
            None,
            None,
            None,
            Some("msg_cola_attachments"),
        )
        .await
        .expect("prompt with attachments");
    wait_idle(&client, &session_id).await;

    let prompts = prompt_blocks(&fake);
    assert_eq!(prompts.len(), 1);
    let expected = json!([
        { "type": "text", "text": "请看附件" },
        { "type": "image", "data": "cG5n", "mimeType": "image/png" },
        {
            "type": "resource",
            "resource": {
                "uri": "data:text/plain;base64,aGVsbG8=",
                "mimeType": "text/plain",
                "text": "hello"
            }
        },
        {
            "type": "resource_link",
            "uri": "data:application/pdf;base64,JVBERi0=",
            "name": "report.pdf",
            "mimeType": "application/pdf"
        }
    ]);
    assert_eq!(prompts[0], expected);
    assert_only_blocks(&prompts[0], &["text", "image", "resource", "resource_link"]);
}

#[tokio::test]
async fn image_only_agent_receives_an_image_block_and_text_file_resource_link() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&["--prompt-image"]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    client
        .prompt(
            &session_id,
            "混合能力",
            &[image_file(), text_file()],
            &[],
            None,
            None,
            None,
            Some("msg_cola_image_only"),
        )
        .await
        .expect("prompt with attachments");
    wait_idle(&client, &session_id).await;

    let prompts = prompt_blocks(&fake);
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        prompts[0],
        json!([
            { "type": "text", "text": "混合能力" },
            { "type": "image", "data": "cG5n", "mimeType": "image/png" },
            {
                "type": "resource_link",
                "uri": "data:text/plain;base64,aGVsbG8=",
                "name": "notes.md",
                "mimeType": "text/plain"
            }
        ])
    );
    assert_only_blocks(&prompts[0], &["text", "image", "resource_link"]);
}

#[tokio::test]
async fn embedded_context_only_agent_receives_image_link_and_text_resource() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&["--prompt-embedded-context"]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    client
        .prompt(
            &session_id,
            "混合能力",
            &[image_file(), text_file()],
            &[],
            None,
            None,
            None,
            Some("msg_cola_embedded_only"),
        )
        .await
        .expect("prompt with attachments");
    wait_idle(&client, &session_id).await;

    let prompts = prompt_blocks(&fake);
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        prompts[0],
        json!([
            { "type": "text", "text": "混合能力" },
            {
                "type": "resource_link",
                "uri": "data:image/png;base64,cG5n",
                "name": "image/png",
                "mimeType": "image/png"
            },
            {
                "type": "resource",
                "resource": {
                    "uri": "data:text/plain;base64,aGVsbG8=",
                    "mimeType": "text/plain",
                    "text": "hello"
                }
            }
        ])
    );
    assert_only_blocks(&prompts[0], &["text", "resource_link", "resource"]);
}

#[tokio::test]
async fn baseline_agent_receives_attachments_degraded_to_resource_links() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&[]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    client
        .prompt(
            &session_id,
            "请看附件",
            &[image_file(), text_file(), pdf_file()],
            &[],
            None,
            None,
            None,
            Some("msg_cola_baseline_attachments"),
        )
        .await
        .expect("prompt with attachments");
    wait_idle(&client, &session_id).await;

    let prompts = prompt_blocks(&fake);
    assert_eq!(prompts.len(), 1);
    let expected = json!([
        { "type": "text", "text": "请看附件" },
        {
            "type": "resource_link",
            "uri": "data:image/png;base64,cG5n",
            "name": "image/png",
            "mimeType": "image/png"
        },
        {
            "type": "resource_link",
            "uri": "data:text/plain;base64,aGVsbG8=",
            "name": "notes.md",
            "mimeType": "text/plain"
        },
        {
            "type": "resource_link",
            "uri": "data:application/pdf;base64,JVBERi0=",
            "name": "report.pdf",
            "mimeType": "application/pdf"
        }
    ]);
    assert_eq!(prompts[0], expected);
    assert_only_blocks(&prompts[0], &["text", "resource_link"]);
}

#[tokio::test]
async fn omitted_prompt_capabilities_default_to_baseline_resource_links() {
    let fake = FakeAcpAgent::new();
    let client = AcpClient::new(fake.config(&["--omit-prompt-capabilities"]));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    client
        .prompt(
            &session_id,
            "请看",
            &[image_file(), text_file()],
            &[],
            None,
            None,
            None,
            Some("msg_cola_omitted_caps"),
        )
        .await
        .expect("prompt with attachments");
    wait_idle(&client, &session_id).await;

    let prompts = prompt_blocks(&fake);
    assert_eq!(prompts.len(), 1);
    assert_eq!(
        block_types(prompts[0].as_array().expect("blocks")),
        vec!["text", "resource_link", "resource_link"]
    );
    assert_only_blocks(&prompts[0], &["text", "resource_link"]);
}

#[tokio::test]
async fn audio_attachment_is_never_sent_or_converted_even_when_advertised() {
    let fake = FakeAcpAgent::new();
    let args = ["--prompt-image", "--prompt-embedded-context", "--prompt-audio"];
    let client = AcpClient::new(config_with_args(&fake, &args.map(str::to_string)));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    client
        .prompt(
            &session_id,
            "听听看",
            &[audio_file()],
            &[],
            None,
            None,
            None,
            Some("msg_cola_audio"),
        )
        .await
        .expect("prompt with audio");
    wait_idle(&client, &session_id).await;

    let prompts = prompt_blocks(&fake);
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0], json!([{ "type": "text", "text": "听听看" }]));
    assert!(
        !prompts[0].to_string().contains("audio"),
        "audio must not be sent or converted: {}",
        prompts[0]
    );
}

#[tokio::test]
async fn text_only_prompt_keeps_only_the_text_block_with_optional_capabilities() {
    let fake = FakeAcpAgent::new();
    let args = ["--prompt-image", "--prompt-embedded-context"];
    let client = AcpClient::new(config_with_args(&fake, &args.map(str::to_string)));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;

    client
        .prompt(
            &session_id,
            "只有文字",
            &[],
            &[],
            None,
            None,
            None,
            Some("msg_cola_text_only"),
        )
        .await
        .expect("text-only prompt");
    wait_idle(&client, &session_id).await;

    let prompts = prompt_blocks(&fake);
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0], json!([{ "type": "text", "text": "只有文字" }]));
}

#[tokio::test]
async fn prompt_and_steer_fallback_share_the_attachment_mapping() {
    let fake = FakeAcpAgent::new();
    let args = ["--prompt-image", "--prompt-embedded-context"];
    let client = AcpClient::new(config_with_args(&fake, &args.map(str::to_string)));
    let directory = fake.dir().to_string_lossy().into_owned();
    let session_id = create_session(&client, &directory).await;
    let files = [image_file(), text_file()];

    client
        .prompt(
            &session_id,
            "第一条",
            &files,
            &[],
            None,
            None,
            None,
            Some("msg_cola_prompt_map"),
        )
        .await
        .expect("prompt");
    wait_idle(&client, &session_id).await;

    let outcome = client
        .steer(
            &session_id,
            "补充一条",
            &files,
            &[],
            None,
            None,
            None,
            Some("msg_cola_steer_map"),
            true,
        )
        .await
        .expect("steer fallback");
    assert_eq!(outcome, SteerOutcome::Merged);
    wait_idle(&client, &session_id).await;

    let prompts = prompt_blocks(&fake);
    assert_eq!(prompts.len(), 2, "both submit through session/prompt");
    let expected_for = |text: &str| {
        json!([
            { "type": "text", "text": text },
            { "type": "image", "data": "cG5n", "mimeType": "image/png" },
            {
                "type": "resource",
                "resource": {
                    "uri": "data:text/plain;base64,aGVsbG8=",
                    "mimeType": "text/plain",
                    "text": "hello"
                }
            }
        ])
    };
    assert_eq!(prompts[0], expected_for("第一条"));
    assert_eq!(prompts[1], expected_for("补充一条"));
    for prompt in &prompts {
        assert_only_blocks(prompt, &["text", "image", "resource", "resource_link"]);
    }
}
