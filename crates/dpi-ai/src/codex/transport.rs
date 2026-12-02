// The Codex request as a whole: `stream` in `api/openai-codex-responses.ts` - the transport choice,
// the two transports, the retry loop, and the terminal events.
//
// The control flow *is* the behaviour, so this file follows the original's `stream` body:
//
//   1. The socket transport runs first unless the caller asked for SSE. Its failures are classified:
//      an API error, a protocol error is final; anything else records a `provider_transport_failure`
//      diagnostic and - if the message had not started - falls back to SSE and marks the session so
//      every later request skips the socket. Two failures are retried on the socket instead of
//      falling back: the server's "connection limit reached" (once, and only before the message
//      started) and "previous response not found", the continuation it has already forgotten (once).
//   2. The SSE body is zstd-compressed when the compressor works, and the retry loop around `fetch`
//      has two independent axes: a retryable status, or retryable text on any status. A non-retryable
//      status still retries while attempts remain, unless its message says the usage limit was hit.
//   3. A turn ends with `done` carrying the stop reason, or `error` carrying the message; a turn that
//      ends without a stop reason is an error, not a silent success.
//
// ## A difference in `partial`
//
// The original pushes one mutable message into every event, so a `start` recorded later holds
// whatever the turn had written by then. The port pushes owned values, so `start` holds the pending
// message, which is what it held at push time there too: nothing is written before the first event.

use std::sync::Arc;

use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::{
    AssistantMessage, AssistantMessageDiagnostic, Context, DiagnosticErrorInfo, DoneReason,
    ErrorReason, Extra, JsNumber, Message, Model, OpenAICodexResponsesOptions, ProviderResponse,
    RequestHooks, Runtime, StopReason, StreamSender, StreamTiming, Transport,
    stream::AssistantMessageEventStream,
};

use crate::clock::Clock;
use crate::codex::compress::compress_request_body_zstd;
use crate::codex::errors::{
    CodexError, is_previous_response_not_found_error, is_websocket_connection_limit_reached_error,
};
use crate::codex::events::{MappedEvent, map_codex_event, websocket_request_frame};
use crate::codex::request::{CodexRequestParts, configuration_update_effort, prepare_request};
use crate::codex::sse::CodexSseStream;
use crate::codex::stats;
use crate::codex::websocket::{
    CodexWebSocketStream, Continuation, DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS,
    WebSocketConnectRequest, WebSocketConnection, WebSocketTransport, acquire_websocket,
    build_cached_websocket_request_body, record_request, uses_cached_context,
};
use crate::codex_retry::{
    DEFAULT_MAX_RETRIES, backoff_delay_ms, get_retry_after_delay_ms, is_retryable_error,
    validate_retry_delay_ms,
};
use crate::error_body::{format_provider_error, normalize_provider_error};
use crate::headers::Headers;
use crate::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use crate::js;
use crate::openai_responses::{
    PromptOptions, StreamSettings, StreamState, ToolOptions, convert_responses_messages,
};
use crate::retry::{Sleeper, TokioSleeper};

/// What one Codex request needs besides the model, the context and the options.
///
/// `websocket` is the port's `globalThis.WebSocket`: `None` is a runtime without one, which is the
/// branch that records a transport diagnostic and answers over SSE.
pub struct CodexRequest {
    /// The client to send SSE requests through.
    pub http: Arc<dyn HttpClient>,
    /// The socket transport, when the runtime has one.
    pub websocket: Option<Arc<dyn WebSocketTransport>>,
    /// The clock for the message timestamp and the diagnostic stamps.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description the `User-Agent` reads.
    pub runtime: Option<Runtime>,
    /// The sleeper the retry loop waits on: the original owns `setTimeout`, a host owns this.
    pub sleeper: Arc<dyn Sleeper>,
}

