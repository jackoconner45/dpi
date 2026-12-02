// The turn loop: the four entry points, the outer/inner loop structure, and the exact termination
// conditions.
//
// # Shape
//
// `agent-loop.ts` has two entry points that return a stream (`agentLoop`, `agentLoopContinue`) and two
// that drive the loop with a caller-supplied sink (`runAgentLoop`, `runAgentLoopContinue`). All four
// share [`run_loop`], and the stream forms are the sink forms plus an [`EventStream`].
//
// The stream forms cannot start a task: `docs/PLAN.md` forbids the library from owning a runtime, and
// the original detaches the loop with `void runAgentLoop(...)`. So [`agent_loop`] returns an
// [`AgentRun`], which holds the event stream *and* the future that drives the loop. A consumer either
// drives it and reads the events afterwards ([`AgentRun::collect`]), or takes a clone of
// [`AgentRun::events`] into another task and drains it there while [`AgentRun::drive`] runs on this
// one - which is the original's arrangement with the task boundary left to the caller. The stream is
// `Clone` and both handles read one queue, so nothing else is needed.
//
// # Termination
//
// Each rule is the original's and each is load-bearing:
//
//   * An assistant message that stopped with `error` or `aborted` is a hard exit: `finishTurn` still
//     runs, then `turn_end`, then `agent_end`. Queues are not polled, so a queued message survives the
//     run - the coding agent relies on that to retry.
//   * `finishTurn` returning `End` exits after `turn_end`, again without polling.
//   * A tool batch whose every finalized result set `terminate` ends the inner loop, so the run ends
//     unless a follow-up or an explicit continuation is pending.
//   * `Continue` guarantees one more request only when nothing else already caused one: a tool batch,
//     steering messages and follow-up messages all satisfy it.
//   * Steering is polled at startup, after `prepareNextTurn`, after each turn, and after the inner
//     loop exits. `startup + post-turn + final` is why the original's test asserts three polls for a
//     single plain-text run.
//   * There is no maximum step or turn count in the original, so there is none here.
//
// # What crosses the LLM boundary
//
// Only [`AgentHooks::convert_to_llm`] turns an [`AgentMessage`] into a [`Message`], once per request,
// after [`AgentHooks::transform_context`] and before [`dpi_ai_core::normalize_context`]. Nothing else in
// this crate reads a message's content.

use std::sync::Arc;

use dpi_ai_core::{
    AssistantMessageEvent, AssistantMessageEventStream, ClientIdentity, Context, JsNumber, Message,
    ModelThinkingLevel, ThinkingLevel, TranscriptContext, get_current_tools, merge_client_identity,
    normalize_context,
};

use crate::cancel::CancelToken;
use crate::clock::Clock;
use crate::error::AgentError;
use crate::event::AgentEvent;
use crate::hooks::{
    AgentContext, AgentHooks, AgentLoopConfig, AgentLoopTurnUpdate, AgentRequestUpdate,
    AgentTurnContext, PrepareRequestContext, TurnDecision, default_agent_identity,
};
use crate::message::AgentMessage;
use crate::sink::EventSink;
use crate::stream_fn::StreamFn;
use crate::tool_call::{ExecutedToolCallBatch, execute_tool_calls, fail_truncated_tool_calls};
use crate::tool_changes::declare_tool_changes;

/// Starts a run with new prompt messages, the stream form of `agentLoop`.
///
/// The prompts are declared and appended, `agent_start` and the first `turn_start` are emitted, each
/// prompt gets `message_start`/`message_end`, and then the loop runs.
#[must_use]
pub fn agent_loop(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    clock: Arc<dyn Clock>,
    signal: CancelToken,
    stream_fn: Arc<dyn StreamFn>,
) -> AgentRun {
    AgentRun::new(signal, move |sink, signal| async move {
        run_agent_loop_with(prompts, context, config, clock, sink, signal, stream_fn).await
    })
}

