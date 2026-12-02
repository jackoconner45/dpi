// Starting a run: `_startRun` and `_prepareRun`, the two halves of turning a trigger into a transcript.
//
// `_startRun` is the session's busiest method because it is where the phase changes. It is worth reading
// in the original's order, because each step exists to make the next one safe:
//
//   1. **The run is marked active first**, before anything awaits. That is what makes a prompt arriving
//      during `before_agent_start` queue into *this* run instead of starting a second one, and what lets an
//      abort requested meanwhile stop the run as soon as it exists. Nothing else in this file would be
//      correct without it.
//   2. **The run is prepared**, which may compact, dispatch `before_agent_start`, rebuild the prompt and the
//      tool loadout, and build the starting message. A failure here resets the phase, flushes what was
//      queued, and rethrows: a prompt that could not be prepared must not leave the session looking busy.
//   3. **Held messages are flushed** *before* the starting messages, because while idle they would have been
//      appended first. No run exists yet, so they cannot split a tool call from its result.
//   4. **The selection is recorded and the pending tool names dropped.** The run's transcript records the
//      loadout, so a restored tool that never registered must not stay pending forever.
//   5. **The loop runs** (`super::turns::drive_run`) and the finally block settles: flush again, emit
//      `agent_settled`, run the deferred actions.
//
// ## Why `_prepareRun`'s message order is what it is
//
// The starting messages are: the prompt patch (if the prompt changed), then the user message, then the
// pending `nextTurn` custom messages, then the handler's messages. The patch leads because it is a system
// message; the `nextTurn` messages follow the user message because that is what "context for this prompt"
// means; the handler's messages come last because a handler that appends sees everything before it.

use dpi_agent::AgentMessage;
use dpi_ai_core::JsNumber;

use crate::core::agent_session::agent_session::SessionCore;
use crate::core::agent_session::config::{PromptDisposition, PromptOptionsState, RunTrigger};
use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::state::DeferredAction;
use crate::messages::{CustomMessage, MessageContent};

impl SessionCore {
    /// Starts a run from `trigger`, `_startRun`.
    ///
    /// `on_started` is called once the run's messages are prepared and before the first request, which is
    /// where RPC reports "started" to its client.
    pub(crate) async fn start_run(
        &self,
        trigger: RunTrigger,
        on_started: Option<&(dyn Fn(PromptDisposition) + Send + Sync)>,
    ) {
        let signal = dpi_agent::CancelToken::new();
        self.shared.with(|state| state.start_run(signal.clone()));

        let messages = match self.prepare_run(trigger).await {
            Ok(messages) => messages,
            Err(error) => {
                self.shared.with(|state| state.go_idle());
                self.flush_pending_bash_messages();
                self.flush_pending_custom_messages();
                self.resolve_idle_wait();
                self.deps
                    .extensions
                    .report_error(crate::extensions::ExtensionError::new(
                        "<runtime>",
                        "prepare_run",
                        error,
                    ));
                return;
            }
        };

        // Held while the run was starting: they go before its starting messages.
        self.flush_pending_bash_messages();
        self.flush_pending_custom_messages();
        if let Some(on_started) = on_started {
            on_started(PromptDisposition::Started);
        }
        self.shared.with(|state| state.failed_response = None);
        self.record_selection();
        self.shared.with(|state| state.pending_tool_names.clear());

        // The run's events reach the session through the agent's subscription, which is installed by the
        // caller of `AgentSession::create`. Any run-loop error is reported on that path, so the driver's
        // result is not inspected here.
        crate::core::agent_session::turns::drive_run(self, messages).await;

        if self.shared.with(|state| state.abort_requested()) {
            self.finish_cancelled_retry_event();
        }
        self.shared.with(|state| {
            state.failed_response = None;
            state.run_prompt_options = None;
        });
        self.flush_pending_bash_messages();
        self.flush_pending_custom_messages();
        self.emit_agent_settled().await;
    }

