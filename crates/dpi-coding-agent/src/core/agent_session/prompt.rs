// Prompt intake: how text, images and custom messages become a run, and what happens when they arrive
// mid-run.
//
// The original's `prompt()` is 35 lines that hide four gates, and each one exists because of a real bug:
//
//   1. **While `agent_settled` is being emitted**, a prompt cannot start a run (the run is finishing), so it
//      is deferred and replayed once settling completes. Without that, a `agent_settled` handler's prompt
//      would race the settlement.
//   2. **An extension command** runs immediately, even mid-run, because a command manages its own model
//      interaction. It is dispatched before anything else, so `/foo` never becomes prompt text.
//   3. **While a compaction is in progress** a prompt is *refused*, not queued: the compaction is rewriting
//      the context the prompt would be appended to.
//   4. **While a run is in flight** a prompt is queued, and `streaming_behavior` is required: `steer` is
//      delivered after the current turn's tool calls, `followUp` only once the agent would stop. A caller
//      that named neither gets an error rather than a guess, because the two are not interchangeable.
//
// ## Why the preflight counter exists
//
// `_promptPreflightCount` is incremented around everything between the input hooks and the run's start.
// Tree navigation refuses while it is non-zero, because a prompt whose context is not yet reserved could
// otherwise start after navigation moved the leaf - and then the prompt would answer a message the user
// just navigated away from. `start_run` marks the run active synchronously, so there is no gap between the
// decrement and the run.
//
// ## Images
//
// A prompt's images are normalized *after* `before_agent_start` and after the model is known, because the
// resize profile comes from the model's input limits. A queued message's images are normalized when the
// message is delivered, for the same reason: the model may have changed while it waited.

use dpi_agent::AgentMessage;
use dpi_ai_core::{ImageContent, JsNumber, ModelThinkingLevel};
use dpi_tui::base64::base64_decode;

use crate::core::agent_session::SessionError;
use crate::core::agent_session::agent_session::SessionCore;
use crate::core::agent_session::config::{
    InputSource, PromptDisposition, PromptOptions, QueuedInputDisposition, RunTrigger,
    StreamingBehavior,
};
use crate::core::agent_session::events::AgentSessionEvent;
use crate::core::agent_session::extensions::InputDecision;
use crate::core::agent_session::seams::expand_prompt_template;
use crate::core::agent_session::state::Delivery;
use crate::messages::{BashExecutionMessage, CustomMessage};
use crate::utils::image_process::{ProcessImageOptions, ProcessImageResult, process_image};
use crate::utils::image_resize_core::ImageResizeOptions;

impl SessionCore {
    /// Sends a prompt, queueing or dispatching it as the four gates decide, `prompt()`.
    ///
    /// # Errors
    ///
    /// [`SessionError::Compacting`], [`SessionError::StreamingWithoutBehavior`],
    /// [`SessionError::NoModelSelected`] and [`SessionError::NoAuth`].
    pub async fn prompt(&self, text: &str, options: PromptOptions) -> Result<(), SessionError> {
        if self.shared.with(|state| state.settling) {
            self.shared.with(|state| {
                state.deferred_settled.push(
                    crate::core::agent_session::state::DeferredAction::Prompt {
                        text: text.to_owned(),
                        options,
                    },
                )
            });
            return Ok(());
        }
        if options.expands()
            && text.starts_with('/')
            && self
                .try_execute_extension_command(text)
                .await
                .map_err(|message| SessionError::CompactionFailed { message })?
        {
            if let Some(preflight) = &options.preflight {
                preflight(PromptDisposition::Handled);
            }
            return Ok(());
        }
        if self.is_compacting_manual() {
            return Err(SessionError::Compacting);
        }

        self.shared.with(|state| state.prompt_preflight += 1);
        let trigger = self.prepare_prompt(text, &options).await;
        self.shared.with(|state| state.prompt_preflight -= 1);
        let trigger = match trigger? {
            Some(trigger) => trigger,
            None => return Ok(()),
        };
        let preflight = options.preflight.clone();
        self.start_run(trigger, preflight.as_deref()).await;
        Ok(())
    }

    /// Whether a manual compaction is running, which refuses a prompt.
    fn is_compacting_manual(&self) -> bool {
        self.shared.with(|state| {
            state.maintenance.manual.is_some() || state.maintenance.branch_summary.is_some()
        })
    }