/// Continues a run from the current transcript, the stream form of `agentLoopContinue`.
///
/// Fails when the transcript is empty or ends with an assistant message, before any event is
/// emitted: the original throws from `agentLoopContinue` for the same two cases.
pub fn agent_loop_continue(
    context: AgentContext,
    config: AgentLoopConfig,
    clock: Arc<dyn Clock>,
    signal: CancelToken,
    stream_fn: Arc<dyn StreamFn>,
) -> Result<AgentRun, AgentError> {
    check_continuable(&context)?;
    Ok(AgentRun::new(signal, move |sink, signal| async move {
        run_agent_loop_continue_with(context, config, clock, sink, signal, stream_fn).await
    }))
}

/// Runs a prompt run to completion, delivering events to `emit`.
///
/// No default stream function is consulted: a caller of this function has one. [`Agent`] resolves its
/// slot before calling.
///
/// [`Agent`]: crate::Agent
pub async fn run_agent_loop(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
    signal: &CancelToken,
    stream_fn: &dyn StreamFn,
) -> Vec<AgentMessage> {
    run_agent_loop_inner(prompts, context, config, clock, emit, signal, stream_fn).await
}

/// Runs a continuation run to completion, delivering events to `emit`.
pub async fn run_agent_loop_continue(
    context: AgentContext,
    config: AgentLoopConfig,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
    signal: &CancelToken,
    stream_fn: &dyn StreamFn,
) -> Result<Vec<AgentMessage>, AgentError> {
    check_continuable(&context)?;
    Ok(run_agent_loop_continue_inner(context, config, clock, emit, signal, stream_fn).await)
}

/// The body of [`run_agent_loop`] with the owned handles the stream form carries.
async fn run_agent_loop_with(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    clock: Arc<dyn Clock>,
    emit: EventSink<'static>,
    signal: CancelToken,
    stream_fn: Arc<dyn StreamFn>,
) -> Vec<AgentMessage> {
    run_agent_loop_inner(
        prompts,
        context,
        config,
        clock.as_ref(),
        &emit,
        &signal,
        stream_fn.as_ref(),
    )
    .await
}

/// The body of [`run_agent_loop_continue`] with the owned handles the stream form carries.
async fn run_agent_loop_continue_with(
    context: AgentContext,
    config: AgentLoopConfig,
    clock: Arc<dyn Clock>,
    emit: EventSink<'static>,
    signal: CancelToken,
    stream_fn: Arc<dyn StreamFn>,
) -> Vec<AgentMessage> {
    run_agent_loop_continue_inner(
        context,
        config,
        clock.as_ref(),
        &emit,
        &signal,
        stream_fn.as_ref(),
    )
    .await
}

/// Whether a transcript can be continued: not empty, and not ending with an assistant message.
fn check_continuable(context: &AgentContext) -> Result<(), AgentError> {
    if context.messages.is_empty() {
        return Err(AgentError::EmptyContextForContinue);
    }
    if context
        .messages
        .last()
        .is_some_and(|message| message.role() == "assistant")
    {
        return Err(AgentError::ContinueFromAssistant);
    }
    Ok(())
}

/// The prompt-run body: declare the prompts, emit the first turn, then run the loop.
async fn run_agent_loop_inner(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
    signal: &CancelToken,
    stream_fn: &dyn StreamFn,
) -> Vec<AgentMessage> {
    let AgentContext { messages, tools } = context;
    let initial_messages = declare_tool_changes(
        &messages,
        prompts,
        &declarations(&tools),
        clock.now_epoch_ms(),
    );
    let mut new_messages = initial_messages.clone();
    let mut current_context = AgentContext {
        messages: {
            let mut all = messages;
            all.extend(initial_messages.iter().cloned());
            all
        },
        tools,
    };

    emit.send(AgentEvent::AgentStart).await;
    emit.send(AgentEvent::TurnStart).await;
    for message in &initial_messages {
        emit.send(AgentEvent::MessageStart {
            message: message.clone(),
        })
        .await;
        emit.send(AgentEvent::MessageEnd {
            message: message.clone(),
        })
        .await;
    }

    run_loop(
        &mut current_context,
        &mut new_messages,
        config,
        clock,
        emit,
        signal,
        stream_fn,
    )
    .await;
    new_messages
}

