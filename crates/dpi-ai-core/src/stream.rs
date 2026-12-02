// The assistant response event protocol and its stream.
//
// `types.ts` declares twelve event variants; `utils/event-stream.ts` makes them an async iterator
// that also owns a final-result promise. The protocol rules, from the original's doc comment:
//
//   * A successful stream emits `start` before any partial update and terminates with `done`.
//   * A stream may terminate directly with `error` when setup fails before generation starts; after
//     `start`, failures also terminate with `error`.
//   * Updates and `done` never appear before `start`.
//   * `partial` is the shared live response-so-far: the original pushes one mutable `output` object
//     into every event, so a consumer that has fallen behind the producer sees the later state. The
//     port's events carry snapshots; [`AssistantMessageEventStream::latest_usage`] exposes the
//     live usage for consumers that need the original's aliasing (the agent loop's
//     `message_update.usage`).
//   * Failures are events. There is no error channel: a failed response is an `error` event whose
//     `error` field is the terminal `AssistantMessage` with `stop_reason` `Error` or `Aborted`.
//
// ## Why a queue and not `Stream` or a trait object
//
// The original is push-based: a provider task calls `stream.push(event)` from an async function and
// the consumer awaits the iterator. Rust has three idiomatic shapes and none is a drop-in:
//
//   * `std`'s `Iterator` cannot await a producer.
//   * `futures::Stream` needs an executor (`futures` + a runtime), which the plan rules out: the
//     library must not hide a thread or an event loop.
//   * A callback (`FnMut(Event)`) inverts control and cannot express `await` on the consumer side.
//
// So the stream is an explicit queue with one producer and one consumer, which is what the
// original is underneath (`FifoQueue` for events plus `FifoQueue` for waiting resolvers).
// [`StreamSender::push`] never blocks; [`AssistantMessageEventStream::next`] returns `None` once the
// terminal event has been read. A caller driving the producer on a thread gets exactly the original's
// overlap; a caller driving it inline still gets the same event sequence. Because the queue is
// bounded by the producer's own pacing, backpressure is the producer's business, as `FifoQueue`'s
// unbounded buffering was.
//
// The terminal message is available two ways: the `done`/`error` event, which is what the original's
// iterator yields, and [`AssistantMessageEventStream::result`], mirroring `result()`'s promise. Both
// are populated from the same terminal event, so a consumer can read either.
//
// ## Timing
//
// `AssistantMessageEventStream` stamps `durationMs` on the terminal message, measured from the
// stream's creation on a monotonic clock. The clock is a parameter ([`StreamTiming`]) rather than
// `performance.now()`, following the plan's rule that the host owns the clock; `Timing::host` reads
// `Instant::now` for a caller that wants the original's behaviour without a test seam.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::content::ToolCall;
use crate::extra::Extra;
use crate::js_number::JsNumber;
use crate::message::AssistantMessage;
use crate::usage::Usage;

// The message model owns `StopReason`; the stream's `reason` members narrow it. Re-exported so a
// consumer of the stream does not have to import from `message`.
pub use crate::message::StopReason;

/// The `reason` of a `done` event: `Extract<StopReason, "stop" | "length" | "toolUse" | "deferred">`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DoneReason {
    /// The model finished its turn.
    Stop,
    /// The output token cap was reached.
    Length,
    /// The model asked for a tool call.
    ToolUse,
    /// The provider returned a durable handle for a later fetch.
    Deferred,
}

impl DoneReason {
    /// The `done` reason for a terminal stop reason, or `None` when it is not a `done` reason.
    #[must_use]
    pub fn from_stop_reason(reason: StopReason) -> Option<Self> {
        match reason {
            StopReason::Stop => Some(Self::Stop),
            StopReason::Length => Some(Self::Length),
            StopReason::ToolUse => Some(Self::ToolUse),
            StopReason::Deferred => Some(Self::Deferred),
            StopReason::Pending | StopReason::Error | StopReason::Aborted => None,
        }
    }

