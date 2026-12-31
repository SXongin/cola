//! Fresh-chat session creation with an in-memory creation claim.

use crate::config::ThreadKey;
use crate::error::BridgeError;

impl crate::bridge::handles::FlowHandles {
    /// Create a brand-new session on the current server and make it the
    /// thread's Active Session through [`Self::activate_created`] (so a session
    /// it displaces is collected: a 404 recreate can leave another mapped
    /// session active until this activation takes over). The creation claim is
    /// in memory only — never a Pending Session — so a second message during an
    /// auth wait cannot claim it or start a concurrent `session/new`, and a
    /// crash leaves no durable pending behind. The transient origin routes
    /// directory-scoped auth/consent cards back to this Chat while the create
    /// waits.
    pub(crate) async fn create_fresh_session(
        &self,
        thread_key: &ThreadKey,
        directory: String,
        topic_anchor: Option<String>,
        topic_root: Option<String>,
    ) -> crate::error::Result<String> {
        let generation = {
            let mut store = self.sessions.store.lock().await;
            store
                .begin_fresh_creation(thread_key, &directory)
                .ok_or_else(|| {
                    BridgeError::State("the session is being created by another message".to_string())
                })?
        };
        let result = self
            .create_fresh_session_claimed(thread_key, directory, topic_anchor, topic_root, generation)
            .await;
        if result.is_err() {
            self.sessions
                .store
                .lock()
                .await
                .release_fresh_creation(thread_key, generation);
        }
        result
    }

    async fn create_fresh_session_claimed(
        &self,
        thread_key: &ThreadKey,
        directory: String,
        topic_anchor: Option<String>,
        topic_root: Option<String>,
        generation: u64,
    ) -> crate::error::Result<String> {
        let mut input = self.backend.new_session_input(Some(&directory));
        input.origin = crate::config::ThreadOrigin::ColaCreated;
        input.origin_thread = Some(thread_key.clone());
        let session = self.backend.create_session(&input).await?;
        let mut entry = crate::config::SessionEntry::new(thread_key.clone(), session.id.clone(), directory);
        entry.origin = crate::config::ThreadOrigin::ColaCreated;
        entry.auto_accept = self.sessions.default_auto_accept();
        entry.topic_anchor = topic_anchor;
        entry.topic_root = topic_root;
        if !self.sessions.activate_created(entry, generation).await? {
            return Err(BridgeError::State(
                "the thread moved on while its session was being created".to_string(),
            ));
        }
        Ok(session.id)
    }
}