/// The continuation body: emit the first turn, then run the loop with no new prompt.
async fn run_agent_loop_continue_inner(
    context: AgentContext,
    config: AgentLoopConfig,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
    signal: &CancelToken,
    stream_fn: &dyn StreamFn,
) -> Vec<AgentMessage> {
    let mut new_messages = Vec::new();
    let mut current_context = context;
    emit.send(AgentEvent::AgentStart).await;
    emit.send(AgentEvent::TurnStart).await;
    run_loop(
        &mut current_context,
        &mut new_messages,
        config,
        clock,
        emit,
        signal,
        stream_fn,
    )
    .await;
    new_messages
}

/// The executable tool declarations, which is what a tool change is diffed against.
fn declarations(tools: &[Arc<dyn crate::tool::AgentTool>]) -> Vec<dpi_ai_core::Tool> {
    tools.iter().map(|tool| tool.declaration()).collect()
}

/// The loop shared by every entry point.
async fn run_loop(
    current_context: &mut AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    mut config: AgentLoopConfig,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
    signal: &CancelToken,
    stream_fn: &dyn StreamFn,
) {
    let mut last_completed_turn: Option<AgentTurnContext> = None;
    let mut explicit_continuation = false;
    // The user may have typed while the previous run was finishing, so steering is polled first.
    let mut pending_messages = config.hooks.get_steering_messages().await;

    // Outer loop: continues when queued follow-up messages arrive after the agent would stop.
    loop {
        let mut has_more_tool_calls = true;

        // Inner loop: process tool calls and steering messages.
        while has_more_tool_calls || !pending_messages.is_empty() {
            let mut prepared_messages: Vec<AgentMessage> = Vec::new();
            if let Some(turn) = &last_completed_turn {
                if let Some(update) = config.hooks.prepare_next_turn(turn, signal).await {
                    apply_turn_update(&mut config, current_context, update, &mut prepared_messages);
                }
                // Preparation can be long-running (a compaction, say). Pick up steering queued while
                // it ran, but only when the earlier poll returned nothing: otherwise one-at-a-time
                // mode would deliver two messages in this turn.
                if pending_messages.is_empty() {
                    pending_messages = config.hooks.get_steering_messages().await;
                }
                emit.send(AgentEvent::TurnStart).await;
            }

            // Process prepared and queued messages before the next assistant response.
            let mut to_append = prepared_messages;
            // `pendingMessages = []` in the original: taking them is the same assignment, and it is
            // what makes the drain point deliver each queued message exactly once.
            to_append.extend(std::mem::take(&mut pending_messages));
            let declared = declare_tool_changes(
                &current_context.messages,
                to_append,
                &declarations(&current_context.tools),
                clock.now_epoch_ms(),
            );
            for message in declared {
                emit.send(AgentEvent::MessageStart {
                    message: message.clone(),
                })
                .await;
                emit.send(AgentEvent::MessageEnd {
                    message: message.clone(),
                })
                .await;
                current_context.messages.push(message.clone());
                new_messages.push(message);
            }
            let request_update = config
                .hooks
                .prepare_request(
                    &PrepareRequestContext {
                        context: current_context.clone(),
                        model: config.model.clone(),
                        thinking_level: config.thinking_level(),
                    },
                    signal,
                )
                .await;
            if let Some(update) = request_update {
                apply_request_update(&mut config, current_context, update);
            }

            let message =
                stream_assistant_response(current_context, &config, emit, signal, stream_fn).await;
            new_messages.push(AgentMessage::assistant(message.clone()));

            if matches!(
                message.stop_reason,
                dpi_ai_core::StopReason::Error | dpi_ai_core::StopReason::Aborted
            ) {
                let turn = AgentTurnContext {
                    message,
                    tool_results: Vec::new(),
                    context: current_context.clone(),
                    new_messages: new_messages.clone(),
                };
                config.hooks.finish_turn(&turn, signal).await;
                emit.send(AgentEvent::TurnEnd {
                    message: AgentMessage::assistant(turn.message),
                    tool_results: Vec::new(),
                })
                .await;
                emit.send(AgentEvent::AgentEnd {
                    messages: new_messages.clone(),
                })
                .await;
                return;
            }

            // Check for tool calls.
            let tool_calls = tool_calls_of(&message);

            let mut tool_results = Vec::new();
            has_more_tool_calls = false;
            if !tool_calls.is_empty() {
                // A `length` stop means the output was cut off, so every call may carry truncated
                // arguments. Fail them all rather than execute a possibly borked call.
                let batch = if message.stop_reason == dpi_ai_core::StopReason::Length {
                    fail_truncated_tool_calls(&tool_calls, clock, emit).await
                } else {
                    execute_tool_calls(
                        current_context,
                        &message,
                        &tool_calls,
                        config.tool_hooks.as_ref(),
                        config.tool_execution,
                        signal,
                        clock,
                        emit,
                    )
                    .await
                };
                let ExecutedToolCallBatch {
                    messages,
                    terminate,
                } = batch;
                tool_results = messages;
                has_more_tool_calls = !terminate;
                for result in &tool_results {
                    current_context
                        .messages
                        .push(AgentMessage::tool_result(result.clone()));
                    new_messages.push(AgentMessage::tool_result(result.clone()));
                }
            }

            let turn = AgentTurnContext {
                message,
                tool_results: tool_results.clone(),
                context: current_context.clone(),
                new_messages: new_messages.clone(),
            };
            let decision = config.hooks.finish_turn(&turn, signal).await;
            emit.send(AgentEvent::TurnEnd {
                message: AgentMessage::assistant(turn.message.clone()),
                tool_results,
            })
            .await;

            if decision == Some(TurnDecision::End) {
                emit.send(AgentEvent::AgentEnd {
                    messages: new_messages.clone(),
                })
                .await;
                return;
            }

            explicit_continuation = decision == Some(TurnDecision::Continue);
            pending_messages = config.hooks.get_steering_messages().await;
            if has_more_tool_calls || !pending_messages.is_empty() {
                explicit_continuation = false;
            }
            last_completed_turn = Some(turn);
        }

        // The agent would stop here. Check for follow-up messages.
        let follow_up_messages = config.hooks.get_follow_up_messages().await;
        if !follow_up_messages.is_empty() {
            explicit_continuation = false;
            pending_messages = follow_up_messages;
            continue;
        }

        // No natural request was selected, so fulfil the continuation decision with one context-only
        // turn.
        if explicit_continuation {
            explicit_continuation = false;
            continue;
        }

        break;
    }

    emit.send(AgentEvent::AgentEnd {
        messages: new_messages.clone(),
    })
    .await;
}