    /// Prepares a run's starting messages, `_prepareRun`.
    ///
    /// # Errors
    ///
    /// A model-runtime or compaction failure, as a message. The caller reports it and resets the phase; the
    /// original throws, and a `Result` is the same decision with the reporting made explicit.
    async fn prepare_run(&self, trigger: RunTrigger) -> Result<Vec<AgentMessage>, String> {
        // Compact first when needed: a response aborted before it could be judged leaves the context over
        // the threshold, and the prompt below is about to add to it.
        if let Some(last) = self.shared.with(|state| state.last_assistant.clone()) {
            self.check_compaction_before_prompt(&last).await;
        }

        let before = self.base_prompt_options();
        let host = self.extension_host();
        let result = self
            .deps
            .extensions
            .emit_before_agent_start(&trigger, &before, &host)
            .await;
        // Extensions register tools from handlers - `session_start`, `resources_discover` and
        // `before_agent_start` are where the examples do it - so the registry is re-read before the
        // request is built. dpi reads `getRegisteredTools()` per request for the same reason: a tool
        // registered during this run's dispatch is declared to this run.
        self.refresh_tool_registry(None);
        let mut options = result.system_prompt_options;
        // A handler may edit `selectedTools`, or call `setActiveTools` which updates the live loadout. An
        // explicit edit wins; otherwise the live loadout is authoritative.
        let handler_edited_tools = options.selected_tools != before.selected_tools;
        if !handler_edited_tools {
            options.selected_tools = self.active_tool_names();
        }
        // A tool registered *during* this dispatch (a `session_start` or `before_agent_start` handler
        // calling `dpi.registerTool`) is in the refreshed registry but was not in the options the
        // handler was handed, so its snippet and guidelines are absent here and the `<tools>` block
        // would omit it while `toolsAdded` declares it - which is what the original never does.
        // Take the missing rows from the refreshed base, rebuild the sections, then re-apply the
        // sections the handler actually changed.
        let handler_sections: Vec<(String, Option<String>)> = {
            let mut changes: Vec<(String, Option<String>)> = Vec::new();
            for (name, value) in &options.sections {
                let original = before
                    .sections
                    .iter()
                    .find(|(section, _)| section == name)
                    .map(|(_, text)| text);
                if original != Some(value) {
                    changes.push((name.clone(), Some(value.clone())));
                }
            }
            for (name, _) in &before.sections {
                if !options.sections.iter().any(|(section, _)| section == name) {
                    changes.push((name.clone(), None));
                }
            }
            changes
        };
        let fresh = self.base_prompt_options();
        for (name, snippet) in &fresh.tool_snippets {
            if !options.tool_snippets.iter().any(|(tool, _)| tool == name) {
                options.tool_snippets.push((name.clone(), snippet.clone()));
            }
        }
        for (name, guidelines) in &fresh.tool_guidelines {
            if !options.tool_guidelines.iter().any(|(tool, _)| tool == name) {
                options
                    .tool_guidelines
                    .push((name.clone(), guidelines.clone()));
            }
        }
        options.sections = self
            .deps
            .prompt_builder
            .sections(&options, &self.resource_snapshot());
        for (name, value) in handler_sections {
            options.sections.retain(|(section, _)| section != &name);
            if let Some(value) = value {
                options.sections.push((name, value));
            }
        }
        if let Some(forced) = result.system_prompt {
            options.force_system_prompt = Some(forced);
        }

        let mut messages: Vec<AgentMessage> = Vec::new();
        match trigger {
            RunTrigger::Custom { message } => messages.push(message.to_agent_message()),
            RunTrigger::User { prompt, images } => {
                let (images, hints) = self.normalize_prompt_images(&images).await;
                let text = if hints.is_empty() {
                    prompt
                } else {
                    format!("{prompt}\n\n{}", hints.join("\n"))
                };
                messages.push(AgentMessage::user_with_images(
                    text,
                    &images,
                    self.deps.clock.now_epoch_ms(),
                ));
            }
        }

        // "Asides" queued for the next prompt travel with it, then the handler's message.
        let pending = self
            .shared
            .with(|state| std::mem::take(&mut state.queues.pending_next_turn));
        for message in pending {
            messages.push(message.to_agent_message());
        }
        if let Some(message) = result.message {
            let custom = CustomMessage {
                custom_type: message.custom_type,
                content: normalise_content(message.content),
                display: message.display,
                details: message.details,
                timestamp: JsNumber::new(self.deps.clock.now_epoch_ms().get()),
            };
            messages.push(custom.to_agent_message());
        }

        if let Some(patch) = self.prompt_patch(&options, &messages) {
            messages.insert(0, patch);
        }
        self.shared
            .with(|state| state.run_prompt_options = Some(options));
        Ok(messages)
    }

