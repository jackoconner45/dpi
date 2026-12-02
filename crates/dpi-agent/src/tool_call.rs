// Running tool calls: preparation, execution, finalization, and the events each step emits.
//
// One assistant message may carry several tool calls, and the original has two ways to run them:
//
//   * **sequential** - prepare, execute and finalize each call before the next starts.
//   * **parallel** (the default) - prepare each call in source order, emit `tool_execution_end` in
//     *completion* order, then emit the tool-result *messages* in source order.
//
// The parallel ordering is the subtle part and is reproduced exactly: a call that resolves first
// reports its end first, but the messages a consumer appends to the transcript come back in the
// assistant's order, because a transcript whose tool results are reordered no longer answers its own
// calls.
//
// A call is *prepared* synchronously in source order even in parallel mode: the abort check, the
// tool lookup, the argument shim, validation and `beforeToolCall` all happen before the next call is
// looked at. That is why an abort during preparation leaves the remaining calls unanswered rather
// than unexamined, and why the original's issue #9986 ("every call of a batch gets an answer") holds
// only because the loop still records an immediate outcome for each one.
//
// # Error text
//
// Every failure becomes an error result whose single text block is the message. The texts are the
// original's byte for byte: `Operation aborted`, `Tool <name> not found`, the validation failure from
// `dpi_ai_core::validate_tool_arguments`, a blocked call's `reason`, and a thrown tool's message. The
// model reads them back, so they are part of the contract.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::{AssistantMessage, JsonObject, JsonValue, ToolCall};

use dpi_ai_core::JsNumber;

use crate::cancel::CancelToken;
use crate::clock::Clock;
use crate::event::AgentEvent;
use crate::hooks::ToolCallHooks;
use crate::message::AgentMessage;
use crate::tool::{AgentTool, AgentToolResult, ToolExecution, ToolExecutionMode};
use crate::tool_hooks::{AfterToolCallContext, BeforeToolCallContext};

// The `Agent` type lives in its own module; the sink and outcome types are declared there.
use crate::sink::EventSink;

/// One tool call after the hooks ran, `AgentToolCallOutcome`.
///
/// `Serialize` so a consumer that records a nested call's outcome - and the oracle, which compares the
/// original's `JSON.stringify` of it - can write it without restating the fields.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentToolCallOutcome {
    /// The call, with prepared arguments when the tool declared a shim.
    pub tool_call: ToolCall,
    /// The result after `afterToolCall`.
    pub result: AgentToolResult,
    /// Whether the result is treated as an error.
    pub is_error: bool,
    /// Milliseconds `execute()` took; absent when the tool did not run.
    ///
    /// A [`JsNumber`] rather than an `f64` so it serialises as the original's `number` does (`0`, not
    /// `0.0`), which is the text a recorded outcome carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<JsNumber>,
}

/// One prepared call, ready to execute.
struct PreparedToolCall {
    tool_call: ToolCall,
    /// The discovered tool, indexed into the context's tool list.
    tool: Arc<dyn AgentTool>,
    args: JsonValue,
}

/// What preparation produced: a call to run, or a result that answers it without running.
enum Preparation {
    Prepared(PreparedToolCall),
    Immediate {
        result: AgentToolResult,
        is_error: bool,
    },
}

/// The result of executing a prepared call.
struct ExecutedToolCall {
    result: AgentToolResult,
    is_error: bool,
    duration_ms: f64,
}

/// What one assistant message's tool calls produced.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExecutedToolCallBatch {
    /// The tool-result messages, in assistant source order.
    pub messages: Vec<dpi_ai_core::ToolResultMessage>,
    /// Whether every finalized result asked for early termination.
    pub terminate: bool,
}

