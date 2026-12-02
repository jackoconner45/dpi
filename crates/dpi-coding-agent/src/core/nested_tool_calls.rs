// Tool calls a tool makes while it runs (`ctx.executeTool()`), for example from codemode scripts.
// `core/nested-tool-calls.ts`.
//
// The agent loop does not know about these: the session runs each one through the agent's tool pipeline
// with its own hooks, emits `tool_execution_*` events carrying `parentToolCallId`, and records the
// calls on the model-issued call's tool result message as `nestedCalls`.
//
// ## The two rules that make this more than bookkeeping
//
//   * **A record is bounded.** A codemode script may call tools in a loop, and the record travels in
//     the transcript, so arguments past a per-call or total size are replaced by their byte count, calls
//     past the count are dropped, and the record is marked `complete: false` when either happened. A
//     silent truncation would be indistinguishable from a complete record.
//   * **A nested call may need the exclusive queue.** When the agent runs tool calls sequentially, or
//     the nested tool declares `executionMode: "sequential"`, the nested call must wait for its
//     predecessors. `holds_queue` is what stops a nested call from waiting on the call that is already
//     holding the queue, which would deadlock.
//
// ## The clock is a parameter
//
// `performance.now()` is not read here: every entry point takes the current monotonic milliseconds, so
// a recorded `durationMs` is reproducible. The original measures two readings per call, which is why
// the recorder takes one at `start` and one at `finish`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dpi_agent::tool_call::AgentToolCallOutcome;
use dpi_agent::{AgentTool, AgentToolResult};
use dpi_ai_core::{
    Extra, JsNumber, JsonObject, JsonValue, NestedToolCallRecord, NestedToolCallStatus,
    NestedToolCalls, Usage,
};

use crate::core::usage_totals::combine_usage;

/// The record's limits, `NESTED_CALL_LIMITS`.
///
/// They exist so a runaway script cannot put an unbounded payload in the transcript; each is a
/// decision a reader can check rather than a tuning knob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NestedCallLimits {
    /// Calls beyond this are dropped.
    pub max_calls: usize,
    /// Arguments over this are replaced by their size.
    pub max_argument_bytes_per_call: usize,
    /// Arguments over this total are replaced by their size.
    pub max_argument_bytes_total: usize,
    /// Error text is cut to this many characters.
    pub max_error_chars: usize,
}

/// The limits the original declares.
pub const NESTED_CALL_LIMITS: NestedCallLimits = NestedCallLimits {
    max_calls: 256,
    max_argument_bytes_per_call: 8 * 1024,
    max_argument_bytes_total: 32 * 1024,
    max_error_chars: 500,
};

/// What the nested calls of one model-issued call leave on its tool result message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NestedCallSummary {
    /// Becomes `nestedCalls`. Absent when no nested call was made.
    pub calls: Option<NestedToolCalls>,
    /// The summed usage of the nested results, added to the message's own usage.
    pub usage: Option<Usage>,
}

/// Collects the nested calls of one model-issued tool call, `NestedCallRecorder`.
///
/// One recorder per scope, shared by the calls nested inside it, so a nested tool's own nested calls
/// land in the same record - which is what makes the record describe the whole subtree.
#[derive(Debug)]
pub struct NestedCallRecorder {
    inner: Mutex<RecorderState>,
}

/// The recorder's state, under one lock.
#[derive(Debug)]
struct RecorderState {
    calls: Vec<NestedToolCallRecord>,
    /// The monotonic reading each unfinished record started at, keyed by its index.
    started_at: BTreeMap<usize, f64>,
    complete: bool,
    argument_bytes: usize,
    usage: Option<Usage>,
}

