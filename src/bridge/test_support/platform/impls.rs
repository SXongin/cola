//! `RecordingPlatform`'s `Platform` and `DeliveryObserver` impls.

use super::*;

use super::super::backend::hang_if_scripted;
use super::super::feishu;

/// The recorder's delivery surface: the transport-recording fake is always
/// wrapped by [`CardDelivery`](crate::feishu::delivery::CardDelivery) in a
/// production-shaped app, so only the ticket bound is injectable — every other
/// answer is the documented no-op (charter C7, ticket #1139).
#[async_trait::async_trait]
impl feishu::delivery::DeliveryObserver for RecordingPlatform {
    async fn submit_ordered(
        &self,
        submission: feishu::delivery::KeyedSubmission<'_>,
    ) -> feishu::delivery::CardWriteTicket {
        feishu::delivery::UNOBSERVED.submit_ordered(submission).await
    }

    fn keyed_write_covered(
        &self,
        message_id: &str,
        generation: u64,
        intent: feishu::delivery::CardWriteIntent,
    ) -> bool {
        feishu::delivery::UNOBSERVED.keyed_write_covered(message_id, generation, intent)
    }

    fn owe_rate_limited_write(&self, message_id: &str, card: &serde_json::Value) -> Option<u64> {
        feishu::delivery::UNOBSERVED.owe_rate_limited_write(message_id, card)
    }

    fn owe_rate_limited_write_parked(&self, message_id: &str, card: &serde_json::Value) -> Option<u64> {
        feishu::delivery::UNOBSERVED.owe_rate_limited_write_parked(message_id, card)
    }

    fn release_card_write(&self, message_id: &str) -> bool {
        feishu::delivery::UNOBSERVED.release_card_write(message_id)
    }

    fn keyed_ticket_await(&self) -> std::time::Duration {
        *self.keyed_ticket_await.lock().unwrap()
    }

    fn keyed_write_settled(
        &self,
        message_id: &str,
        generation: u64,
        intent: feishu::delivery::CardWriteIntent,
    ) -> Option<bool> {
        feishu::delivery::UNOBSERVED.keyed_write_settled(message_id, generation, intent)
    }

    async fn drain_pending_card_updates(&self, force: bool) {
        feishu::delivery::UNOBSERVED
            .drain_pending_card_updates(force)
            .await
    }

    fn has_pending_card_update(&self, message_id: &str) -> bool {
        feishu::delivery::UNOBSERVED.has_pending_card_update(message_id)
    }

    fn pending_card_write(&self, message_id: &str, card: &serde_json::Value) -> Option<u64> {
        feishu::delivery::UNOBSERVED.pending_card_write(message_id, card)
    }

    fn card_write_delivered(&self, message_id: &str, seq: u64) -> bool {
        feishu::delivery::UNOBSERVED.card_write_delivered(message_id, seq)
    }

    fn failed_card_write(&self, message_id: &str, card: &serde_json::Value) -> Option<u64> {
        feishu::delivery::UNOBSERVED.failed_card_write(message_id, card)
    }

    fn settled_card_write_delivered(&self, message_id: &str) -> Option<bool> {
        feishu::delivery::UNOBSERVED.settled_card_write_delivered(message_id)
    }

    fn defer_notice_until_delivered(
        &self,
        message_id: &str,
        seq: u64,
        notice: feishu::DeferredNotice,
    ) -> feishu::NoticeGate {
        feishu::delivery::UNOBSERVED.defer_notice_until_delivered(message_id, seq, notice)
    }
}

#[async_trait::async_trait]
impl feishu::Platform for RecordingPlatform {
    async fn get_ws_endpoint(&self) -> crate::error::Result<String> {
        Ok("wss://example.test".into())
    }

    fn delivery(&self) -> &dyn feishu::delivery::DeliveryObserver {
        self
    }