/// Runs one tool call through the same steps a model-issued call takes, with no events.
///
/// A tool that calls another tool uses this, so permission hooks apply to nested calls too. Never
/// fails for a tool's failure: an aborted signal, an unknown tool, a validation error, a blocked call
/// and a thrown error all come back as `is_error: true`. An aborted signal is checked first, before
/// the hooks.
// The original's `RunToolCallOptions` is one object of eight members, and a caller is expected to pass
// all of them; a builder would add a type the original has no analogue for.
#[allow(clippy::too_many_arguments)]
pub async fn run_tool_call(
    tool_call: ToolCall,
    tools: &[Arc<dyn AgentTool>],
    assistant_message: &AssistantMessage,
    context: &crate::hooks::AgentContext,
    tool_hooks: &dyn ToolCallHooks,
    signal: &CancelToken,
    clock: &dyn Clock,
    on_update: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
) -> AgentToolCallOutcome {
    let preparation = prepare(
        tool_call.clone(),
        tools,
        assistant_message,
        context,
        tool_hooks,
        signal,
    )
    .await;
    let (prepared, executed) = match preparation {
        Preparation::Immediate { result, is_error } => {
            return AgentToolCallOutcome {
                tool_call,
                result,
                is_error,
                duration_ms: None,
            };
        }
        Preparation::Prepared(prepared) => {
            let executed = execute(&prepared, signal, clock, on_update).await;
            (prepared, executed)
        }
    };
    finalize(
        context,
        assistant_message,
        tool_hooks,
        signal,
        clock,
        &prepared,
        executed,
    )
    .await
}

/// A boxed per-call task: one tool call's prepared execution, run concurrently with its siblings.
pub(crate) type ToolCallFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = (usize, AgentToolCallOutcome)> + Send + 'a>>;

/// Runs a message's tool calls, choosing the mode the config and the tools ask for.
// Eight: the same context, message, hooks and signal every step needs, plus the batch's mode, clock and
// sink. Threading them through a struct would duplicate the loop's own state.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_tool_calls(
    context: &crate::hooks::AgentContext,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    tool_hooks: &dyn ToolCallHooks,
    mode: ToolExecutionMode,
    signal: &CancelToken,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
) -> ExecutedToolCallBatch {
    // A tool that declares `sequential` forces the whole batch: it must not overlap a sibling.
    let forced_sequential = tool_calls.iter().any(|call| {
        context
            .tool(&call.name)
            .and_then(|tool| tool.execution_mode())
            .is_some_and(|mode| mode == ToolExecutionMode::Sequential)
    });
    if mode == ToolExecutionMode::Sequential || forced_sequential {
        {
            execute_sequential(
                context,
                assistant_message,
                tool_calls,
                tool_hooks,
                signal,
                clock,
                emit,
            )
            .await
        }
    } else {
        execute_parallel(
            context,
            assistant_message,
            tool_calls,
            tool_hooks,
            signal,
            clock,
            emit,
        )
        .await
    }
}

/// The sequential path: one call at a time, its events in source order.
async fn execute_sequential(
    context: &crate::hooks::AgentContext,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    tool_hooks: &dyn ToolCallHooks,
    signal: &CancelToken,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
) -> ExecutedToolCallBatch {
    let mut finalized_calls = Vec::with_capacity(tool_calls.len());
    let mut messages = Vec::with_capacity(tool_calls.len());

    for tool_call in tool_calls {
        emit_tool_execution_start(tool_call, emit).await;
        let finalized = match prepare(
            tool_call.clone(),
            &context.tools,
            assistant_message,
            context,
            tool_hooks,
            signal,
        )
        .await
        {
            Preparation::Immediate { result, is_error } => AgentToolCallOutcome {
                tool_call: tool_call.clone(),
                result,
                is_error,
                duration_ms: None,
            },
            Preparation::Prepared(prepared) => {
                let update_sink = update_sink(tool_call.clone(), emit);
                let executed = execute(&prepared, signal, clock, Some(Arc::new(update_sink))).await;
                finalize(
                    context,
                    assistant_message,
                    tool_hooks,
                    signal,
                    clock,
                    &prepared,
                    executed,
                )
                .await
            }
        };
        emit_tool_execution_end(&finalized, emit).await;
        let result_message = tool_result_message(&finalized, clock);
        emit_tool_result_message(&result_message, emit).await;
        finalized_calls.push(finalized);
        messages.push(result_message);
    }

    ExecutedToolCallBatch {
        terminate: should_terminate(&finalized_calls),
        messages,
    }
}