impl NestedCallRecorder {
    /// An empty recorder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(RecorderState {
                calls: Vec::new(),
                started_at: BTreeMap::new(),
                complete: true,
                argument_bytes: 0,
                usage: None,
            }),
        }
    }

    /// Records a call as it starts, at monotonic `now_ms`.
    ///
    /// Answers the record's index, or `None` when the call is dropped for exceeding the count. The
    /// index rather than the record itself so a caller can hand it back to [`Self::finish`] without
    /// holding a borrow across the await.
    pub fn start(
        &self,
        id: &str,
        name: &str,
        arguments: &JsonObject,
        now_ms: f64,
    ) -> Option<usize> {
        let mut state = self.lock();
        if state.calls.len() >= NESTED_CALL_LIMITS.max_calls {
            state.complete = false;
            return None;
        }

        let json = JsonValue::Object(arguments.clone()).to_json_text();
        let bytes = json.len();
        let mut record = NestedToolCallRecord {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: None,
            arguments_bytes: None,
            status: NestedToolCallStatus::Unfinished,
            duration_ms: None,
            error: None,
            extra: Extra::new(),
        };
        if bytes > NESTED_CALL_LIMITS.max_argument_bytes_per_call
            || state.argument_bytes + bytes > NESTED_CALL_LIMITS.max_argument_bytes_total
        {
            // Over a limit: the size is kept and the arguments are dropped, which is what makes the
            // truncation visible in the record instead of silent.
            record.arguments_bytes = Some(JsNumber::new(bytes as f64));
            state.complete = false;
        } else {
            record.arguments = Some(arguments.clone());
            state.argument_bytes += bytes;
        }

        let index = state.calls.len();
        state.calls.push(record);
        state.started_at.insert(index, now_ms);
        Some(index)
    }

    /// Marks a record finished, at monotonic `now_ms`.
    pub fn finish(&self, index: Option<usize>, is_error: bool, error_text: &str, now_ms: f64) {
        let Some(index) = index else {
            return;
        };
        let mut state = self.lock();
        let started = state.started_at.remove(&index).unwrap_or(now_ms);
        let Some(record) = state.calls.get_mut(index) else {
            return;
        };
        record.status = if is_error {
            NestedToolCallStatus::Error
        } else {
            NestedToolCallStatus::Ok
        };
        // Rounded, as the original's `Math.round` does: a fractional millisecond in the transcript is
        // noise, and the recorded oracle compares the integer.
        record.duration_ms = Some(JsNumber::new((now_ms - started).round()));
        if is_error && !error_text.is_empty() {
            record.error = Some(truncate_chars(
                error_text,
                NESTED_CALL_LIMITS.max_error_chars,
            ));
        }
    }

    /// Adds a nested result's usage to the scope's total.
    pub fn add_usage(&self, usage: &Usage) {
        let mut state = self.lock();
        state.usage = match &state.usage {
            Some(total) => Some(combine_usage(total, usage)),
            None => Some(usage.clone()),
        };
    }

    /// The summed usage of every nested result, including calls dropped from the record.
    #[must_use]
    pub fn total_usage(&self) -> Option<Usage> {
        self.lock().usage.clone()
    }

    /// A copy of the record so far, or `None` when no nested call was made.
    ///
    /// `complete` is recomputed here rather than only tracked: a record whose last call never finished
    /// is incomplete even though nothing was truncated, and the transcript's reader needs to know
    /// that.
    #[must_use]
    pub fn snapshot(&self) -> Option<NestedToolCalls> {
        let state = self.lock();
        if state.calls.is_empty() && state.complete {
            return None;
        }
        let calls = state.calls.clone();
        let all_settled = calls
            .iter()
            .all(|call| call.status != NestedToolCallStatus::Unfinished);
        Some(NestedToolCalls {
            calls,
            complete: state.complete && all_settled,
            extra: Extra::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RecorderState> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for NestedCallRecorder {
    fn default() -> Self {
        Self::new()
    }
}

/// How a nested call runs.
#[derive(Clone, Default)]
pub struct NestedToolCallOptions {
    /// Cancellation. Defaults to the calling tool's signal, which the host supplies when absent.
    pub signal: Option<dpi_ai_core::CancelToken>,
    /// Receives the nested tool's partial results, in addition to the `tool_execution_update` events.
    pub on_update: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
}

impl std::fmt::Debug for NestedToolCallOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NestedToolCallOptions")
            .field("signal", &self.signal)
            .field("on_update", &self.on_update.is_some())
            .finish()
    }
}

/// A `tool_execution_*` event of a nested call, `NestedToolExecutionEvent`.
#[derive(Clone, Debug, PartialEq)]
pub enum NestedToolExecutionEvent {
    /// The call started.
    Start {
        /// The nested call's id, `<caller id>/<n>`.
        tool_call_id: String,
        /// The nested tool's name.
        tool_name: String,
        /// The arguments.
        arguments: JsonValue,
        /// The call that issued it.
        parent_tool_call_id: String,
    },
    /// The call reported a partial result.
    Update {
        /// The nested call's id.
        tool_call_id: String,
        /// The nested tool's name.
        tool_name: String,
        /// The arguments.
        arguments: JsonValue,
        /// The partial result.
        partial_result: AgentToolResult,
        /// The call that issued it.
        parent_tool_call_id: String,
    },
    /// The call finished.
    End {
        /// The nested call's id.
        tool_call_id: String,
        /// The nested tool's name.
        tool_name: String,
        /// The result.
        result: AgentToolResult,
        /// Whether the result is an error.
        is_error: bool,
        /// How long it took, when the host measured it.
        duration_ms: Option<JsNumber>,
        /// The call that issued it.
        parent_tool_call_id: String,
    },
}

impl NestedToolExecutionEvent {
    /// The event's `type`, as the original's union spells it.
    #[must_use]
    pub fn tag(&self) -> &'static str {
        match self {
            NestedToolExecutionEvent::Start { .. } => "tool_execution_start",
            NestedToolExecutionEvent::Update { .. } => "tool_execution_update",
            NestedToolExecutionEvent::End { .. } => "tool_execution_end",
        }
    }
}