impl Default for CodexRequest {
    fn default() -> Self {
        Self {
            http: Arc::new(crate::http::NoHttpClient),
            websocket: None,
            clock: Clock::host(),
            hooks: RequestHooks::default(),
            runtime: None,
            sleeper: Arc::new(TokioSleeper),
        }
    }
}

impl Clone for CodexRequest {
    fn clone(&self) -> Self {
        Self {
            http: Arc::clone(&self.http),
            websocket: self.websocket.as_ref().map(Arc::clone),
            clock: self.clock.clone(),
            hooks: self.hooks.clone(),
            runtime: self.runtime.clone(),
            sleeper: Arc::clone(&self.sleeper),
        }
    }
}

impl std::fmt::Debug for CodexRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodexRequest")
            .field("clock", &self.clock)
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .field("has_websocket", &self.websocket.is_some())
            .finish()
    }
}

/// The wire name this adapter's messages carry.
fn codex_api() -> &'static str {
    crate::codex::API
}

/// `stream`: one request, and the event stream its response produces.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICodexResponsesOptions>,
    request: &CodexRequest,
) -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    let producer = sender.clone();
    let task_model = model.clone();
    let task_context = context.clone();
    let task_options = options.cloned();
    let task_request = request.clone();
    let body = async move {
        run(
            &task_model,
            &task_context,
            task_options.as_ref(),
            &task_request,
            &producer,
        )
        .await;
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(body);
        }
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime builds")
            .block_on(body),
    }
    stream
}

/// The `start` event, pushed once: by the first socket frame, or before the SSE body is read.
struct StartGate {
    emitted: bool,
    started: bool,
}

impl StartGate {
    fn new() -> Self {
        Self {
            emitted: false,
            started: false,
        }
    }

    /// Marks the message as started and pushes `start` the first time.
    fn mark_started(&mut self, state: &StreamState, sender: &StreamSender) {
        self.started = true;
        if !self.emitted {
            self.emitted = true;
            sender.push(dpi_ai_core::AssistantMessageEvent::Start {
                partial: state.output().clone(),
                extra: Extra::new(),
            });
        }
    }

    /// Pushes `start` if the socket transport never did.
    fn emit(&mut self, state: &StreamState, sender: &StreamSender) {
        if !self.emitted {
            self.emitted = true;
            sender.push(dpi_ai_core::AssistantMessageEvent::Start {
                partial: state.output().clone(),
                extra: Extra::new(),
            });
        }
    }
}