/// The parallel path: prepare in order, execute concurrently, emit ends in completion order.
async fn execute_parallel(
    context: &crate::hooks::AgentContext,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    tool_hooks: &dyn ToolCallHooks,
    signal: &CancelToken,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
) -> ExecutedToolCallBatch {
    // Each entry is either an immediate answer or a future to run, exactly as the original's
    // `FinalizedToolCallEntry` union is.
    enum Entry {
        Immediate(AgentToolCallOutcome),
        Pending {
            tool_call: ToolCall,
            prepared: PreparedToolCall,
        },
    }

    let mut entries: Vec<Entry> = Vec::with_capacity(tool_calls.len());
    for tool_call in tool_calls {
        emit_tool_execution_start(tool_call, emit).await;
        match prepare(
            tool_call.clone(),
            &context.tools,
            assistant_message,
            context,
            tool_hooks,
            signal,
        )
        .await
        {
            Preparation::Immediate { result, is_error } => {
                let finalized = AgentToolCallOutcome {
                    tool_call: tool_call.clone(),
                    result,
                    is_error,
                    duration_ms: None,
                };
                emit_tool_execution_end(&finalized, emit).await;
                entries.push(Entry::Immediate(finalized));
            }
            Preparation::Prepared(prepared) => entries.push(Entry::Pending {
                tool_call: tool_call.clone(),
                prepared,
            }),
        }
    }

    // Run every pending entry concurrently and collect the outcomes in completion order, which is
    // the order `Promise.all` settles nothing in but the order the emits interleave - each task
    // emits its own end as it finishes.
    let mut pending = Vec::new();
    for entry in entries {
        match entry {
            Entry::Immediate(finalized) => pending.push(FutureOutcome::Done(finalized)),
            Entry::Pending {
                tool_call,
                prepared,
            } => {
                pending.push(FutureOutcome::Pending((tool_call, prepared)));
            }
        }
    }
    // Indexed outcomes, so the message order is the source order while the ends are completion order.
    let ordered = run_pending(
        pending,
        context,
        assistant_message,
        tool_hooks,
        signal,
        clock,
        emit,
    )
    .await;

    let mut messages = Vec::with_capacity(ordered.len());
    for finalized in &ordered {
        let result_message = tool_result_message(finalized, clock);
        emit_tool_result_message(&result_message, emit).await;
        messages.push(result_message);
    }
    ExecutedToolCallBatch {
        terminate: should_terminate(&ordered),
        messages,
    }
}

/// One parallel entry before it runs.
enum FutureOutcome {
    Done(AgentToolCallOutcome),
    Pending((ToolCall, PreparedToolCall)),
}

/// Runs the pending entries concurrently, keeping the source order of the outcomes.
///
/// Written out rather than with `join_all` because the crate has no `futures` dependency: the bodies
/// are spawned onto the current tokio runtime only when one is available, and otherwise polled
/// together by hand. Running them on the runtime is what makes the concurrency real.
async fn run_pending(
    entries: Vec<FutureOutcome>,
    context: &crate::hooks::AgentContext,
    assistant_message: &AssistantMessage,
    tool_hooks: &dyn ToolCallHooks,
    signal: &CancelToken,
    clock: &dyn Clock,
    emit: &EventSink<'_>,
) -> Vec<AgentToolCallOutcome> {
    // Immediate answers keep their slot; pending ones are started in source order.
    let mut slots: Vec<Option<AgentToolCallOutcome>> = Vec::with_capacity(entries.len());
    let mut tasks = Vec::new();
    for entry in entries {
        match entry {
            FutureOutcome::Done(finalized) => {
                slots.push(Some(finalized));
                tasks.push(None);
            }
            FutureOutcome::Pending((tool_call, prepared)) => {
                slots.push(None);
                tasks.push(Some((tool_call, prepared)));
            }
        }
    }

    // The tasks hold borrows of the context, so they are boxed futures awaited together rather than
    // spawned: `tokio::join!` over a fixed arity is not available, and `spawn` needs `'static`.
    // Polling them in one `join_all`-shaped loop is what gives the overlap.
    let mut futures: Vec<ToolCallFuture<'_>> = Vec::new();
    for (index, task) in tasks.into_iter().enumerate() {
        let Some((tool_call, prepared)) = task else {
            continue;
        };
        futures.push(Box::pin(async move {
            let update_sink = update_sink(tool_call, emit);
            let executed = execute(&prepared, signal, clock, Some(Arc::new(update_sink))).await;
            let finalized = finalize(
                context,
                assistant_message,
                tool_hooks,
                signal,
                clock,
                &prepared,
                executed,
            )
            .await;
            emit_tool_execution_end(&finalized, emit).await;
            (index, finalized)
        }));
    }

    let completed = join_all(futures).await;
    let mut results: Vec<AgentToolCallOutcome> = Vec::with_capacity(slots.len());
    let mut by_index: Vec<Option<AgentToolCallOutcome>> = (0..slots.len()).map(|_| None).collect();
    for (index, outcome) in completed {
        by_index[index] = Some(outcome);
    }
    for (index, slot) in slots.into_iter().enumerate() {
        results.push(
            slot.or_else(|| by_index[index].take())
                .expect("every entry has an outcome"),
        );
    }
    results
}