/// What a nested-call runner needs from its host, `NestedToolCallHost`.
///
/// A trait rather than the session itself so a test can drive the runner with a scripted host, which is
/// what makes the exclusive-queue behaviour comparable without a real agent.
#[async_trait::async_trait]
pub trait NestedToolCallHost: Send + Sync {
    /// The tools a nested call resolves against.
    fn tools(&self) -> Vec<Arc<dyn AgentTool>>;

    /// Whether every nested call runs exclusively, as when the agent executes calls sequentially.
    fn is_sequential(&self) -> bool;

    /// Runs the call through the tool pipeline, with hooks that report `parent_tool_call_id`.
    ///
    /// `on_update` is owned rather than borrowed because the tool pipeline takes it by value
    /// (`dpi_agent::ToolExecution::on_update`) and a tool may keep it across an await.
    async fn run_tool_call(
        &self,
        tool_call_id: &str,
        name: &str,
        arguments: JsonObject,
        parent_tool_call_id: &str,
        signal: Option<dpi_ai_core::CancelToken>,
        on_update: Option<Arc<dyn Fn(AgentToolResult) + Send + Sync>>,
    ) -> AgentToolCallOutcome;

    /// Emits one `tool_execution_*` event.
    async fn emit(&self, event: NestedToolExecutionEvent);
}

/// The calls below one model-issued call share its recorder.
#[derive(Debug)]
struct CallScope {
    recorder: Arc<NestedCallRecorder>,
    next_id: usize,
    /// Set inside a call that holds the exclusive queue, so its own nested calls do not wait on it.
    holds_queue: bool,
}

/// Runs nested calls on behalf of the tool that issued them, `NestedToolCallRunner`.
pub struct NestedToolCallRunner {
    host: Arc<dyn NestedToolCallHost>,
    /// Scopes by the id of the calling call.
    scopes: Mutex<BTreeMap<String, CallScope>>,
    /// Serializes the nested calls that must not run concurrently.
    ///
    /// A mutex rather than a promise chain: the original builds one because JavaScript has no other
    /// primitive, and a `tokio` mutex is the same serialization with less machinery.
    exclusive: tokio::sync::Mutex<()>,
}

impl NestedToolCallRunner {
    /// A runner over `host`.
    #[must_use]
    pub fn new(host: Arc<dyn NestedToolCallHost>) -> Self {
        Self {
            host,
            scopes: Mutex::new(BTreeMap::new()),
            exclusive: tokio::sync::Mutex::new(()),
        }
    }