/// Applies a `prepareNextTurn` replacement: its context, its messages, and its config changes.
fn apply_turn_update(
    config: &mut AgentLoopConfig,
    current_context: &mut AgentContext,
    update: AgentLoopTurnUpdate,
    prepared_messages: &mut Vec<AgentMessage>,
) {
    let AgentLoopTurnUpdate {
        context,
        messages,
        model,
        thinking_level,
    } = update;
    if let Some(context) = context {
        *current_context = context;
    }
    *prepared_messages = messages;
    config.apply_update(model, thinking_level);
}

/// Applies a `prepareRequest` replacement.
fn apply_request_update(
    config: &mut AgentLoopConfig,
    current_context: &mut AgentContext,
    update: AgentRequestUpdate,
) {
    let AgentRequestUpdate {
        context,
        model,
        thinking_level,
    } = update;
    if let Some(context) = context {
        *current_context = context;
    }
    config.apply_update(model, thinking_level);
}

/// The tool calls of an assistant message, in content order.
fn tool_calls_of(message: &dpi_ai_core::AssistantMessage) -> Vec<dpi_ai_core::ToolCall> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            dpi_ai_core::content::AssistantContent::ToolCall(call) => Some(call.clone()),
            _ => None,
        })
        .collect()
}

/// Streams one assistant response, forwarding its events and appending the message.
///
/// This is where [`AgentMessage`] becomes [`Message`]. The partial message is pushed into the context
/// as soon as the stream starts, so a consumer that reads the context mid-turn sees the growing
/// response; the finished message replaces it in place, exactly as the original assigns
/// `context.messages[context.messages.length - 1]`.
async fn stream_assistant_response(
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    emit: &EventSink<'_>,
    signal: &CancelToken,
    stream_fn: &dyn StreamFn,
) -> dpi_ai_core::AssistantMessage {
    // `transformContext` works at the agent level; `convertToLlm` is the only crossing.
    let messages = config
        .hooks
        .transform_context(context.messages.clone(), signal)
        .await;
    let llm_messages = config.hooks.convert_to_llm(&messages);
    let llm_context: TranscriptContext = normalize_context(Context {
        system_prompt: None,
        messages: llm_messages,
        tools: None,
        extra: dpi_ai_core::Extra::new(),
    });

    // Resolved per call, because a short-lived OAuth token can expire during a long tool phase. An
    // empty resolved key falls back to the configured one, which is the original's `||`.
    let resolved_api_key = match config
        .hooks
        .get_api_key(config.model.provider.as_str())
        .await
    {
        Some(key) if !key.is_empty() => Some(key),
        _ => config.options.api_key.clone(),
    };

    let mut options = config.options.clone();
    options.api_key = resolved_api_key;
    options.identity = Some(merge_identity(config.identity.as_ref()));

    let response: AssistantMessageEventStream =
        stream_fn.stream(&config.model, llm_context, options).await;
    consume_assistant_events(context, config, emit, &response).await
}

