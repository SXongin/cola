//! `MockBackend`'s `Backend` and `ServerLifecycle` impls.

use super::*;

#[async_trait::async_trait]
impl crate::backend::Backend for MockBackend {
    /// The mock's declared surface, scripted by the test (ADR-0106). The
    /// default is the full-capability V2 client the card tests drive; the task
    /// scenarios are folded by [`Self::without_task_surface`] /
    /// [`Self::with_child_only_runs`].
    fn capabilities(&self) -> crate::backend::AgentCapabilities {
        self.capabilities
    }

    /// OpenCode-shaped by default, like the rest of the mock's defaults; a test
    /// that needs Codex copy sets it.
    fn client_kind(&self) -> crate::config::ClientKind {
        crate::config::ClientKind::Opencode
    }

    fn new_session_input(&self, directory: Option<&str>) -> crate::backend::types::CreateSessionInput {
        crate::backend::types::CreateSessionInput {
            id: None,
            agent: None,
            // OpenCode-shaped by default: its selection rides each prompt, so
            // the creation body names no model (a Codex-shaped client has the
            // bridge set the Pending Session's model here instead).
            model: None,
            location: directory.map(|d| crate::backend::types::Location {
                directory: d.to_string(),
            }),
            origin: crate::config::ThreadOrigin::ColaCreated,
            origin_thread: None,
        }
    }

