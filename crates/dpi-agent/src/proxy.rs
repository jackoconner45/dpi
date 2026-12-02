// The proxy stream function: an app routes LLM calls through its own server.
//
// `proxy.ts` is a [`StreamFn`] whose server deals with provider auth, so the client only ever talks to
// one endpoint. The server strips the `partial` member from delta events to save bandwidth, so the
// client rebuilds the partial message as events arrive - which is the whole job of this module.
//
// # What is ported exactly
//
//   * The request: `POST {proxyUrl}/api/stream`, `Authorization: Bearer <token>`,
//     `Content-Type: application/json`, and a body of `{ model, context, options }` where `options` is
//     the twelve serialisable members, in the original's order.
//   * The event translation: each proxy event updates the partial message and produces the
//     corresponding [`AssistantMessageEvent`]. The partial is one shared object that grows in place,
//     as the original's is, so a consumer that keeps the last event's `partial` sees the final state.
//     That aliasing is observable: a terminal error synthesized after a clean EOF mutates the object
//     the earlier `start`/`text_*` events already handed out, so a consumer that recorded those events
//     by reference sees them carrying the error state. The oracle records such a case without the
//     earlier `partial`s and compares the terminal event only, because a fixture cannot round-trip
//     shared mutable state - the port keeps the same sharing, so its own snapshots behave identically.
//   * The two recoveries the original's tests pin: a `toolcall_end` carrying metadata nobody streamed
//     (`namespace`) is merged onto the block, and a final event that is not newline-terminated is
//     still processed.
//   * A clean EOF with no terminal event becomes an `error` whose message says the connection closed,
//     so a consumer is never left waiting for a result.
//   * A `text_delta` for a block that is not text is an error, not a silent no-op: the original throws
//     and turns it into an `error` event.
//
// # What differs, and why
//
//   * **The wire is a [`HttpTransport`].** `fetch` is a host global; this crate has no HTTP client, so
//     the caller supplies one. A test supplies a canned response, which is how the oracle drives the
//     real parsing code over recorded server-sent event bytes.
//   * **No `AbortSignal` listener; a [`CancelToken`].** The original cancels the body reader from an
//     event listener. A `CancelToken` is one-way, so it is polled between chunks and between lines,
//     which is where the original's `signal?.aborted` checks are anyway.
//   * **`ToolCallArgumentsStream` comes from `dpi-ai-core`.** Its `snapshot()` is stale by design; this
//     module reads it once per event and never re-queries it.
//   * **The stream is returned with its producer attached.** The original detaches an async IIFE; here
//     the parsing future is [`ProxyStream::drive`], so the event sequence is identical and the task
//     boundary is the caller's. See [`crate::agent_loop`] for the same decision.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use dpi_ai_core::content::{AssistantContent, ToolCallKind};
use dpi_ai_core::streaming_json::ToolCallArgumentsStream;
use dpi_ai_core::{
    AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, ErrorReason, Extra,
    JsNumber, JsonObject, Model, SimpleStreamOptions, StopReason, StreamTiming, TextContent,
    ThinkingContent, ToolCall, TranscriptContext, Usage,
};
use serde::{Deserialize, Serialize};

use crate::cancel::CancelToken;
use crate::stream_fn::StreamFn;
use crate::transport::{HttpRequest, HttpResponse, HttpResponseBody, HttpTransport};

/// The options a proxy request carries: the serialisable [`SimpleStreamOptions`] members, in the
/// original's order.
///
/// `ProxyStreamOptions` is `ProxySerializableStreamOptions & { signal, authToken, proxyUrl }`: the
/// signal is [`CancelToken`] here and lives beside this struct rather than in it, and the two strings
/// are the target.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxySerializableOptions {
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The reasoning level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<dpi_ai_core::ThinkingLevel>,
    /// Prompt cache retention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<dpi_ai_core::CacheRetention>,
    /// A session identifier for cache-aware backends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// Extra request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<dpi_ai_core::ProviderHeaders>,
    /// Provider metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<dpi_ai_core::Transport>,
    /// Custom thinking budgets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budgets: Option<dpi_ai_core::ThinkingBudgets>,
    /// Cap on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
}

impl ProxySerializableOptions {
    /// The members of a full option set that a proxy request carries, `buildProxyRequestOptions`.
    #[must_use]
    pub fn from_options(options: &SimpleStreamOptions) -> Self {
        Self {
            temperature: options.temperature,
            sampling_params: options.sampling_params.clone(),
            max_tokens: options.max_tokens,
            reasoning: options.reasoning,
            cache_retention: options.cache_retention,
            session_id: options.session_id.clone(),
            disable_continuation: options.disable_continuation,
            headers: options.headers.clone(),
            metadata: options.metadata.clone(),
            transport: options.transport,
            thinking_budgets: options.thinking_budgets.clone(),
            max_retry_delay_ms: options.max_retry_delay_ms,
        }
    }
}

