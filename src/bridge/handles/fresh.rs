//! Fresh-chat session creation with an in-memory creation claim.

use std::sync::Arc;

use crate::bridge::session::SessionStore;
use crate::bridge::turn::{CollectReason, Turn};
use crate::config::{SessionEntry, ThreadKey};
use crate::error::BridgeError;

/// Releases a fresh creation claim and its transient origin on every exit —
/// success, error, or a cancelled/dropped wait future.
struct FreshCreationGuard {
    store: Arc<tokio::sync::Mutex<SessionStore>>,
    key: ThreadKey,
    generation: u64,
}

impl FreshCreationGuard {
    fn new(store: Arc<tokio::sync::Mutex<SessionStore>>, key: ThreadKey, generation: u64) -> Self {
        Self {
            store,
            key,
            generation,
        }
    }
}

impl Drop for FreshCreationGuard {
    fn drop(&mut self) {
        let store = Arc::clone(&self.store);
        let key = self.key.clone();
        let generation = self.generation;
        if let Ok(mut store) = store.try_lock() {
            store.release_fresh_creation(&key, generation);
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                store.lock().await.release_fresh_creation(&key, generation);
            });
        }
    }
}

impl crate::bridge::handles::SessionsHandle {
    async fn activate_fresh_created(
        &self,
        entry: SessionEntry,
        generation: u64,
    ) -> crate::error::Result<Option<(Option<String>, bool)>> {
        let mut store = self.store.lock().await;
        let outcome = store.activate_created_with_displacements(entry, generation)?;
        if outcome.is_some() {
            self.cache.lock().await.clear();
        }
        Ok(outcome)
    }
}

impl crate::bridge::handles::FlowHandles {
    /// Create a brand-new session on the current server and make it the
    /// thread's Active Session through a claim-scoped collecting activation:
    /// any displaced Session's waiting card is collected (`SwitchedAway`) and
    /// its client-held mirror released, matching the ordinary switch path. The
    /// creation claim and transient origin are in memory only — never a Pending
    /// Session — so a second message during an auth wait cannot claim it or
    /// start a concurrent `session/new`, a crash leaves no durable pending
    /// behind, and a dropped wait future releases them through the guard. The
    /// transient origin routes directory-scoped auth/consent cards back to this
    /// Chat while the create waits.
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
        let _guard =
            FreshCreationGuard::new(Arc::clone(&self.sessions.store), thread_key.clone(), generation);
        let mut input = self.backend.new_session_input(Some(&directory));
        input.origin = crate::config::ThreadOrigin::ColaCreated;
        input.origin_thread = Some(thread_key.clone());
        let session = self.backend.create_session(&input).await?;
        let mut entry = SessionEntry::new(thread_key.clone(), session.id.clone(), directory);
        entry.origin = crate::config::ThreadOrigin::ColaCreated;
        entry.auto_accept = self.sessions.default_auto_accept();
        entry.topic_anchor = topic_anchor;
        entry.topic_root = topic_root;
        let Some((displaced, stolen)) = self.sessions.activate_fresh_created(entry, generation).await? else {
            return Err(BridgeError::State(
                "the thread moved on while its session was being created".to_string(),
            ));
        };
        if let Some(previous) = displaced {
            Turn::collect_waiting(&self.cards, &previous, CollectReason::SwitchedAway).await;
            self.release_mirror(&previous).await;
        }
        if stolen {
            Turn::collect_waiting(&self.cards, &session.id, CollectReason::SwitchedAway).await;
            self.release_mirror(&session.id).await;
        }
        Ok(session.id)
    }
}