/// One turn, from the message's construction to its terminal event.
async fn run(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICodexResponsesOptions>,
    request: &CodexRequest,
    sender: &StreamSender,
) {
    let configuration_update_effort = configuration_update_effort(model, options);
    let settings = StreamSettings {
        api: dpi_ai_core::Api::from(codex_api()),
        // Codex records the effort on the message only when `configuration_update` items carry it.
        configuration_update_effort: configuration_update_effort.clone(),
        service_tier: options.and_then(|options| options.service_tier).flatten(),
    };
    let mut state = StreamState::new(model, context, settings, request.clock.now());
    match turn(
        model,
        context,
        options,
        request,
        &mut state,
        configuration_update_effort.as_deref(),
        sender,
    )
    .await
    {
        Ok(()) => {}
        Err(error) => {
            let aborted = is_aborted(request);
            let mut message = state.into_output();
            message.stop_reason = if aborted {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            message.error_message = Some(format_provider_error(
                &normalize_provider_error(&HttpError::Transport(error.message().to_string())),
                None,
            ));
            sender.push(dpi_ai_core::AssistantMessageEvent::Error {
                reason: if aborted {
                    ErrorReason::Aborted
                } else {
                    ErrorReason::Error
                },
                error: message,
                extra: Extra::new(),
            });
            sender.end(None);
        }
    }
}

/// The body of the turn: build, send, and finish with `done`.
async fn turn(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICodexResponsesOptions>,
    request: &CodexRequest,
    state: &mut StreamState,
    configuration_update_effort: Option<&str>,
    sender: &StreamSender,
) -> Result<(), CodexError> {
    let mut parts = prepare_request(
        model,
        context,
        options,
        request.runtime.as_ref(),
        request.clock.clone(),
        configuration_update_effort,
    )?;
    if let Some(inspect) = &request.hooks.on_payload
        && let Some(replacement) = inspect(&parts.body)
    {
        parts.body = replacement;
    }
    let body_json = JsonValue::Object(parts.body.clone()).to_json_text();
    let transport = options
        .and_then(|options| options.transport)
        .unwrap_or(Transport::Auto);
    let mut gate = StartGate::new();

    if transport != Transport::Sse {
        let websocket_disabled_for_session =
            stats::is_websocket_sse_fallback_active(parts.cache_session_id.as_deref());
        if websocket_disabled_for_session {
            stats::record_websocket_sse_fallback(parts.cache_session_id.as_deref());
        } else {
            let mut retried_connection_limit = false;
            let mut retried_missing_continuation = false;
            loop {
                gate.started = false;
                let result = process_websocket_stream(
                    &parts, state, model, request, options, &mut gate, sender,
                )
                .await;
                match result {
                    Ok(()) => {
                        if is_aborted(request) {
                            return Err(CodexError::Message("Request was aborted".to_string()));
                        }
                        let message = assert_successful_output(state.output())?;
                        sender.push(dpi_ai_core::AssistantMessageEvent::Done {
                            reason: DoneReason::from_stop_reason(message.stop_reason)
                                .expect("a done reason"),
                            message: message.clone(),
                            extra: Extra::new(),
                        });
                        sender.end(None);
                        return Ok(());
                    }
                    Err(error) => {
                        let started = gate.started;
                        let connection_limit_before_start =
                            !started && is_websocket_connection_limit_reached_error(&error);
                        let aborted = is_aborted(request);
                        if !aborted
                            && is_previous_response_not_found_error(&error)
                            && !retried_missing_continuation
                        {
                            retried_missing_continuation = true;
                            continue;
                        }
                        if !aborted && connection_limit_before_start && !retried_connection_limit {
                            retried_connection_limit = true;
                            continue;
                        }
                        if aborted || (error.is_non_transport() && !connection_limit_before_start) {
                            return Err(error);
                        }
                        append_transport_failure_diagnostic(
                            state,
                            &error,
                            transport,
                            started,
                            body_json.len(),
                            request.clock.clone(),
                        );
                        stats::record_websocket_failure(parts.cache_session_id.as_deref(), &error);
                        if started {
                            return Err(error);
                        }
                        stats::record_websocket_sse_fallback(parts.cache_session_id.as_deref());
                        break;
                    }
                }
            }
        }
    }

    // The socket transport sends the plain JSON frame; the SSE body is compressed when the
    // compressor is available, which is the branch Node takes.
    let compressed = compress_request_body_zstd(&body_json);
    if compressed.is_some() {
        parts.sse_headers.set("content-encoding", "zstd");
    }
    let response = fetch_with_retry(
        &parts.url,
        &parts.sse_headers,
        compressed.as_deref(),
        &body_json,
        options,
        request,
    )
    .await?;
    // `if (!response.body) throw new Error("No response body")` comes before `start`, which is why a
    // bodyless response produces one event and not two.
    //
    // A `BodyStream` reports "no body" as a closed, empty channel, so this differs from the original
    // in exactly one case: a body whose whole reply arrived and whose reader finished before this
    // check is reported as missing instead of empty. Every real reader (and the reference client)
    // holds its sender open until the body is drained, which is why the check is exact in practice.
    if response.body.is_closed() {
        return Err(CodexError::Message("No response body".to_string()));
    }
    gate.emit(state, sender);
    process_stream(response, state, request, sender).await?;

    if is_aborted(request) {
        return Err(CodexError::Message("Request was aborted".to_string()));
    }
    let message = assert_successful_output(state.output())?;
    sender.push(dpi_ai_core::AssistantMessageEvent::Done {
        reason: DoneReason::from_stop_reason(message.stop_reason).expect("a done reason"),
        message: message.clone(),
        extra: Extra::new(),
    });
    sender.end(None);
    Ok(())
}

/// `assertSuccessfulOutput`: a turn that produced no stop reason, or failed, is an error.
fn assert_successful_output(message: &AssistantMessage) -> Result<&AssistantMessage, CodexError> {
    if message.stop_reason == StopReason::Pending {
        return Err(CodexError::Message(
            "Codex stream ended without a stop reason".to_string(),
        ));
    }
    if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
        return Err(CodexError::Message(
            message
                .error_message
                .clone()
                .unwrap_or_else(|| "An unknown error occurred".to_string()),
        ));
    }
    Ok(message)
}