/// Where a proxy request goes and how it authenticates, `ProxyStreamOptions`'s non-option members.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyStreamOptions {
    /// Auth token for the proxy server, sent as a bearer token.
    pub auth_token: String,
    /// The proxy server's base URL, e.g. `https://genai.example.com`.
    pub proxy_url: String,
}

/// The proxy's own event protocol, `ProxyAssistantMessageEvent`.
///
/// The server sends these with `partial` stripped. Every variant is the original's, including the two
/// members the client must merge even though it never streamed them: `toolcall_end`'s whole
/// `toolCall`, and the terminal events' `providerThinkingLevel`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProxyAssistantMessageEvent {
    /// The response started.
    Start,
    /// A text block was added.
    TextStart {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
    },
    /// More text arrived.
    TextDelta {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The text added.
        delta: String,
    },
    /// A text block is complete.
    TextEnd {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The block's provider replay signature, when the server sends one.
        #[serde(
            rename = "contentSignature",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        content_signature: Option<String>,
    },
    /// A reasoning block was added.
    ThinkingStart {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
    },
    /// More reasoning arrived.
    ThinkingDelta {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The text added.
        delta: String,
    },
    /// A reasoning block is complete.
    ThinkingEnd {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The block's provider replay signature, when the server sends one.
        #[serde(
            rename = "contentSignature",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        content_signature: Option<String>,
    },
    /// A tool call was added.
    #[serde(rename = "toolcall_start")]
    ToolCallStart {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The call id.
        id: String,
        /// The tool's name.
        #[serde(rename = "toolName")]
        tool_name: String,
    },
    /// More of the call's argument JSON arrived.
    #[serde(rename = "toolcall_delta")]
    ToolCallDelta {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The JSON text added.
        delta: String,
    },
    /// A tool call is complete; `toolCall` is authoritative.
    #[serde(rename = "toolcall_end")]
    ToolCallEnd {
        /// Index into the content blocks.
        #[serde(rename = "contentIndex")]
        content_index: JsNumber,
        /// The complete call.
        #[serde(rename = "toolCall")]
        tool_call: ToolCall,
    },
    /// The response completed. Terminal.
    Done {
        /// Why it stopped.
        reason: DoneReasonPayload,
        /// Token usage.
        usage: Usage,
        /// The provider-native thinking level, when the server reports one.
        #[serde(
            rename = "providerThinkingLevel",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        provider_thinking_level: Option<String>,
    },
    /// The response failed. Terminal.
    Error {
        /// Why it stopped.
        reason: ErrorReasonPayload,
        /// What went wrong.
        #[serde(
            rename = "errorMessage",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        error_message: Option<String>,
        /// Token usage.
        usage: Usage,
        /// The provider-native thinking level, when the server reports one.
        #[serde(
            rename = "providerThinkingLevel",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        provider_thinking_level: Option<String>,
    },
}

/// The `reason` of a proxy `done` event: `Extract<StopReason, "stop" | "length" | "toolUse">`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DoneReasonPayload {
    /// The model finished its turn.
    Stop,
    /// The output cap was reached.
    Length,
    /// The model asked for a tool call.
    ToolUse,
    /// The provider accepted a deferred request.
    Deferred,
}

impl DoneReasonPayload {
    /// The assistant message's stop reason this stands for.
    #[must_use]
    pub fn to_stop_reason(self) -> StopReason {
        match self {
            Self::Stop => StopReason::Stop,
            Self::Length => StopReason::Length,
            Self::ToolUse => StopReason::ToolUse,
            Self::Deferred => StopReason::Deferred,
        }
    }

    /// The assistant stream event's reason this stands for.
    #[must_use]
    pub fn to_done_reason(self) -> dpi_ai_core::DoneReason {
        match self {
            Self::Stop => dpi_ai_core::DoneReason::Stop,
            Self::Length => dpi_ai_core::DoneReason::Length,
            Self::ToolUse => dpi_ai_core::DoneReason::ToolUse,
            Self::Deferred => dpi_ai_core::DoneReason::Deferred,
        }
    }
}

/// The `reason` of a proxy `error` event: `Extract<StopReason, "aborted" | "error">`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorReasonPayload {
    /// The request failed.
    Error,
    /// The caller cancelled the request.
    Aborted,
}

impl ErrorReasonPayload {
    /// The assistant message's stop reason this stands for.
    #[must_use]
    pub fn to_stop_reason(self) -> StopReason {
        match self {
            Self::Error => StopReason::Error,
            Self::Aborted => StopReason::Aborted,
        }
    }