    /// The pre-prompt compaction check, `_prepareRun`'s `_checkCompaction(lastAssistant, false)`.
    ///
    /// `skip_aborted_check: false` is the difference from the post-run check: an aborted response is
    /// exactly what a pre-prompt check is looking for, because a cancelled turn may have filled the context
    /// without ever being judged.
    async fn check_compaction_before_prompt(&self, message: &dpi_ai_core::AssistantMessage) {
        let settings = self
            .deps
            .settings
            .compaction_settings(self.model().as_ref());
        let branch = self.deps.store.branch();
        let message_model = self.model_for_message(message);
        let selected = self.model();
        let projected = self.projected_entries();
        let entry_id = self.find_persisted_entry_id(message);
        let evidence = crate::core::agent_session::compaction::CompactionEvidence {
            message,
            message_model: message_model.as_ref(),
            selected_model: selected.as_ref(),
            projection: &projected,
            branch: &branch,
            message_entry_id: entry_id.as_deref(),
            recovery_attempted: self.shared.with(|state| state.overflow_recovery_attempted),
            settings,
            skip_aborted_check: false,
        };
        match crate::core::agent_session::compaction::plan(&evidence) {
            crate::core::agent_session::compaction::CompactionCase::None => {}
            _ => {
                self.run_auto_compaction(
                    crate::core::agent_session::config::CompactionReason::Threshold,
                    false,
                    &dpi_agent::CancelToken::new(),
                )
                .await;
            }
        }
    }

    /// The system-message patch for a changed prompt, `_preparePromptAndToolLoadout`.
    ///
    /// The loadout is applied first, so the patch's tool list is the one the request will carry. The patch is
    /// the *diff* against what the model last saw, which is why an unchanged prompt produces nothing: a
    /// system message that repeated the prompt would cost a round of tokens per turn.
    pub(crate) fn prompt_patch(
        &self,
        options: &PromptOptionsState,
        messages: &[AgentMessage],
    ) -> Option<AgentMessage> {
        let declared = {
            let mut registry = self
                .registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            registry.apply_loadout(&options.selected_tools, &self.filters)
        };
        let declared_names: Vec<String> =
            declared.iter().map(|tool| tool.name().to_owned()).collect();
        let mut options = options.clone();
        options.selected_tools = declared_names;
        options.hidden_tools = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hidden_declarations()
            .iter()
            .cloned()
            .collect();
        self.agent.set_tools(declared);
        let snapshot = self.resource_snapshot();
        let next = self.deps.prompt_builder.sections(&options, &snapshot);
        let llm: Vec<dpi_ai_core::Message> = crate::messages::convert_to_llm(messages);
        let current = dpi_ai_core::transcript::get_current_system_message(&llm)
            .and_then(|message| message.sections)
            .map(|sections| {
                sections
                    .iter()
                    .map(|(name, value)| (name.to_owned(), value.clone().unwrap_or_default()))
                    .collect::<Vec<(String, String)>>()
            })
            .unwrap_or_default();
        let diff = diff_sections(&current, &next);
        if diff.is_empty() {
            return None;
        }
        let mut sections = dpi_ai_core::OrderedMap::new();
        for (name, value) in diff {
            sections.insert(name, value);
        }
        Some(AgentMessage::system(dpi_ai_core::SystemMessage {
            role: dpi_ai_core::message::SystemRole::System,
            content: dpi_ai_core::message::SystemContent::Text(String::new()),
            sections: Some(sections),
            tools_added: None,
            tools_removed: None,
            timestamp: self.deps.clock.now_epoch_ms(),
            extra: dpi_ai_core::Extra::new(),
        }))
    }