/// `appendAssistantMessageDiagnostic(createAssistantMessageDiagnostic("provider_transport_failure"))`.
fn append_transport_failure_diagnostic(
    state: &mut StreamState,
    error: &CodexError,
    transport: Transport,
    websocket_started: bool,
    request_bytes: usize,
    clock: Clock,
) {
    let mut details = JsonObject::new();
    details.insert(
        "configuredTransport",
        JsonValue::from(transport_name(transport)),
    );
    if !websocket_started {
        details.insert("fallbackTransport", JsonValue::from("sse"));
    }
    details.insert("eventsEmitted", JsonValue::from(websocket_started));
    details.insert(
        "phase",
        JsonValue::from(if websocket_started {
            "after_message_stream_start"
        } else {
            "before_message_stream_start"
        }),
    );
    details.insert("requestBytes", JsonValue::from(request_bytes as i64));
    let diagnostic = AssistantMessageDiagnostic {
        kind: "provider_transport_failure".to_string(),
        timestamp: clock.now(),
        error: Some(DiagnosticErrorInfo {
            name: Some(error.name().to_string()),
            message: error.message().to_string(),
            stack: None,
            code: error.diagnostic_code(),
            extra: Extra::new(),
        }),
        details: Some(details),
        extra: Extra::new(),
    };
    state
        .output_mut()
        .diagnostics
        .get_or_insert_with(Vec::new)
        .push(diagnostic);
}

/// The `configuredTransport` value: the option as the caller spelled it.
fn transport_name(transport: Transport) -> &'static str {
    match transport {
        Transport::Sse => "sse",
        Transport::Websocket => "websocket",
        Transport::WebsocketCached => "websocket-cached",
        Transport::Auto => "auto",
    }
}

