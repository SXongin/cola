//! The OpenCode HTTP adapter: it implements the backend contract
//! ([`crate::backend::Backend`]) over the server's REST API.
//!
//! The adapter ([`client::OpenCodeBackend`]) is generation-blind. Protocol
//! differences live behind the per-generation **strategy** boundary
//! ([`strategy`], ADR-0055): a strategy owns that generation's endpoint paths,
//! request bodies and response decoders, and the adapter forwards every call to
//! the selected one. The V1 strategy (the unprefixed 1.18.x surface) lives under
//! [`v1`], together with the legacy wire decoder — deleting that module is V1
//! retirement. The V2 strategy (the `/api`-only 2.0.x surface) lives under
//! [`v2`], and attach-time detection lives in [`generation`] (spec #364 §2).
//!
//! Protocol field names for the message/transcript read live only in the
//! strategy's private wire decoder; everything else imports the contract from
//! [`crate::backend`], never from here.

pub(crate) mod attach;
#[cfg(test)]
mod attach_live;
pub mod client;
#[cfg(test)]
mod conformance;
pub(crate) mod discovery;
pub(crate) mod generation;
pub(crate) mod lifecycle;
#[cfg(test)]
mod live;
pub(crate) mod strategy;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tool_conformance;
pub(crate) mod tool_semantics;
pub(crate) mod transport;
pub(crate) mod v1;
pub(crate) mod v2;
#[cfg(test)]
mod wire;

// The shared DTOs are the contract's own vocabulary and live at
// [`crate::backend::types`] (spec #860, #870). This re-export keeps the old
// path compiling for one release; new code imports the contract module.
pub use crate::backend::types;

use std::sync::Arc;

use crate::backend::{
    Backend, BackendDirectory, ChildEvidence, DirectoryBackend, PromptSkill, SessionTranscript, SkillInfo,
    TaskRuntime,
};
use crate::error::Result;
use async_trait::async_trait;
use client::OpenCodeBackend;
use types::{
    AgentInfo, CreateSessionInput, FormAnswer, ModelInfo, ModelSurface, ModelSurfaceQuery, PermissionRequest,
    PromptFile, ProviderModels, QuestionRequest, Session, SessionInfo, SessionList, SessionSelection,
    SessionStatus,
};