/// The identity a request is made with: the caller's merged over the default, field by field.
fn merge_identity(identity: Option<&ClientIdentity>) -> ClientIdentity {
    let default = default_agent_identity();
    merge_client_identity(&[Some(&default), identity]).expect("the default identity is not empty")
}

/// Consumes one assistant stream, forwarding its events and appending the message.
async fn consume_assistant_events(
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    emit: &EventSink<'_>,
    response: &AssistantMessageEventStream,
) -> dpi_ai_core::AssistantMessage {
    // The level this run asked for, recorded on the message whichever transport answered.
    let thinking_level = requested_thinking_level(config);
    let mut partial_started = false;

    while let Some(event) = next_stream_event(response).await {
        match &event {
            AssistantMessageEvent::Start { partial, .. } => {
                context
                    .messages
                    .push(AgentMessage::assistant(partial.clone()));
                partial_started = true;
                emit.send(AgentEvent::MessageStart {
                    message: AgentMessage::assistant(partial.clone()),
                })
                .await;
            }
            AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => {
                let final_message = finish_stream_message(response, thinking_level);
                if partial_started {
                    replace_last_assistant(context, &final_message);
                } else {
                    context
                        .messages
                        .push(AgentMessage::assistant(final_message.clone()));
                    emit.send(AgentEvent::MessageStart {
                        message: AgentMessage::assistant(final_message.clone()),
                    })
                    .await;
                }
                emit.send(AgentEvent::MessageEnd {
                    message: AgentMessage::assistant(final_message.clone()),
                })
                .await;
                return final_message;
            }
            _ => {
                // A delta only moves a partial message once `start` created one. A provider that
                // emits a delta first is out of contract, and the original ignores it for the same
                // reason (`if (partialMessage)`).
                if partial_started {
                    // The original's `event.partial` is the provider's live `output` object, so a
                    // consumer that has fallen behind the producer copies the state the producer has
                    // reached by the time it reads the event, not the state when the event was
                    // pushed. The wire only keeps the message's `usage`, so that is the member this
                    // takes from the live value: in a fast stream every delta carries the final
                    // usage, while a slow stream's early deltas carry zeros. The rest stays the
                    // event's snapshot, the port's documented deviation for `partial` contents.
                    if let Some(snapshot) = event.partial() {
                        let mut message = snapshot.clone();
                        if let Some(usage) = response.latest_usage() {
                            message.usage = usage;
                        }
                        replace_last_assistant(context, &message);
                        emit.send(AgentEvent::MessageUpdate {
                            message: AgentMessage::assistant(message),
                            assistant_message_event: event.clone(),
                        })
                        .await;
                    }
                }
            }
        }
    }

    // No terminal event and no drain left: the original awaits a promise nothing resolves. A future
    // cannot hang, so the result is reported as a failed response instead.
    let final_message = finish_stream_message(response, thinking_level);
    if partial_started {
        replace_last_assistant(context, &final_message);
    } else {
        context
            .messages
            .push(AgentMessage::assistant(final_message.clone()));
        emit.send(AgentEvent::MessageStart {
            message: AgentMessage::assistant(final_message.clone()),
        })
        .await;
    }
    emit.send(AgentEvent::MessageEnd {
        message: AgentMessage::assistant(final_message.clone()),
    })
    .await;
    final_message
}