/// Polls a set of futures together, so their awaits interleave.
///
/// A hand-written `join_all`: every future is polled in turn by this task, each registering its own
/// waker. Two tools that await I/O therefore overlap exactly as `Promise.all`'s do, and no future needs
/// `'static`. Polling order is source order, which makes the completion order of instantly-ready tools
/// the source order too - what the original gets from starting each async function in turn.
async fn join_all<F>(futures: Vec<F>) -> Vec<F::Output>
where
    F: std::future::Future,
{
    use std::task::Poll;

    let length = futures.len();
    let mut futures: Vec<Option<std::pin::Pin<Box<F>>>> = futures
        .into_iter()
        .map(|future| Some(Box::pin(future)))
        .collect();
    let mut outputs: Vec<Option<F::Output>> = (0..length).map(|_| None).collect();
    std::future::poll_fn(|context| {
        let mut pending = false;
        for index in 0..futures.len() {
            let Some(future) = futures[index].as_mut() else {
                continue;
            };
            match future.as_mut().poll(context) {
                Poll::Ready(output) => {
                    outputs[index] = Some(output);
                    futures[index] = None;
                }
                Poll::Pending => pending = true,
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outputs
        .into_iter()
        .map(|slot| slot.expect("every future completed"))
        .collect()
}

/// Prepares one call: abort check, lookup, shim, validation, `beforeToolCall`.
async fn prepare(
    tool_call: ToolCall,
    tools: &[Arc<dyn AgentTool>],
    assistant_message: &AssistantMessage,
    context: &crate::hooks::AgentContext,
    tool_hooks: &dyn ToolCallHooks,
    signal: &CancelToken,
) -> Preparation {
    // Once aborted, preparation and the hooks are skipped; the caller still records this outcome, so
    // no call is left without an answer (#9986).
    if signal.is_cancelled() {
        return Preparation::Immediate {
            result: error_result("Operation aborted"),
            is_error: true,
        };
    }
    let Some(tool) = tools.iter().find(|tool| tool.name() == tool_call.name) else {
        return Preparation::Immediate {
            result: error_result(format!("Tool {} not found", tool_call.name)),
            is_error: true,
        };
    };
    let tool = Arc::clone(tool);

    let prepared_call = prepare_arguments(&*tool, &tool_call);
    let validated = dpi_ai_core::validate_tool_arguments(&tool.declaration(), &prepared_call);
    let args = match validated {
        Ok(args) => args,
        Err(error) => {
            return Preparation::Immediate {
                result: error_result(error.to_string()),
                is_error: true,
            };
        }
    };

    // The arguments are shared with the hook, which may mutate them; whatever it leaves is what the
    // tool executes, without revalidation - the original's documented behaviour.
    let shared_args = Arc::new(std::sync::Mutex::new(args));
    let before = tool_hooks
        .before_tool_call(
            &BeforeToolCallContext {
                assistant_message: assistant_message.clone(),
                tool_call: tool_call.clone(),
                args: Arc::clone(&shared_args),
                context: context.clone(),
            },
            signal,
        )
        .await;
    let args = shared_args
        .lock()
        .expect("the argument slot is never poisoned")
        .clone();
    if signal.is_cancelled() {
        return Preparation::Immediate {
            result: error_result("Operation aborted"),
            is_error: true,
        };
    }
    if let Some(before) = before {
        if before.block == Some(true) {
            let mut result = error_result(
                before
                    .reason
                    .clone()
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or_else(|| "Tool execution was blocked".to_string()),
            );
            if before.terminate == Some(true) {
                result.terminate = Some(true);
            }
            return Preparation::Immediate {
                result,
                is_error: true,
            };
        }
    }

    Preparation::Prepared(PreparedToolCall {
        tool_call: prepared_call,
        tool,
        args,
    })
}

/// Applies the tool's argument shim, `prepareToolCallArguments`.
///
/// The original compares by identity to decide "unchanged"; `None` from the shim is that case.
fn prepare_arguments(tool: &dyn AgentTool, tool_call: &ToolCall) -> ToolCall {
    match tool.prepare_arguments(&tool_call.arguments) {
        Some(arguments) => ToolCall {
            arguments,
            ..tool_call.clone()
        },
        None => tool_call.clone(),
    }
}

/// Runs a prepared call, timing `execute()` and draining its updates.
async fn execute(
    prepared: &PreparedToolCall,
    signal: &CancelToken,
    clock: &dyn Clock,
    on_update: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
) -> ExecutedToolCall {
    // The original's rule: an update is accepted until the tool's promise settles, and a call made
    // after that is dropped. The flag lives in the sink's closure, so a tool that stashes the
    // callback cannot emit after the fact.
    let accepting = Arc::new(AtomicBool::new(true));
    let accepting_for_sink = Arc::clone(&accepting);
    let sink: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>> = on_update.map(|on_update| {
        Arc::new(move |result: AgentToolResult| {
            if accepting_for_sink.load(Ordering::Relaxed) {
                on_update(result);
            }
        }) as Arc<dyn Fn(AgentToolResult) + Send + Sync>
    });

    // The clock's monotonic reading, so a test with a frozen clock records a duration of 0 - which is
    // what the original produces when `performance.now` is a constant.
    let started = clock.now_monotonic_ms();
    // `execute` takes a borrow of the sink; the boxed closure is passed by value to the tool.
    let execution = ToolExecution {
        tool_call_id: &prepared.tool_call.id,
        arguments: prepared.args.clone(),
        signal: signal.clone(),
        on_update: sink,
    };
    let outcome = prepared.tool.execute(execution).await;
    let duration_ms = clock.now_monotonic_ms() - started;
    accepting.store(false, Ordering::Relaxed);

    match outcome {
        Ok(result) => ExecutedToolCall {
            is_error: result.is_error == Some(true),
            result,
            duration_ms,
        },
        Err(failure) => ExecutedToolCall {
            result: error_result(failure.message),
            is_error: true,
            duration_ms,
        },
    }
}

/// Applies `afterToolCall` and produces the call's final outcome.
async fn finalize(
    context: &crate::hooks::AgentContext,
    assistant_message: &AssistantMessage,
    tool_hooks: &dyn ToolCallHooks,
    signal: &CancelToken,
    _clock: &dyn Clock,
    prepared: &PreparedToolCall,
    executed: ExecutedToolCall,
) -> AgentToolCallOutcome {
    let mut result = executed.result;
    let mut is_error = executed.is_error;

    let after = tool_hooks
        .after_tool_call(
            &AfterToolCallContext {
                assistant_message: assistant_message.clone(),
                tool_call: prepared.tool_call.clone(),
                args: prepared.args.clone(),
                result: result.clone(),
                is_error,
                context: context.clone(),
            },
            signal,
        )
        .await;
    if let Some(override_result) = after {
        if let Some(replacement) = override_result.is_error {
            is_error = replacement;
        }
        result = merge_override(result, override_result);
    }

    AgentToolCallOutcome {
        tool_call: prepared.tool_call.clone(),
        result,
        is_error,
        duration_ms: Some(JsNumber::new(executed.duration_ms)),
    }
}

/// The `afterToolCall` merge, field by field.
///
/// Structured content not replaced along with the content may no longer match it, so it is dropped
/// when `content` is given without it.
fn merge_override(
    result: AgentToolResult,
    override_result: crate::tool_hooks::AfterToolCallResult,
) -> AgentToolResult {
    let structured_content = match &override_result.structured_content {
        Some(value) => Some(value.clone()),
        None => {
            if override_result.content.is_some() {
                None
            } else {
                result.structured_content.clone()
            }
        }
    };
    AgentToolResult {
        content: override_result.content.unwrap_or(result.content),
        details: override_result.details.or(result.details),
        structured_content,
        usage: override_result.usage.or(result.usage),
        is_error: override_result.is_error.or(result.is_error),
        terminate: override_result.terminate.or(result.terminate),
    }
}

/// Whether every finalized call asked the batch to stop, `shouldTerminateToolBatch`.
///
/// An empty batch does not terminate: the original returns `false` for `length === 0`.
fn should_terminate(finalized: &[AgentToolCallOutcome]) -> bool {
    !finalized.is_empty()
        && finalized
            .iter()
            .all(|outcome| outcome.result.terminate == Some(true))
}

/// An error result: one text block, and `details: {}` as the original's `createErrorToolResult` has.
fn error_result(message: impl Into<String>) -> AgentToolResult {
    AgentToolResult {
        content: vec![UserContentBlock::Text(dpi_ai_core::TextContent::new(
            message.into(),
        ))],
        details: Some(JsonValue::Object(JsonObject::new())),
        ..AgentToolResult::default()
    }
}

/// The transcript entry for a finalized call, `createToolResultMessage`.
fn tool_result_message(
    outcome: &AgentToolCallOutcome,
    clock: &dyn Clock,
) -> dpi_ai_core::ToolResultMessage {
    dpi_ai_core::ToolResultMessage {
        role: dpi_ai_core::message::ToolResultRole::ToolResult,
        tool_call_id: outcome.tool_call.id.clone(),
        tool_name: outcome.tool_call.name.clone(),
        // Untyped tools can return no content; normalising here keeps a null out of the transcript.
        content: outcome.result.content.clone(),
        details: outcome.result.details.clone(),
        usage: outcome.result.usage.clone(),
        nested_calls: None,
        is_error: outcome.is_error,
        timestamp: clock.now_epoch_ms(),
        duration_ms: outcome.duration_ms,
        extra: dpi_ai_core::Extra::new(),
    }
}

/// The update sink a tool is given: one `tool_execution_update` per accepted partial result.
///
/// The closure owns a clone of the sink, so it needs no borrow of the run and can be handed to a
/// tool that outlives this call. Updates are queued, not awaited: [`EventSink::push_now`] appends and
/// the loop drains the queue before the call's end event, which puts a partial result ahead of its own
/// end without the tool awaiting anything.
fn update_sink(
    tool_call: ToolCall,
    emit: &EventSink<'_>,
) -> impl Fn(AgentToolResult) + Send + Sync + 'static {
    let emit = emit.handle();
    move |partial_result| {
        emit.push(AgentEvent::ToolExecutionUpdate {
            tool_call_id: tool_call.id.clone(),
            tool_name: tool_call.name.clone(),
            args: JsonValue::Object(tool_call.arguments.clone()),
            partial_result,
        });
    }
}

/// Emits `tool_execution_start`.
async fn emit_tool_execution_start(tool_call: &ToolCall, emit: &EventSink<'_>) {
    emit.send(AgentEvent::ToolExecutionStart {
        tool_call_id: tool_call.id.clone(),
        tool_name: tool_call.name.clone(),
        args: JsonValue::Object(tool_call.arguments.clone()),
    })
    .await;
}

/// Emits `tool_execution_end`.
async fn emit_tool_execution_end(outcome: &AgentToolCallOutcome, emit: &EventSink<'_>) {
    emit.send(AgentEvent::ToolExecutionEnd {
        tool_call_id: outcome.tool_call.id.clone(),
        tool_name: outcome.tool_call.name.clone(),
        result: outcome.result.clone(),
        is_error: outcome.is_error,
        duration_ms: outcome.duration_ms,
    })
    .await;
}

/// Emits the tool result's `message_start` and `message_end`.
async fn emit_tool_result_message(message: &dpi_ai_core::ToolResultMessage, emit: &EventSink<'_>) {
    emit.send(AgentEvent::MessageStart {
        message: AgentMessage::tool_result(message.clone()),
    })
    .await;
    emit.send(AgentEvent::MessageEnd {
        message: AgentMessage::tool_result(message.clone()),
    })
    .await;
}

/// Fails every call of a message truncated by the output token limit.
///
/// A streamed tool call's arguments are finalized with a salvage parser, so a truncated message can
/// yield arguments that parse and even validate while being silently incomplete. None of them is
/// safe to execute, so each becomes an error result telling the model to re-issue the call.
pub(crate) async fn fail_truncated_tool_calls(
    tool_calls: &[ToolCall],
    clock: &dyn Clock,
    emit: &EventSink<'_>,
) -> ExecutedToolCallBatch {
    let mut messages = Vec::with_capacity(tool_calls.len());
    for tool_call in tool_calls {
        emit_tool_execution_start(tool_call, emit).await;
        let outcome = AgentToolCallOutcome {
            tool_call: tool_call.clone(),
            result: error_result(format!(
                "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                tool_call.name
            )),
            is_error: true,
            duration_ms: None,
        };
        emit_tool_execution_end(&outcome, emit).await;
        let result_message = tool_result_message(&outcome, clock);
        emit_tool_result_message(&result_message, emit).await;
        messages.push(result_message);
    }
    ExecutedToolCallBatch {
        messages,
        terminate: false,
    }
}