    async fn create_session(
        &self,
        input: &crate::backend::types::CreateSessionInput,
    ) -> crate::error::Result<crate::backend::types::Session> {
        self.created_session_dirs
            .lock()
            .await
            .push(input.location.as_ref().map(|l| l.directory.clone()));
        self.created_session_models
            .lock()
            .await
            .push(input.model.as_ref().map(|model| model.id.clone()));
        let gate = self
            .create_session_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(gate) = gate {
            self.create_session_gate_entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _permit = gate.acquire().await;
        }
        if self
            .fail_create_session_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_create_session_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "Simulated create failure".into(),
            ));
        }
        Ok(crate::backend::types::Session {
            id: self.session_id.clone(),
            project_id: None,
            agent: None,
            title: None,
            location: None,
            cost: None,
            time: None,
        })
    }

    async fn list_sessions(
        &self,
        query: crate::backend::types::SessionListQuery,
    ) -> crate::error::Result<crate::backend::types::SessionList> {
        hang_if_scripted(&self.hang_list_sessions).await;
        self.list_sessions_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.session_list_queries.lock().await.push(query.clone());
        Ok(query.apply_locally(crate::backend::types::SessionList::new(
            self.session_list.clone(),
            self.session_list_truncated,
        )))
    }

    async fn readiness_probe(&self) -> crate::error::Result<()> {
        let delay_ms = self
            .readiness_probe_delay_ms
            .load(std::sync::atomic::Ordering::SeqCst);
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
        hang_if_scripted(&self.hang_readiness_probe).await;
        self.readiness_probe_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self
            .fail_readiness_probe
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            // A real refused connection yields the `BridgeError::Http` transport
            // shape `answered` classifies as "no response" (the lifecycle helper
            // is backend-neutral and must not read it as readiness).
            let error = reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(std::time::Duration::from_millis(100))
                .build()
                .expect("client")
                .get("http://127.0.0.1:1/")
                .send()
                .await
                .expect_err("port 1 must fail at the transport layer");
            return Err(crate::error::BridgeError::Http(error));
        }
        Ok(())
    }

    fn take_session_moves(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.pending_session_moves.lock().expect("pending moves lock"))
    }

    fn event_stream_epoch(&self) -> u64 {
        self.event_stream_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    async fn update_session_title(&self, session_id: &str, title: &str) -> crate::error::Result<()> {
        self.update_title_calls
            .lock()
            .await
            .push((session_id.to_string(), title.to_string()));
        if self.fail_title_patch {
            return Err(crate::error::BridgeError::OpenCode(
                "Simulated title failure".into(),
            ));
        }
        self.session_titles
            .lock()
            .unwrap()
            .insert(session_id.to_string(), title.to_string());
        Ok(())
    }

    /// The Bridge deliberately never deletes a server session (`/switch forget`
    /// keeps it, ADR-0008); the capability exists on the seam for the generation
    /// wire tests, so the mock is a no-op.
    async fn delete_session(&self, _session_id: &str) -> crate::error::Result<()> {
        Ok(())
    }

    /// Record the release and serve a scripted failure when one is armed: the
    /// bridge's release is best-effort, so a test can prove the command still
    /// lands when the client cannot free its mirror.
    async fn release_session(&self, session_id: &str) -> crate::error::Result<()> {
        self.release_calls.lock().await.push(session_id.to_string());
        if self.hang_release.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            self.hang_release
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        if self.fail_release_count.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            self.fail_release_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "Simulated release failure".into(),
            ));
        }
        Ok(())
    }

    async fn release_idle_session(&self, session_id: &str) -> crate::error::Result<bool> {
        self.release_idle_calls.lock().await.push(session_id.to_string());
        Ok(true)
    }

    /// The mock is OpenCode-shaped unless a test opts into the provider axis;
    /// its lifecycle messages keep naming OpenCode, like the real default.
    fn client_name(&self) -> &'static str {
        "OpenCode"
    }

    fn start_hint(&self) -> &'static str {
        "请启动 OpenChamber（或手动 `opencode serve`），或把配置改为 `start_server = \"auto\"`。"
    }

    fn owns_next_turn_pending(&self) -> bool {
        self.next_turn_pending
    }

    fn tracks_thread_provider(&self) -> bool {
        self.tracks_thread_provider
    }

    fn has_provider_navigation(&self) -> bool {
        self.provider_navigation
    }

    /// The mock's neutral catalog bucket is Codex's (`codex`), so an
    /// OpenCode-shaped mock (no provider axis) never exercises it and a
    /// Codex-shaped one treats it as reserved (issues #906, #910).
    fn is_neutral_provider(&self, provider: &str) -> bool {
        provider == "codex"
    }

    async fn known_thread_provider(&self, _session_id: &str) -> Option<String> {
        self.known_thread_provider.clone()
    }

    async fn known_thread_provider_fact(
        &self,
        session_id: &str,
    ) -> crate::backend::types::ProviderFactSnapshot {
        crate::backend::types::ProviderFactSnapshot {
            provider_id: self.known_thread_provider(session_id).await,
            generation: self.provider_fact_generation(),
        }
    }

    fn configured_provider(&self, directory: &str) -> Option<String> {
        self.configured_providers.get(directory).cloned()
    }

    fn configured_provider_fact(&self, directory: &str) -> crate::backend::types::ProviderFactSnapshot {
        crate::backend::types::ProviderFactSnapshot {
            provider_id: self.configured_provider(directory),
            generation: self.provider_fact_generation(),
        }
    }

    fn provider_fact_generation(&self) -> u64 {
        let generation = self
            .provider_fact_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let read = self
            .provider_fact_generation_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        if read
            == self
                .provider_generation_change_after_snapshot
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.provider_fact_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        generation
    }

    fn neutral_provider_id(&self) -> Option<&'static str> {
        self.tracks_thread_provider.then_some("codex")
    }

    async fn record_pending_model(
        &self,
        session_id: &str,
        model: &str,
        variant: Option<&str>,
    ) -> crate::error::Result<()> {
        if let Some(message) = self.pending_error.lock().await.clone() {
            return Err(crate::error::BridgeError::OpenCode(message));
        }
        self.pending_selections.lock().await.insert(
            session_id.to_string(),
            (Some(model.to_string()), variant.map(str::to_string)),
        );
        Ok(())
    }

    async fn record_pending_variant(
        &self,
        session_id: &str,
        variant: Option<&str>,
    ) -> crate::error::Result<()> {
        if let Some(message) = self.pending_error.lock().await.clone() {
            return Err(crate::error::BridgeError::OpenCode(message));
        }
        let mut pending = self.pending_selections.lock().await;
        let selection = pending
            .entry(session_id.to_string())
            .or_insert_with(|| (None, None));
        selection.1 = variant.map(str::to_string);
        // `None` is an explicit reset marker, not the absence of a selection:
        // keep the key so `has_pending_selection` mirrors the real adapter.
        Ok(())
    }

    async fn pending_model(&self, session_id: &str) -> Option<String> {
        let pending = self.pending_selections.lock().await;
        let (model, variant) = pending.get(session_id)?;
        let model = model.as_ref()?;
        Some(match variant.as_deref() {
            Some(variant) => format!("{model}@{variant}"),
            None => model.clone(),
        })
    }

    async fn pending_variant(&self, session_id: &str) -> Option<String> {
        self.pending_selections
            .lock()
            .await
            .get(session_id)
            .and_then(|(_, variant)| variant.clone())
    }

    async fn has_pending_selection(&self, session_id: &str) -> bool {
        self.pending_selections.lock().await.contains_key(session_id)
    }

    async fn take_applied_effort(&self, session_id: &str) -> Option<Option<String>> {
        self.applied_efforts.lock().await.remove(session_id)
    }

    async fn applied_effort(&self, session_id: &str) -> Option<Option<String>> {
        self.applied_efforts.lock().await.get(session_id).cloned()
    }

    async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        files: &[crate::backend::types::PromptFile],
        skills: &[crate::backend::PromptSkill],
        _model: Option<&crate::backend::types::ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
    ) -> crate::error::Result<()> {
        self.prompt_calls.lock().await.push(text.to_string());
        self.prompt_files.lock().await.push(files.len());
        self.prompt_file_parts.lock().await.push(
            files
                .iter()
                .map(|file| (file.mime.clone(), file.name.clone(), file.data_base64.clone()))
                .collect(),
        );
        self.prompt_skills.lock().await.push(skills.to_vec());
        self.prompt_message_ids
            .lock()
            .await
            .push(message_id.map(|s| s.to_string()));
        self.prompt_models
            .lock()
            .await
            .push(_model.map(|m| format!("{}/{}", m.provider_id, m.id)));
        self.prompt_variants
            .lock()
            .await
            .push(variant.map(|v| v.to_string()));
        self.prompt_agents.lock().await.push(agent.map(|s| s.to_string()));
        // Hold the turn in flight while a test injects state (a pending
        // request) through the normal seams, then release it into the scripted
        // outcome — abort or success.
        if let Some(gate) = &self.prompt_gate {
            let _permit = gate.acquire().await;
        }
        if self.stale_session_404 && session_id != self.session_id {
            return Err(crate::error::BridgeError::SessionNotFound(session_id.to_string()));
        }
        if self.fail_prompt_count.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            self.fail_prompt_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                self.fail_prompt_message
                    .clone()
                    .unwrap_or_else(|| "Simulated provider failure".into()),
            ));
        }
        if let Some(err) = &self.prompt_error {
            return Err(crate::error::BridgeError::OpenCode(err.clone()));
        }
        // The admitted user message: a rejected submit leaves none behind, and
        // the default transcript serves the ones a real server persisted so the
        // async-native Turn can anchor and render the submitted turn.
        self.prompts
            .lock()
            .unwrap()
            .push((message_id.unwrap_or_default().to_string(), text.to_string()));
        if let Some(hook) = &self.on_prompt {
            hook();
        }
        // A prompt script wins over the construction-time `parts`: the prompt
        // that matches makes `transcript` serve its own parts, so the submitted
        // turn renders consistently through the observed read.
        if let Some((_, parts)) = self
            .prompt_scripts
            .iter()
            .find(|(needle, _)| needle.is_empty() || text.contains(needle.as_str()))
        {
            *self.last_prompt_parts.lock().unwrap() = Some(parts.clone());
        }
        Ok(())
    }

    /// The mock's steer: submit (like the default) and report a merge, unless
    /// the scenario arms [`Self::report_started_turn_once`] or
    /// [`Self::refuse_steer_no_live_run_once`] (the latter submits nothing —
    /// the typed refusal ADR-0113 re-routes).
    #[allow(clippy::too_many_arguments)] // the trait fixes the arity; a scenario drives every knob (#1318)
    async fn steer(
        &self,
        session_id: &str,
        text: &str,
        files: &[crate::backend::types::PromptFile],
        skills: &[crate::backend::PromptSkill],
        model: Option<&crate::backend::types::ModelInfo>,
        variant: Option<&str>,
        agent: Option<&str>,
        message_id: Option<&str>,
        _may_start_turn: bool,
    ) -> crate::error::Result<crate::backend::SteerOutcome> {
        if let Some(hook) = &self.on_steer {
            hook();
        }
        let refused = self
            .steer_refused_no_live_run
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |remaining| remaining.checked_sub(1),
            )
            .is_ok();
        if refused {
            return Ok(crate::backend::SteerOutcome::RefusedNoLiveRun);
        }
        let started = self
            .steer_started_turn
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        self.prompt(session_id, text, files, skills, model, variant, agent, message_id)
            .await?;
        Ok(if started {
            crate::backend::SteerOutcome::StartedTurn
        } else {
            crate::backend::SteerOutcome::Merged
        })
    }

    /// Read one Session's neutral transcript (ADR-0053). A scripted transcript
    /// wins; otherwise the scenario's default typed shape is served (spec
    /// #332, #334–#339).
    async fn transcript(&self, session_id: &str) -> crate::error::Result<SessionTranscript> {
        // A test may hold the read in flight — after the reader's own marker
        // check — and inject state before releasing it (#394).
        let gate = self.transcript_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            self.transcript_gate_entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _permit = gate.acquire().await;
        }
        // A test hook keyed on the gate-entered read index: state that must
        // change at a specific read (spec #602 review, round 5 — the
        // finalization confirmation read is the third gate-entered read) is
        // flipped here, before the read is served.
        if let Some(hook) = self.on_transcript_read.lock().unwrap().as_ref() {
            hook(
                self.transcript_gate_entered
                    .load(std::sync::atomic::Ordering::SeqCst),
            );
        }
        hang_if_scripted(&self.hang_transcript).await;
        // A one-shot failure: exactly `count` initial reads serve a 500, the
        // later ones normally — one caller's read arm degrades without
        // failing the whole turn.
        if self
            .fail_transcript_reads
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_transcript_reads
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            self.transcript_calls.lock().await.push(session_id.to_string());
            return Err(crate::error::BridgeError::OpenCode(format!(
                "transcript {session_id} failed: 500 Internal Server Error"
            )));
        }
        // A per-session hang (#457): the read never resolves — the caller's own
        // bound must abandon it. The guard is dropped before parking, so a
        // release can still clear the set.
        let hanging = self.hang_transcripts.lock().await.contains(session_id);
        if hanging {
            std::future::pending::<()>().await;
        }
        // A session a test marked failing serves a 500, recorded like any other
        // read (the read was spent): the ledger's activity carry-over pins the
        // failed gather (spec #501).
        if self.fail_transcripts.lock().await.contains(session_id) {
            self.transcript_calls.lock().await.push(session_id.to_string());
            return Err(crate::error::BridgeError::OpenCode(format!(
                "transcript {session_id} failed: 500 Internal Server Error"
            )));
        }
        let scripted = {
            let mut scripts = self.transcript_scripts.lock().await;
            match scripts.get_mut(session_id) {
                Some(script) if !script.is_empty() => Some(if script.len() == 1 {
                    script[0].clone()
                } else {
                    script.remove(0)
                }),
                _ => None,
            }
        };
        let mut transcript = match scripted {
            Some(transcript) => transcript,
            None => self.default_transcript(session_id),
        };
        // The deterministic ever-changing stream (spec #602 review): rewrite the
        // last assistant text in place, so each read carries a fresh body the
        // card has not seen, while the served text stays bounded (the rewrite
        // replaces the source's run rather than appending).
        if self.growing_transcript.load(std::sync::atomic::Ordering::SeqCst) {
            let n = self
                .growing_transcript_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if let Some(message) = transcript
                .messages
                .iter_mut()
                .rev()
                .find(|message| message.role == MessageRole::Assistant)
            {
                for part in message.parts.iter_mut() {
                    if let Part::Text(text) = part {
                        text.text = format!("第{n}段。");
                        break;
                    }
                }
            }
        }
        // The run lifecycle, applied exactly like the real adapter's (issue
        // #454, review #588): retirements leave the live list and unconfirmed
        // markers ride every read.
        let capabilities = self.capabilities;
        let surface = crate::backend::runs::LiveRunSurface {
            reports_live_runs: capabilities.reports_live_runs(),
            child_evidence: capabilities.child_evidence,
        };
        // A read has no carrier write to gate the overlay on: the pass's
        // durable facts are already recorded, so its admission is dropped here
        // (ADR-0111 §2).
        let _pass = self.overlay.runs().observe(session_id, &mut transcript, surface);
        // A targeted read delay (spec #602 review, round 7): a read whose newest
        // assistant text matches the configured marker is a delayed-but-
        // SUCCESSFUL read — one-shot, so later reads flow. Used to prove the
        // finalization read gets the full per-read timeout, not a grace-capped
        // one.
        let delay = {
            let guard = self.delay_reads_with_tail.lock().unwrap();
            guard.as_ref().and_then(|(tail, delay)| {
                let newest_text = transcript
                    .messages
                    .iter()
                    .rev()
                    .find(|message| message.role == MessageRole::Assistant)
                    .and_then(|message| {
                        message.parts.iter().find_map(|part| match part {
                            Part::Text(text) => Some(text.text.as_str()),
                            _ => None,
                        })
                    });
                (newest_text == Some(tail.as_str())).then_some(*delay)
            })
        };
        if let Some(delay) = delay {
            *self.delay_reads_with_tail.lock().unwrap() = None;
            tokio::time::sleep(delay).await;
        }
        self.transcript_calls.lock().await.push(session_id.to_string());
        Ok(transcript)
    }

    /// No scripted session diff yet: the mock answers V1's `Ok(None)` arm,
    /// which is a no-entry Turn Diff (ADR-0087).
    ///
    /// [`Self::given_session_diff`] switches the mock to the V2 arm and names
    /// the diff the read serves.
    async fn session_diff(
        &self,
        session_id: &str,
        from: Option<&str>,
        to: Option<&str>,
        context: Option<u32>,
    ) -> crate::error::Result<Option<crate::backend::TurnDiff>> {
        self.session_diff_calls.lock().await.push((
            session_id.to_string(),
            from.map(str::to_string),
            to.map(str::to_string),
            context,
        ));
        if self.hang_session_diff.load(std::sync::atomic::Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.fail_session_diff.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crate::error::BridgeError::OpenCode(
                "session diff failed: 503".to_string(),
            ));
        }
        if !self
            .session_diff_available
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(None);
        }
        Ok(Some(
            self.session_diff
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .unwrap_or_default(),
        ))
    }

    async fn list_permissions(
        &self,
        _d: Option<&str>,
    ) -> crate::error::Result<Vec<crate::backend::types::PermissionRequest>> {
        self.list_permission_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        hang_if_scripted(&self.hang_list_permissions).await;
        if self
            .fail_list_permissions
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(crate::error::BridgeError::OpenCode(
                "permission list failed: 500 Internal Server Error".into(),
            ));
        }
        let replied = self.replied_permissions.lock().await;
        let permissions = self.permissions.lock().await;
        let out: Vec<_> = permissions
            .iter()
            .filter(|p| !replied.contains(&p.request_id))
            .cloned()
            .collect();
        Ok(out)
    }

    async fn list_questions(
        &self,
        d: Option<&str>,
    ) -> crate::error::Result<Vec<crate::backend::types::QuestionRequest>> {
        self.list_question_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        hang_if_scripted(&self.hang_list_questions).await;
        if self.fail_list_questions.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crate::error::BridgeError::OpenCode(
                "simulated form list failure".into(),
            ));
        }
        let replied = self.replied_questions.lock().await;
        let omitted = self.omitted_questions.lock().await;
        // The real V2 read is location-scoped: a directory with its own
        // script sees only those forms, so a shared-connection test can prove
        // each holder is listed separately. A directory without one keeps the
        // legacy global `questions` (existing tests script that).
        let mut source = match d.and_then(|dir| self.questions_by_directory.get(dir)) {
            Some(forms) => forms.clone(),
            None => self.questions.clone(),
        };
        source.extend(self.recovered_questions.lock().await.iter().cloned());
        Ok(source
            .into_iter()
            .filter(|q| !replied.contains(&q.id) && !omitted.contains(&q.id))
            .collect())
    }

    async fn mcp_server_statuses(
        &self,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<Vec<crate::backend::types::McpServerStatus>>> {
        hang_if_scripted(&self.hang_mcp_statuses).await;
        if self.fail_mcp_statuses.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(crate::error::BridgeError::OpenCode(
                "simulated MCP status failure".into(),
            ));
        }
        let Some(map) = &self.mcp_statuses else {
            return Ok(None);
        };
        let statuses = directory
            .and_then(|dir| map.get(dir))
            .or_else(|| map.get(""))
            .cloned()
            .unwrap_or_default();
        Ok(Some(statuses))
    }

    async fn session_capabilities(
        &self,
        session_id: &str,
        _directory: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::types::SessionCapabilities>> {
        hang_if_scripted(&self.hang_session_capabilities).await;
        Ok(self.session_capabilities.get(session_id).cloned())
    }

    async fn thread_settings(
        &self,
        session_id: &str,
        _directory: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::types::ThreadSettings>> {
        self.thread_settings_read_calls
            .lock()
            .await
            .push(session_id.to_string());
        hang_if_scripted(&self.hang_thread_settings).await;
        let delay = *self
            .thread_settings_delay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        Ok(self.thread_settings.lock().await.get(session_id).cloned())
    }

    async fn update_thread_settings(
        &self,
        session_id: &str,
        patch: &crate::backend::types::ThreadSettingsPatch,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::types::ThreadSettings>> {
        let delay = *self
            .thread_settings_delay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        self.thread_settings_update_calls
            .lock()
            .await
            .push(ThreadSettingsUpdateCall {
                session_id: session_id.to_string(),
                patch: patch.clone(),
                directory: directory.map(str::to_string),
            });
        let mut settings = self.thread_settings.lock().await;
        let Some(settings) = settings.get_mut(session_id) else {
            return Ok(None);
        };
        if !settings.update_available {
            return Err(crate::error::BridgeError::Client {
                client: "codex",
                detail: "thread/settings/update is not available on this codex app-server \
                         (the experimental settings surface was not detected)"
                    .to_string(),
            });
        }
        for field in &mut settings.fields {
            match field.kind {
                crate::backend::types::ThreadSettingKind::ApprovalPolicy => {
                    if let Some(value) = &patch.approval_policy {
                        field.current = Some(value.clone());
                    }
                }
                crate::backend::types::ThreadSettingKind::Sandbox => {
                    if let Some(value) = &patch.sandbox {
                        field.current = Some(value.clone());
                    }
                }
            }
        }
        Ok(Some(settings.clone()))
    }

    async fn model_context_window(&self, _provider: &str, _model: &str) -> crate::error::Result<Option<i64>> {
        self.context_window_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self.context_window)
    }

    fn configured_default_model(&self) -> Option<crate::backend::types::ModelInfo> {
        self.default_model.clone()
    }

    async fn list_agents(&self) -> Vec<crate::backend::types::AgentInfo> {
        self.agents.clone()
    }

    async fn try_list_agents_for_session(
        &self,
        session_id: Option<&str>,
    ) -> crate::error::Result<Vec<crate::backend::types::AgentInfo>> {
        if let Some(error) = self.fail_agent_read.lock().await.clone() {
            return Err(crate::error::BridgeError::SessionLost {
                session_id: session_id.unwrap_or("ses_test").to_string(),
                detail: error,
            });
        }
        Ok(self.list_agents().await)
    }

    async fn try_session_agent(&self, session_id: &str) -> crate::error::Result<Option<String>> {
        if let Some(error) = self.fail_agent_read.lock().await.clone() {
            return Err(crate::error::BridgeError::SessionLost {
                session_id: session_id.to_string(),
                detail: error,
            });
        }
        Ok(None)
    }

    async fn try_model_surface(
        &self,
        query: crate::backend::types::ModelSurfaceQuery<'_>,
    ) -> crate::error::Result<crate::backend::types::ModelSurface> {
        if let Some(error) = self.fail_model_surface.lock().await.clone() {
            return Err(crate::error::BridgeError::SessionLost {
                session_id: query.session_id.unwrap_or("ses_test").to_string(),
                detail: error,
            });
        }
        Ok(self.model_surface(query).await)
    }

    async fn session_config_options(
        &self,
        session_id: &str,
        _directory: Option<&str>,
    ) -> crate::error::Result<Option<Vec<crate::backend::types::SessionConfigOption>>> {
        if let Some(error) = self.fail_session_config_options.lock().await.clone() {
            return Err(crate::error::BridgeError::Client {
                client: "mock",
                detail: error,
            });
        }
        Ok(self.session_config_options.lock().await.get(session_id).cloned())
    }

    async fn session_supports_settings(
        &self,
        _session_id: Option<&str>,
        _directory: Option<&str>,
    ) -> crate::error::Result<bool> {
        let gated = self.session_supports_settings_gate.lock().unwrap().take();
        if let Some(gate) = gated {
            self.session_supports_settings_gate_entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let permit = gate.acquire().await.expect("settings support test gate closed");
            permit.forget();
        }
        Ok(self.capabilities.settings)
    }

    async fn set_session_config_option(
        &self,
        session_id: &str,
        option_id: &str,
        value: &crate::backend::types::SessionConfigOptionValue,
        directory: Option<&str>,
    ) -> crate::error::Result<Option<Vec<crate::backend::types::SessionConfigOption>>> {
        self.set_config_option_calls.lock().await.push((
            session_id.to_string(),
            option_id.to_string(),
            value.clone(),
            directory.map(str::to_string),
        ));
        let delay_ms = self
            .set_config_option_delay_ms
            .load(std::sync::atomic::Ordering::SeqCst);
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
        }
        if let Some(error) = self.fail_set_config_option.lock().await.clone() {
            return Err(crate::error::BridgeError::Client {
                client: "mock",
                detail: error,
            });
        }
        hang_if_scripted(&self.hang_set_config_option).await;
        let mut guard = self.session_config_options.lock().await;
        if !guard.contains_key(session_id) {
            return Ok(None);
        }
        if let Some(replacement) = self.set_config_option_result.lock().await.clone() {
            guard.insert(session_id.to_string(), replacement.clone());
            return Ok(Some(replacement));
        }
        let options = guard.get_mut(session_id).expect("checked above");
        if let Some(option) = options.iter_mut().find(|option| option.id == option_id) {
            option.current_value = value.clone();
        }
        Ok(Some(options.clone()))
    }

    async fn list_skills(&self, directory: Option<&str>) -> Vec<crate::backend::SkillInfo> {
        self.list_skills_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.list_skills_directories
            .lock()
            .await
            .push(directory.map(str::to_string));
        self.skills.clone()
    }

    async fn list_models(&self) -> Vec<crate::backend::types::ProviderModels> {
        self.provider_models.clone()
    }

    async fn model_surface(
        &self,
        query: crate::backend::types::ModelSurfaceQuery<'_>,
    ) -> crate::backend::types::ModelSurface {
        self.model_surface_queries
            .lock()
            .await
            .push(ModelSurfaceQueryRecord {
                scope: query.scope.map(str::to_string),
                selected: query.selected.map(str::to_string),
                pending: query.pending.map(str::to_string),
                catalog_only: query.catalog_only,
                ack_budget: query.ack_budget,
            });
        let gate = self
            .next_model_surface_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .or_else(|| {
                self.model_surface_gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            });
        if let Some(gate) = gate {
            self.model_surface_gate_entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _permit = gate.acquire().await;
        }
        if let Some(surface) = &self.model_surface {
            // A client's declared shape, with the caller's current selection
            // filled in the way both real adapters do.
            let mut surface = surface.clone();
            if surface.current.is_none() {
                surface.current = query.current.clone();
            }
            return surface;
        }
        // The default mock speaks OpenCode's two-page tree so the `/model`
        // regression tests can keep seeding `provider_models`.
        let providers = &self.provider_models;
        if let (Some("provider"), Some(provider)) = (query.scope, query.selected) {
            let models = providers
                .iter()
                .find(|p| p.provider == provider)
                .map(|p| p.models.as_slice())
                .unwrap_or_default();
            let options: Vec<crate::backend::types::ModelOption> = models
                .iter()
                .map(|model| crate::backend::types::ModelOption {
                    id: model.id.clone(),
                    variants: model.variants.clone(),
                    value: Some(format!("{provider}/{}", model.id)),
                    ..Default::default()
                })
                .collect();
            return crate::backend::types::ModelSurface {
                current: query.current.clone(),
                scopes: vec![crate::backend::types::ModelScope {
                    id: "model".into(),
                    title: provider.to_string(),
                    changeable: crate::backend::types::ChangeScope::ThisTurn,
                    pick: crate::backend::types::PickKind::Model,
                    options: options.clone(),
                    note: None,
                    free_text: None,
                    intro: Some(if options.is_empty() {
                        "_(该 provider 没有可用模型)_".to_string()
                    } else {
                        "**选择 model**（下一条消息开始生效）：".to_string()
                    }),
                }],
            };
        }
        let options: Vec<crate::backend::types::ModelOption> = providers
            .iter()
            .map(|p| crate::backend::types::ModelOption::new(p.provider.clone()))
            .collect();
        let intro = if options.is_empty() {
            "_(没有可用模型)_".to_string()
        } else {
            format!("**选择 provider**（共 {} 个）：", options.len())
        };
        crate::backend::types::ModelSurface {
            current: query.current.clone(),
            scopes: vec![crate::backend::types::ModelScope {
                id: "provider".into(),
                title: "选择模型".into(),
                changeable: crate::backend::types::ChangeScope::ThisTurn,
                pick: crate::backend::types::PickKind::DrillDown,
                options,
                note: None,
                free_text: None,
                intro: Some(intro),
            }],
        }
    }

    async fn is_cola_authored(&self, message_id: &str) -> bool {
        self.authored_message_ids
            .lock()
            .expect("authored ids")
            .contains(message_id)
            || crate::backend::parsing::is_cola_message_id(message_id)
    }

    async fn list_auth_requests(
        &self,
        _directory: Option<&str>,
    ) -> crate::error::Result<Vec<crate::backend::types::AuthRequest>> {
        hang_if_scripted(&self.hang_list_auth_requests).await;
        if self
            .fail_list_auth_requests
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_list_auth_requests
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "simulated auth list failure".into(),
            ));
        }
        Ok(self.auth_requests.lock().await.clone())
    }

    async fn select_auth_method(
        &self,
        _session_id: &str,
        request_id: &str,
        method_id: &str,
        _directory: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::types::AuthRequest>> {
        self.auth_replies.lock().await.push((
            "select".to_string(),
            request_id.to_string(),
            Some(method_id.to_string()),
        ));
        if self
            .fail_auth_reply_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_auth_reply_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "simulated auth failure".into(),
            ));
        }
        let delay = self.auth_reply_delay_ms.load(std::sync::atomic::Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        if self.auth_reply_not_found {
            return Err(crate::error::BridgeError::NotFound(request_id.to_string()));
        }
        let mut requests = self.auth_requests.lock().await;
        let Some(index) = requests.iter().position(|req| req.id == request_id) else {
            return Err(crate::error::BridgeError::NotFound(request_id.to_string()));
        };
        let Some(method) = requests[index]
            .methods
            .iter()
            .find(|method| method.id == method_id)
        else {
            return Err(crate::error::BridgeError::Client {
                client: "acp",
                detail: format!("unknown auth method `{method_id}`"),
            });
        };
        if method.kind != crate::backend::types::AuthMethodKind::Agent {
            return Err(crate::error::BridgeError::Client {
                client: "acp",
                detail: format!("terminal auth method `{method_id}` cannot be invoked"),
            });
        }
        if let Some(reason) = self.auth_select_failure.lock().await.clone() {
            let request = &mut requests[index];
            request.failure = Some(reason);
            request.fallback = None;
            request.retryable = true;
            return Ok(Some(request.clone()));
        }
        if let Some(fallback) = *self.auth_select_fallback.lock().await {
            let request = &mut requests[index];
            request.fallback = Some(fallback);
            request.failure = None;
            request.retryable = true;
            return Ok(Some(request.clone()));
        }
        requests.remove(index);
        Ok(None)
    }

    async fn retry_auth(
        &self,
        _session_id: &str,
        request_id: &str,
        _directory: Option<&str>,
    ) -> crate::error::Result<crate::backend::types::AuthRetryOutcome> {
        use crate::backend::types::{AuthMethodKind, AuthRetryOutcome};
        self.auth_replies
            .lock()
            .await
            .push(("retry".to_string(), request_id.to_string(), None));
        if self
            .fail_auth_reply_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_auth_reply_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "simulated auth failure".into(),
            ));
        }
        let delay = self.auth_reply_delay_ms.load(std::sync::atomic::Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        if self.auth_reply_not_found {
            return Err(crate::error::BridgeError::NotFound(request_id.to_string()));
        }
        let mut requests = self.auth_requests.lock().await;
        let Some(index) = requests.iter().position(|req| req.id == request_id) else {
            return Err(crate::error::BridgeError::NotFound(request_id.to_string()));
        };
        let has_agent_method = requests[index]
            .methods
            .iter()
            .any(|method| method.kind == AuthMethodKind::Agent);
        if !has_agent_method {
            let old = requests.remove(index);
            if !self.terminal_auth_authenticated {
                let mut fresh = old;
                fresh.id = format!("{request_id}-next");
                fresh.failure = None;
                fresh.fallback = None;
                fresh.retryable = false;
                requests.push(fresh);
            }
            return Ok(AuthRetryOutcome::Resumed);
        }
        if let Some(reason) = self.auth_select_failure.lock().await.clone() {
            let request = &mut requests[index];
            request.failure = Some(reason);
            request.fallback = None;
            request.retryable = true;
            return Ok(AuthRetryOutcome::Updated(Box::new(request.clone())));
        }
        if let Some(fallback) = *self.auth_select_fallback.lock().await {
            let request = &mut requests[index];
            request.fallback = Some(fallback);
            request.failure = None;
            request.retryable = true;
            return Ok(AuthRetryOutcome::Updated(Box::new(request.clone())));
        }
        requests.remove(index);
        Ok(AuthRetryOutcome::Resolved)
    }

    async fn reply_question(
        &self,
        session_id: &str,
        request_id: &str,
        answers: &[crate::backend::types::FormAnswer],
        d: Option<&str>,
    ) -> crate::error::Result<()> {
        self.reply_question_routes.lock().await.push((
            request_id.to_string(),
            session_id.to_string(),
            d.map(str::to_string),
        ));
        let positional = answers
            .iter()
            .map(|answer| {
                answer
                    .value
                    .as_ref()
                    .map_or_else(Vec::new, crate::backend::types::FormValue::to_strings)
            })
            .collect();
        self.record_question_reply(request_id, positional, answers.to_vec())
            .await?;
        if self
            .fail_reply_question_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_reply_question_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "simulated question reply failure".into(),
            ));
        }
        Ok(())
    }

    async fn reject_question(
        &self,
        session_id: &str,
        request_id: &str,
        d: Option<&str>,
    ) -> crate::error::Result<()> {
        self.reply_question_routes.lock().await.push((
            request_id.to_string(),
            session_id.to_string(),
            d.map(str::to_string),
        ));
        self.record_question_reply(request_id, vec![vec!["__reject__".to_string()]], Vec::new())
            .await
    }

    async fn reply_location_form(
        &self,
        request_id: &str,
        answers: &[crate::backend::types::FormAnswer],
        d: Option<&str>,
    ) -> crate::error::Result<()> {
        self.location_reply_calls.lock().await.push((
            request_id.to_string(),
            Some(answers.to_vec()),
            d.map(str::to_string),
        ));
        Self::location_form_outcome(
            self.location_form_retryable_404
                .load(std::sync::atomic::Ordering::SeqCst),
            self.location_form_settled
                .load(std::sync::atomic::Ordering::SeqCst),
            request_id,
            &self.replied_questions,
        )
        .await
    }

    async fn reject_location_form(&self, request_id: &str, d: Option<&str>) -> crate::error::Result<()> {
        self.location_reply_calls
            .lock()
            .await
            .push((request_id.to_string(), None, d.map(str::to_string)));
        Self::location_form_outcome(
            self.location_form_retryable_404
                .load(std::sync::atomic::Ordering::SeqCst),
            self.location_form_settled
                .load(std::sync::atomic::Ordering::SeqCst),
            request_id,
            &self.replied_questions,
        )
        .await
    }

    async fn reply_permission(
        &self,
        session_id: &str,
        r: &str,
        reply: &str,
        _d: Option<&str>,
    ) -> crate::error::Result<()> {
        let gate = self
            .reply_permission_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(gate) = gate {
            self.reply_permission_gate_entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _permit = gate.acquire().await;
        }
        self.reply_permission_sessions
            .lock()
            .await
            .push(session_id.to_string());
        self.reply_permission_calls
            .lock()
            .await
            .push((r.to_string(), reply.to_string()));
        if self.reply_permission_not_found {
            return Err(crate::error::BridgeError::NotFound(format!("permission {r}")));
        }
        if self
            .fail_reply_permission_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_reply_permission_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "simulated permission reply failure".into(),
            ));
        }
        // Like the real server, a replied request leaves the pending list.
        self.replied_permissions.lock().await.insert(r.to_string());
        Ok(())
    }

    async fn cancel_permission(
        &self,
        _session_id: &str,
        r: &str,
        _d: Option<&str>,
    ) -> crate::error::Result<()> {
        self.cancel_permission_calls.lock().await.push(r.to_string());
        if self.reply_permission_not_found {
            return Err(crate::error::BridgeError::NotFound(format!("permission {r}")));
        }
        if self
            .fail_reply_permission_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_reply_permission_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "simulated permission cancel failure".into(),
            ));
        }
        self.replied_permissions.lock().await.insert(r.to_string());
        Ok(())
    }

    async fn session_info(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<crate::backend::types::SessionInfo> {
        self.session_info_calls.lock().await.push(session_id.to_string());
        let call = self.session_info_calls.lock().await.len();
        if self
            .hang_session_info_on_call
            .load(std::sync::atomic::Ordering::SeqCst)
            == call
        {
            std::future::pending::<()>().await;
        }
        if self
            .fail_session_info_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_session_info_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                "simulated session_info failure".into(),
            ));
        }
        hang_if_scripted(&self.hang_session_info).await;
        if let Some(required) = self.session_info_required_directories.get(session_id)
            && directory != Some(required.as_str())
        {
            return Err(crate::error::BridgeError::OpenCode(format!(
                "session not found in directory scope: {session_id}"
            )));
        }
        let row = self
            .session_infos
            .get(session_id)
            .cloned()
            .or_else(|| self.session_list.iter().find(|row| row.id == session_id).cloned());
        let explicit = self.session_directories.lock().expect("session directories lock");
        if let Some(row) = row {
            let directory = explicit.get(session_id).cloned().unwrap_or(row.directory);
            let parent_id = self.session_parents.get(session_id).cloned().or(row.parent_id);
            let title = self
                .session_titles
                .lock()
                .unwrap()
                .get(session_id)
                .cloned()
                .or_else(|| (!row.title.is_empty()).then_some(row.title));
            let model = self.session_model.clone().or_else(|| {
                row.model
                    .clone()
                    .and_then(|model| serde_json::from_value(model).ok())
            });
            return Ok(crate::backend::types::SessionInfo {
                id: row.id,
                parent_id,
                directory,
                title,
                agent: row.agent,
                model,
                time: row.time,
            });
        }
        let directory = explicit.get(session_id).cloned().unwrap_or_default();
        drop(explicit);
        Ok(crate::backend::types::SessionInfo {
            id: session_id.to_string(),
            parent_id: self.session_parents.get(session_id).cloned(),
            directory,
            title: self.session_titles.lock().unwrap().get(session_id).cloned(),
            agent: None,
            model: self.session_model.clone(),
            time: None,
        })
    }

    async fn session_selection(
        &self,
        session_id: &str,
        _d: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::types::SessionSelection>> {
        if let Some(error) = &self.session_selection_error {
            return Err(crate::error::BridgeError::OpenCode(error.clone()));
        }
        hang_if_scripted(&self.hang_session_selection).await;
        if !self.durable_selection {
            return Ok(None);
        }
        Ok(self.session_selections.lock().await.get(session_id).cloned())
    }

    async fn session_last_run_model(
        &self,
        session_id: &str,
        _d: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::types::ModelInfo>> {
        if let Some(error) = &self.session_last_run_model_error {
            return Err(crate::error::BridgeError::OpenCode(error.clone()));
        }
        Ok(self.session_last_run_models.get(session_id).cloned())
    }

    fn keeps_session_selection(&self) -> bool {
        self.durable_selection
    }

    fn reuse_continues_an_admitted_turn(&self) -> bool {
        self.reuse_continues_an_admitted_turn
    }

    fn pending_request_recovery(&self) -> crate::backend::PendingRequestRecovery {
        self.pending_request_recovery
    }

    async fn recover_pending_requests(
        &self,
        session_id: &str,
        directory: Option<&str>,
    ) -> crate::error::Result<bool> {
        self.recover_pending_calls
            .lock()
            .await
            .push((session_id.to_string(), directory.map(str::to_string)));
        let remaining = self
            .pending_recovery_unsettled
            .load(std::sync::atomic::Ordering::SeqCst);
        if remaining > 0 {
            self.pending_recovery_unsettled
                .store(remaining - 1, std::sync::atomic::Ordering::SeqCst);
            return Ok(false);
        }
        let mut permissions = self.permissions.lock().await;
        let mut replay = self.pending_recovery_permissions.lock().await;
        let (mine, rest): (Vec<_>, Vec<_>) = replay
            .drain(..)
            .partition(|request| request.session_id.as_deref() == Some(session_id));
        *replay = rest;
        permissions.extend(mine);
        drop(permissions);
        let mut questions = self.recovered_questions.lock().await;
        let mut replay = self.pending_recovery_questions.lock().await;
        let (mine, rest): (Vec<_>, Vec<_>) = replay
            .drain(..)
            .partition(|request| request.session_id == session_id);
        *replay = rest;
        questions.extend(mine);
        Ok(true)
    }

    async fn rekey_pending_request(&self, from: &str, to: &str) -> bool {
        if self
            .rekey_pending_misses
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.permissions
                .lock()
                .await
                .retain(|request| request.request_id != from);
            self.recovered_questions
                .lock()
                .await
                .retain(|request| request.id != from);
            return false;
        }
        if from == to {
            return true;
        }
        let mut permissions = self.permissions.lock().await;
        if permissions.iter().any(|request| request.request_id == from) {
            if permissions.iter().any(|request| request.request_id == to) {
                return false;
            }
            if let Some(request) = permissions.iter_mut().find(|request| request.request_id == from) {
                request.request_id = to.to_string();
            }
            return true;
        }
        drop(permissions);
        let mut questions = self.recovered_questions.lock().await;
        if questions.iter().any(|request| request.id == from) {
            if questions.iter().any(|request| request.id == to) {
                return false;
            }
            if let Some(request) = questions.iter_mut().find(|request| request.id == from) {
                request.id = to.to_string();
            }
            return true;
        }
        false
    }

    fn resume_supported(&self) -> bool {
        self.resume_supported
    }

    fn background_supported(&self) -> bool {
        self.background_supported
    }

    async fn switch_session_model(
        &self,
        session_id: &str,
        model: &crate::backend::types::ModelInfo,
    ) -> crate::error::Result<()> {
        if let Some(error) = &self.switch_error {
            return Err(crate::error::BridgeError::OpenCode(error.clone()));
        }
        hang_if_scripted(&self.hang_switch).await;
        let gate = self
            .switch_model_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(gate) = gate {
            self.switch_model_gate_entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _permit = gate.acquire().await;
        }
        self.switch_model_calls
            .lock()
            .await
            .push((session_id.to_string(), model.clone()));
        self.session_selections
            .lock()
            .await
            .entry(session_id.to_string())
            .or_default()
            .model = Some(model.clone());
        // The applied-then-lost scenario (issue #910): the change landed, but
        // the answer never does (and a peer may have moved it again).
        let moved = self
            .after_switch_selection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(moved) = moved {
            self.session_selections
                .lock()
                .await
                .entry(session_id.to_string())
                .or_default()
                .model = Some(moved);
        }
        if self.hang_after_apply.swap(0, std::sync::atomic::Ordering::SeqCst) > 0 {
            std::future::pending::<()>().await;
        }
        Ok(())
    }

    async fn switch_session_agent(&self, session_id: &str, agent: &str) -> crate::error::Result<()> {
        if let Some(error) = &self.switch_error {
            return Err(crate::error::BridgeError::OpenCode(error.clone()));
        }
        self.switch_agent_calls
            .lock()
            .await
            .push((session_id.to_string(), agent.to_string()));
        self.session_selections
            .lock()
            .await
            .entry(session_id.to_string())
            .or_default()
            .agent = Some(agent.to_string());
        Ok(())
    }

    async fn session_status(
        &self,
        session_id: &str,
        _d: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::types::SessionStatus>> {
        self.session_status_reads
            .lock()
            .await
            .push(session_id.to_string());
        // One-shot routing-window gate (ADR-0113): parked AFTER the read is
        // recorded, so a test sees the routing read arrive and can lease the
        // guard before the handler's admission runs.
        let gated = self.status_gate.lock().unwrap().take();
        if let Some(gate) = gated {
            self.status_gate_entered
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let permit = gate.acquire().await.expect("status test gate closed");
            permit.forget();
        }
        if let Some(err) = &self.session_status_error {
            return Err(crate::error::BridgeError::OpenCode(err.clone()));
        }
        if self
            .session_status_fails
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(crate::error::BridgeError::OpenCode(
                "simulated session_status failure".into(),
            ));
        }
        // Scripts the ADR-0028 busy→idle race: the FIRST read reports Busy
        // (the snapshot gather sees a mid-flight turn), later reads serve the
        // map (the follow's arm-time check sees the turn already finished).
        if self
            .status_busy_once
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(Some(crate::backend::types::SessionStatus::Busy));
        }
        // Scripts the gather→arm idle→busy window: the gather reads Idle, the
        // follow's own status read sees Busy.
        // Scripts the gather→prepare split: the first read serves, the second
        // hangs so the prepare's outer bound is what ends it.
        if self
            .hang_status_after_first
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.hang_status_next
                .store(true, std::sync::atomic::Ordering::SeqCst);
        } else if self
            .hang_status_next
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            std::future::pending::<()>().await;
        }
        if self
            .status_idle_then_busy_once
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            self.status_busy_after_idle
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return Ok(Some(crate::backend::types::SessionStatus::Idle));
        }
        if self
            .status_busy_after_idle
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(Some(crate::backend::types::SessionStatus::Busy));
        }
        // A scripted entry is served verbatim (`Some(None)` → unknown); a
        // missing key means idle (the server removes finished runs).
        Ok(match self.session_statuses.lock().await.get(session_id) {
            Some(status) => *status,
            None => Some(crate::backend::types::SessionStatus::Idle),
        })
    }

    /// The scripted runtime verdict (issue #454). Empty by default, so a test
    /// that does not care gets the same no-op reconciliation V1 would produce;
    /// a test scripts verdicts through [`Self::task_runtime`]'s `Arc`.
    async fn task_runtime(
        &self,
        session_id: &str,
        _directory: Option<&str>,
        shells: &[String],
        children: &[String],
    ) -> crate::error::Result<crate::backend::TaskRuntime> {
        self.task_runtime_calls.lock().await.push((
            session_id.to_string(),
            shells.to_vec(),
            children.to_vec(),
        ));
        hang_if_scripted(&self.hang_task_runtime).await;
        if self
            .fail_task_runtime_reads
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_task_runtime_reads
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(format!(
                "task runtime {session_id} failed: 500 Internal Server Error"
            )));
        }
        Ok(self
            .task_runtime
            .lock()
            .expect("the task-runtime lock is never poisoned")
            .clone())
    }

    /// The scripted child-evidence read (#591, issue #464). A child with no
    /// scripted evidence answers `Unfinished` — no evidence, exactly like V1's
    /// arm — so a test only scripts the suspects whose evidence it means to
    /// pin.
    async fn child_evidence(&self, session_id: &str) -> crate::error::Result<crate::backend::ChildEvidence> {
        self.child_evidence_calls
            .lock()
            .await
            .push(session_id.to_string());
        hang_if_scripted(&self.hang_child_evidence).await;
        if self
            .fail_child_evidence_reads
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_child_evidence_reads
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(format!(
                "child evidence {session_id} failed: 500 Internal Server Error"
            )));
        }
        Ok(self
            .child_evidence
            .lock()
            .await
            .get(session_id)
            .copied()
            .unwrap_or(crate::backend::ChildEvidence::Unfinished))
    }

    fn tasks(&self) -> &crate::bridge::tasks::TasksHandle {
        &self.overlay
    }

    fn runs(&self) -> &crate::backend::runs::RunLifecycle {
        self.overlay.runs()
    }

    /// The scripted output window (spec #588, #592), keyed by shell id; a
    /// missing key answers `Ok(None)` like a vanished record.
    async fn shell_output(
        &self,
        shell_id: &str,
        _directory: Option<&str>,
    ) -> crate::error::Result<Option<crate::backend::ShellOutputWindow>> {
        self.shell_output_calls.lock().await.push(shell_id.to_string());
        hang_if_scripted(&self.hang_shell_output).await;
        if self
            .fail_shell_output_reads
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_shell_output_reads
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(format!(
                "shell output {shell_id} failed: 500 Internal Server Error"
            )));
        }
        Ok(self
            .shell_outputs
            .lock()
            .expect("the shell-output lock is never poisoned")
            .get(shell_id)
            .cloned()
            .flatten())
    }

    async fn interrupt(&self, session_id: &str) -> crate::error::Result<()> {
        self.interrupt_calls.lock().await.push(session_id.to_string());
        self.recovery_ops
            .lock()
            .await
            .push(format!("interrupt:{session_id}"));
        if self
            .fail_interrupt_count
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            self.fail_interrupt_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                self.fail_interrupt_message
                    .clone()
                    .unwrap_or_else(|| "Simulated interrupt failure".into()),
            ));
        }
        Ok(())
    }

    async fn background(&self, session_id: &str) -> crate::error::Result<()> {
        self.background_calls.lock().await.push(session_id.to_string());
        Ok(())
    }

    async fn resume(&self, session_id: &str) -> crate::error::Result<()> {
        self.resume_calls.lock().await.push(session_id.to_string());
        self.recovery_ops
            .lock()
            .await
            .push(format!("resume:{session_id}"));
        if self.fail_resume_count.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            self.fail_resume_count
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            return Err(crate::error::BridgeError::OpenCode(
                self.fail_resume_message
                    .clone()
                    .unwrap_or_else(|| "Simulated resume failure".into()),
            ));
        }
        Ok(())
    }
    async fn compact(&self, _s: &str) -> crate::error::Result<()> {
        self.compact_calls.lock().await.push(_s.to_string());
        Ok(())
    }
    fn base_url(&self) -> String {
        if self.serverless {
            String::new()
        } else {
            "http://mock".into()
        }
    }

    fn for_directory(self: Arc<Self>, directory: &str) -> Arc<dyn crate::backend::DirectoryBackend> {
        Arc::new(crate::backend::BackendDirectory::new(self, directory.to_string()))
    }
}