/// `processWebSocketStream`: one request on the socket transport.
async fn process_websocket_stream(
    parts: &CodexRequestParts,
    state: &mut StreamState,
    model: &Model,
    request: &CodexRequest,
    options: Option<&OpenAICodexResponsesOptions>,
    gate: &mut StartGate,
    sender: &StreamSender,
) -> Result<(), CodexError> {
    let Some(transport) = request.websocket.as_ref() else {
        return Err(CodexError::Message(
            "WebSocket transport is not available in this runtime".to_string(),
        ));
    };
    let idle_timeout_ms = normalize_timeout_ms(options.and_then(|options| options.timeout_ms))?;
    let connect_timeout_ms =
        normalize_timeout_ms(options.and_then(|options| options.websocket_connect_timeout_ms))?
            .or(Some(DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS));
    let acquired = acquire_websocket(
        transport.as_ref(),
        WebSocketConnectRequest {
            url: parts.websocket_url.clone(),
            headers: parts.websocket_headers.to_record(),
            connect_timeout_ms,
            cancel: request.hooks.cancel.clone(),
        },
        parts.cache_session_id.as_deref(),
        &parts.account_id,
        request.clock.now_ms(),
    )
    .await?;

    // The original compares the *raw* option: `options?.transport === "websocket-cached" ||
    // options?.transport === "auto"`. An absent option therefore means "run the socket, but do not
    // send a continuation", even though the transport selection defaults to `auto`.
    let use_cached_context = options
        .and_then(|options| options.transport)
        .is_some_and(uses_cached_context);
    let request_body = match (use_cached_context, acquired.entry.as_ref()) {
        (true, Some(entry)) => {
            let mut entry = entry.lock().expect("not poisoned");
            let continuation = entry.continuation.as_mut();
            build_cached_websocket_request_body(continuation, &parts.body)
        }
        _ => parts.body.clone(),
    };
    record_request(
        parts.cache_session_id.as_deref(),
        &request_body,
        acquired.reused,
        use_cached_context,
    );

    let outcome = drive_websocket(
        acquired.socket.clone(),
        &request_body,
        state,
        request,
        idle_timeout_ms,
        gate,
        sender,
    )
    .await;

    let mut keep_connection = true;
    match &outcome {
        Ok(()) => {
            if is_aborted(request) {
                keep_connection = false;
            } else if use_cached_context
                && let Some(entry) = acquired.entry.as_ref()
                && let Some(response_id) = state.output().response_id.clone()
            {
                let items = replay_items(model, state.output(), request)?;
                entry.lock().expect("not poisoned").continuation = Some(Continuation {
                    last_request_body: parts.body.clone(),
                    last_response_id: response_id,
                    last_response_items: items,
                });
            }
        }
        Err(_) => {
            if let Some(entry) = acquired.entry.as_ref() {
                entry.lock().expect("not poisoned").continuation = None;
            }
            keep_connection = false;
        }
    }
    acquired
        .release(
            keep_connection,
            parts.cache_session_id.as_deref(),
            &parts.account_id,
        )
        .await;
    outcome
}

/// The request frame and the response events of one socket request.
async fn drive_websocket(
    socket: Arc<dyn WebSocketConnection>,
    request_body: &JsonObject,
    state: &mut StreamState,
    request: &CodexRequest,
    idle_timeout_ms: Option<f64>,
    gate: &mut StartGate,
    sender: &StreamSender,
) -> Result<(), CodexError> {
    socket
        .send_text(&websocket_request_frame(request_body))
        .await?;
    let mut events = CodexWebSocketStream::new(socket, idle_timeout_ms);
    loop {
        let Some(next) = events.next_event().await else {
            break;
        };
        let raw = next?;
        let mapped = map_raw_event(&raw, state, request)?;
        match mapped {
            MappedEvent::Skip => continue,
            MappedEvent::Forward(event) => {
                gate.mark_started(state, sender);
                state
                    .consume_event(&event, &request.clock, sender)
                    .map_err(CodexError::from)?;
            }
            MappedEvent::Terminal(event) => {
                gate.mark_started(state, sender);
                state
                    .consume_event(&event, &request.clock, sender)
                    .map_err(CodexError::from)?;
                break;
            }
        }
    }
    if let Some(failure) = state.epilogue_failure() {
        return Err(CodexError::from(failure));
    }
    Ok(())
}

/// One raw event: the caller's observer first, then the Codex mapping, as `mapCodexEvents` does.
///
/// The original wraps a throwing `onProviderStreamEvent` in `ProviderStreamEventCallbackError` so the
/// failure is not mistaken for a transport failure. A Rust callback returns `()` and cannot fail, so
/// that error class has no port; a panic is the caller's bug and is not turned into a provider error.
fn map_raw_event(
    event: &JsonValue,
    state: &mut StreamState,
    request: &CodexRequest,
) -> Result<MappedEvent, CodexError> {
    if let Some(observe) = &request.hooks.on_provider_stream_event
        && let Some(members) = event.as_object()
    {
        let mut object = JsonObject::new();
        for (key, value) in members.iter() {
            object.insert(key, value.clone());
        }
        observe(&object);
    }
    let mut output = state.output().clone();
    let mapped = map_codex_event(event, &mut output, state.request_service_tier())?;
    state.output_mut().end_turn = output.end_turn;
    Ok(mapped)
}

