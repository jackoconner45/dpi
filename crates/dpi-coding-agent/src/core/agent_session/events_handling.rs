// Agent events, reduced into persistence, session state and extension dispatch.
//
// The session subscribes to every agent event for three reasons, and the original's `_handleAgentEvent` is
// exactly that list:
//
//   1. **Persistence.** `message_end` is the only point where a finalized message exists, and it is where the
//      transcript is appended. Persisting anywhere else would either duplicate a message (a delta) or miss
//      one (an aborted response still has a final message).
//   2. **Bookkeeping.** A delivered user message leaves its queue; a successful assistant message resets the
//      retry counter and the overflow-recovery flag; `turn_end` flushes the context-only messages.
//   3. **Extension dispatch**, which happens before the public listeners so a handler sees an event before a
//      renderer does, and a renderer sees the handler's replacement rather than the original.
//
// ## The replacement rule
//
// `message_end` may return a replacement message, and the replacement has to reach the agent's stored object,
// the persisted entry and every later event. The original mutates the target object in place
// (`_replaceMessageInPlace`). Rust cannot, so the persisted entry is the copy that matters: the agent's
// transcript holds the original, and the store holds the replacement, which is what a projection reads back.
// That is the one place this port's transcript and the store's can differ, so it is stated here and the
// replacement is what `refresh_finalized_context` installs.

use std::sync::Arc;

use dpi_agent::{AgentEvent, AgentMessage};
use dpi_ai_core::AssistantMessage;

use crate::core::agent_session::agent_session::SessionCore;
use crate::core::agent_session::checkpoints::BoundaryKind;
use crate::core::agent_session::state::QueueKind;
use crate::extensions::ExtensionEvent;
use crate::messages::{CodingAgentRole, convert_to_llm};

impl SessionCore {
    /// Subscribes to the agent's events, `this.agent.subscribe(this._handleAgentEvent)`.
    ///
    /// The subscription is installed once, at construction, and never replaced: the original's callbacks
    /// read the current extension runner at execution time, and so do these (through the session's
    /// deps). The listener holds the core weakly, because the core holds the agent that holds the
    /// listener, and a strong reference would never be dropped.
    ///
    /// The listener returns a future, so the agent awaits it in listener order: every event is fully
    /// persisted and dispatched before the next one is reduced. That is what makes a `message_end` visible
    /// to the `turn_end` that follows it.
    pub(crate) fn subscribe_to_agent(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let subscription = self.agent.subscribe(move |event, _signal| {
            let weak = weak.clone();
            async move {
                if let Some(core) = weak.upgrade() {
                    core.handle_agent_event(&event).await;
                }
            }
        });
        *self
            .agent_subscription
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(subscription);
    }

    /// Reduces one agent event, `_handleAgentEvent`.
    ///
    /// Called from the session's agent subscription, so it must not block: every await here is either a store
    /// append (synchronous in practice) or an extension dispatch, which the original also awaits before a
    /// listener runs.
    pub(crate) async fn handle_agent_event(&self, event: &AgentEvent) {
        // An abort requested while the run was starting stops it here: `agent_start` arrives before the
        // first request.
        if matches!(event, AgentEvent::AgentStart)
            && self.shared.with(|state| state.abort_requested())
        {
            self.agent.abort();
        }

        if let AgentEvent::MessageStart { message } = event {
            self.track_delivered_message(message);
        }

        // Extensions first, then the public listeners, so a renderer sees a handler's replacement.
        self.emit_extension_event(event).await;
        // `agent_end` is published once, as the session's own event: the original replaces the loop's member
        // rather than emitting both, because a mode that saw two would finish a transcript twice.
        match event {
            AgentEvent::AgentEnd { messages } => {
                let will_retry = self.will_retry_after_end(messages);
                self.publish(
                    crate::core::agent_session::events::AgentSessionEvent::AgentEnd(
                        crate::core::agent_session::events::AgentEndEvent {
                            messages: messages.clone(),
                            will_retry,
                        },
                    ),
                );
            }
            other => self.publish(
                crate::core::agent_session::events::AgentSessionEvent::Agent {
                    event: other.clone(),
                    parent_tool_call_id: None,
                },
            ),
        }

        match event {
            AgentEvent::MessageEnd { message } => self.persist_message_end(message).await,
            AgentEvent::TurnEnd { .. } => self.flush_pending_custom_messages(),
            _ => {}
        }
    }