#[async_trait::async_trait]
impl crate::backend::ServerLifecycle for MockBackend {
    /// The mock has no runtime to discover: it reports the state a test set.
    /// An attached mock (the default) is "attached, nothing to do"; a
    /// serverless one reports serverless, so the Lazy Start / NoServer paths
    /// are reachable (the real adapter would start a server instead).
    async fn ensure_attached(
        &self,
        _request: crate::backend::EnsureAttached<'_>,
    ) -> crate::error::Result<crate::backend::AttachOutcome> {
        self.ensure_attached_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(if self.serverless {
            crate::backend::AttachOutcome::Serverless
        } else {
            crate::backend::AttachOutcome::Attached
        })
    }

    async fn attachment_status(
        &self,
    ) -> crate::error::Result<Option<crate::backend::lifecycle::AttachmentStatus>> {
        if let Some(error) = &self.attachment_error {
            return Err(crate::error::BridgeError::OpenCode(error.clone()));
        }
        Ok(self.attachment.clone())
    }

    async fn client_report(&self) -> Option<crate::backend::lifecycle::ClientReport> {
        self.client_report.clone()
    }

    async fn restart_plan(&self) -> crate::error::Result<crate::backend::RestartPlan> {
        Ok(self
            .restart_plan
            .lock()
            .unwrap()
            .unwrap_or(crate::backend::RestartPlan::NoServer { may_start: false }))
    }

    async fn restart_server(&self) -> crate::error::Result<crate::backend::RestartOutcome> {
        self.restart_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self
            .restart_outcome
            .lock()
            .unwrap()
            .unwrap_or(crate::backend::RestartOutcome::NoServer))
    }

    async fn probe_turn(&self) -> crate::backend::lifecycle::TurnProbe {
        self.turn_probe_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.turn_probe
            .clone()
            .unwrap_or(crate::backend::lifecycle::TurnProbe::NotAttempted {
                detail: "the mock has no turn probe".to_string(),
            })
    }
}