/// `convertResponsesMessages` for the response's own items, minus the tool outputs.
fn replay_items(
    model: &Model,
    output: &AssistantMessage,
    request: &CodexRequest,
) -> Result<Vec<JsonValue>, CodexError> {
    let context = dpi_ai_core::normalize_context(Context {
        messages: vec![Message::Assistant(output.clone())],
        ..Context::default()
    });
    let grammar = std::collections::HashMap::new();
    let options = PromptOptions {
        grammar_tool_input_properties: &grammar,
        supports_mid_convo_system_messages: false,
        supports_additional_tools: false,
        supports_tool_search: false,
        tool_options: ToolOptions::default(),
        configuration_update_effort: None,
        effort_baseline_initial: false,
    };
    let items = convert_responses_messages(model, &context, &options, request.clock.clone())
        .map_err(CodexError::Protocol)?;
    Ok(items
        .into_iter()
        .filter(|item| {
            let kind = item.get("type").and_then(JsonValue::as_str);
            kind != Some("function_call_output") && kind != Some("custom_tool_call_output")
        })
        .collect())
}

/// The SSE request, with the retry policy around it.
async fn fetch_with_retry(
    url: &str,
    headers: &Headers,
    body_bytes: Option<&[u8]>,
    body_text: &str,
    options: Option<&OpenAICodexResponsesOptions>,
    request: &CodexRequest,
) -> Result<HttpResponse, CodexError> {
    let max_retries =
        options
            .and_then(|options| options.max_retries)
            .map_or(DEFAULT_MAX_RETRIES, |retries| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let retries = retries.get().max(0.0) as u32;
                retries
            });
    let mut last_error: Option<CodexError> = None;
    for attempt in 0..=max_retries {
        if is_aborted(request) {
            return Err(CodexError::Message("Request was aborted".to_string()));
        }
        match attempt_request(url, headers, body_bytes, body_text, options, request).await {
            Ok(Attempt::Response(response)) => return Ok(response),
            Ok(Attempt::Refused {
                status,
                error_text,
                headers,
            }) => {
                if attempt < max_retries && is_retryable_error(status, &error_text) {
                    let delay_ms = match get_retry_after_delay_ms(&headers, request.clock.now_ms())
                    {
                        Some(delay) => validate_retry_delay_ms(
                            delay,
                            options
                                .and_then(|options| options.max_retry_delay_ms)
                                .map(JsNumber::get),
                        )
                        .map_err(CodexError::Message)?,
                        None => backoff_delay_ms(attempt),
                    };
                    sleep(request, delay_ms).await?;
                    continue;
                }
                last_error = Some(CodexError::Message(parse_error_response(
                    status,
                    &error_text,
                    request.clock.now_ms(),
                )));
            }
            Err(error) => {
                if is_aborted(request) || error.message() == "Request was aborted" {
                    return Err(CodexError::Message("Request was aborted".to_string()));
                }
                last_error = Some(error);
            }
        }
        // The original's catch: a network error, or a message it composed, is retried while attempts
        // remain - unless the message says the usage limit was hit, which retrying cannot fix.
        if attempt < max_retries
            && last_error
                .as_ref()
                .is_some_and(|error| !error.message().contains("usage limit"))
        {
            let delay_ms = backoff_delay_ms(attempt);
            sleep(request, delay_ms).await?;
            continue;
        }
        break;
    }
    Err(last_error.unwrap_or_else(|| CodexError::Message("Failed after retries".to_string())))
}

/// What one attempt produced.
enum Attempt {
    /// A 2xx response whose body is still arriving.
    Response(HttpResponse),
    /// A non-2xx response, its body already read.
    Refused {
        /// The status code.
        status: u16,
        /// The body text.
        error_text: String,
        /// The response headers, for a server-requested delay.
        headers: Headers,
    },
}