    /// Emits `agent_settled` and runs the deferred actions, `_emitAgentSettled`.
    ///
    /// Boxed because a deferred prompt re-enters `prompt` -> `start_run` -> this function. The recursion is
    /// one level in practice (a handler settles, defers, and its replay does not defer again), but the type
    /// checker cannot know that, so the future is boxed rather than the replay dropped.
    fn emit_agent_settled(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(self.settle())
    }

    /// The body of [`SessionCore::emit_agent_settled`].
    async fn settle(&self) {
        if let Some(warmer) = &self.deps.cache_warmer {
            warmer.on_agent_settled();
        }
        self.shared.with(|state| {
            state.settling = true;
        });
        let aborted = self.shared.with(|state| state.abort_requested());
        self.shared.with(|state| state.go_idle());
        self.dispatch_extension(crate::extensions::ExtensionEvent::AgentSettled {})
            .await;
        self.publish(AgentSessionEvent::AgentSettled { aborted });
        self.shared.with(|state| state.settling = false);

        let deferred = self
            .shared
            .with(|state| std::mem::take(&mut state.deferred_settled));
        for action in deferred {
            match action {
                DeferredAction::Prompt { text, options } => {
                    // Boxed because the replay re-enters `prompt`, which reaches this function through
                    // `start_run`: the recursion is one level deep in practice (a handler settles, defers,
                    // and its replay does not defer again) but the type checker cannot know that. A failure
                    // is reported rather than propagated, since the deferred action has no caller left.
                    if let Err(error) = Box::pin(self.prompt(&text, options)).await {
                        self.deps
                            .extensions
                            .report_error(crate::extensions::ExtensionError::new(
                                "<runtime>",
                                "deferred_prompt",
                                error.to_string(),
                            ));
                    }
                }
                DeferredAction::CustomMessage {
                    message,
                    trigger_turn,
                    deliver_as,
                } => {
                    if let Err(error) = self
                        .send_custom_message(message, trigger_turn, deliver_as)
                        .await
                    {
                        self.deps
                            .extensions
                            .report_error(crate::extensions::ExtensionError::new(
                                "<runtime>",
                                "deferred_custom_message",
                                error.to_string(),
                            ));
                    }
                }
            }
        }
        self.resolve_idle_wait();
    }

    /// Reports a retry an abort interrupted, `_finishCancelledRetry`.
    fn finish_cancelled_retry_event(&self) {
        let attempt = self.shared.with(|state| {
            let attempt = state.retry_attempt;
            state.retry_attempt = 0;
            attempt
        });
        if attempt == 0 {
            return;
        }
        self.publish(AgentSessionEvent::AutoRetryEnd {
            success: false,
            attempt,
            final_error: Some(crate::core::agent_session::retry::cancelled_message().to_owned()),
        });
    }
}

/// The sections that changed between what the model saw and what the prompt now says.
///
/// A section present only in `next` is added; one present only in `current` is removed, which is expressed by
/// the original as a `null` value. A section whose text is unchanged is not repeated.
fn diff_sections(
    current: &[(String, String)],
    next: &[(String, String)],
) -> Vec<(String, Option<String>)> {
    let mut diff = Vec::new();
    for (name, value) in next {
        let previous = current.iter().find(|(existing, _)| existing == name);
        if previous.map(|(_, previous)| previous) != Some(value) {
            diff.push((name.clone(), Some(value.clone())));
        }
    }
    for (name, _) in current {
        if !next.iter().any(|(existing, _)| existing == name) {
            diff.push((name.clone(), None));
        }
    }
    diff
}

/// A handler's message content, with an absent body normalised to an empty block list.
///
/// An untyped extension can pass `null` or omit `content`. The original normalises at ingestion so an empty
/// array never reaches agent state or the transcript.
fn normalise_content(content: MessageContent) -> MessageContent {
    match content {
        MessageContent::Blocks(blocks) => MessageContent::Blocks(blocks),
        MessageContent::Text(text) => {
            if text.is_empty() {
                MessageContent::Blocks(Vec::new())
            } else {
                MessageContent::Text(text)
            }
        }
    }
}

/// The prompt options a run starts from, for a caller that wants the base set.
#[must_use]
pub fn default_options(core: &SessionCore) -> PromptOptionsState {
    core.base_prompt_options()
}
