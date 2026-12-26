//! `build_app` and the inbound-message / card-action drivers.

use super::*;

pub(crate) async fn build_app(
    cfg: crate::config::Config,
    backend: MockBackend,
) -> (Arc<App>, Arc<RecordingPlatform>) {
    build_app_with_config_path(cfg, std::path::PathBuf::from("cola.toml"), backend).await
}

/// [`build_app`] with the exact config-file path the daemon resolved: the seam
/// for `/client` tests that read and rewrite a real temporary `cola.toml`.
pub(crate) async fn build_app_with_config_path(
    cfg: crate::config::Config,
    config_path: std::path::PathBuf,
    backend: MockBackend,
) -> (Arc<App>, Arc<RecordingPlatform>) {
    let platform = Arc::new(RecordingPlatform::new());
    let layout = crate::state::StateLayout::from_config(&cfg);
    let app =
        Arc::new(App::with_layout(cfg, layout, config_path, Arc::new(backend), platform.clone()).unwrap());
    // The Completion Notice's repaint delay (#650) is a production timing
    // constant, like the cadences `scripted_app_with` injects: the tests that pin
    // it store their own value, and every other notice test runs without the
    // wall-clock wait. The send is still spawned either way, so a test asserting
    // a notice must await it (`wait_for_notice`).
    app.completion_notice_delay_ms
        .store(0, std::sync::atomic::Ordering::Relaxed);
    (app, platform)
}

/// Build a plain text `IncomingMessage` for tests (no parent, no images).
/// `None` means "no explicit requester": the message acts as [`TEST_HOST`],
/// the Principal every `test_config` app admits. Use [`incoming_anonymous`]
/// for an identity-less payload.
pub(crate) fn incoming(
    message_id: String,
    chat_id: String,
    chat_type: String,
    thread_id: Option<String>,
    text: String,
    requester: Option<String>,
) -> crate::bridge::IncomingMessage {
    crate::bridge::IncomingMessage {
        message_id,
        chat_id,
        chat_type,
        thread_id,
        parent_id: None,
        view: None,
        text,
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: Some(requester.unwrap_or_else(|| TEST_HOST.to_string())),
    }
}

/// A plain text message with NO sender identity — the gate must fail closed.
pub(crate) fn incoming_anonymous(
    message_id: String,
    chat_id: String,
    chat_type: String,
    thread_id: Option<String>,
    text: String,
) -> crate::bridge::IncomingMessage {
    crate::bridge::IncomingMessage {
        message_id,
        chat_id,
        chat_type,
        thread_id,
        parent_id: None,
        view: None,
        text,
        images: vec![],
        files: vec![],
        omitted: vec![],
        requester_open_id: None,
    }
}

/// Drive a slash command through the coordinator's message entry point — the
/// production parse → gate → route path — instead of calling the dispatcher
/// directly. The routing is what a test at this level is about; the
/// dispatcher's own unit concerns live in `command.rs`. `text` must round-trip
/// through [`crate::bridge::command::parse_command`] to the same command the
/// test means.
pub(crate) async fn send_command(app: &Arc<App>, text: &str, message_id: &str) {
    send_command_in(
        app,
        text,
        crate::config::ThreadKey::new("chat_1".into(), "chat_1".into()),
        message_id,
        crate::config::ConversationKind::P2p,
    )
    .await;
}

/// [`send_command`] for an explicit conversation: the helper rebuilds the
/// `IncomingMessage` from `thread_key` and `kind`, so the coordinator derives
/// exactly the routing the direct call used to pass by hand. A
/// [`Topic`](crate::config::ConversationKind::Topic) carries `thread_key`'s
/// thread id; the other kinds are the chat's top level.
pub(crate) async fn send_command_in(
    app: &Arc<App>,
    text: &str,
    thread_key: crate::config::ThreadKey,
    message_id: &str,
    kind: crate::config::ConversationKind,
) {
    let chat_type = match kind {
        crate::config::ConversationKind::GroupLobby => "group",
        _ => "p2p",
    };
    let thread_id = match kind {
        crate::config::ConversationKind::Topic => Some(thread_key.thread_id.clone()),
        _ => None,
    };
    app.handle_message(incoming(
        message_id.into(),
        thread_key.chat_id,
        chat_type.into(),
        thread_id,
        text.into(),
        None,
    ))
    .await;
}

/// Dispatch a card action as the Host (ADR-0035). A real click carries the
/// clicking user's `open_id` on the value (the platform threads it in) and the
/// bridge's gate refuses a click without one, so tests that mean "the Host
/// clicked this" go through this helper instead of `App::handle_card_action`.
#[async_trait::async_trait]
pub(crate) trait HostCardAction {
    async fn host_action(&self, value: serde_json::Value)
    -> Option<crate::bridge::handler::CardActionResult>;
    /// Dispatch a rendered button value as if Feishu supplied the containing
    /// card's message id in callback context (it is not part of the card JSON).
    async fn host_action_on_message(
        &self,
        value: serde_json::Value,
        message_id: &str,
    ) -> Option<crate::bridge::handler::CardActionResult>;
}

#[async_trait::async_trait]
impl HostCardAction for Arc<App> {
    async fn host_action(
        &self,
        value: serde_json::Value,
    ) -> Option<crate::bridge::handler::CardActionResult> {
        let mut value = value;
        value["operator_open_id"] = serde_json::Value::String(TEST_HOST.to_string());
        self.handle_card_action(value).await
    }

    async fn host_action_on_message(
        &self,
        mut value: serde_json::Value,
        message_id: &str,
    ) -> Option<crate::bridge::handler::CardActionResult> {
        value["operator_open_id"] = serde_json::Value::String(TEST_HOST.to_string());
        value["open_message_id"] = serde_json::Value::String(message_id.to_string());
        self.handle_card_action(value).await
    }
}