    /// Runs the input hooks, expands templates, queues while streaming and checks the model, `_preparePrompt`.
    ///
    /// Returns the run's trigger, or `None` when the prompt was handled or queued.
    async fn prepare_prompt(
        &self,
        text: &str,
        options: &PromptOptions,
    ) -> Result<Option<RunTrigger>, SessionError> {
        let source = options.source.unwrap_or(InputSource::Interactive);
        let behavior = if self.is_streaming() {
            options.streaming_behavior
        } else {
            None
        };
        let Some((mut text, images)) = self
            .run_input_handlers(text, &options.images, source, behavior)
            .await
        else {
            if let Some(preflight) = &options.preflight {
                preflight(PromptDisposition::Handled);
            }
            return Ok(None);
        };

        if options.expands() {
            text = self.expand_skill_command(&text).await;
            text = expand_prompt_template(&text, &self.deps.resources.prompt_templates());
        }

        if self.is_streaming() {
            let Some(behavior) = options.streaming_behavior else {
                return Err(SessionError::StreamingWithoutBehavior);
            };
            match behavior {
                StreamingBehavior::FollowUp => self.queue_follow_up(&text, &images),
                StreamingBehavior::Steer => self.queue_steer(&text, &images),
            }
            if let Some(preflight) = &options.preflight {
                preflight(PromptDisposition::Queued);
            }
            return Ok(None);
        }

        let model = self.model().ok_or(SessionError::NoModelSelected)?;
        let has_auth = self
            .deps
            .models
            .has_configured_auth(model.provider.as_str())
            || self.deps.models.check_auth(model.provider.as_str()).await;
        if !has_auth {
            let provider = model.provider.to_string();
            let message = if self.deps.models.is_using_oauth(model.provider.as_str()) {
                format!(
                    "Authentication failed for \"{provider}\". Credentials may have expired or network is unavailable. Run '/login {provider}' to re-authenticate."
                )
            } else {
                format!("No API key found for {provider}. Run '/login {provider}' to authenticate.")
            };
            return Err(SessionError::NoAuth { provider, message });
        }

        Ok(Some(RunTrigger::User {
            prompt: text,
            images,
        }))
    }

    /// Runs the `input` handlers, `_runInputHandlers`.
    ///
    /// A handler may consume the text or transform it; a transform's images replace the originals only when
    /// it supplied any, which is what makes a text-only rewrite leave the images alone.
    pub(crate) async fn run_input_handlers(
        &self,
        text: &str,
        images: &[ImageContent],
        source: InputSource,
        behavior: Option<StreamingBehavior>,
    ) -> Option<(String, Vec<ImageContent>)> {
        if !self.deps.extensions.has_handlers("input") {
            return Some((text.to_owned(), images.to_vec()));
        }
        let host = self.extension_host();
        let decision = self
            .deps
            .extensions
            .emit_input(
                text,
                images,
                source.as_str(),
                behavior.map(StreamingBehavior::as_str),
                &host,
            )
            .await;
        match decision {
            InputDecision::Handled => None,
            InputDecision::Continue => Some((text.to_owned(), images.to_vec())),
            InputDecision::Transform {
                text: replaced,
                images: replaced_images,
            } => Some((replaced, replaced_images.unwrap_or_else(|| images.to_vec()))),
        }
    }

    /// Expands a `/skill:name args` command to its full body, `_expandSkillCommand`.
    ///
    /// An unknown skill passes through unchanged, and a read failure reports an extension error and also
    /// passes through: a missing skill file must not swallow the user's prompt.
    pub(crate) async fn expand_skill_command(&self, text: &str) -> String {
        let Some(rest) = text.strip_prefix("/skill:") else {
            return text.to_owned();
        };
        let (name, args) = match rest.split_once(' ') {
            Some((name, args)) => (name, args.trim()),
            None => (rest, ""),
        };
        let Some(skill) = self
            .deps
            .resources
            .skills()
            .into_iter()
            .find(|skill| skill.name == name)
        else {
            return text.to_owned();
        };
        match std::fs::read_to_string(&skill.file_path) {
            Ok(body) => crate::core::agent_session::skill::build_skill_block(
                &skill.name,
                &skill.file_path,
                &skill.base_dir,
                &body,
                args,
            ),
            Err(error) => {
                self.deps
                    .extensions
                    .report_error(crate::extensions::ExtensionError::new(
                        skill.file_path.clone(),
                        "skill_expansion",
                        error.to_string(),
                    ));
                text.to_owned()
            }
        }
    }