    async fn reply_card(&self, reply_to: &str, card: &serde_json::Value) -> crate::error::Result<String> {
        // One scripted outcome per call drives the create's failure class (or
        // lands it). A failed send is not recorded — it never reached Feishu —
        // except the two shapes whose whole point is what the attempt left
        // behind.
        let queued = self.reply_card_outcomes.lock().unwrap().pop_front();
        let outcome = queued.or_else(|| *self.reply_card_always.lock().unwrap());
        if let Some(ReplyOutcome::Failed) = outcome {
            return Err(crate::error::BridgeError::Feishu(
                "simulated reply_card failure".into(),
            ));
        }
        if let Some(ReplyOutcome::RejectedRecorded) = outcome {
            self.calls.lock().await.push(PlatformCall::ReplyCard {
                reply_to: reply_to.into(),
                card: card.clone(),
            });
            return Err(crate::error::BridgeError::CardContentRejected {
                code: 230099,
                detail: "simulated card content rejection".into(),
            });
        }
        // The scripted id is consumed when the call is MADE, before any gate
        // parks it: a create parked in flight must not let the next reply take
        // its identity.
        let reply_id = self
            .reply_ids
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "msg_reply".into());
        if let Some(ReplyOutcome::AfterSend) = outcome {
            self.calls.lock().await.push(PlatformCall::ReplyCard {
                reply_to: reply_to.into(),
                card: card.clone(),
            });
            return Err(crate::error::BridgeError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "simulated accepted-but-lost reply_card response",
            )));
        }
        match outcome {
            None | Some(ReplyOutcome::Lands) => {}
            Some(ReplyOutcome::Ambiguous) => {
                return Err(crate::error::BridgeError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "simulated reply_card failure",
                )));
            }
            Some(ReplyOutcome::Rejected) => {
                return Err(crate::error::BridgeError::CardContentRejected {
                    code: 230099,
                    detail: "simulated card content rejection".into(),
                });
            }
            Some(ReplyOutcome::Refused(status)) => {
                return Err(crate::error::BridgeError::FeishuHttp {
                    status,
                    detail: "simulated reply_card refusal".into(),
                });
            }
            _ => {}
        }
        if let Some(gate) = self.take_gate("reply", reply_to) {
            wait_gate(gate).await;
        }
        self.calls.lock().await.push(PlatformCall::ReplyCard {
            reply_to: reply_to.into(),
            card: card.clone(),
        });
        Ok(reply_id)
    }

    async fn reply_card_with_uuid(
        &self,
        reply_to: &str,
        card: &serde_json::Value,
        uuid: &str,
    ) -> crate::error::Result<String> {
        if let Some(message_id) = self.sent_uuids.lock().unwrap().get(uuid).cloned() {
            return Ok(message_id);
        }
        let message_id = feishu::Platform::reply_card(self, reply_to, card).await?;
        self.sent_uuids
            .lock()
            .unwrap()
            .insert(uuid.to_string(), message_id.clone());
        Ok(message_id)
    }

    async fn send_card_with_uuid(
        &self,
        receive_id_type: &str,
        receive_id: &str,
        card: &serde_json::Value,
        uuid: &str,
    ) -> crate::error::Result<String> {
        if let Some(message_id) = self.sent_uuids.lock().unwrap().get(uuid).cloned() {
            return Ok(message_id);
        }
        let message_id = feishu::Platform::send_card(self, receive_id_type, receive_id, card).await?;
        self.sent_uuids
            .lock()
            .unwrap()
            .insert(uuid.to_string(), message_id.clone());
        Ok(message_id)
    }

    async fn send_card(
        &self,
        _receive_id_type: &str,
        receive_id: &str,
        card: &serde_json::Value,
    ) -> crate::error::Result<String> {
        if let Some(gate) = self.take_gate("send", receive_id) {
            wait_gate(gate).await;
        }
        let remaining = self.fail_send_card.load(std::sync::atomic::Ordering::SeqCst);
        if remaining > 0 {
            if remaining != ALWAYS {
                self.fail_send_card
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            return Err(crate::error::BridgeError::Feishu(
                "simulated send_card failure".into(),
            ));
        }
        self.calls.lock().await.push(PlatformCall::SendCard {
            receive_id: receive_id.into(),
            card: card.clone(),
        });
        Ok("msg_sent".into())
    }

    async fn send_message(
        &self,
        receive_id_type: &str,
        receive_id: &str,
        msg_type: &str,
        content: &serde_json::Value,
    ) -> crate::error::Result<String> {
        self.calls.lock().await.push(PlatformCall::SendMessage {
            receive_id_type: receive_id_type.into(),
            receive_id: receive_id.into(),
            msg_type: msg_type.into(),
            content: content.clone(),
        });
        Ok("msg_sent".into())
    }

    async fn update_message(&self, message_id: &str, card: &serde_json::Value) -> crate::error::Result<()> {
        let failure = {
            let mut scripted = self.fail_update.lock().unwrap();
            let applicable = match scripted.as_ref() {
                Some((UpdateFailure::Content(needle), _)) => card.to_string().contains(*needle),
                Some(_) => true,
                None => false,
            };
            if !applicable {
                None
            } else {
                let failure = scripted.as_ref().map(|(failure, _)| *failure);
                let spent = scripted.as_mut().is_some_and(|(_, remaining)| {
                    if *remaining == ALWAYS {
                        false
                    } else if *remaining <= 1 {
                        true
                    } else {
                        *remaining -= 1;
                        false
                    }
                });
                if spent {
                    *scripted = None;
                }
                failure
            }
        };
        let gate = self.take_gate("update", message_id);
        let accepted_before_reply = gate.as_ref().is_some_and(|gate| gate.accepted_before_reply);
        if accepted_before_reply {
            self.calls.lock().await.push(PlatformCall::UpdateMessage {
                message_id: message_id.into(),
                card: card.clone(),
            });
        }
        if let Some(gate) = gate {
            wait_gate(gate).await;
        }
        if !accepted_before_reply {
            self.calls.lock().await.push(PlatformCall::UpdateMessage {
                message_id: message_id.into(),
                card: card.clone(),
            });
        }
        match failure {
            None => Ok(()),
            Some(UpdateFailure::Permanent) => Err(crate::error::BridgeError::Feishu(
                "simulated card update failure".into(),
            )),
            Some(UpdateFailure::ContentRefused) => Err(crate::error::BridgeError::CardContentRejected {
                code: 230099,
                detail: "simulated card content rejection".into(),
            }),
            Some(UpdateFailure::MessageGone) => Err(crate::error::BridgeError::Feishu(
                "update error 230002: message not found".into(),
            )),
            Some(UpdateFailure::Http404) => Err(crate::error::BridgeError::FeishuHttp {
                status: 404,
                detail: "simulated bare 404".into(),
            }),
            Some(UpdateFailure::RateLimited) => Err(crate::error::BridgeError::FeishuRateLimited {
                code: 230429,
                detail: "simulated frequency limit".into(),
            }),
            Some(UpdateFailure::Content(_)) => Err(crate::error::BridgeError::Feishu(
                "simulated card update failure".into(),
            )),
            Some(UpdateFailure::Transport) => Err(crate::error::BridgeError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "simulated update transport failure",
            ))),
        }
    }

    async fn edit_message(
        &self,
        message_id: &str,
        msg_type: &str,
        content: &serde_json::Value,
    ) -> crate::error::Result<crate::feishu::MessageEditOutcome> {
        let failed = self
            .fail_edit_message_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0;
        if failed {
            self.fail_edit_message_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            self.calls.lock().await.push(PlatformCall::EditMessageFailed {
                message_id: message_id.into(),
                content: content.clone(),
            });
            return Err(crate::error::BridgeError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "simulated ambiguous message edit failure",
            )));
        }
        let limit_reached = self
            .refuse_edit_message_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0;
        if limit_reached {
            self.refuse_edit_message_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
        let rate_limited = self
            .rate_limit_edit_message_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0;
        if rate_limited {
            self.rate_limit_edit_message_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
        let rejected = self
            .reject_edit_message_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0;
        if rejected {
            self.reject_edit_message_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
        let (outcome, business_code) = if limit_reached {
            (crate::feishu::MessageEditOutcome::EditLimitReached, Some(230072))
        } else if rate_limited {
            (crate::feishu::MessageEditOutcome::RateLimited, Some(230020))
        } else if rejected {
            (crate::feishu::MessageEditOutcome::Refused, Some(230099))
        } else {
            (crate::feishu::MessageEditOutcome::Updated, None)
        };
        self.calls.lock().await.push(PlatformCall::EditMessage {
            message_id: message_id.into(),
            msg_type: msg_type.into(),
            content: content.clone(),
            outcome,
            business_code,
        });
        Ok(outcome)
    }

    async fn reply_text(&self, message_id: &str, text: &str) -> crate::error::Result<String> {
        self.calls.lock().await.push(PlatformCall::ReplyText {
            message_id: message_id.into(),
            text: text.into(),
        });
        if let Some(gate) = self.take_gate("reply_text", message_id) {
            wait_gate(gate).await;
        }
        if self
            .fail_reply_text_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_reply_text_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::Feishu(
                "simulated reply_text failure".into(),
            ));
        }
        Ok("msg_text".into())
    }

    async fn reply_in_thread(
        &self,
        message_id: &str,
        text: &str,
    ) -> crate::error::Result<(String, Option<String>)> {
        let remaining = self
            .fail_reply_in_thread
            .load(std::sync::atomic::Ordering::SeqCst);
        if remaining > 0 {
            if remaining != ALWAYS {
                self.fail_reply_in_thread
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }
            return Err(crate::error::BridgeError::Feishu(
                "simulated reply_in_thread failure".into(),
            ));
        }
        let thread_id = self.reply_in_thread_thread_id.clone();
        self.calls.lock().await.push(PlatformCall::ReplyInThread {
            message_id: message_id.into(),
            text: text.into(),
            thread_id: thread_id.clone(),
        });
        // The mock's created topic-reply message id becomes the anchor.
        Ok(("msg_topic_reply".into(), thread_id))
    }

    async fn reply_completion_notice(
        &self,
        message_id: &str,
        open_id: &str,
        name: Option<&str>,
        text: &str,
    ) -> crate::error::Result<String> {
        self.calls.lock().await.push(PlatformCall::CompletionNotice {
            reply_to: message_id.into(),
            open_id: open_id.into(),
            name: name.map(|s| s.to_string()),
            text: text.into(),
        });
        Ok("msg_notice".into())
    }

    async fn set_instant_reminder(
        &self,
        chat_id: &str,
        is_group: bool,
        user_ids: &[String],
        on: bool,
    ) -> crate::error::Result<()> {
        // Recorded even when failing, so a test can assert the attempt was
        // made and the turn still proceeded.
        self.calls.lock().await.push(PlatformCall::InstantReminder {
            chat_id: chat_id.into(),
            is_group,
            user_ids: user_ids.to_vec(),
            on,
        });
        if self
            .fail_instant_reminder
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(crate::error::BridgeError::Feishu(
                "simulated set_instant_reminder failure".into(),
            ));
        }
        Ok(())
    }

    async fn pin_message(&self, message_id: &str) -> crate::error::Result<()> {
        self.calls.lock().await.push(PlatformCall::PinMessage {
            message_id: message_id.into(),
            on: true,
        });
        if self.fail_pin.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crate::error::BridgeError::Feishu(
                "simulated pin_message failure".into(),
            ));
        }
        Ok(())
    }

    async fn unpin_message(&self, message_id: &str) -> crate::error::Result<()> {
        self.calls.lock().await.push(PlatformCall::PinMessage {
            message_id: message_id.into(),
            on: false,
        });
        if self.fail_pin.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crate::error::BridgeError::Feishu(
                "simulated unpin_message failure".into(),
            ));
        }
        Ok(())
    }

    async fn user_name(&self, open_id: &str) -> crate::error::Result<Option<String>> {
        self.user_name_calls.lock().unwrap().push(open_id.to_string());
        let delay = *self.user_name_delay.lock().unwrap();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        Ok(self.user_names.get(open_id).cloned())
    }

    async fn chat_name(&self, chat_id: &str) -> crate::error::Result<Option<String>> {
        Ok(self.chat_names.get(chat_id).cloned())
    }

    async fn bot_open_id(&self) -> crate::error::Result<String> {
        Ok("ou_test_bot".into())
    }

    async fn list_messages(
        &self,
        container_id_type: &str,
        container_id: &str,
    ) -> crate::error::Result<Vec<crate::feishu::client::ChatMessage>> {
        hang_if_scripted(&self.hang_topic_messages).await;
        if let Some(messages) = self
            .message_history
            .lock()
            .unwrap()
            .get(&(container_id_type.to_string(), container_id.to_string()))
            .cloned()
        {
            return Ok(messages);
        }
        if self.no_topic_messages.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        Ok(vec![crate::feishu::client::ChatMessage {
            message_id: "msg_in_topic_anchor".into(),
            msg_type: "interactive".into(),
            create_time: "0".into(),
            chat_id: "chat_1".into(),
            sender: Some(crate::feishu::client::ChatMessageSender {
                id: Some("cli_bot".into()),
                sender_type: Some("app".into()),
            }),
            body: None,
        }])
    }

    async fn get_message(
        &self,
        message_id: &str,
    ) -> crate::error::Result<crate::feishu::client::FeishuMessage> {
        self.get_message_calls
            .lock()
            .unwrap()
            .push(message_id.to_string());
        // The mock serves parents via `quoted_messages`; a missing entry is
        // a hard failure (like a real `im:message` permission error) so
        // degradation paths are testable. A scripted delay spends a quote's
        // budget the way a slow first read does.
        let delay = *self.quoted_message_delay.lock().unwrap();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        self.quoted_messages
            .lock()
            .unwrap()
            .get(message_id)
            .cloned()
            .ok_or_else(|| crate::error::BridgeError::Feishu(format!("mock: no quoted message {message_id}")))
    }

    async fn get_card_view(&self, message_id: &str) -> crate::error::Result<serde_json::Value> {
        self.card_view_reads.lock().unwrap().push(message_id.to_string());
        if let Some(gate) = self.take_gate("card_view", message_id) {
            wait_gate(gate).await;
        }
        let transport_failures = self
            .fail_card_view_transport_count
            .load(std::sync::atomic::Ordering::SeqCst);
        if transport_failures > 0 {
            self.fail_card_view_transport_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "simulated card view transport failure",
            )));
        }
        if self.deleted_messages.lock().unwrap().contains(message_id) {
            return Err(crate::error::BridgeError::Feishu(
                "get card view error 230002: message not found".into(),
            ));
        }
        // Scripted via `given_card_view`; a missing entry is a hard failure
        // (like a real read of a deleted or non-card message), so the reap's
        // bare-ending fallback is what every unscripted test exercises.
        self.card_views
            .lock()
            .unwrap()
            .get(message_id)
            .cloned()
            .ok_or_else(|| crate::error::BridgeError::Feishu(format!("mock: no card view {message_id}")))
    }

    async fn download_image(
        &self,
        _message_id: &str,
        _image_key: &str,
    ) -> crate::error::Result<crate::feishu::client::ImageAttachment> {
        Ok(crate::feishu::client::ImageAttachment {
            mime: "image/png".into(),
            data: vec![1, 2, 3, 4],
        })
    }

    async fn download_file(
        &self,
        message_id: &str,
        file_key: &str,
        name: &str,
    ) -> crate::error::Result<crate::feishu::client::FileAttachment> {
        self.download_file_calls.lock().unwrap().push((
            message_id.to_string(),
            file_key.to_string(),
            name.to_string(),
        ));
        let delay = *self.download_file_delay.lock().unwrap();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        // Scripted per file_key: a present `Some` is served, a present `None`
        // fails (the 下载失败 omission). Absent = a small PDF with the caller's
        // name, so an unscripted quoted-file parent still attaches.
        if let Some(scripted) = self.downloaded_files.lock().unwrap().get(file_key) {
            return match scripted {
                Some(file) => Ok(file.clone()),
                None => Err(crate::error::BridgeError::Feishu(format!(
                    "mock: download file {file_key} failed"
                ))),
            };
        }
        Ok(crate::feishu::client::FileAttachment {
            mime: "application/pdf".into(),
            name: name.to_string(),
            data: b"%PDF-1.7".to_vec(),
        })
    }

    async fn upload_image(
        &self,
        content: &crate::backend::FileContent,
    ) -> crate::error::Result<Option<String>> {
        self.upload_image_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        // Embeddability is the same production caps check the real platform
        // applies, so a bridge test's routing (an image embeds, a PDF does not)
        // is the real decision, not a mock's shortcut.
        if !crate::feishu::image::embeddable_image(content) {
            return Ok(None);
        }
        // A test may park the upload (single-flight tests): signal entry, then
        // hold until released, so a concurrent resolver is forced to await it.
        // Taken BEFORE the scripted failure so a test can park a call that then
        // fails — the failure/waiter race the settle semantics pin (B1).
        if let Some(gate) = self.take_gate("upload_image", "") {
            wait_gate(gate).await;
        }
        if self
            .fail_upload_image_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_upload_image_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::Feishu(
                "simulated upload_image failure".into(),
            ));
        }
        self.calls.lock().await.push(PlatformCall::UploadImage {
            mime: content.mime.clone(),
            size: content.size,
        });
        Ok(Some(self.image_key.lock().unwrap().clone()))
    }

    async fn upload_file(
        &self,
        content: &crate::backend::FileContent,
    ) -> crate::error::Result<Option<String>> {
        // The same production cap the real platform applies, so a bridge test's
        // routing (a PDF delivers, a >30MB file does not) is the real decision.
        if !crate::feishu::file::deliverable_file(content) {
            return Ok(None);
        }
        if self
            .fail_upload_file_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_upload_file_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::Feishu(
                "simulated upload_file failure".into(),
            ));
        }
        // A test may park the upload (the stale-panel test): signal entry, then
        // hold until released, so the panel can be replaced mid-upload.
        if let Some(gate) = self.take_gate("upload_file", "") {
            wait_gate(gate).await;
        }
        self.calls.lock().await.push(PlatformCall::UploadFile {
            name: content.name.clone(),
            mime: content.mime.clone(),
            size: content.size,
            content: content.data.clone().unwrap_or_default(),
        });
        Ok(Some(self.file_key.lock().unwrap().clone()))
    }

    async fn reply_message(
        &self,
        message_id: &str,
        msg_type: &str,
        content: &serde_json::Value,
    ) -> crate::error::Result<(String, Option<String>)> {
        if self
            .fail_send_message_definite_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_send_message_definite_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::FeishuHttp {
                status: 400,
                detail: "simulated definite send failure".into(),
            });
        }
        if self
            .ambiguous_send_message_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.ambiguous_send_message_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::FeishuHttp {
                status: 503,
                detail: "simulated post-accept send failure".into(),
            });
        }
        if self
            .fail_send_message_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_send_message_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::Feishu(
                "simulated send_message failure".into(),
            ));
        }
        let reply_id = self
            .message_reply_ids
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "msg_file".into());
        let gate = self.take_gate("send_message", message_id);
        let accepted_before_reply = gate.as_ref().is_some_and(|gate| gate.accepted_before_reply);
        if accepted_before_reply {
            self.calls.lock().await.push(PlatformCall::SendMessageReply {
                message_id: message_id.into(),
                msg_type: msg_type.into(),
                content: content.clone(),
            });
        }
        if let Some(gate) = gate {
            wait_gate(gate).await;
        }
        if !accepted_before_reply {
            self.calls.lock().await.push(PlatformCall::SendMessageReply {
                message_id: message_id.into(),
                msg_type: msg_type.into(),
                content: content.clone(),
            });
        }
        Ok((reply_id, Some("omt_file".into())))
    }
}