    /// The message-level stop reason this stands for.
    #[must_use]
    pub fn to_stop_reason(self) -> StopReason {
        match self {
            Self::Stop => StopReason::Stop,
            Self::Length => StopReason::Length,
            Self::ToolUse => StopReason::ToolUse,
            Self::Deferred => StopReason::Deferred,
        }
    }
}

/// The `reason` of an `error` event: `Extract<StopReason, "aborted" | "error">`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorReason {
    /// The request failed.
    Error,
    /// The caller cancelled the request.
    Aborted,
}

impl ErrorReason {
    /// The `error` reason for a terminal stop reason, or `None` when it is not an `error` reason.
    #[must_use]
    pub fn from_stop_reason(reason: StopReason) -> Option<Self> {
        match reason {
            StopReason::Error => Some(Self::Error),
            StopReason::Aborted => Some(Self::Aborted),
            _ => None,
        }
    }

    /// The message-level stop reason this stands for.
    #[must_use]
    pub fn to_stop_reason(self) -> StopReason {
        match self {
            Self::Error => StopReason::Error,
            Self::Aborted => StopReason::Aborted,
        }
    }
}

/// One event of the assistant response protocol.
///
/// Member order matches the original's object literals, so the serialised form of a value built by
/// an adapter matches what `JSON.stringify` would have produced for the same object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AssistantMessageEvent {
    /// The response started. Always the first event of a successful stream.
    #[serde(rename = "start")]
    Start {
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A text block was added. Its text is empty at this point.
    #[serde(rename = "text_start")]
    TextStart {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// More text arrived for the block at `contentIndex`.
    #[serde(rename = "text_delta")]
    TextDelta {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The text added.
        delta: String,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A text block is complete; `content` is authoritative.
    #[serde(rename = "text_end")]
    TextEnd {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The block's complete text.
        content: String,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A reasoning block was added. Its text is empty at this point unless it is redacted.
    #[serde(rename = "thinking_start")]
    ThinkingStart {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// More reasoning arrived for the block at `contentIndex`.
    #[serde(rename = "thinking_delta")]
    ThinkingDelta {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The text added.
        delta: String,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A reasoning block is complete; `content` is authoritative.
    #[serde(rename = "thinking_end")]
    ThinkingEnd {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The block's complete text.
        content: String,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A tool call was added. Its arguments are provider-specific at this point.
    #[serde(rename = "toolcall_start")]
    ToolCallStart {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// More of the tool call's argument JSON arrived.
    #[serde(rename = "toolcall_delta")]
    ToolCallDelta {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The JSON text added.
        delta: String,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A tool call is complete; `toolCall` is authoritative.
    #[serde(rename = "toolcall_end")]
    ToolCallEnd {
        /// Index into `partial.content`.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The complete call.
        #[serde(rename = "toolCall")]
        tool_call: ToolCall,
        /// The response so far.
        partial: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// The response completed successfully. Terminal.
    #[serde(rename = "done")]
    Done {
        /// Why it stopped.
        reason: DoneReason,
        /// The final message.
        message: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// The response failed or was cancelled. Terminal.
    #[serde(rename = "error")]
    Error {
        /// Why it stopped.
        reason: ErrorReason,
        /// The final message, carrying `errorMessage`.
        error: AssistantMessage,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
}

impl AssistantMessageEvent {
    /// Whether this event terminates the stream.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done { .. } | Self::Error { .. })
    }

    /// The terminal message this event carries, if it is terminal.
    ///
    /// This is the original's `extractResult`: `message` for `done`, `error` for `error`.
    #[must_use]
    pub fn terminal_message(&self) -> Option<&AssistantMessage> {
        match self {
            Self::Done { message, .. } => Some(message),
            Self::Error { error, .. } => Some(error),
            _ => None,
        }
    }

    /// The terminal message, consumed.
    #[must_use]
    pub fn into_terminal_message(self) -> Option<AssistantMessage> {
        match self {
            Self::Done { message, .. } => Some(message),
            Self::Error { error, .. } => Some(error),
            _ => None,
        }
    }

    /// The `partial` member every non-terminal update carries.
    #[must_use]
    pub fn partial(&self) -> Option<&AssistantMessage> {
        match self {
            Self::Start { partial, .. }
            | Self::TextStart { partial, .. }
            | Self::TextDelta { partial, .. }
            | Self::TextEnd { partial, .. }
            | Self::ThinkingStart { partial, .. }
            | Self::ThinkingDelta { partial, .. }
            | Self::ThinkingEnd { partial, .. }
            | Self::ToolCallStart { partial, .. }
            | Self::ToolCallDelta { partial, .. }
            | Self::ToolCallEnd { partial, .. } => Some(partial),
            Self::Done { .. } | Self::Error { .. } => None,
        }
    }

    /// The wire name of this event, for logs and error messages.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Start { .. } => "start",
            Self::TextStart { .. } => "text_start",
            Self::TextDelta { .. } => "text_delta",
            Self::TextEnd { .. } => "text_end",
            Self::ThinkingStart { .. } => "thinking_start",
            Self::ThinkingDelta { .. } => "thinking_delta",
            Self::ThinkingEnd { .. } => "thinking_end",
            Self::ToolCallStart { .. } => "toolcall_start",
            Self::ToolCallDelta { .. } => "toolcall_delta",
            Self::ToolCallEnd { .. } => "toolcall_end",
            Self::Done { .. } => "done",
            Self::Error { .. } => "error",
        }
    }
}

/// The clocks a stream reads: one comparable to a message's `timestamp`, one for the delta.
///
/// The original uses two clocks for two jobs, and so does this:
///
///   * `#startedAt = Date.now()` decides whether a message predates the stream. That comparison is
///     against `message.timestamp`, also epoch milliseconds, so this clock has to be epoch-based.
///   * `#startedAtMonotonic = performance.now()` measures the duration, so a system clock
///     adjustment during a response cannot produce a negative or absurd `durationMs`.
///
/// Splitting them is what makes [`StreamTiming::frozen`] usable in a test: both readings are 0, so a
/// message with a real timestamp always looks newer than the stream and gets `0` as its duration
/// instead of a fabricated number.
#[derive(Clone, Copy, Debug)]
pub struct StreamTiming {
    epoch_ms: fn() -> JsNumber,
    monotonic_ms: fn() -> JsNumber,
}

impl StreamTiming {
    /// The host's clocks: `SystemTime` for the epoch reading, `Instant` for the duration.
    #[must_use]
    pub const fn host() -> Self {
        Self {
            epoch_ms: host_epoch_ms,
            monotonic_ms: host_monotonic_ms,
        }
    }

    /// A fixed clock: every reading is `0`, so a timed message gets `durationMs: 0`.
    #[must_use]
    pub const fn frozen() -> Self {
        Self {
            epoch_ms: zero_ms,
            monotonic_ms: zero_ms,
        }
    }

    /// A clock built from two readings, for a caller that drives time itself.
    #[must_use]
    pub const fn from_fns(epoch_ms: fn() -> JsNumber, monotonic_ms: fn() -> JsNumber) -> Self {
        Self {
            epoch_ms,
            monotonic_ms,
        }
    }

    /// The epoch reading, comparable to an `AssistantMessage.timestamp`.
    #[must_use]
    pub fn now_epoch(self) -> JsNumber {
        (self.epoch_ms)()
    }

    /// The monotonic reading, only ever subtracted from another reading of itself.
    #[must_use]
    pub fn now_monotonic(self) -> JsNumber {
        (self.monotonic_ms)()
    }
}

impl Default for StreamTiming {
    fn default() -> Self {
        Self::host()
    }
}

fn host_epoch_ms() -> JsNumber {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    JsNumber::new(since_epoch.as_secs_f64() * 1000.0)
}

fn host_monotonic_ms() -> JsNumber {
    // `Instant` has no epoch of its own, so this anchors on a process-wide start; the value is only
    // ever subtracted from another reading of the same clock.
    use std::sync::OnceLock;
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    JsNumber::new(origin.elapsed().as_secs_f64() * 1000.0)
}

fn zero_ms() -> JsNumber {
    JsNumber::new(0.0)
}

/// The producer half of an [`AssistantMessageEventStream`].
///
/// `push` never blocks and is ignored once the stream is finished, as the original's is.
#[derive(Clone, Debug)]
pub struct StreamSender {
    shared: Arc<StreamShared>,
}

impl StreamSender {
    /// Queues an event.
    ///
    /// Events after a terminal one are dropped, matching the original's `if (this.done) return`.
    /// A terminal event is timed and recorded as the result before the consumer can observe it.
    pub fn push(&self, event: AssistantMessageEvent) {
        let mut state = self
            .shared
            .state
            .lock()
            .expect("stream state is never poisoned");
        if state.finished {
            return;
        }
        let event = self.shared.time_terminal(event);
        if event.is_terminal() {
            state.finished = true;
        }
        if let Some(message) = event.terminal_message() {
            state.result = Some(message.clone());
        }
        if let Some(partial) = event.partial().or_else(|| event.terminal_message()) {
            state.latest_usage = Some(partial.usage.clone());
        }
        state.events.push_back(event);
    }

    /// Finishes the stream with an optional result, mirroring `end(result?)`.
    ///
    /// When `result` is given it becomes the stream's result even though no terminal event carried
    /// it; the original uses this for adapters that push `done` and then `end()` with the same
    /// message. A stream already finished by a terminal event ignores the call, and a stream ended
    /// this way yields no further events.
    pub fn end(&self, result: Option<AssistantMessage>) {
        let mut state = self
            .shared
            .state
            .lock()
            .expect("stream state is never poisoned");
        match result {
            Some(message) if !state.finished => {
                let message = self.shared.time_message(message);
                state.finished = true;
                state.latest_usage = Some(message.usage.clone());
                state.result = Some(message);
            }
            Some(message) => {
                if state.result.is_none() {
                    let message = self.shared.time_message(message);
                    state.latest_usage = Some(message.usage.clone());
                    state.result = Some(message);
                }
            }
            None => {
                state.finished = true;
            }
        }
    }

    /// Whether the stream has a terminal event or an explicit `end`.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("stream state is never poisoned")
            .finished
    }
}

/// The consumer half: the events of one assistant response, in order.
///
/// Cloneable so a UI can hold one handle while the caller keeps another; both read the same queue,
/// so cloning is for sharing one consumer, not for fanning out.
#[derive(Clone, Debug)]
pub struct AssistantMessageEventStream {
    shared: Arc<StreamShared>,
}

impl AssistantMessageEventStream {
    /// A stream and its producer handle.
    #[must_use]
    pub fn new(timing: StreamTiming) -> (StreamSender, Self) {
        let shared = Arc::new(StreamShared {
            state: Mutex::new(StreamState {
                events: VecDeque::new(),
                finished: false,
                result: None,
                latest_usage: None,
            }),
            started_at_ms: timing.now_epoch(),
            started_at_monotonic_ms: timing.now_monotonic(),
            timing,
            cancelled: Arc::new(AtomicBool::new(false)),
        });
        (
            StreamSender {
                shared: Arc::clone(&shared),
            },
            Self { shared },
        )
    }

    /// A stream on the host clock.
    #[must_use]
    pub fn host_clock() -> (StreamSender, Self) {
        Self::new(StreamTiming::host())
    }

    /// The next event, or `None` once the stream is finished and drained.
    ///
    /// This is the original's `[Symbol.asyncIterator]` body without the `await`: a caller that has
    /// pushed everything reads the same sequence a consumer would have awaited.
    pub fn next(&self) -> Option<AssistantMessageEvent> {
        let mut state = self
            .shared
            .state
            .lock()
            .expect("stream state is never poisoned");
        state.events.pop_front()
    }

    /// The provider's latest usage, as of its last push.
    ///
    /// The original pushes one mutable `output` object into every event, so a consumer that reads an
    /// event after the producer has advanced sees the advanced usage (the producer replaces it when a
    /// chunk reports one). The port's events carry snapshots, so this keeps the live value separately:
    /// `message_update`'s wire `usage` is the only member the JSON and RPC protocols keep, and a
    /// consumer that has fallen behind saw the final usage on every delta. A consumer that keeps up
    /// gets the same value as the event's own `partial`.
    #[must_use]
    pub fn latest_usage(&self) -> Option<Usage> {
        self.shared
            .state
            .lock()
            .expect("stream state is never poisoned")
            .latest_usage
            .clone()
    }

    /// The terminal message, once one has been produced.
    ///
    /// Mirrors `result()`'s promise, already resolved: `None` while the response is in flight or
    /// when the stream ended without a message.
    #[must_use]
    pub fn result(&self) -> Option<AssistantMessage> {
        self.shared
            .state
            .lock()
            .expect("stream state is never poisoned")
            .result
            .clone()
    }

    /// Whether a terminal event has been pushed or `end` was called.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.shared
            .state
            .lock()
            .expect("stream state is never poisoned")
            .finished
    }

    /// The cancellation flag a producer should poll between chunks.
    ///
    /// The original passes an `AbortSignal` through the request options; the port exposes the same
    /// thing as a token shared by producer and caller, because the signal is behaviour, not data.
    #[must_use]
    pub fn cancel_token(&self) -> CancelToken {
        CancelToken {
            cancelled: Arc::clone(self.shared.cancelled_handle()),
        }
    }

    /// Whether cancelling was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.shared.cancelled.load(Ordering::Relaxed)
    }
}

/// A shared "the caller cancelled" flag.
///
/// The original's `AbortSignal` is a one-way notification; this is the same, with no callback
/// registry because nothing here can call back into an executor.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
}

impl CancelToken {
    /// A fresh, uncancelled token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation. Idempotent.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether cancellation was requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct StreamShared {
    state: Mutex<StreamState>,
    /// When the stream was created, on the epoch clock: compared with `message.timestamp`.
    started_at_ms: JsNumber,
    /// When the stream was created, on the monotonic clock: the origin for `durationMs`.
    started_at_monotonic_ms: JsNumber,
    timing: StreamTiming,
    cancelled: Arc<AtomicBool>,
}

impl StreamShared {
    /// Stamps `durationMs` on a terminal message, under the original's rules:
    ///
    ///   * never when the message already has a duration,
    ///   * never when its `timestamp` predates the stream (a forwarded response started elsewhere,
    ///     such as a deferred result fetched later).
    ///
    /// The original also skips a stream that is already `done`; `StreamSender::push` has already
    /// returned in that case, so the guard is at the call site.
    fn time_terminal(&self, event: AssistantMessageEvent) -> AssistantMessageEvent {
        match event {
            AssistantMessageEvent::Done {
                reason,
                message,
                extra,
            } => AssistantMessageEvent::Done {
                reason,
                message: self.time_message(message),
                extra,
            },
            AssistantMessageEvent::Error {
                reason,
                error,
                extra,
            } => AssistantMessageEvent::Error {
                reason,
                error: self.time_message(error),
                extra,
            },
            other => other,
        }
    }

    fn time_message(&self, mut message: AssistantMessage) -> AssistantMessage {
        if message.duration_ms.is_some() {
            return message;
        }
        if message.timestamp < self.started_at_ms {
            return message;
        }
        let elapsed = self.timing.now_monotonic().get() - self.started_at_monotonic_ms.get();
        // `Math.max(0, Math.round(...))`: a clock that went backwards yields 0, not a negative
        // duration.
        message.duration_ms = Some(JsNumber::new(elapsed.max(0.0).round()));
        message
    }

    fn cancelled_handle(&self) -> &Arc<AtomicBool> {
        &self.cancelled
    }
}

#[derive(Debug)]
struct StreamState {
    events: VecDeque<AssistantMessageEvent>,
    finished: bool,
    result: Option<AssistantMessage>,
    /// The provider's latest usage: what the original's aliased `output` shows a consumer that has
    /// fallen behind the producer.
    latest_usage: Option<Usage>,
}