/// The stream's terminal message with this run's thinking level recorded on it.
///
/// The original stamps it unconditionally: `Object.assign(await response.result(), { thinkingLevel:
/// config.reasoning ?? "off" })`. So the level comes from the run's config, not from what the
/// transport answered with.
fn finish_stream_message(
    response: &AssistantMessageEventStream,
    thinking_level: ModelThinkingLevel,
) -> dpi_ai_core::AssistantMessage {
    match response.result() {
        Some(mut message) => {
            message.thinking_level = Some(thinking_level);
            message
        }
        None => {
            let mut message = dpi_ai_core::AssistantMessage::pending(
                dpi_ai_core::Api::from("unknown"),
                dpi_ai_core::ProviderId::from("unknown"),
                "unknown",
                JsNumber::new(0.0),
            );
            message.stop_reason = dpi_ai_core::StopReason::Error;
            message.error_message = Some(AgentError::StreamEndedWithoutResult.to_string());
            message.thinking_level = Some(thinking_level);
            message
        }
    }
}

/// The `thinkingLevel` a run records: `config.reasoning ?? "off"`.
fn requested_thinking_level(config: &AgentLoopConfig) -> ModelThinkingLevel {
    match config.thinking_level() {
        None => ModelThinkingLevel::Off,
        Some(ThinkingLevel::Minimal) => ModelThinkingLevel::Minimal,
        Some(ThinkingLevel::Low) => ModelThinkingLevel::Low,
        Some(ThinkingLevel::Medium) => ModelThinkingLevel::Medium,
        Some(ThinkingLevel::High) => ModelThinkingLevel::High,
        Some(ThinkingLevel::Xhigh) => ModelThinkingLevel::Xhigh,
        Some(ThinkingLevel::Max) => ModelThinkingLevel::Max,
    }
}

/// Replaces the last transcript entry with an updated partial assistant message.
fn replace_last_assistant(context: &mut AgentContext, message: &dpi_ai_core::AssistantMessage) {
    if let Some(last) = context.messages.last_mut() {
        if matches!(last, AgentMessage::Llm(Message::Assistant(_))) {
            *last = AgentMessage::assistant(message.clone());
            return;
        }
    }
    // A delta arrived before any `start`: the message still belongs at the end.
    context
        .messages
        .push(AgentMessage::assistant(message.clone()));
}

/// The next event of a stream, yielding while a concurrent producer has not pushed one yet.
///
/// `AssistantMessageEventStream::next` is a queue pop, so `None` means either "empty right now" or
/// "finished"; `is_finished` tells them apart. The gap is bridged by yielding to the runtime, which
/// lets a producer on another task run. A caller that pushes everything before reading never yields.
async fn next_stream_event(stream: &AssistantMessageEventStream) -> Option<AssistantMessageEvent> {
    loop {
        if let Some(event) = stream.next() {
            return Some(event);
        }
        if stream.is_finished() {
            return None;
        }
        tokio::task::yield_now().await;
    }
}