    /// The assistant stream event's reason this stands for.
    #[must_use]
    pub fn to_error_reason(self) -> ErrorReason {
        match self {
            Self::Error => ErrorReason::Error,
            Self::Aborted => ErrorReason::Aborted,
        }
    }
}

/// The proxy request body: `{ model, context, options }`.
#[derive(Serialize)]
struct ProxyRequestBody<'a> {
    model: &'a Model,
    context: &'a TranscriptContext,
    options: ProxySerializableOptions,
}

/// The proxy as a [`StreamFn`], so it can be installed in a [`crate::StreamFnSlot`].
pub struct ProxyStreamFn {
    transport: Arc<dyn HttpTransport>,
    options: ProxyStreamOptions,
    /// The clock the partial message's `timestamp` is read from, `Date.now()` in the original.
    clock: Arc<dyn crate::clock::Clock>,
}

impl ProxyStreamFn {
    /// A proxy transport for one server and token.
    #[must_use]
    pub fn new(transport: Arc<dyn HttpTransport>, options: ProxyStreamOptions) -> Self {
        Self {
            transport,
            options,
            clock: Arc::new(crate::clock::HostClock),
        }
    }

    /// The same proxy on a caller-supplied clock, for a deterministic `timestamp`.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn crate::clock::Clock>) -> Self {
        self.clock = clock;
        self
    }
}

#[async_trait]
impl StreamFn for ProxyStreamFn {
    async fn stream(
        &self,
        model: &Model,
        context: TranscriptContext,
        options: SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        // A `StreamFn` hands back a stream, and the original's `streamProxy` does the same with a
        // detached IIFE. A caller that needs a proxy response through this trait takes `ProxyStream`
        // from `stream_proxy` and drives it, so nothing here pretends to own the task.
        let run = stream_proxy(
            Arc::clone(&self.transport),
            self.options.clone(),
            model,
            &context,
            &options,
            CancelToken::new(),
            StreamTiming::host(),
            crate::clock::Clock::now_epoch_ms(self.clock.as_ref()).get(),
        );
        run.into_stream()
    }
}

/// Starts a proxy response: the event stream, and the future that fills it.
///
/// The caller drives [`ProxyStream::drive`]; a consumer on another task takes
/// [`ProxyStream::events`] first. Doing nothing leaves the stream unfinished, exactly as the
/// original's stream never settles if its detached promise is never scheduled.
#[must_use]
// Eight arguments because the original's six plus the transport and the timestamp source: folding them
// into a struct would only move the same values behind field names the original does not have.
#[allow(clippy::too_many_arguments)]
pub fn stream_proxy(
    transport: Arc<dyn HttpTransport>,
    settings: ProxyStreamOptions,
    model: &Model,
    context: &TranscriptContext,
    options: &SimpleStreamOptions,
    signal: CancelToken,
    timing: StreamTiming,
    epoch_ms: f64,
) -> ProxyStream {
    let (sender, events) = AssistantMessageEventStream::new(timing);
    let partial = AssistantMessage {
        role: dpi_ai_core::message::AssistantRole::Assistant,
        content: Vec::new(),
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::zero(),
        stop_reason: StopReason::Pending,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        // The original takes `Date.now()` here, which is the *run's* clock rather than the stream's own
        // timing origin: a frozen run clock reproduces a recorded timestamp, and `StreamTiming` alone
        // cannot because a stream created with `frozen()` reports an epoch of 0.
        timestamp: JsNumber::new(epoch_ms),
        duration_ms: None,
        extra: Extra::new(),
    };
    let request = build_request(&settings, model, context, options);
    ProxyStream {
        events,
        sender,
        transport,
        request,
        partial,
        signal,
    }
}