    /// Runs `name` on behalf of the call `caller_id`, `execute`.
    ///
    /// The nested call gets the id `<caller id>/<n>`. Never fails for a tool failure: the outcome
    /// carries `is_error` instead, which is what makes a nested call usable from an extension.
    pub async fn execute(
        &self,
        caller_id: &str,
        name: &str,
        arguments: JsonObject,
        options: NestedToolCallOptions,
        now_ms: impl Fn() -> f64,
    ) -> AgentToolCallOutcome {
        let scope = {
            let scopes = self.lock_scopes();
            match scopes.get(caller_id) {
                Some(scope) => CallScope {
                    recorder: Arc::clone(&scope.recorder),
                    next_id: scope.next_id,
                    holds_queue: scope.holds_queue,
                },
                None => CallScope {
                    recorder: Arc::new(NestedCallRecorder::new()),
                    next_id: 1,
                    holds_queue: false,
                },
            }
        };
        let tool_call_id = format!("{caller_id}/{}", scope.next_id);
        let next_id = scope.next_id + 1;
        {
            let mut scopes = self.lock_scopes();
            scopes.insert(
                caller_id.to_owned(),
                CallScope {
                    recorder: Arc::clone(&scope.recorder),
                    next_id,
                    holds_queue: scope.holds_queue,
                },
            );
        }

        let record = scope
            .recorder
            .start(&tool_call_id, name, &arguments, now_ms());
        self.host
            .emit(NestedToolExecutionEvent::Start {
                tool_call_id: tool_call_id.clone(),
                tool_name: name.to_owned(),
                arguments: JsonValue::Object(arguments.clone()),
                parent_tool_call_id: caller_id.to_owned(),
            })
            .await;

        // A nested call needs the exclusive queue when the agent is sequential, or when the nested tool
        // declares it; a call that already holds the queue does not wait on itself.
        let nested_is_sequential = self
            .host
            .tools()
            .iter()
            .find(|tool| tool.name() == name)
            .map(|tool| tool.execution_mode() == Some(dpi_agent::ToolExecutionMode::Sequential))
            .unwrap_or(false);
        let exclusive = !scope.holds_queue && (self.host.is_sequential() || nested_is_sequential);
        let guard = if exclusive {
            Some(self.exclusive.lock().await)
        } else {
            None
        };

        {
            let mut scopes = self.lock_scopes();
            scopes.insert(
                tool_call_id.clone(),
                CallScope {
                    recorder: Arc::clone(&scope.recorder),
                    next_id: 1,
                    holds_queue: scope.holds_queue || exclusive,
                },
            );
        }

        // The caller's own callback and the event both fire on a partial result, but the host's
        // `run_tool_call` takes a synchronous callback while an emit is async. So the callback queues
        // the partial and the queue is drained here: the order a handler observes is the same, and a
        // synchronous callback is what the tool pipeline can actually accept.
        let pending: Arc<Mutex<Vec<AgentToolResult>>> = Arc::new(Mutex::new(Vec::new()));
        let outcome = {
            let on_update = options.on_update.clone();
            // A second handle for the drain below: the closure moves its own, so the outer one stays
            // usable after `run_tool_call` returns.
            let drain_handle = Arc::clone(&pending);
            let pending = Arc::clone(&pending);
            let relay: Arc<dyn Fn(AgentToolResult) + Send + Sync> =
                Arc::new(move |partial: AgentToolResult| {
                    if let Some(callback) = &on_update {
                        callback(partial.clone());
                    }
                    pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .push(partial);
                });

            let result = self
                .host
                .run_tool_call(
                    &tool_call_id,
                    name,
                    arguments.clone(),
                    caller_id,
                    options.signal.clone(),
                    Some(Arc::clone(&relay)),
                )
                .await;
            self.lock_scopes().remove(&tool_call_id);
            drop(guard);

            // Drain before the awaits: holding a std guard across an await would block the task that
            // the awaited emit may itself need, so the queued partials are taken out first.
            let queued: Vec<AgentToolResult> = drain_handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .collect();
            for partial in queued {
                self.host
                    .emit(NestedToolExecutionEvent::Update {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: name.to_owned(),
                        arguments: JsonValue::Object(arguments.clone()),
                        partial_result: partial,
                        parent_tool_call_id: caller_id.to_owned(),
                    })
                    .await;
            }
            result
        };

        let text = text_of(&outcome.result);
        scope
            .recorder
            .finish(record, outcome.is_error, &text, now_ms());
        // A nested result is not persisted, so its usage is only counted through the recorder.
        if let Some(usage) = &outcome.result.usage {
            scope.recorder.add_usage(usage);
        }
        self.host
            .emit(NestedToolExecutionEvent::End {
                tool_call_id,
                tool_name: name.to_owned(),
                result: outcome.result.clone(),
                is_error: outcome.is_error,
                duration_ms: outcome.duration_ms,
                parent_tool_call_id: caller_id.to_owned(),
            })
            .await;
        outcome
    }

    /// Removes and returns the record of the nested calls a model-issued call made, `takeRecord`.
    #[must_use]
    pub fn take_record(&self, tool_call_id: &str) -> Option<NestedCallSummary> {
        let scope = self.lock_scopes().remove(tool_call_id);
        let scope = scope?;
        Some(NestedCallSummary {
            calls: scope.recorder.snapshot(),
            usage: scope.recorder.total_usage(),
        })
    }

    /// Forgets every scope, `clear`.
    pub fn clear(&self) {
        self.lock_scopes().clear();
    }

    fn lock_scopes(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, CallScope>> {
        self.scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The text one tool result contributes, which is the error text a record keeps.
#[must_use]
pub fn text_of(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            dpi_ai_core::content::UserContentBlock::Text(content) => Some(content.text.clone()),
            dpi_ai_core::content::UserContentBlock::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `errorText.slice(0, max)` in UTF-16 units, which is what the original's `slice` counts.
fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}