/// A run whose events are a stream and whose work is a future, the shape of `agentLoop`.
///
/// The original starts the loop in a detached promise and returns the stream. Rust has no detached
/// task without a runtime, so the loop body is [`AgentRun::drive`]: call it to run, or clone
/// [`AgentRun::events`] into another task and drain the stream there while `drive` runs here.
/// The future a run's body produces: the messages the run emitted.
pub type RunBodyFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Vec<AgentMessage>> + Send>>;

pub struct AgentRun {
    events: dpi_ai_core::EventStream<AgentEvent, Vec<AgentMessage>>,
    sender: dpi_ai_core::EventStreamSender<AgentEvent, Vec<AgentMessage>>,
    signal: CancelToken,
    body: Box<dyn FnOnce(EventSink<'static>, CancelToken) -> RunBodyFuture + Send>,
}

impl AgentRun {
    /// A run whose body pushes into a fresh stream, cancellable through `signal`.
    fn new<B, F>(signal: CancelToken, body: B) -> Self
    where
        B: FnOnce(EventSink<'static>, CancelToken) -> F + Send + 'static,
        F: std::future::Future<Output = Vec<AgentMessage>> + Send + 'static,
    {
        let (sender, events) = dpi_ai_core::EventStream::new(is_agent_end, messages_of_agent_end);
        Self {
            events,
            sender,
            signal,
            body: Box::new(move |sink, signal| Box::pin(body(sink, signal))),
        }
    }

    /// A clone of the event stream, for a consumer on another task.
    #[must_use]
    pub fn events(&self) -> dpi_ai_core::EventStream<AgentEvent, Vec<AgentMessage>> {
        self.events.clone()
    }

    /// The run's result, once [`AgentRun::drive`] finished.
    #[must_use]
    pub fn result(&self) -> Option<Vec<AgentMessage>> {
        self.events.result()
    }

    /// Drives the loop, pushing each event into the stream and finishing it with the result.
    ///
    /// This is the original's detached promise, awaited where the caller chooses.
    pub async fn drive(self) -> Vec<AgentMessage> {
        let push_sender = self.sender.clone();
        let sink = EventSink::from_fn(move |event| push_sender.push(event));
        let body = self.body;
        let messages = body(sink, self.signal).await;
        self.sender.end(Some(messages.clone()));
        messages
    }

    /// Drives the run, returning every event and the result.
    pub async fn collect(self) -> (Vec<AgentEvent>, Vec<AgentMessage>) {
        let events_stream = self.events.clone();
        let messages = self.drive().await;
        let mut events = Vec::new();
        while let Some(event) = events_stream.next() {
            events.push(event);
        }
        (events, messages)
    }
}

/// `isComplete` for an agent stream: a run ends at `agent_end`.
fn is_agent_end(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::AgentEnd { .. })
}

/// `extractResult` for an agent stream: the messages `agent_end` carries.
fn messages_of_agent_end(event: &AgentEvent) -> Vec<AgentMessage> {
    match event {
        AgentEvent::AgentEnd { messages } => messages.clone(),
        _ => Vec::new(),
    }
}

/// A frozen clock for a stream-form run, which must own its clock across an await.
#[must_use]
pub fn frozen_clock(epoch_ms: f64) -> Arc<dyn Clock> {
    Arc::new(crate::clock::FrozenClock::at(epoch_ms))
}

/// The hooks that do nothing, for a caller that wants the default behaviour named.
#[must_use]
pub fn no_hooks() -> Arc<dyn AgentHooks> {
    Arc::new(crate::hooks::NoHooks)
}

/// The tools a transcript currently declares, `getCurrentTools`.
#[must_use]
pub fn current_tools(messages: &[Message]) -> Vec<dpi_ai_core::Tool> {
    get_current_tools(messages)
}

/// The declarations of a context's executable tools.
#[must_use]
pub fn context_declarations(context: &AgentContext) -> Vec<dpi_ai_core::Tool> {
    declarations(&context.tools)
}