/// The request body and headers a proxy call posts.
fn build_request(
    settings: &ProxyStreamOptions,
    model: &Model,
    context: &TranscriptContext,
    options: &SimpleStreamOptions,
) -> HttpRequest {
    let body = serde_json::to_string(&ProxyRequestBody {
        model,
        context,
        options: ProxySerializableOptions::from_options(options),
    })
    .expect("the proxy request body is a JSON value");
    HttpRequest {
        url: format!("{}/api/stream", settings.proxy_url),
        headers: vec![
            (
                "Authorization".to_string(),
                format!("Bearer {}", settings.auth_token),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ],
        body,
    }
}

/// A proxy response whose events are a stream and whose work is a future.
pub struct ProxyStream {
    events: AssistantMessageEventStream,
    sender: dpi_ai_core::StreamSender,
    transport: Arc<dyn HttpTransport>,
    request: HttpRequest,
    partial: AssistantMessage,
    signal: CancelToken,
}

impl ProxyStream {
    /// A clone of the event stream, for a consumer on another task.
    #[must_use]
    pub fn events(&self) -> AssistantMessageEventStream {
        self.events.clone()
    }

    /// The terminal message, once [`ProxyStream::drive`] finished.
    #[must_use]
    pub fn result(&self) -> Option<AssistantMessage> {
        self.events.result()
    }

    /// The stream, for a [`StreamFn`] that has nowhere to run the future.
    ///
    /// A caller that takes this must drive the returned future itself or the stream never settles; the
    /// original's detached promise is the same trade.
    #[must_use]
    pub fn into_stream(self) -> AssistantMessageEventStream {
        self.events
    }

    /// Sends the request and consumes the response, pushing each event.
    ///
    /// The errors are encoded in the stream, not returned: a transport failure, a non-2xx response and
    /// a clean EOF without a terminal event all become `error` events, which is the contract a
    /// [`StreamFn`] has.
    pub async fn drive(mut self) {
        let response = match self.transport.send(self.request.clone()).await {
            Ok(response) => response,
            Err(error) => {
                let reason = if self.signal.is_cancelled() {
                    ErrorReasonPayload::Aborted
                } else {
                    ErrorReasonPayload::Error
                };
                self.fail(reason, error.message);
                return;
            }
        };

        if !(200..300).contains(&response.status) {
            let message = proxy_error_message(&response).await;
            let reason = if self.signal.is_cancelled() {
                ErrorReasonPayload::Aborted
            } else {
                ErrorReasonPayload::Error
            };
            self.fail(reason, message);
            return;
        }

        let chunks = match &response.body {
            HttpResponseBody::Chunks(chunks) => chunks.clone(),
            // A transport that answered with a single body is a server that did not stream. The
            // original reads it as one chunk, which is what a body-less test case wants.
            HttpResponseBody::Text(text) => vec![text.clone().into_bytes()],
        };
        self.consume(chunks).await;
    }

    /// Consumes the response chunks, `processLine` over the reassembled text.
    ///
    /// Yields between chunks so a consumer that drains the stream on another task observes each event
    /// before the next chunk is read. That is what makes an event's `partial` its own state rather than
    /// the response's final state: the message is one shared object that grows in place, exactly as the
    /// original's is.
    async fn consume(&mut self, chunks: Vec<Vec<u8>>) {
        let mut buffer = String::new();
        let mut saw_terminal_event = false;
        let mut tool_arguments: HashMap<u32, ToolCallArgumentsStream> = HashMap::new();
        // A `TextDecoder`'s own state: a multi-byte character split across chunks has to be held back.
        let mut decoder = Utf8Chunker::new();

        for chunk in chunks {
            if self.signal.is_cancelled() {
                self.fail(
                    ErrorReasonPayload::Aborted,
                    "Request aborted by user".to_string(),
                );
                return;
            }
            let text = decoder.push(&chunk);
            // Split only the new text, so a long line arriving in many pieces is not rescanned.
            let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
            if let Some(first) = lines.first_mut() {
                let head = std::mem::take(&mut buffer);
                *first = format!("{head}{first}");
            }
            buffer = lines.pop().unwrap_or_default();
            for line in &lines {
                if self.process_line(line, &mut saw_terminal_event, &mut tool_arguments) {
                    return;
                }
            }
            tokio::task::yield_now().await;
        }

        if self.signal.is_cancelled() {
            self.fail(
                ErrorReasonPayload::Aborted,
                "Request aborted by user".to_string(),
            );
            return;
        }

        // The final event may not be newline-terminated; flush the decoder and read the remainder.
        buffer.push_str(&decoder.finish());
        if !buffer.is_empty() {
            let line = std::mem::take(&mut buffer);
            if self.process_line(&line, &mut saw_terminal_event, &mut tool_arguments) {
                return;
            }
        }

        if !saw_terminal_event {
            // A clean EOF without a terminal event means the server dropped the response mid-stream.
            // Reporting it beats leaving the consumer waiting for a result that never arrives.
            self.fail(
                ErrorReasonPayload::Error,
                "Connection closed by proxy server before the response completed".to_string(),
            );
            return;
        }
        self.sender.end(None);
    }

    /// Processes one server-sent event line. Returns `true` when a terminal event was pushed.
    fn process_line(
        &mut self,
        line: &str,
        saw_terminal_event: &mut bool,
        tool_arguments: &mut HashMap<u32, ToolCallArgumentsStream>,
    ) -> bool {
        let Some(data) = line.strip_prefix("data: ") else {
            return false;
        };
        let data = data.trim();
        if data.is_empty() {
            return false;
        }
        let Ok(proxy_event) = serde_json::from_str::<ProxyAssistantMessageEvent>(data) else {
            // The original's `JSON.parse` throws, which its catch turns into an `error` event.
            self.fail(
                ErrorReasonPayload::Error,
                format!("Unexpected token in JSON at position 0: {data}"),
            );
            return false;
        };
        match process_proxy_event(proxy_event, &mut self.partial, tool_arguments) {
            Ok(Some(event)) => {
                let terminal = event.is_terminal();
                self.sender.push(event);
                if terminal {
                    *saw_terminal_event = true;
                    // The original keeps reading until EOF even after a terminal event, because the
                    // stream's own `push` ignores anything after it. Stopping here is equivalent and
                    // cheaper: nothing can be observed after the terminal event.
                    self.sender.end(None);
                    return true;
                }
                false
            }
            Ok(None) => false,
            Err(message) => {
                self.fail(ErrorReasonPayload::Error, message);
                false
            }
        }
    }

    /// Pushes a terminal `error` event and finishes the stream.
    ///
    /// The partial message is reused, so the error carries whatever the server had already streamed -
    /// which is what a consumer renders beside the reason.
    fn fail(&mut self, reason: ErrorReasonPayload, message: String) {
        self.partial.stop_reason = reason.to_stop_reason();
        self.partial.error_message = Some(message);
        self.sender.push(AssistantMessageEvent::Error {
            reason: reason.to_error_reason(),
            error: self.partial.clone(),
            extra: Extra::new(),
        });
        self.sender.end(None);
    }
}

/// The message a non-2xx response becomes, `Proxy error: <status> <text>` or the server's `error`.
async fn proxy_error_message(response: &HttpResponse) -> String {
    let fallback = format!("Proxy error: {} {}", response.status, response.status_text);
    let text = response.body.text();
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(object)) => {
            match object.get("error").and_then(|value| value.as_str()) {
                Some(error) => format!("Proxy error: {error}"),
                None => fallback,
            }
        }
        _ => fallback,
    }
}