    /// Queues a steering message, `_queueSteer`.
    pub(crate) fn queue_steer(&self, text: &str, images: &[ImageContent]) {
        self.shared
            .with(|state| state.queues.steering.push(text.to_owned()));
        self.publish_queue();
        self.agent
            .steer(user_message(text, images, self.deps.clock.now_epoch_ms()));
    }

    /// Queues a follow-up message, `_queueFollowUp`.
    pub(crate) fn queue_follow_up(&self, text: &str, images: &[ImageContent]) {
        self.shared
            .with(|state| state.queues.follow_up.push(text.to_owned()));
        self.publish_queue();
        self.agent
            .follow_up(user_message(text, images, self.deps.clock.now_epoch_ms()));
    }

    /// Queues a steering or follow-up message from an extension, `steer` and `followUp`.
    ///
    /// # Errors
    ///
    /// [`SessionError::CannotQueueCommand`] when the text is an extension command: a command has its own
    /// lifecycle and cannot be replayed from a queue.
    pub async fn steer(
        &self,
        text: &str,
        images: &[ImageContent],
        source: InputSource,
    ) -> Result<QueuedInputDisposition, SessionError> {
        self.queue_user_input(text, images, Delivery::Steer, source)
            .await
    }

    /// Queues a follow-up message from an extension.
    ///
    /// # Errors
    ///
    /// [`SessionError::CannotQueueCommand`] as [`SessionCore::steer`].
    pub async fn follow_up(
        &self,
        text: &str,
        images: &[ImageContent],
        source: InputSource,
    ) -> Result<QueuedInputDisposition, SessionError> {
        self.queue_user_input(text, images, Delivery::FollowUp, source)
            .await
    }

    /// Runs the input hooks and queues, `_queueUserInput`.
    async fn queue_user_input(
        &self,
        text: &str,
        images: &[ImageContent],
        delivery: Delivery,
        source: InputSource,
    ) -> Result<QueuedInputDisposition, SessionError> {
        if text.starts_with('/') {
            self.throw_if_extension_command(text)?;
        }
        let behavior = if self.is_streaming() {
            delivery.streaming_behavior()
        } else {
            None
        };
        let Some((text, images)) = self
            .run_input_handlers(text, images, source, behavior)
            .await
        else {
            return Ok(QueuedInputDisposition::Handled);
        };
        let text = self.expand_skill_command(&text).await;
        let text = expand_prompt_template(&text, &self.deps.resources.prompt_templates());
        match delivery {
            Delivery::Steer => self.queue_steer(&text, &images),
            Delivery::FollowUp | Delivery::NextTurn => self.queue_follow_up(&text, &images),
        }
        Ok(QueuedInputDisposition::Queued)
    }

    /// Refuses to queue text that names an extension command, `_throwIfExtensionCommand`.
    fn throw_if_extension_command(&self, text: &str) -> Result<(), SessionError> {
        let rest = &text[1..];
        let name = match rest.split_once(' ') {
            Some((name, _)) => name,
            None => rest,
        };
        if self.deps.extensions.command(name).is_some() {
            return Err(SessionError::CannotQueueCommand {
                command: name.to_owned(),
            });
        }
        Ok(())
    }

    /// Executes an extension command, `_tryExecuteExtensionCommand`.
    ///
    /// Returns whether a command of that name existed and ran. A handler's failure is reported and still
    /// counts as handled: the command was found, and falling through to a prompt would send the command text
    /// to the model.
    pub(crate) async fn try_execute_extension_command(&self, text: &str) -> Result<bool, String> {
        let rest = &text[1..];
        let (name, args) = match rest.split_once(' ') {
            Some((name, args)) => (name, args.to_owned()),
            None => (rest, String::new()),
        };
        let Some(command) = self.deps.extensions.command(name) else {
            return Ok(false);
        };
        let host = self.extension_host();
        match (command.handler)(args, &host).await {
            Ok(()) => Ok(true),
            Err(message) => {
                self.deps
                    .extensions
                    .report_error(crate::extensions::ExtensionError::new(
                        format!("command:{name}"),
                        "command",
                        message,
                    ));
                Ok(true)
            }
        }
    }