/// One `fetch`, with the header timeout the caller's `timeoutMs` sets.
async fn attempt_request(
    url: &str,
    headers: &Headers,
    body_bytes: Option<&[u8]>,
    body_text: &str,
    options: Option<&OpenAICodexResponsesOptions>,
    request: &CodexRequest,
) -> Result<Attempt, CodexError> {
    let mut http_request = HttpRequest::post(url, headers.to_record(), body_text.to_string());
    if let Some(body_bytes) = body_bytes {
        // Exactly one of the two bodies is set: the compressed bytes replace the text.
        http_request.body = String::new();
        http_request.body_bytes = Some(body_bytes.to_vec());
    }
    http_request.timeout = normalize_timeout_ms(options.and_then(|options| options.timeout_ms))?
        .filter(|timeout| *timeout > 0.0)
        .map(|timeout| std::time::Duration::from_secs_f64(timeout / 1000.0));
    http_request.cancel = request.hooks.cancel.clone();
    let response = match request.http.send(http_request).await {
        Ok(response) => response,
        Err(HttpError::Status {
            status,
            headers,
            body,
            ..
        }) => {
            // A client that hands back the status instead of the response: the adapter's `onResponse`
            // still sees it, and the body is the one the client already read.
            observe_response(
                request,
                &StatusRecord {
                    status,
                    headers: &headers,
                },
            );
            return Ok(Attempt::Refused {
                status,
                error_text: body,
                headers,
            });
        }
        Err(error) => {
            if request
                .hooks
                .cancel
                .as_ref()
                .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
                && !matches!(error, HttpError::Aborted)
            {
                return Err(CodexError::Message("Request was aborted".to_string()));
            }
            return Err(CodexError::Message(error.message()));
        }
    };
    observe_response(
        request,
        &StatusRecord {
            status: response.status,
            headers: &response.headers,
        },
    );
    if response.is_ok() {
        return Ok(Attempt::Response(response));
    }
    let status = response.status;
    let response_headers = response.headers.clone();
    let error_text = read_body_text(response.body).await;
    Ok(Attempt::Refused {
        status,
        error_text,
        headers: response_headers,
    })
}

/// What the `onResponse` hook records: `{status, headers}`.
struct StatusRecord<'a> {
    status: u16,
    headers: &'a Headers,
}

/// The `onResponse` hook, with the record shape `headersToRecord` produces.
fn observe_response(request: &CodexRequest, response: &StatusRecord<'_>) {
    if let Some(observe) = &request.hooks.on_response {
        observe(&ProviderResponse {
            status: JsNumber::from(i64::from(response.status)),
            headers: response.headers.to_record(),
            extra: Extra::new(),
        });
    }
}

/// `parseErrorResponse`: the message a caller reads, with the friendly usage-limit wording.
///
/// The thrown message is `friendlyMessage || message`, so the ChatGPT usage-limit wording wins over
/// the provider's own text - which is the whole reason the friendly form exists.
///
fn parse_error_response(status: u16, raw: &str, now_ms: f64) -> String {
    let trimmed = js::trim(raw);
    let fallback = if trimmed.is_empty() {
        "Request failed".to_string()
    } else {
        trimmed.to_string()
    };
    let Ok(parsed) = JsonValue::parse(raw) else {
        return fallback;
    };
    let Some(error) = parsed.get("error").filter(|error| !error.is_null()) else {
        return fallback;
    };
    let code = error
        .get("code")
        .and_then(JsonValue::as_str)
        .filter(|code| !code.is_empty())
        .or_else(|| error.get("type").and_then(JsonValue::as_str))
        .unwrap_or_default();
    let friendly = (is_usage_limit_code(code) || status == 429).then(|| {
        let plan = error
            .get("plan_type")
            .and_then(JsonValue::as_str)
            .map(|plan| format!(" ({} plan)", plan.to_lowercase()))
            .unwrap_or_default();
        let reset = error
            .get("resets_at")
            .and_then(JsonValue::as_number)
            .map(JsNumber::get)
            .map(|resets_at| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let minutes = (((resets_at * 1000.0 - now_ms) / 60_000.0).round().max(0.0)) as i64;
                format!(" Try again in ~{minutes} min.")
            })
            .unwrap_or_default();
        format!("You have hit your ChatGPT usage limit{plan}.{reset}")
            .trim()
            .to_string()
    });
    let message = error
        .get("message")
        .and_then(JsonValue::as_str)
        .filter(|message| !message.is_empty())
        .map(str::to_string);
    friendly.or(message).unwrap_or(fallback)
}