    /// Removes a delivered user message from its queue, `_handleAgentEvent`'s queue bookkeeping.
    fn track_delivered_message(&self, message: &AgentMessage) {
        if message.role() != "user" {
            return;
        }
        self.shared
            .with(|state| state.overflow_recovery_attempted = false);
        let text = match message.as_message() {
            Some(dpi_ai_core::Message::User(user)) => match &user.content {
                dpi_ai_core::message::UserContent::Text(text) => text.clone(),
                dpi_ai_core::message::UserContent::Blocks(blocks) => blocks
                    .iter()
                    .filter_map(|block| match block {
                        dpi_ai_core::content::UserContentBlock::Text(text) => {
                            Some(text.text.as_str())
                        }
                        dpi_ai_core::content::UserContentBlock::Image(_) => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            },
            _ => String::new(),
        };
        let delivered = self.shared.with(|state| state.queues.take_delivered(&text));
        if let Some(kind) = delivered {
            let _: QueueKind = kind;
            self.publish_queue();
        }
    }

    /// Persists a finalized message, `_handleAgentEvent`'s `message_end` branch.
    ///
    /// A `custom` message becomes a custom-message entry; the four LLM roles become message entries. The three
    /// remaining custom roles (a bash execution, a branch summary, a compaction summary) are persisted where
    /// they are created, so nothing is appended for them here.
    async fn persist_message_end(&self, message: &AgentMessage) {
        let replacement = if self.deps.extensions.has_handlers("message_end") {
            let host = self.extension_host();
            self.deps.extensions.emit_message_end(message, &host).await
        } else {
            None
        };
        let message = replacement.unwrap_or_else(|| message.clone());

        let entry_id = match message.as_custom() {
            Some(custom) => {
                custom_entry_from(custom).map(|(custom_type, content, display, details)| {
                    self.deps
                        .store
                        .append_custom_message(&custom_type, content, display, details)
                })
            }
            None => match message.role() {
                "system" | "user" | "assistant" | "toolResult" => {
                    Some(self.deps.store.append_message(message.clone()))
                }
                _ => None,
            },
        };

        if let Some(entry_id) = &entry_id {
            // No `entry_appended` here: a message's arrival is already announced by its own `message_start`
            // and `message_end`, and the original publishes `entry_appended` only for entries that arrive
            // outside a message's lifecycle (a cache warmer's entry, a boundary draft, an injected message).
            self.record_entry_id(&message, entry_id);
        }

        let Some(assistant) = message.as_assistant() else {
            return;
        };
        let successful = assistant.stop_reason != dpi_ai_core::StopReason::Error;
        self.shared.with(|state| {
            state.last_assistant = Some(assistant.clone());
            if assistant.stop_reason != dpi_ai_core::StopReason::Error
                && assistant.stop_reason != dpi_ai_core::StopReason::Length
            {
                state.overflow_recovery_attempted = false;
            }
        });
        if successful {
            let attempt = self.shared.with(|state| state.retry_attempt);
            if attempt > 0 {
                self.publish(
                    crate::core::agent_session::events::AgentSessionEvent::AutoRetryEnd {
                        success: true,
                        attempt,
                        final_error: None,
                    },
                );
                self.shared.with(|state| state.retry_attempt = 0);
            }
        }
    }

    /// Dispatches the extension event an agent event corresponds to, `_emitExtensionEvent`.
    pub(crate) async fn emit_extension_event(&self, event: &AgentEvent) {
        match event {
            AgentEvent::AgentStart => {
                self.shared.with(|state| state.turn_index = 0);
                let pending = self
                    .shared
                    .with(|state| std::mem::take(&mut state.pending_extension_events));
                for queued in pending {
                    self.dispatch_extension(queued).await;
                }
                self.dispatch_extension(ExtensionEvent::AgentStart).await;
            }
            AgentEvent::AgentEnd { messages } => {
                let outcome = self.shared.with(|state| state.last_outcome);
                // `agent_end` reaches a handler with the run's messages and its outcome, which is what
                // dpi's `AgentEndEvent` carries and what an extension inspecting the finished
                // transcript reads.
                self.dispatch_extension(ExtensionEvent::AgentEnd {
                    outcome,
                    messages: messages.clone(),
                })
                .await;
            }
            AgentEvent::TurnStart => {
                self.dispatch_extension(ExtensionEvent::TurnStart).await;
            }
            AgentEvent::TurnEnd { message, .. } => {
                // `turn_end` is delivered once, by the boundary dispatch in the `finish_turn` hook -
                // the only place a handler's "continue" can still change what the loop does. This arm
                // used to dispatch it a second time as a plain event, so every `turn_end` handler ran
                // twice per turn while the original runs it once.
                let _ = message;
                self.shared.with(|state| state.turn_index += 1);
            }
            AgentEvent::MessageStart { .. } => {
                self.dispatch_extension(ExtensionEvent::MessageStart).await;
            }
            AgentEvent::MessageUpdate { .. } => {
                self.dispatch_extension(ExtensionEvent::MessageUpdate).await;
            }
            AgentEvent::MessageEnd { message } => {
                // The replacement is applied by `emit_message_end`; this dispatch is the observation,
                // and it carries the message because a scripted handler reads it.
                self.dispatch_extension(ExtensionEvent::MessageEnd {
                    message: message.clone(),
                })
                .await;
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                ..
            } => {
                self.dispatch_extension(ExtensionEvent::ToolExecutionStart {
                    tool_name: tool_name.clone(),
                    tool_call_id: tool_call_id.clone(),
                })
                .await;
            }
            AgentEvent::ToolExecutionUpdate {
                tool_call_id,
                tool_name,
                ..
            } => {
                self.dispatch_extension(ExtensionEvent::ToolExecutionUpdate {
                    tool_name: tool_name.clone(),
                    tool_call_id: tool_call_id.clone(),
                })
                .await;
            }
            AgentEvent::ToolExecutionEnd {
                tool_call_id,
                tool_name,
                is_error,
                ..
            } => {
                self.dispatch_extension(ExtensionEvent::ToolExecutionEnd {
                    tool_name: tool_name.clone(),
                    tool_call_id: tool_call_id.clone(),
                    is_error: *is_error,
                })
                .await;
            }
        }
    }

    /// Dispatches the `turn_end` boundary, returning the handler's "continue" as a turn decision.
    pub(crate) async fn dispatch_turn_end_boundary(
        &self,
        turn: &dpi_agent::AgentTurnContext,
    ) -> Option<dpi_agent::TurnDecision> {
        if !self.deps.extensions.has_handlers("turn_end") {
            return None;
        }
        let message = &turn.message;
        let message_entry_id = match self.find_persisted_entry_id(message) {
            Some(id) => id,
            None => {
                self.deps
                    .extensions
                    .report_error(crate::extensions::ExtensionError::new(
                        "<boundary>",
                        "turn_end",
                        "turn_end could not resolve the persisted assistant entry ID",
                    ));
                return None;
            }
        };
        let tool_result_ids: Vec<String> = turn
            .tool_results
            .iter()
            .filter_map(|result| self.find_entry_id_of(&AgentMessage::tool_result(result.clone())))
            .collect();
        let host = self.extension_host();
        let preview =
            |drafts: &[crate::core::agent_session::extensions::SessionBoundaryDraft]| {
                self.boundary_preview(drafts, BoundaryKind::TurnEnd)
            };
        let result = self
            .deps
            .extensions
            .emit_boundary(&ExtensionEvent::TurnEnd, &host, &preview)
            .await;
        let _ = (message_entry_id, tool_result_ids);
        self.commit_boundary_drafts(&result.entries);
        if result.continue_run
            && !self
                .boundary_preview(&[], BoundaryKind::TurnEnd)
                .can_continue
        {
            self.report_invalid_boundary_continuation(BoundaryKind::TurnEnd);
            return None;
        }
        result
            .continue_run
            .then_some(dpi_agent::TurnDecision::Continue)
    }

    /// Whether an `agent_end` will be followed by a retry, `_willRetryAfterAgentEnd`.
    fn will_retry_after_end(&self, messages: &[AgentMessage]) -> bool {
        let settings = self.deps.settings.retry_settings();
        let attempt = self.shared.with(|state| state.retry_attempt);
        let aborted = self.shared.with(|state| state.abort_requested());
        let last_assistant = messages
            .iter()
            .rev()
            .find_map(|message| message.as_assistant());
        let message_model = last_assistant.and_then(|message| self.model_for_message(message));
        let selected = self.model();
        crate::core::agent_session::retry::will_retry_after_end(
            settings,
            attempt,
            aborted,
            messages,
            message_model.as_ref(),
            selected.as_ref(),
        )
    }

    /// Builds a preview of the context a set of drafts would produce, `_buildBoundaryContext`.
    ///
    /// The preview is applied to a fork when the store supports one, so a compaction or a context edit in the
    /// drafts is reflected; otherwise the live projection answers, and the difference is a `can_continue` that
    /// ignores the drafts. That case is reported: a handler that appends a compaction draft and asks to
    /// continue would get an answer computed without it.
    pub(crate) fn boundary_preview(
        &self,
        drafts: &[crate::core::agent_session::extensions::SessionBoundaryDraft],
        boundary: BoundaryKind,
    ) -> crate::core::agent_session::extensions::BoundaryContextPreview {
        let projection = match (drafts.is_empty(), self.deps.store.fork_for_preview()) {
            (true, _) => self.deps.store.projection(),
            (false, Some(fork)) => {
                for draft in drafts {
                    crate::core::agent_session::checkpoints::apply_draft(fork.as_ref(), draft);
                }
                fork.projection()
            }
            (false, None) => {
                self.deps.extensions.report_error(crate::extensions::ExtensionError::new(
                    "<boundary>",
                    boundary.as_str(),
                    "the transcript store cannot fork, so a boundary preview ignores its drafts",
                ));
                self.deps.store.projection()
            }
        };
        let pending_messages = self
            .shared
            .with(|state| state.queues.pending_custom.clone())
            .into_iter()
            .map(|message| message.to_agent_message())
            .collect::<Vec<_>>();
        let mut pending = self.agent.peek_queued_messages();
        pending.extend(pending_messages);
        let pending_custom = self
            .shared
            .with(|state| !state.queues.pending_custom.is_empty());
        let inputs = crate::core::agent_session::checkpoints::PreviewInputs {
            boundary,
            queued: self.agent.has_queued_messages(),
            pending_messages: pending,
            pending_custom,
        };
        crate::core::agent_session::checkpoints::build_preview(&projection, &inputs)
    }

    /// Installs the store's projection as the agent's transcript, `_refreshFinalizedContext`.
    pub(crate) fn refresh_finalized_context(&self) {
        let projection = self.deps.store.projection();
        let ids: Vec<Option<String>> = projection
            .entries
            .iter()
            .flat_map(|entry| {
                std::iter::repeat_n(Some(entry.source_entry_id.clone()), entry.messages.len())
            })
            .collect();
        self.agent.set_messages(projection.messages);
        self.shared.with(|state| state.entry_ids = ids);
    }

    /// The entry ids of the agent's current transcript.
    pub(crate) fn entry_ids(&self) -> Vec<Option<String>> {
        self.shared.with(|state| state.entry_ids.clone())
    }

    /// Records `message`'s entry id at its transcript position.
    fn record_entry_id(&self, message: &AgentMessage, entry_id: &str) {
        let messages = self.agent.messages();
        let Some(index) = messages.iter().rposition(|candidate| candidate == message) else {
            return;
        };
        self.shared.with(|state| {
            if state.entry_ids.len() <= index {
                state.entry_ids.resize(index + 1, None);
            }
            state.entry_ids[index] = Some(entry_id.to_owned());
        });
    }

    /// The persisted entry id of any transcript entry, by equality against the branch.
    fn find_entry_id_of(&self, target: &AgentMessage) -> Option<String> {
        self.deps
            .store
            .branch()
            .into_iter()
            .rev()
            .find_map(|entry| match entry {
                crate::core::agent_session::seams::SessionEntry::Message { id, message }
                    if message == *target =>
                {
                    Some(id)
                }
                _ => None,
            })
    }

    /// The persisted entry id of a message, `_findPersistedMessageEntryId`.
    ///
    /// Three answers, in the original's order: the recorded id; a branch entry holding the same message; and
    /// the projection's entry for the message's transcript position.
    pub(crate) fn find_persisted_entry_id(&self, message: &AssistantMessage) -> Option<String> {
        let target = AgentMessage::assistant(message.clone());
        let messages = self.agent.messages();
        let position = messages
            .iter()
            .position(|candidate| matches!(candidate, AgentMessage::Llm(dpi_ai_core::Message::Assistant(inner)) if inner.timestamp == message.timestamp && inner.content == message.content));
        if let Some(position) = position {
            if let Some(Some(id)) = self.entry_ids().get(position) {
                return Some(id.clone());
            }
        }
        for entry in self.deps.store.branch().into_iter().rev() {
            if let crate::core::agent_session::seams::SessionEntry::Message { id, message } = entry
            {
                if message == target {
                    return Some(id);
                }
            }
        }
        let position = position?;
        let projection = self.deps.store.projection();
        let mut walked = 0usize;
        for entry in &projection.entries {
            if position < walked + entry.messages.len() {
                return Some(entry.source_entry_id.clone());
            }
            walked += entry.messages.len();
        }
        None
    }

    /// The `finish_turn` hook body: dispatches `turn_end` and answers the loop's decision.
    pub(crate) async fn finish_turn(
        &self,
        turn: &dpi_agent::AgentTurnContext,
        signal: &dpi_agent::CancelToken,
    ) -> Option<dpi_agent::TurnDecision> {
        // `turns::finish_turn` is the hook itself: it records the outcome and dispatches the boundary,
        // whose reply is the decision. This used to dispatch the boundary a second time afterwards, so
        // every `turn_end` handler ran twice per turn.
        crate::core::agent_session::turns::finish_turn(self, turn, signal).await
    }

    /// The `transform_context` hook: hides undeclarable tools and projects a forced prompt.
    pub(crate) async fn transform_context(
        &self,
        messages: Vec<AgentMessage>,
        _signal: &dpi_agent::CancelToken,
    ) -> Vec<AgentMessage> {
        let hidden: Vec<String> = self
            .registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hidden_declarations()
            .iter()
            .cloned()
            .collect();
        let forced = self
            .shared
            .with(|state| state.run_prompt_options.clone())
            .and_then(|options| options.force_system_prompt);
        let filtered: Vec<AgentMessage> = if hidden.is_empty() {
            messages
        } else {
            messages
                .into_iter()
                .map(|message| hide_declarations(message, &hidden))
                .collect()
        };
        let Some(forced) = forced else {
            return filtered;
        };
        // The forced prompt leads and every other system message is dropped, so the request opens with
        // exactly the text a handler asked for. Runs after the `context` handlers, which is why it is the
        // last thing `transform_context` does.
        let llm: Vec<dpi_ai_core::Message> = convert_to_llm(&filtered);
        let current = dpi_ai_core::transcript::get_current_system_message(&llm);
        let head = dpi_ai_core::SystemMessage {
            role: dpi_ai_core::message::SystemRole::System,
            content: dpi_ai_core::message::SystemContent::Text(forced),
            sections: None,
            tools_added: current
                .as_ref()
                .and_then(|message| message.tools_added.clone()),
            tools_removed: None,
            timestamp: current.as_ref().map_or_else(
                || self.deps.clock.now_epoch_ms(),
                |message| message.timestamp,
            ),
            extra: dpi_ai_core::Extra::new(),
        };
        let mut out: Vec<AgentMessage> = vec![AgentMessage::system(head)];
        out.extend(
            filtered
                .into_iter()
                .filter(|message| message.role() != "system"),
        );
        out
    }

    /// The `before_tool_call` hook: dispatches `tool_call` and blocks the call when a handler vetoes.
    pub(crate) async fn before_tool_call(
        &self,
        context: &dpi_agent::tool_hooks::BeforeToolCallContext,
        parent_tool_call_id: Option<&str>,
    ) -> Option<dpi_agent::tool_hooks::BeforeToolCallResult> {
        if !self.deps.extensions.has_handlers("tool_call") {
            return None;
        }
        let _ = parent_tool_call_id;
        let input = context
            .args
            .lock()
            .map(|args| args.clone())
            .unwrap_or(dpi_ai_core::JsonValue::Null);
        let event = ExtensionEvent::ToolCall {
            tool_name: context.tool_call.name.clone(),
            input,
            tool_call_id: context.tool_call.id.clone(),
        };
        let host = self.extension_host();
        let replies = self.deps.extensions.emit(&event, &host).await;
        let reply = match replies {
            Ok(replies) => crate::core::agent_session::replies::last_reply(replies),
            Err(errors) => {
                for error in errors {
                    self.deps.extensions.report_error(error);
                }
                crate::extensions::ExtensionReply::None
            }
        };
        match reply {
            crate::extensions::ExtensionReply::Block(veto) => {
                Some(dpi_agent::tool_hooks::BeforeToolCallResult {
                    block: Some(true),
                    reason: veto.reason,
                    terminate: veto.end_turn.then_some(true),
                })
            }
            // dpi hands the handler the caller's own arguments object, so a handler's in-place mutation
            // *is* the caller's mutation; `BeforeToolCallResult` has no arguments member to carry it
            // instead. Across the extension boundary the edit arrives as a value, so it is written back
            // into the caller's arguments, which is the same outcome by the only route left.
            crate::extensions::ExtensionReply::ToolCallInput(input) => {
                if let Ok(mut args) = context.args.lock() {
                    *args = input;
                }
                None
            }
            _ => None,
        }
    }

    /// The `after_tool_call` hook: dispatches `tool_result` and answers a replacement.
    pub(crate) async fn after_tool_call(
        &self,
        context: &dpi_agent::tool_hooks::AfterToolCallContext,
        parent_tool_call_id: Option<&str>,
    ) -> Option<dpi_agent::tool_hooks::AfterToolCallResult> {
        if !self.deps.extensions.has_handlers("tool_result") {
            return None;
        }
        let _ = parent_tool_call_id;
        // `emit_tool_result` threads the event through the handlers and merges their partial edits,
        // so a handler that only redacts `content` keeps the tool's own details and usage.
        let host = self.extension_host();
        self.deps
            .extensions
            .emit_tool_result(
                &crate::extensions::ToolResultFields {
                    tool_name: &context.tool_call.name,
                    tool_call_id: &context.tool_call.id,
                    parent_tool_call_id,
                    input: &dpi_ai_core::JsonValue::Object(context.tool_call.arguments.clone()),
                    content: &context.result.content,
                    structured_content: context.result.structured_content.as_ref(),
                    is_error: context.is_error,
                    usage: context.result.usage.as_ref(),
                    details: context.result.details.as_ref(),
                },
                &host,
            )
            .await
            .map(|edit| dpi_agent::tool_hooks::AfterToolCallResult {
                content: edit.content,
                details: edit.details,
                structured_content: edit.structured_content,
                is_error: edit.is_error,
                usage: edit.usage,
                terminate: None,
            })
    }
}

/// A custom message's store entry parts, when its payload is one this package wrote.
fn custom_entry_from(
    custom: &dpi_agent::CustomAgentMessage,
) -> Option<(
    String,
    crate::messages::MessageContent,
    bool,
    Option<dpi_ai_core::JsonValue>,
)> {
    let data = &custom.data;
    let custom_type = data.get("customType")?.as_str()?.to_owned();
    let content = match data.get("content")? {
        dpi_ai_core::JsonValue::String(text) => crate::messages::MessageContent::Text(text.clone()),
        other => {
            let mut blocks = Vec::new();
            for block in other.as_array()? {
                match block.get("type")?.as_str()? {
                    "text" => blocks.push(dpi_ai_core::content::UserContentBlock::Text(
                        dpi_ai_core::TextContent::new(block.get("text")?.as_str()?.to_owned()),
                    )),
                    "image" => blocks.push(dpi_ai_core::content::UserContentBlock::Image(
                        dpi_ai_core::ImageContent::new(
                            block.get("data")?.as_str()?.to_owned(),
                            block.get("mimeType")?.as_str()?.to_owned(),
                        ),
                    )),
                    _ => return None,
                }
            }
            crate::messages::MessageContent::Blocks(blocks)
        }
    };
    let display = data
        .get("display")
        .and_then(dpi_ai_core::JsonValue::as_bool)
        .unwrap_or(false);
    let details = data
        .get("details")
        .filter(|value| !value.is_null())
        .cloned();
    Some((custom_type, content, display, details))
}

/// Whether a role is one this package's transcript carries, for a diagnostic.
#[must_use]
pub fn is_coding_agent_role(role: &str) -> bool {
    [
        CodingAgentRole::BashExecution.as_str(),
        CodingAgentRole::Custom.as_str(),
        CodingAgentRole::BranchSummary.as_str(),
        CodingAgentRole::CompactionSummary.as_str(),
    ]
    .contains(&role)
}

/// Filters hidden tool declarations out of one system message.
///
/// A declaration a `prepareLoadout` hook hid is removed from both lists, which is what keeps the projected
/// declarations consistent across requests: the whole transcript is filtered with the current set, so the
/// model never sees a declaration the loadout would not have sent.
fn hide_declarations(message: AgentMessage, hidden: &[String]) -> AgentMessage {
    let Some(system) = message.as_system() else {
        return message;
    };
    if system.tools_added.is_none() && system.tools_removed.is_none() {
        return message;
    }
    let mut system = system.clone();
    if let Some(added) = &system.tools_added {
        let kept: Vec<dpi_ai_core::Tool> = added
            .iter()
            .filter(|tool| !hidden.iter().any(|name| name == &tool.name))
            .cloned()
            .collect();
        system.tools_added = (!kept.is_empty()).then_some(kept);
    }
    if let Some(removed) = &system.tools_removed {
        let kept: Vec<dpi_ai_core::ToolReference> = removed
            .iter()
            .filter(|tool| !hidden.iter().any(|name| name == &tool.name))
            .cloned()
            .collect();
        system.tools_removed = (!kept.is_empty()).then_some(kept);
    }
    AgentMessage::system(system)
}