    /// Sends a custom message, `sendCustomMessage`.
    ///
    /// Four cases, in the original's order: `nextTurn` stores it for the next prompt; a streaming run takes
    /// it as a steer (or a follow-up) when it should trigger a turn; otherwise a trigger starts a run; and a
    /// streaming run that must not trigger defers it to the end of the turn, because appending it now would
    /// split a tool call from its result.
    ///
    /// # Errors
    ///
    /// The errors [`SessionCore::prompt`] can produce, when the message starts a run.
    pub async fn send_custom_message(
        &self,
        message: CustomMessage,
        trigger_turn: bool,
        deliver_as: Option<Delivery>,
    ) -> Result<(), SessionError> {
        if deliver_as == Some(Delivery::NextTurn) {
            self.shared
                .with(|state| state.queues.pending_next_turn.push(message));
            return Ok(());
        }
        if self.is_streaming() && trigger_turn {
            let app = message.to_agent_message();
            match deliver_as {
                Some(Delivery::FollowUp) => self.agent.follow_up(app),
                _ => self.agent.steer(app),
            }
            return Ok(());
        }
        if trigger_turn {
            if self.shared.with(|state| state.settling) {
                self.shared.with(|state| {
                    state.deferred_settled.push(
                        crate::core::agent_session::state::DeferredAction::CustomMessage {
                            message,
                            trigger_turn,
                            deliver_as,
                        },
                    )
                });
                return Ok(());
            }
            self.start_run(RunTrigger::Custom { message }, None).await;
            return Ok(());
        }
        if self.is_streaming() {
            self.shared
                .with(|state| state.queues.pending_custom.push(message));
            return Ok(());
        }
        self.append_custom_message(&message);
        Ok(())
    }

    /// Appends a custom message to the store and publishes its lifecycle, `_appendCustomMessage`.
    pub(crate) fn append_custom_message(&self, message: &CustomMessage) {
        self.deps.store.append_custom_message(
            &message.custom_type,
            message.content.clone(),
            message.display,
            message.details.clone(),
        );
        self.refresh_finalized_context();
        let event = message.to_agent_message();
        self.publish(AgentSessionEvent::Agent {
            event: dpi_agent::AgentEvent::MessageStart {
                message: event.clone(),
            },
            parent_tool_call_id: None,
        });
        self.publish(AgentSessionEvent::Agent {
            event: dpi_agent::AgentEvent::MessageEnd { message: event },
            parent_tool_call_id: None,
        });
    }

    /// Appends the custom messages queued during a run, `_flushPendingCustomMessages`.
    pub(crate) fn flush_pending_custom_messages(&self) {
        let pending = self
            .shared
            .with(|state| std::mem::take(&mut state.queues.pending_custom));
        for message in pending {
            self.append_custom_message(&message);
        }
    }

    /// Appends the bash results recorded during a run, `_flushPendingBashMessages`.
    pub(crate) fn flush_pending_bash_messages(&self) {
        let pending = self
            .shared
            .with(|state| std::mem::take(&mut state.queues.pending_bash));
        if pending.is_empty() {
            return;
        }
        for message in pending {
            self.deps.store.append_message(message.to_agent_message());
        }
        self.refresh_finalized_context();
    }

    /// Records a bash result, `recordBashResult`.
    ///
    /// While the agent streams, the result is queued: appending it now would put it between a tool call and
    /// its result.
    pub fn record_bash_result(
        &self,
        command: &str,
        result: &crate::core::agent_session::seams::BashResult,
        exclude_from_context: bool,
    ) {
        let message = bash_message(
            command,
            result,
            self.deps.clock.now_epoch_ms(),
            exclude_from_context,
        );
        if self.is_streaming() {
            self.shared
                .with(|state| state.queues.pending_bash.push(message));
        } else {
            self.deps.store.append_message(message.to_agent_message());
            self.refresh_finalized_context();
        }
    }

    /// Sends a user message, `sendUserMessage`.
    ///
    /// # Errors
    ///
    /// Whatever [`SessionCore::prompt`] produces.
    pub async fn send_user_message(
        &self,
        content: UserMessageContent,
        deliver_as: Option<Delivery>,
        expand_prompt_templates: bool,
    ) -> Result<(), SessionError> {
        let (text, images) = content.split();
        self.prompt(
            &text,
            PromptOptions {
                expand_prompt_templates: Some(expand_prompt_templates),
                images,
                streaming_behavior: deliver_as.and_then(Delivery::streaming_behavior),
                source: Some(InputSource::Extension),
                preflight: None,
            },
        )
        .await
    }