/// `/usage_limit_reached|usage_not_included|rate_limit_exceeded/i`.
fn is_usage_limit_code(code: &str) -> bool {
    let lowered = code.to_lowercase();
    [
        "usage_limit_reached",
        "usage_not_included",
        "rate_limit_exceeded",
    ]
    .iter()
    .any(|marker| lowered.contains(marker))
}

/// `processStream`: the SSE body, mapped event by event into the shared machine.
async fn process_stream(
    response: HttpResponse,
    state: &mut StreamState,
    request: &CodexRequest,
    sender: &StreamSender,
) -> Result<(), CodexError> {
    let mut body: BodyStream = response.body;
    let mut events = CodexSseStream::new();
    loop {
        if is_aborted(request) {
            return Err(CodexError::Message("Request was aborted".to_string()));
        }
        let chunk = match body.recv().await {
            None => break,
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => {
                if request
                    .hooks
                    .cancel
                    .as_ref()
                    .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
                {
                    return Err(CodexError::Message("Request was aborted".to_string()));
                }
                return Err(CodexError::Message(error.message()));
            }
        };
        consume_events(events.push(&chunk)?, state, request, sender)?;
    }
    consume_events(events.end()?, state, request, sender)?;
    if let Some(failure) = state.epilogue_failure() {
        return Err(CodexError::from(failure));
    }
    Ok(())
}

/// One chunk's events, in order.
fn consume_events(
    events: Vec<JsonValue>,
    state: &mut StreamState,
    request: &CodexRequest,
    sender: &StreamSender,
) -> Result<(), CodexError> {
    for raw in events {
        match map_raw_event(&raw, state, request)? {
            MappedEvent::Skip => continue,
            MappedEvent::Forward(mapped) | MappedEvent::Terminal(mapped) => state
                .consume_event(&mapped, &request.clock, sender)
                .map_err(CodexError::from)?,
        }
    }
    Ok(())
}

/// Reads one body to its end, for an error message.
async fn read_body_text(mut body: BodyStream) -> String {
    let mut text = Vec::new();
    while let Some(chunk) = body.recv().await {
        match chunk {
            Ok(chunk) => text.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

/// `normalizeTimeoutMs`: a finite, non-negative millisecond count, floored.
fn normalize_timeout_ms(value: Option<JsNumber>) -> Result<Option<f64>, CodexError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.get();
    if !value.is_finite() || value < 0.0 {
        return Err(CodexError::Message(format!("Invalid timeoutMs: {value}")));
    }
    Ok(Some(value.floor()))
}

/// `sleep(ms, signal)`, recorded through the injected sleeper so a test sees the delays.
async fn sleep(request: &CodexRequest, delay_ms: f64) -> Result<(), CodexError> {
    request
        .sleeper
        .sleep(delay_ms, request.hooks.cancel.as_ref())
        .await
        .map_err(|()| CodexError::Message("Request was aborted".to_string()))
}

/// Whether the caller cancelled.
fn is_aborted(request: &CodexRequest) -> bool {
    request
        .hooks
        .cancel
        .as_ref()
        .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
}