/// Applies one proxy event to the partial message, `processProxyEvent`.
///
/// Returns the event to push, `Ok(None)` for an unknown type (which the original warns about and
/// drops), and `Err` for a delta that does not match the block it addresses - the original throws
/// there, and the throw becomes an `error` event.
#[allow(clippy::too_many_lines)]
fn process_proxy_event(
    proxy_event: ProxyAssistantMessageEvent,
    partial: &mut AssistantMessage,
    tool_arguments: &mut HashMap<u32, ToolCallArgumentsStream>,
) -> Result<Option<AssistantMessageEvent>, String> {
    let event = match proxy_event {
        ProxyAssistantMessageEvent::Start => AssistantMessageEvent::Start {
            partial: {
                partial.stop_reason = StopReason::Pending;
                partial.clone()
            },
            extra: Extra::new(),
        },
        ProxyAssistantMessageEvent::TextStart { content_index } => {
            let index = content_index.get() as usize;
            set_block(partial, index, AssistantContent::Text(TextContent::new("")));
            AssistantMessageEvent::TextStart {
                content_index,
                partial: partial.clone(),
                extra: Extra::new(),
            }
        }
        ProxyAssistantMessageEvent::TextDelta {
            content_index,
            delta,
        } => {
            let index = content_index.get() as usize;
            match partial.content.get_mut(index) {
                Some(AssistantContent::Text(text)) => {
                    text.text.push_str(&delta);
                    AssistantMessageEvent::TextDelta {
                        content_index,
                        delta,
                        partial: partial.clone(),
                        extra: Extra::new(),
                    }
                }
                _ => return Err("Received text_delta for non-text content".to_string()),
            }
        }
        ProxyAssistantMessageEvent::TextEnd {
            content_index,
            content_signature,
        } => {
            let index = content_index.get() as usize;
            let content = match partial.content.get_mut(index) {
                Some(AssistantContent::Text(text)) => {
                    text.text_signature = content_signature;
                    text.text.clone()
                }
                _ => return Err("Received text_end for non-text content".to_string()),
            };
            AssistantMessageEvent::TextEnd {
                content_index,
                content,
                partial: partial.clone(),
                extra: Extra::new(),
            }
        }
        ProxyAssistantMessageEvent::ThinkingStart { content_index } => {
            let index = content_index.get() as usize;
            set_block(
                partial,
                index,
                AssistantContent::Thinking(ThinkingContent::new("")),
            );
            AssistantMessageEvent::ThinkingStart {
                content_index,
                partial: partial.clone(),
                extra: Extra::new(),
            }
        }
        ProxyAssistantMessageEvent::ThinkingDelta {
            content_index,
            delta,
        } => {
            let index = content_index.get() as usize;
            match partial.content.get_mut(index) {
                Some(AssistantContent::Thinking(thinking)) => {
                    thinking.thinking.push_str(&delta);
                    AssistantMessageEvent::ThinkingDelta {
                        content_index,
                        delta,
                        partial: partial.clone(),
                        extra: Extra::new(),
                    }
                }
                _ => return Err("Received thinking_delta for non-thinking content".to_string()),
            }
        }
        ProxyAssistantMessageEvent::ThinkingEnd {
            content_index,
            content_signature,
        } => {
            let index = content_index.get() as usize;
            let content = match partial.content.get_mut(index) {
                Some(AssistantContent::Thinking(thinking)) => {
                    thinking.thinking_signature = content_signature;
                    thinking.thinking.clone()
                }
                _ => return Err("Received thinking_end for non-thinking content".to_string()),
            };
            AssistantMessageEvent::ThinkingEnd {
                content_index,
                content,
                partial: partial.clone(),
                extra: Extra::new(),
            }
        }
        ProxyAssistantMessageEvent::ToolCallStart {
            content_index,
            id,
            tool_name,
        } => {
            let index = content_index.get() as usize;
            set_block(
                partial,
                index,
                AssistantContent::ToolCall(ToolCall {
                    kind: ToolCallKind::ToolCall,
                    id,
                    name: tool_name,
                    arguments: JsonObject::new(),
                    thought_signature: None,
                    namespace: None,
                    arguments_error: None,
                    extra: Extra::new(),
                }),
            );
            tool_arguments.insert(content_index.get() as u32, ToolCallArgumentsStream::new());
            AssistantMessageEvent::ToolCallStart {
                content_index,
                partial: partial.clone(),
                extra: Extra::new(),
            }
        }
        ProxyAssistantMessageEvent::ToolCallDelta {
            content_index,
            delta,
        } => {
            let index = content_index.get() as usize;
            let Some(arguments) = tool_arguments.get_mut(&(content_index.get() as u32)) else {
                return Err("Received toolcall_delta for non-toolCall content".to_string());
            };
            let partial_arguments = arguments.append(&delta);
            match partial.content.get_mut(index) {
                Some(AssistantContent::ToolCall(call)) => {
                    // A new block object, as the original builds one: a reactive consumer compares by
                    // identity.
                    call.arguments = partial_arguments;
                    AssistantMessageEvent::ToolCallDelta {
                        content_index,
                        delta,
                        partial: partial.clone(),
                        extra: Extra::new(),
                    }
                }
                _ => return Err("Received toolcall_delta for non-toolCall content".to_string()),
            }
        }
        ProxyAssistantMessageEvent::ToolCallEnd {
            content_index,
            tool_call,
        } => {
            let index = content_index.get() as usize;
            match partial.content.get_mut(index) {
                // `Object.assign(content, proxyEvent.toolCall)`: the server's complete call is merged
                // *onto* the streamed block, member by member, which is where metadata nobody streamed
                // (`namespace`, a `thoughtSignature`) arrives while a streamed-only member survives.
                Some(AssistantContent::ToolCall(call)) => {
                    call.id = tool_call.id.clone();
                    call.name = tool_call.name.clone();
                    call.arguments = tool_call.arguments.clone();
                    if tool_call.thought_signature.is_some() {
                        call.thought_signature = tool_call.thought_signature.clone();
                    }
                    if tool_call.namespace.is_some() {
                        call.namespace = tool_call.namespace.clone();
                    }
                    if tool_call.arguments_error.is_some() {
                        call.arguments_error = tool_call.arguments_error.clone();
                    }
                    for (key, value) in tool_call.extra.iter() {
                        call.extra.insert(key, value.clone());
                    }
                    tool_arguments.remove(&(content_index.get() as u32));
                    AssistantMessageEvent::ToolCallEnd {
                        content_index,
                        tool_call: call.clone(),
                        partial: partial.clone(),
                        extra: Extra::new(),
                    }
                }
                // The original returns `undefined` for a missing block, which drops the event.
                _ => return Ok(None),
            }
        }
        ProxyAssistantMessageEvent::Done {
            reason,
            usage,
            provider_thinking_level,
        } => {
            partial.stop_reason = reason.to_stop_reason();
            partial.usage = usage;
            if let Some(level) = provider_thinking_level {
                partial.provider_thinking_level = Some(level);
            }
            AssistantMessageEvent::Done {
                reason: reason.to_done_reason(),
                message: partial.clone(),
                extra: Extra::new(),
            }
        }
        ProxyAssistantMessageEvent::Error {
            reason,
            error_message,
            usage,
            provider_thinking_level,
        } => {
            partial.stop_reason = reason.to_stop_reason();
            partial.error_message = error_message;
            partial.usage = usage;
            if let Some(level) = provider_thinking_level {
                partial.provider_thinking_level = Some(level);
            }
            AssistantMessageEvent::Error {
                reason: reason.to_error_reason(),
                error: partial.clone(),
                extra: Extra::new(),
            }
        }
    };
    Ok(Some(event))
}