    /// Clears both queues, `clearQueue`.
    pub fn clear_queue(&self) -> (Vec<String>, Vec<String>) {
        self.agent.clear_all_queues();
        let cleared = self.shared.with(|state| {
            (
                std::mem::take(&mut state.queues.steering),
                std::mem::take(&mut state.queues.follow_up),
            )
        });
        self.publish_queue();
        cleared
    }

    /// Normalizes a prompt's images against the current model's limits, `_normalizePromptImages`.
    ///
    /// Every image goes through `processImage` with the settings' auto-resize flag and the routed
    /// model's resize profile: a supported type is re-encoded only when it has to be resized, a
    /// convertible-but-unsupported one is converted to PNG, and one that can be neither is replaced
    /// by its omission message. Returns the accepted images and the hints the prompt carries:
    /// "[Image omitted: …]" tells the model something was attached and why it is not there, which is
    /// more useful than silently dropping it.
    pub(crate) async fn normalize_prompt_images(
        &self,
        images: &[ImageContent],
    ) -> (Vec<ImageContent>, Vec<String>) {
        let mut kept = Vec::new();
        let mut hints = Vec::new();
        // `_limitsModel()`: the routed physical model's limits, which is the request's own.
        let limits_model = self.limits_model();
        let resize_profile = limits_model
            .as_ref()
            .and_then(|model| model.input_limits.as_ref())
            .and_then(|limits| limits.images.as_ref())
            .and_then(|images| images.resize.as_ref());
        let options = ProcessImageOptions {
            auto_resize_images: Some(self.deps.settings.image_auto_resize()),
            resize_options: resize_profile.map(ImageResizeOptions::from_profile),
        };
        for image in images {
            match process_image(
                &base64_decode(&image.data),
                &image.mime_type,
                Some(&options),
            ) {
                ProcessImageResult::Err { message } => hints.push(message),
                ProcessImageResult::Ok {
                    data,
                    mime_type,
                    hints: processed_hints,
                } => {
                    kept.push(ImageContent::new(data, mime_type));
                    hints.extend(processed_hints);
                }
            }
        }
        (kept, hints)
    }
}

/// A user message's content, `sendUserMessage`'s first argument.
#[derive(Clone, Debug)]
pub enum UserMessageContent {
    /// Plain text.
    Text(String),
    /// Text and images, in the caller's order.
    Blocks(Vec<dpi_ai_core::content::UserContentBlock>),
}

impl UserMessageContent {
    /// Splits the content into the prompt text and its images.
    ///
    /// Text blocks are joined with a newline, which is what the original's `textParts.join("\n")` does. An
    /// empty image list becomes no images, so a caller that passes an empty vector gets a text-only prompt.
    #[must_use]
    pub fn split(&self) -> (String, Vec<ImageContent>) {
        match self {
            UserMessageContent::Text(text) => (text.clone(), Vec::new()),
            UserMessageContent::Blocks(blocks) => {
                let mut texts = Vec::new();
                let mut images = Vec::new();
                for block in blocks {
                    match block {
                        dpi_ai_core::content::UserContentBlock::Text(text) => {
                            texts.push(text.text.clone());
                        }
                        dpi_ai_core::content::UserContentBlock::Image(image) => {
                            images.push(image.clone());
                        }
                    }
                }
                (texts.join("\n"), images)
            }
        }
    }
}

/// A queued user message: one text block, then the images.
fn user_message(text: &str, images: &[ImageContent], timestamp: JsNumber) -> AgentMessage {
    if images.is_empty() {
        AgentMessage::user_text(text, timestamp)
    } else {
        AgentMessage::user_with_images(text, images, timestamp)
    }
}

/// A bash execution's transcript entry.
fn bash_message(
    command: &str,
    result: &crate::core::agent_session::seams::BashResult,
    timestamp: JsNumber,
    exclude_from_context: bool,
) -> BashExecutionMessage {
    let mut message = BashExecutionMessage::new(command, result.output.clone(), timestamp);
    message.exit_code = result.exit_code;
    message.cancelled = result.cancelled;
    message.truncated = result.truncated;
    message.exclude_from_context = exclude_from_context;
    message
}

/// The level a custom message's delivery implies, for a caller building one.
#[must_use]
pub fn delivery_level() -> ModelThinkingLevel {
    ModelThinkingLevel::Off
}