#[async_trait]
impl Backend for OpenCodeBackend {
    fn client_name(&self) -> &'static str {
        "OpenCode"
    }

    fn client_kind(&self) -> crate::config::ClientKind {
        crate::config::ClientKind::Opencode
    }

    fn start_hint(&self) -> &'static str {
        "请启动 OpenChamber（或手动 `opencode serve`），或把配置改为 `start_server = \"auto\"`。"
    }

    fn new_session_input(&self, directory: Option<&str>) -> CreateSessionInput {
        OpenCodeBackend::new_session_input(self, directory)
    }

    async fn create_session(&self, input: &CreateSessionInput) -> Result<Session> {
        OpenCodeBackend::create_session(self, input).await
    }

    async fn list_sessions(&self, query: crate::backend::types::SessionListQuery) -> Result<SessionList> {
        OpenCodeBackend::list_sessions(self, query).await
    }

    async fn readiness_probe(&self) -> Result<()> {
        OpenCodeBackend::readiness_probe(self).await
    }

    fn take_session_moves(&self) -> Vec<(String, String)> {
        OpenCodeBackend::take_session_moves(self)
    }

    fn event_stream_epoch(&self) -> u64 {
        OpenCodeBackend::event_stream_epoch(self)
    }

    async fn update_session_title(&self, session_id: &str, title: &str) -> Result<()> {
        OpenCodeBackend::update_session_title(self, session_id, title).await
    }

    async fn delete_session(&self, session_id: &str) -> Result<()> {
        OpenCodeBackend::delete_session(self, session_id).await
    }

    async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        files: &[PromptFile],
        skills: &[PromptSkill],
        model: Option<&ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
    ) -> Result<()> {
        OpenCodeBackend::prompt(
            self, session_id, text, files, skills, model, variant, agent, message_id,
        )
        .await
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        reply: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        OpenCodeBackend::reply_permission(self, session_id, request_id, reply, directory).await
    }

    async fn cancel_permission(
        &self,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        OpenCodeBackend::cancel_permission(self, session_id, request_id, directory).await
    }

    async fn list_permissions(&self, directory: Option<&str>) -> Result<Vec<PermissionRequest>> {
        OpenCodeBackend::list_permissions(self, directory).await
    }

    async fn list_questions(&self, directory: Option<&str>) -> Result<Vec<QuestionRequest>> {
        OpenCodeBackend::list_questions(self, directory).await
    }

    async fn mcp_server_statuses(
        &self,
        directory: Option<&str>,
    ) -> Result<Option<Vec<types::McpServerStatus>>> {
        OpenCodeBackend::mcp_server_statuses(self, directory).await
    }

    async fn reply_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &[FormAnswer],
        directory: Option<&str>,
    ) -> Result<()> {
        OpenCodeBackend::reply_question(self, session_id, request_id, answers, directory).await
    }

    async fn reject_question(
        &self,
        session_id: &str,
        request_id: &str,
        directory: Option<&str>,
    ) -> Result<()> {
        OpenCodeBackend::reject_question(self, session_id, request_id, directory).await
    }

    async fn reply_location_form(
        &self,
        request_id: &str,
        answers: &[FormAnswer],
        directory: Option<&str>,
    ) -> Result<()> {
        OpenCodeBackend::reply_location_form(self, request_id, answers, directory).await
    }

    async fn reject_location_form(&self, request_id: &str, directory: Option<&str>) -> Result<()> {
        OpenCodeBackend::reject_location_form(self, request_id, directory).await
    }

    async fn transcript(&self, session_id: &str) -> Result<SessionTranscript> {
        OpenCodeBackend::transcript(self, session_id).await
    }

    async fn session_diff(
        &self,
        session_id: &str,
        from: Option<&str>,
        to: Option<&str>,
        context: Option<u32>,
    ) -> Result<Option<crate::backend::TurnDiff>> {
        OpenCodeBackend::session_diff(self, session_id, from, to, context).await
    }

    async fn session_selection(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionSelection>> {
        OpenCodeBackend::session_selection(self, session_id, directory).await
    }

    async fn session_last_run_model(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<ModelInfo>> {
        OpenCodeBackend::session_last_run_model(self, session_id, directory).await
    }

    async fn switch_session_model(&self, session_id: &str, model: &ModelInfo) -> Result<()> {
        OpenCodeBackend::switch_session_model(self, session_id, model).await
    }

    async fn switch_session_agent(&self, session_id: &str, agent: &str) -> Result<()> {
        OpenCodeBackend::switch_session_agent(self, session_id, agent).await
    }

    fn keeps_session_selection(&self) -> bool {
        OpenCodeBackend::keeps_session_selection(self)
    }

    fn reuse_continues_an_admitted_turn(&self) -> bool {
        OpenCodeBackend::reuse_continues_an_admitted_turn(self)
    }

    fn resume_supported(&self) -> bool {
        OpenCodeBackend::resume_supported(self)
    }

    fn background_supported(&self) -> bool {
        OpenCodeBackend::background_supported(self)
    }

    async fn session_status(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<SessionStatus>> {
        OpenCodeBackend::session_status(self, session_id, directory).await
    }

    async fn task_runtime(
        &self,
        session_id: &str,
        directory: Option<&str>,
        shells: &[String],
        children: &[String],
    ) -> Result<TaskRuntime> {
        OpenCodeBackend::task_runtime(self, session_id, directory, shells, children).await
    }

    fn capabilities(&self) -> crate::backend::AgentCapabilities {
        OpenCodeBackend::capabilities(self)
    }

    fn pending_request_recovery(&self) -> crate::backend::PendingRequestRecovery {
        crate::backend::PendingRequestRecovery::ServerListed
    }

    async fn shell_output(
        &self,
        shell_id: &str,
        directory: Option<&str>,
    ) -> Result<Option<crate::backend::ShellOutputWindow>> {
        OpenCodeBackend::shell_output(self, shell_id, directory).await
    }

    async fn child_evidence(&self, session_id: &str) -> Result<ChildEvidence> {
        OpenCodeBackend::child_evidence(self, session_id).await
    }

    fn tasks(&self) -> &crate::bridge::tasks::TasksHandle {
        OpenCodeBackend::tasks(self)
    }

    fn runs(&self) -> &crate::backend::runs::RunLifecycle {
        OpenCodeBackend::runs(self)
    }

    async fn model_context_window(&self, provider: &str, model: &str) -> Result<Option<i64>> {
        OpenCodeBackend::model_context_window(self, provider, model).await
    }

    fn configured_default_model(&self) -> Option<ModelInfo> {
        OpenCodeBackend::configured_default_model(self)
    }

    async fn list_agents(&self) -> Vec<AgentInfo> {
        OpenCodeBackend::list_agents(self).await
    }

    async fn list_skills(&self, directory: Option<&str>) -> Vec<SkillInfo> {
        OpenCodeBackend::list_skills(self, directory).await
    }

    async fn list_models(&self) -> Vec<ProviderModels> {
        OpenCodeBackend::list_models(self).await
    }

    async fn model_surface(&self, query: ModelSurfaceQuery<'_>) -> ModelSurface {
        OpenCodeBackend::model_surface(self, query).await
    }

    fn has_provider_navigation(&self) -> bool {
        true
    }

    async fn session_info(&self, session_id: &str, directory: Option<&str>) -> Result<SessionInfo> {
        OpenCodeBackend::session_info(self, session_id, directory).await
    }

    async fn interrupt(&self, session_id: &str) -> Result<()> {
        OpenCodeBackend::interrupt(self, session_id).await
    }

    async fn resume(&self, session_id: &str) -> Result<()> {
        OpenCodeBackend::resume(self, session_id).await
    }

    async fn background(&self, session_id: &str) -> Result<()> {
        OpenCodeBackend::background(self, session_id).await
    }

    async fn compact(&self, session_id: &str) -> Result<()> {
        OpenCodeBackend::compact(self, session_id).await
    }

    fn base_url(&self) -> String {
        OpenCodeBackend::base_url(self)
    }

    fn for_directory(self: Arc<Self>, directory: &str) -> Arc<dyn DirectoryBackend> {
        Arc::new(BackendDirectory::new(self, directory.to_string()))
    }
}