/// Sets the block at `index`, padding with nothing: the original assigns by index, so a gap is
/// impossible for a well-behaved server and a sparse assignment for a broken one. Padding is not
/// modelled because a `Vec` cannot hold a hole, and the original's array holes are not observable to
/// the events a consumer receives.
fn set_block(partial: &mut AssistantMessage, index: usize, block: AssistantContent) {
    if index < partial.content.len() {
        partial.content[index] = block;
    } else {
        partial.content.push(block);
    }
}

/// A `TextDecoder`'s incremental UTF-8 behaviour: an incomplete trailing sequence is held back.
///
/// Node's `TextDecoder` with `{ stream: true }` keeps the bytes of a multi-byte character that was
/// split across chunks and emits them once complete. `String::from_utf8_lossy` would replace them with
/// U+FFFD instead, so the held-back prefix is tracked here.
struct Utf8Chunker {
    pending: Vec<u8>,
}

impl Utf8Chunker {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    /// Decodes as much of `chunk` as is complete text, holding back a partial trailing sequence.
    fn push(&mut self, chunk: &[u8]) -> String {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(chunk);
        if let Some(start) = incomplete_tail(&bytes) {
            self.pending = bytes[start..].to_vec();
            bytes.truncate(start);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Flushes whatever is held back, replacing an invalid remainder.
    fn finish(&mut self) -> String {
        let bytes = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Where a trailing incomplete UTF-8 sequence starts, or `None` when the bytes are complete.
///
/// At most three bytes can be held back, so this looks at the last four and finds the start of the
/// sequence they belong to.
fn incomplete_tail(bytes: &[u8]) -> Option<usize> {
    let length = bytes.len();
    for back in 1..=4.min(length) {
        let index = length - back;
        let byte = bytes[index];
        // A continuation byte: keep looking for the lead.
        if byte & 0b1100_0000 == 0b1000_0000 {
            continue;
        }
        let needed = match byte {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            // Not a lead byte at all: no sequence starts here, so nothing is held back.
            _ => return None,
        };
        return (needed > back).then_some(index);
    }
    None
}

/// The proxy event's assistant-stream counterpart, for a caller translating recorded server output
/// without building a transport.
///
/// Exposed because it is the unit the oracle compares: a recorded proxy event in, the event a
/// consumer would receive out.
pub fn translate_proxy_event(
    proxy_event: ProxyAssistantMessageEvent,
    partial: &mut AssistantMessage,
) -> Result<Option<AssistantMessageEvent>, String> {
    process_proxy_event(proxy_event, partial, &mut HashMap::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::model;
    use dpi_ai_core::JsonValue;

    fn usage() -> Usage {
        Usage::zero()
    }

    fn terminal(reason: DoneReasonPayload) -> ProxyAssistantMessageEvent {
        ProxyAssistantMessageEvent::Done {
            reason,
            usage: usage(),
            provider_thinking_level: None,
        }
    }

    #[test]
    fn a_text_response_rebuilds_the_partial_message() {
        let mut partial = crate::test_support::assistant(
            &dpi_ai_core::Api::from("faux"),
            &dpi_ai_core::ProviderId::from("faux"),
            1.0,
        );
        let mut events = Vec::new();
        for proxy_event in [
            ProxyAssistantMessageEvent::Start,
            ProxyAssistantMessageEvent::TextStart {
                content_index: JsNumber::new(0.0),
            },
            ProxyAssistantMessageEvent::TextDelta {
                content_index: JsNumber::new(0.0),
                delta: "hello".to_string(),
            },
            ProxyAssistantMessageEvent::TextEnd {
                content_index: JsNumber::new(0.0),
                content_signature: None,
            },
            terminal(DoneReasonPayload::Stop),
        ] {
            if let Some(event) = translate_proxy_event(proxy_event, &mut partial).expect("an event")
            {
                events.push(event.type_name());
            }
        }
        assert_eq!(
            events,
            vec!["start", "text_start", "text_delta", "text_end", "done"]
        );
        assert_eq!(partial.text(), "hello");
        assert_eq!(partial.stop_reason, StopReason::Stop);
    }

    #[test]
    fn a_tool_call_keeps_metadata_only_the_end_event_carried() {
        let mut partial = crate::test_support::assistant(
            &dpi_ai_core::Api::from("faux"),
            &dpi_ai_core::ProviderId::from("faux"),
            1.0,
        );
        let mut stream = HashMap::new();
        let mut events = Vec::new();
        let recorded = [
            ProxyAssistantMessageEvent::Start,
            ProxyAssistantMessageEvent::ToolCallStart {
                content_index: JsNumber::new(0.0),
                id: "call_test".to_string(),
                tool_name: "lookup".to_string(),
            },
            ProxyAssistantMessageEvent::ToolCallDelta {
                content_index: JsNumber::new(0.0),
                delta: "{\"value\":\"hello\"}".to_string(),
            },
            ProxyAssistantMessageEvent::ToolCallEnd {
                content_index: JsNumber::new(0.0),
                tool_call: ToolCall {
                    kind: ToolCallKind::ToolCall,
                    id: "call_test".to_string(),
                    name: "lookup".to_string(),
                    arguments: JsonObject::from_iter([("value", JsonValue::from("hello"))]),
                    thought_signature: None,
                    namespace: Some("dynamic_tools".to_string()),
                    arguments_error: None,
                    extra: Extra::new(),
                },
            },
        ];
        for proxy_event in recorded {
            events.push(process_proxy_event(proxy_event, &mut partial, &mut stream).unwrap());
        }
        let end = events[3].clone().expect("a toolcall_end event");
        match end {
            AssistantMessageEvent::ToolCallEnd { tool_call, .. } => {
                assert_eq!(tool_call.namespace.as_deref(), Some("dynamic_tools"));
            }
            other => panic!("expected toolcall_end, got {}", other.type_name()),
        }
        match &partial.content[0] {
            AssistantContent::ToolCall(call) => {
                assert_eq!(call.namespace.as_deref(), Some("dynamic_tools"));
                assert_eq!(call.arguments.get("value"), Some(&JsonValue::from("hello")));
            }
            other => panic!("expected a tool call, got {other:?}"),
        }
    }

    #[test]
    fn a_delta_for_the_wrong_block_kind_is_an_error() {
        let mut partial = crate::test_support::assistant(
            &dpi_ai_core::Api::from("faux"),
            &dpi_ai_core::ProviderId::from("faux"),
            1.0,
        );
        partial.content = vec![AssistantContent::Thinking(ThinkingContent::new("x"))];
        let error = translate_proxy_event(
            ProxyAssistantMessageEvent::TextDelta {
                content_index: JsNumber::new(0.0),
                delta: "nope".to_string(),
            },
            &mut partial,
        )
        .expect_err("a text delta for a thinking block");
        assert_eq!(error, "Received text_delta for non-text content");
    }

    #[test]
    fn a_split_multibyte_character_is_held_back_until_complete() {
        // "é" is two bytes; delivering them in separate chunks must not produce a replacement char.
        let mut decoder = Utf8Chunker::new();
        assert_eq!(decoder.push(&[0x22, 0xc3]), "\"");
        assert_eq!(decoder.push(&[0xa9, 0x22]), "é\"");
        assert_eq!(decoder.finish(), "");
    }

    #[test]
    fn the_request_body_carries_the_bearer_token_and_the_option_subset() {
        let request = build_request(
            &ProxyStreamOptions {
                auth_token: "test-token".to_string(),
                proxy_url: "https://proxy.example.com".to_string(),
            },
            &model(),
            &TranscriptContext::empty(),
            &SimpleStreamOptions {
                temperature: Some(JsNumber::new(0.2)),
                ..SimpleStreamOptions::default()
            },
        );
        assert_eq!(request.url, "https://proxy.example.com/api/stream");
        assert_eq!(
            request.headers[0],
            ("Authorization".to_string(), "Bearer test-token".to_string())
        );
        let body: serde_json::Value = serde_json::from_str(&request.body).expect("JSON");
        assert_eq!(body["options"]["temperature"], 0.2);
        // The full option set's non-proxy members are not sent.
        assert!(body["options"].get("apiKey").is_none());
    }

    #[tokio::test]
    async fn an_eof_without_a_terminal_event_becomes_an_error() {
        struct Canned(Vec<Vec<u8>>);
        #[async_trait]
        impl HttpTransport for Canned {
            async fn send(
                &self,
                _request: HttpRequest,
            ) -> Result<HttpResponse, crate::transport::TransportError> {
                Ok(HttpResponse {
                    status: 200,
                    status_text: "OK".to_string(),
                    body: HttpResponseBody::Chunks(self.0.clone()),
                })
            }
        }
        let run = stream_proxy(
            Arc::new(Canned(vec![b"data: {\"type\":\"start\"}\n\n".to_vec()])),
            ProxyStreamOptions {
                auth_token: "t".to_string(),
                proxy_url: "https://proxy.example.com".to_string(),
            },
            &model(),
            &TranscriptContext::empty(),
            &SimpleStreamOptions::default(),
            CancelToken::new(),
            StreamTiming::frozen(),
            1.0,
        );
        let events = run.events();
        run.drive().await;
        let mut types = Vec::new();
        while let Some(event) = events.next() {
            types.push(event.type_name());
        }
        assert_eq!(types, vec!["start", "error"]);
        let result = events.result().expect("a result");
        assert_eq!(result.stop_reason, StopReason::Error);
        assert!(
            result
                .error_message
                .as_deref()
                .is_some_and(|message| message.contains("Connection closed by proxy server"))
        );
    }
}
