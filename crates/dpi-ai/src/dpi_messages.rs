// The pi-messages adapter: pi's own message protocol spoken to a gateway.
//
// `api/pi-messages.ts` is the simplest real provider, which is why it is the template. The request is
// one `POST` of `{ model, context, options }` to `<baseUrl>/messages`, and the response is an SSE
// stream of serialized assistant-message events. No message conversion happens at all - the backend
// receives the transcript as it stands - so the adapter is request construction, event conversion and
// error shaping, and nothing else.
//
// ## The request
//
// ```text
// POST <baseUrl with trailing slashes removed>/messages[?debug=1]
// User-Agent: <identity>
// <attribution headers>
// authorization: Bearer <apiKey>
// accept: text/event-stream
// content-type: application/json
//
// {"model":"<id>","context":{"messages":[…]},"options":{"temperature":…,"maxTokens":…,
//   "reasoning":…,"cacheRetention":…,"sessionId":…,"toolChoice":…}}
// ```
//
// An unset option contributes no key: the payload is an object literal in the original, so nothing
// becomes `null`. The body is assembled as text rather than through `serde_json::Value`, because a
// `Value` round trip sorts object keys and loses `JsNumber`'s number text, and the bytes are the
// contract.
//
// ## Event conversion
//
// The wire events are close to the internal ones with three differences the converter handles: a
// `toolcall_start` carries `id`/`toolName` instead of a call, `done`/`error` carry usage and terminal
// metadata instead of a message, and `contentIndex` arrives from the wire and must be validated
// before it indexes the content array.
//
// ## Deviations
//
//   * **`onPayload`/`onResponse`/`onProviderStreamEvent`/cancellation** are
//     [`dpi_ai_core::RequestHooks`]; the clock is a [`crate::clock::Clock`]; the transport is a
//     [`crate::http::HttpClient`]. Those three seams are what let the oracle record a request without
//     a socket or wall-clock time.
//   * **"response has no body"** is not reported separately. `fetch` can return a bodyless response;
//     the port's transport always produces a channel, so a bodyless response is indistinguishable
//     from an empty one and surfaces as "stream ended without a terminal event".
//   * **Unknown members of a wire event** are kept in the event's `extra`, which serialises after
//     `partial` where the original's spread puts them before it. The member set is identical; only
//     the order of members the port does not model differs. No event the original emits from its own
//     adapter carries unknown members.

use std::collections::HashMap;

use dpi_ai_core::content::{AssistantContent, TextKind, ThinkingKind, ToolCallKind};
use dpi_ai_core::diagnostics::{AssistantMessageDiagnostic, DiagnosticCode, DiagnosticErrorInfo};
use dpi_ai_core::provider_options::{CompletionsToolChoicePreset, DpiMessagesToolChoice};
use dpi_ai_core::stream::{AssistantMessageEventStream, ErrorReason, StreamTiming};
use dpi_ai_core::{
    Api, AssistantMessage, AssistantMessageEvent, CacheRetention, Context, DpiMessagesOptions,
    Extra, JsNumber, JsonObject, JsonValue, Model, ProviderEnv, ProviderId, ProviderResponse,
    RequestHooks, Runtime, StopReason, StreamSender, TextContent, ThinkingContent, ToolCall,
    TranscriptContext, Usage,
};

use crate::clock::Clock;
use crate::http::{BodyStream, HttpClient, HttpRequest, HttpResponse};
use crate::identity::{get_identity_headers, target_of};
use crate::js;
use crate::sse::SseDecoder;

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "pi-messages";

/// The longest diagnostic string the port keeps, the original's `8192` UTF-16 units.
const MAX_DIAGNOSTIC_CHARS: usize = 8192;

/// A backend error, with the body and the diagnostic context the original keeps for it.
#[derive(Clone, Debug, PartialEq)]
pub struct DpiMessagesResponseError {
    /// The composed message, `"<status> <statusText>: <message or body>(<code>)"`.
    pub message: String,
    /// The backend's error code, when it sent one.
    pub code: Option<String>,
    /// The diagnostic `details` object the original attaches to the failed message.
    pub diagnostic_details: JsonObject,
}

impl std::fmt::Display for DpiMessagesResponseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Everything one request needs besides the model, the context and the options.
///
/// Owned rather than borrowed so the producer can run on its own task: a streaming response has to
/// be forwarded while the caller is still reading, and an `Arc<dyn HttpClient>` plus a cloned hook set
/// is what makes that possible without a lifetime tying the task to the caller's stack.
#[derive(Clone)]
pub struct DpiMessagesRequest {
    /// The client to send through.
    pub http: std::sync::Arc<dyn HttpClient>,
    /// The clock for the message timestamp and the diagnostic stamps.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description for a detailed `User-Agent`.
    pub runtime: Option<Runtime>,
}

impl std::fmt::Debug for DpiMessagesRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DpiMessagesRequest")
            .field("clock", &self.clock)
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .finish()
    }
}

/// `stream`: one request, and the event stream its response produces.
///
/// The producer runs on its own task, so the caller reads events as they arrive rather than after the
/// response finished; that is the original's overlap. Without a runtime (a synchronous caller) the
/// producer runs inline to completion, which produces the same event sequence.
///
/// A failure is an `error` event, not an `Err`, which is the protocol's rule (see
/// [`dpi_ai_core::stream`]).
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&DpiMessagesOptions>,
    request: &DpiMessagesRequest,
) -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    let producer = sender.clone();
    let task_model = model.clone();
    let task_context = context.clone();
    let task_options = options.cloned();
    let task_request = request.clone();
    let body = async move {
        if let Err(failure) = execute(
            &task_model,
            &task_context,
            task_options.as_ref(),
            &task_request,
            &producer,
        )
        .await
        {
            producer.push(failure_event(&task_model, &failure, &task_request));
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(body);
        }
        Err(_) => futures_block_on(body),
    }
    stream
}

/// Runs a future to completion on a fresh single-thread runtime.
///
/// The fallback for a caller that has none: a provider stream must still be produced, and a
/// single-threaded runtime costs one thread's stack for the duration rather than requiring the caller
/// to own a runtime it otherwise does not need.
fn futures_block_on<F: std::future::Future<Output = ()>>(future: F) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime builds")
        .block_on(future);
}

/// The request the adapter builds, before it is sent.
///
/// Exposed because the request is the contract: a caller can record it, and the oracle compares it.
pub fn build_request(
    model: &Model,
    context: &Context,
    options: Option<&DpiMessagesOptions>,
    hooks: &RequestHooks,
    runtime: Option<&Runtime>,
) -> Result<HttpRequest, String> {
    let api_key = options
        .and_then(|options| options.api_key.clone())
        .ok_or_else(|| {
            format!(
                "No API key provided for provider \"{}\"",
                model.provider.as_str()
            )
        })?;

    let mut url = format!("{}/messages", model.base_url.trim_end_matches('/'));
    if options.and_then(|options| options.debug) == Some(true) {
        url.push_str("?debug=1");
    }

    let payload = build_payload(model, context, options)?;
    let payload = match &hooks.on_payload {
        Some(inspect) => inspect(&payload).unwrap_or(payload),
        None => payload,
    };
    let body = JsonValue::Object(payload).to_json_text();

    let mut headers = get_identity_headers(
        &target_of(model.provider.as_str(), &model.base_url),
        options.and_then(|options| options.identity.as_ref()),
        runtime,
    );
    headers.insert("authorization", format!("Bearer {api_key}"));
    headers.insert("accept", "text/event-stream".to_string());
    headers.insert("content-type", "application/json".to_string());
    // Model headers, then request headers: later sources win and `null` removes one.
    if let Some(merged) = crate::headers::ProviderHeadersBuilder::new()
        .with_record(model.headers.as_ref())
        .with_overrides(options.and_then(|options| options.headers.as_ref()))
        .finish()
    {
        for (name, value) in merged.iter() {
            headers.insert(name, value.clone());
        }
    }

    let mut request = HttpRequest::post(url, headers, body);
    request.cancel = hooks.cancel.clone();
    request.timeout = options
        .and_then(|options| options.timeout_ms)
        .map(|timeout| std::time::Duration::from_secs_f64(timeout.get() / 1000.0));
    Ok(request)
}

/// The payload the adapter builds, `{ model, context, options }`.
pub fn build_payload(
    model: &Model,
    context: &Context,
    options: Option<&DpiMessagesOptions>,
) -> Result<JsonObject, String> {
    let normalized = TranscriptContext::normalize(context.clone());
    let context_text = serde_json::to_string(&normalized).map_err(|error| error.to_string())?;
    let context_value = JsonValue::parse(&context_text).map_err(|error| error.to_string())?;

    let mut payload_options = JsonObject::new();
    insert_option(
        &mut payload_options,
        "temperature",
        options
            .and_then(|options| options.temperature)
            .map(JsonValue::from),
    );
    insert_option(
        &mut payload_options,
        "maxTokens",
        options
            .and_then(|options| options.max_tokens)
            .map(JsonValue::from),
    );
    insert_option(
        &mut payload_options,
        "reasoning",
        options.and_then(|options| options.reasoning).map(|level| {
            JsonValue::from(match level {
                dpi_ai_core::ThinkingLevel::Minimal => "minimal",
                dpi_ai_core::ThinkingLevel::Low => "low",
                dpi_ai_core::ThinkingLevel::Medium => "medium",
                dpi_ai_core::ThinkingLevel::High => "high",
                dpi_ai_core::ThinkingLevel::Xhigh => "xhigh",
                dpi_ai_core::ThinkingLevel::Max => "max",
            })
        }),
    );
    insert_option(
        &mut payload_options,
        "cacheRetention",
        resolve_cache_retention(
            options.and_then(|options| options.cache_retention),
            options.and_then(|options| options.env.as_ref()),
        )
        .map(|retention| {
            JsonValue::from(match retention {
                CacheRetention::None => "none",
                CacheRetention::Short => "short",
                CacheRetention::Long => "long",
            })
        }),
    );
    insert_option(
        &mut payload_options,
        "sessionId",
        options
            .and_then(|options| options.session_id.clone())
            .map(JsonValue::from),
    );
    insert_option(
        &mut payload_options,
        "toolChoice",
        options
            .and_then(|options| options.tool_choice.as_ref())
            .map(tool_choice_json),
    );

    let mut payload = JsonObject::new();
    payload.insert("model", JsonValue::from(model.id.clone()));
    payload.insert("context", context_value);
    payload.insert("options", JsonValue::Object(payload_options));
    Ok(payload)
}

/// `streamSimple`: `buildBaseOptions` plus the neutral reasoning and tool-choice fields.
///
/// The original's `streamSimple` spreads the simple options into the provider's own, so every field
/// the provider reads arrives here already resolved; this forwards and lets the caller do the same.
#[must_use]
pub fn merge_simple_options(options: &dpi_ai_core::SimpleStreamOptions) -> DpiMessagesOptions {
    DpiMessagesOptions {
        api_key: options.api_key.clone(),
        env: options.env.clone(),
        headers: options.headers.clone(),
        identity: options.identity.clone(),
        timeout_ms: options.timeout_ms,
        max_retries: options.max_retries,
        max_retry_delay_ms: options.max_retry_delay_ms,
        temperature: options.temperature,
        sampling_params: options.sampling_params.clone(),
        max_tokens: options.max_tokens,
        transport: options.transport,
        cache_retention: options.cache_retention,
        session_id: options.session_id.clone(),
        disable_continuation: options.disable_continuation,
        websocket_connect_timeout_ms: options.websocket_connect_timeout_ms,
        metadata: options.metadata.clone(),
        reasoning: options.reasoning,
        tool_choice: options.tool_choice.map(|choice| match choice {
            dpi_ai_core::ToolChoice::None => {
                DpiMessagesToolChoice::Preset(CompletionsToolChoicePreset::None)
            }
            dpi_ai_core::ToolChoice::Auto => {
                DpiMessagesToolChoice::Preset(CompletionsToolChoicePreset::Auto)
            }
        }),
        debug: None,
        extra: options.extra.clone(),
    }
}

async fn execute(
    model: &Model,
    context: &Context,
    options: Option<&DpiMessagesOptions>,
    request: &DpiMessagesRequest,
    sender: &StreamSender,
) -> Result<(), StreamFailure> {
    let http_request = build_request(
        model,
        context,
        options,
        &request.hooks,
        request.runtime.as_ref(),
    )
    .map_err(StreamFailure::Message)?;
    let response = request
        .http
        .send(http_request.clone())
        .await
        .map_err(|error| StreamFailure::Message(error.message()))?;

    if let Some(observe) = &request.hooks.on_response {
        observe(&ProviderResponse {
            status: JsNumber::from(i64::from(response.status)),
            headers: response.headers.to_record(),
            extra: Extra::new(),
        });
    }

    let status = response.status;
    let status_text = response.status_text.clone();
    let response_headers = response.headers.clone();
    if !response.is_ok() {
        let body = read_body_text(response).await;
        return Err(StreamFailure::Response(create_response_error(
            model,
            &http_request.url,
            status,
            &status_text,
            &body,
            request.clock.now(),
        )));
    }
    let _ = response_headers;

    let mut body = response.body;
    let mut decoder = SseDecoder::new();
    let mut converter = EventConverter::new(pending_message(model, request.clock.now()));
    loop {
        let chunk = match body.recv().await {
            None => break,
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => return Err(StreamFailure::Message(error.message())),
        };
        if dispatch(decoder.push(&chunk), &mut converter, request, sender)? {
            return Ok(());
        }
    }
    if dispatch(decoder.end(), &mut converter, request, sender)? {
        return Ok(());
    }
    Err(StreamFailure::Message(format!(
        "{} stream ended without a terminal event",
        model.provider.as_str()
    )))
}

/// What went wrong, in the shape the adapter reports it.
enum StreamFailure {
    /// A backend response with a status and a body.
    Response(DpiMessagesResponseError),
    /// Anything else: no key, a bad event, a transport failure, an unterminated stream.
    Message(String),
}

impl StreamFailure {
    fn message(&self) -> String {
        match self {
            Self::Response(error) => error.message.clone(),
            Self::Message(message) => message.clone(),
        }
    }
}

/// Feeds parsed wire events through the converter. `true` when a terminal event was pushed.
fn dispatch(
    events: Vec<crate::sse::ServerSentEvent>,
    converter: &mut EventConverter,
    request: &DpiMessagesRequest,
    sender: &StreamSender,
) -> Result<bool, StreamFailure> {
    for event in events {
        let text = js::trim(&event.data);
        if text.is_empty() || text == "[DONE]" {
            continue;
        }
        let parsed =
            JsonValue::parse(text).map_err(|error| StreamFailure::Message(error.to_string()))?;
        // A `null` data payload parses to null and is skipped, not converted.
        if parsed.is_null() {
            continue;
        }
        if let Some(observe) = &request.hooks.on_provider_stream_event {
            let mut object = JsonObject::new();
            if let Some(members) = parsed.as_object() {
                for (key, value) in members.iter() {
                    object.insert(key, value.clone());
                }
            }
            observe(&object);
        }
        let converted = converter.convert(&parsed).map_err(StreamFailure::Message)?;
        let terminal = converted.is_terminal();
        sender.push(converted);
        if terminal {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn read_body_text(response: HttpResponse) -> String {
    let mut body: BodyStream = response.body;
    let mut text = Vec::new();
    while let Some(chunk) = body.recv().await {
        match chunk {
            Ok(chunk) => text.extend_from_slice(&chunk),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

fn pending_message(model: &Model, timestamp: JsNumber) -> AssistantMessage {
    AssistantMessage::pending(
        Api::from(API),
        ProviderId::from(model.provider.as_str().to_string()),
        model.id.clone(),
        timestamp,
    )
}

fn failure_event(
    model: &Model,
    failure: &StreamFailure,
    request: &DpiMessagesRequest,
) -> AssistantMessageEvent {
    let aborted = request
        .hooks
        .cancel
        .as_ref()
        .is_some_and(dpi_ai_core::CancelToken::is_cancelled);
    let mut message = pending_message(model, request.clock.now());
    message.stop_reason = if aborted {
        StopReason::Aborted
    } else {
        StopReason::Error
    };
    message.error_message = Some(failure.message());
    // A backend failure keeps the diagnostic context the original attaches, so a caller sees the
    // status and URL the gateway answered with.
    if !aborted && let StreamFailure::Response(error) = failure {
        message.diagnostics = Some(vec![AssistantMessageDiagnostic {
            kind: "dpi_messages_response_failure".to_string(),
            timestamp: request.clock.now(),
            error: Some(DiagnosticErrorInfo {
                name: Some("DpiMessagesResponseError".to_string()),
                message: error.message.clone(),
                stack: None,
                code: error.code.clone().map(DiagnosticCode::Text),
                extra: Extra::new(),
            }),
            details: Some(error.diagnostic_details.clone()),
            extra: Extra::new(),
        }]);
    }
    AssistantMessageEvent::Error {
        reason: if aborted {
            ErrorReason::Aborted
        } else {
            ErrorReason::Error
        },
        error: message,
        extra: Extra::new(),
    }
}

/// `createPiMessagesResponseError`: the message a caller reads plus the diagnostic details.
fn create_response_error(
    model: &Model,
    url: &str,
    status: u16,
    status_text: &str,
    body: &str,
    timestamp: JsNumber,
) -> DpiMessagesResponseError {
    let parsed = JsonValue::parse(body).ok();
    let error_object = parsed
        .as_ref()
        .and_then(|parsed| parsed.get("error"))
        .and_then(JsonValue::as_object);
    let message = error_object
        .and_then(|error| error.get("message"))
        .and_then(JsonValue::as_str);
    let code = error_object
        .and_then(|error| error.get("code"))
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    let suffix = message.unwrap_or(body);
    let code_suffix = code
        .as_ref()
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    let composed = format!("{status} {status_text}: {suffix}{code_suffix}");

    let mut details = JsonObject::new();
    details.insert("version", JsonValue::from(1i64));
    details.insert(
        "provider",
        JsonValue::from(model.provider.as_str().to_string()),
    );
    details.insert("model", JsonValue::from(model.id.clone()));
    details.insert("url", JsonValue::from(url.to_string()));
    details.insert("status", JsonValue::from(i64::from(status)));
    details.insert("statusText", JsonValue::from(status_text.to_string()));
    match error_object {
        Some(error) => {
            details.insert("error", JsonValue::Object(error.clone()));
        }
        None => {
            details.insert("body", JsonValue::from(truncate_diagnostic_string(body)));
        }
    }
    details.insert("timestampMs", JsonValue::from(timestamp));

    DpiMessagesResponseError {
        message: composed,
        code,
        diagnostic_details: details,
    }
}

/// `truncateDiagnosticString`: cap a body kept in diagnostics, and mark that it was cut.
fn truncate_diagnostic_string(value: &str) -> String {
    if js::utf16_len(value) > MAX_DIAGNOSTIC_CHARS {
        let (head, _) = js::slice_utf16(value, 0, MAX_DIAGNOSTIC_CHARS);
        format!("{head}…")
    } else {
        value.to_string()
    }
}

fn insert_option(object: &mut JsonObject, key: &str, value: Option<JsonValue>) {
    if let Some(value) = value {
        object.insert(key, value);
    }
}

fn tool_choice_json(choice: &DpiMessagesToolChoice) -> JsonValue {
    match choice {
        DpiMessagesToolChoice::Preset(preset) => JsonValue::from(match preset {
            CompletionsToolChoicePreset::None => "none",
            CompletionsToolChoicePreset::Auto => "auto",
            CompletionsToolChoicePreset::Required => "required",
        }),
        // Passed through as given: this API forwards `toolChoice` to the backend rather than
        // translating it, so a named function arrives as `{ function: { name } }` with no `type`
        // member. Recorded from the original, which is why the absence of `type` is deliberate.
        DpiMessagesToolChoice::Function { function, .. } => {
            let mut inner = JsonObject::new();
            inner.insert("name", JsonValue::from(function.name.clone()));
            let mut object = JsonObject::new();
            object.insert("function", JsonValue::Object(inner));
            JsonValue::Object(object)
        }
    }
}

/// `getProviderEnvValue`: the scoped environment first, then the process environment.
///
/// The original also reads `/proc/self/environ` as a Bun-sandbox fallback; a Rust process inherits
/// its environment normally, so there is nothing to recover.
#[must_use]
pub fn provider_env_value(name: &str, env: Option<&ProviderEnv>) -> Option<String> {
    // `env?.[name] || process.env[name]`: the scoped override wins, an empty value falls through.
    env.and_then(|env| env.get(name).cloned())
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

/// `resolveCacheRetention`: the caller's value, else the legacy `DPI_CACHE_RETENTION` opt-in.
fn resolve_cache_retention(
    cache_retention: Option<CacheRetention>,
    env: Option<&ProviderEnv>,
) -> Option<CacheRetention> {
    if cache_retention.is_some() {
        return cache_retention;
    }
    if provider_env_value("DPI_CACHE_RETENTION", env).as_deref() == Some("long") {
        Some(CacheRetention::Long)
    } else {
        None
    }
}

/// Converts wire events into the internal protocol, keeping the shared partial message.
struct EventConverter {
    partial: AssistantMessage,
    tool_arguments: HashMap<usize, dpi_ai_core::streaming_json::ToolCallArgumentsStream>,
}

impl EventConverter {
    fn new(partial: AssistantMessage) -> Self {
        Self {
            partial,
            tool_arguments: HashMap::new(),
        }
    }

    fn convert(&mut self, event: &JsonValue) -> Result<AssistantMessageEvent, String> {
        let kind = event
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        let index = if event.get("contentIndex").is_some() {
            Some(self.validate_content_index(event, &kind)?)
        } else {
            None
        };
        match kind.as_str() {
            "done" => {
                let reason = event
                    .get("reason")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("stop");
                let stop_reason = match reason {
                    "stop" => StopReason::Stop,
                    "length" => StopReason::Length,
                    "toolUse" => StopReason::ToolUse,
                    other => {
                        return Err(format!("Invalid pi-messages done reason {other:?}"));
                    }
                };
                self.partial.stop_reason = stop_reason;
                if let Some(usage) = event.get("usage") {
                    self.partial.usage = parse_usage(usage)?;
                }
                if let Some(response_id) = event.get("responseId").and_then(JsonValue::as_str) {
                    self.partial.response_id = Some(response_id.to_string());
                }
                if let Some(response_model) = event.get("responseModel").and_then(JsonValue::as_str)
                {
                    self.partial.response_model = Some(response_model.to_string());
                }
                if let Some(level) = event
                    .get("providerThinkingLevel")
                    .and_then(JsonValue::as_str)
                {
                    self.partial.provider_thinking_level = Some(level.to_string());
                }
                if let Some(rewrite) = event.get("rewrite") {
                    self.append_rewrite(rewrite);
                }
                Ok(AssistantMessageEvent::Done {
                    reason: dpi_ai_core::DoneReason::from_stop_reason(stop_reason)
                        .expect("done carries a done reason"),
                    message: self.partial.clone(),
                    extra: Extra::new(),
                })
            }
            "error" => {
                let reason = event
                    .get("reason")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("error");
                let stop_reason = match reason {
                    "aborted" => StopReason::Aborted,
                    "error" => StopReason::Error,
                    other => {
                        return Err(format!("Invalid pi-messages error reason {other:?}"));
                    }
                };
                self.partial.stop_reason = stop_reason;
                if let Some(usage) = event.get("usage") {
                    self.partial.usage = parse_usage(usage)?;
                }
                if let Some(message) = event.get("errorMessage").and_then(JsonValue::as_str) {
                    self.partial.error_message = Some(message.to_string());
                }
                if let Some(response_id) = event.get("responseId").and_then(JsonValue::as_str) {
                    self.partial.response_id = Some(response_id.to_string());
                }
                if let Some(response_model) = event.get("responseModel").and_then(JsonValue::as_str)
                {
                    self.partial.response_model = Some(response_model.to_string());
                }
                if let Some(level) = event
                    .get("providerThinkingLevel")
                    .and_then(JsonValue::as_str)
                {
                    self.partial.provider_thinking_level = Some(level.to_string());
                }
                if let Some(rewrite) = event.get("rewrite") {
                    self.append_rewrite(rewrite);
                }
                Ok(AssistantMessageEvent::Error {
                    reason: ErrorReason::from_stop_reason(stop_reason)
                        .expect("error carries an error reason"),
                    error: self.partial.clone(),
                    extra: Extra::new(),
                })
            }
            "start" => Ok(AssistantMessageEvent::Start {
                partial: self.partial.clone(),
                extra: extra_of(event, &["type"]),
            }),
            "text_start" => {
                let index = index.expect("a content event carries an index");
                self.partial
                    .content
                    .push(AssistantContent::Text(TextContent {
                        kind: TextKind::Text,
                        text: String::new(),
                        text_signature: None,
                        extra: Extra::new(),
                    }));
                Ok(AssistantMessageEvent::TextStart {
                    content_index: JsNumber::from(index),
                    partial: self.partial.clone(),
                    extra: extra_of(event, &["type", "contentIndex"]),
                })
            }
            "text_delta" => {
                let index = index.expect("a content event carries an index");
                let delta = event
                    .get("delta")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(AssistantContent::Text(block)) = self.partial.content.get_mut(index) {
                    block.text.push_str(&delta);
                }
                Ok(AssistantMessageEvent::TextDelta {
                    content_index: JsNumber::from(index),
                    delta,
                    partial: self.partial.clone(),
                    extra: extra_of(event, &["type", "contentIndex", "delta"]),
                })
            }
            "text_end" => {
                let index = index.expect("a content event carries an index");
                let content = event
                    .get("content")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                let signature = event
                    .get("contentSignature")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
                if let Some(AssistantContent::Text(block)) = self.partial.content.get_mut(index) {
                    block.text = content.clone();
                    block.text_signature = signature;
                }
                Ok(AssistantMessageEvent::TextEnd {
                    content_index: JsNumber::from(index),
                    content,
                    partial: self.partial.clone(),
                    extra: extra_of(event, &["type", "contentIndex", "content"]),
                })
            }
            "thinking_start" => {
                let index = index.expect("a content event carries an index");
                self.partial
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent {
                        kind: ThinkingKind::Thinking,
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: None,
                        extra: Extra::new(),
                    }));
                Ok(AssistantMessageEvent::ThinkingStart {
                    content_index: JsNumber::from(index),
                    partial: self.partial.clone(),
                    extra: extra_of(event, &["type", "contentIndex"]),
                })
            }
            "thinking_delta" => {
                let index = index.expect("a content event carries an index");
                let delta = event
                    .get("delta")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(AssistantContent::Thinking(block)) = self.partial.content.get_mut(index)
                {
                    block.thinking.push_str(&delta);
                }
                Ok(AssistantMessageEvent::ThinkingDelta {
                    content_index: JsNumber::from(index),
                    delta,
                    partial: self.partial.clone(),
                    extra: extra_of(event, &["type", "contentIndex", "delta"]),
                })
            }
            "thinking_end" => {
                let index = index.expect("a content event carries an index");
                let content = event
                    .get("content")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                let signature = event
                    .get("contentSignature")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string);
                let redacted = event.get("redacted").and_then(JsonValue::as_bool);
                if let Some(AssistantContent::Thinking(block)) = self.partial.content.get_mut(index)
                {
                    block.thinking = content.clone();
                    block.thinking_signature = signature;
                    block.redacted = redacted;
                }
                Ok(AssistantMessageEvent::ThinkingEnd {
                    content_index: JsNumber::from(index),
                    content,
                    partial: self.partial.clone(),
                    extra: extra_of(event, &["type", "contentIndex", "content"]),
                })
            }
            "toolcall_start" => {
                let index = index.expect("a content event carries an index");
                let id = event
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                let name = event
                    .get("toolName")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                self.partial
                    .content
                    .push(AssistantContent::ToolCall(ToolCall {
                        kind: ToolCallKind::ToolCall,
                        id,
                        name,
                        arguments: JsonObject::new(),
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                        extra: Extra::new(),
                    }));
                self.tool_arguments.insert(
                    index,
                    dpi_ai_core::streaming_json::ToolCallArgumentsStream::new(),
                );
                Ok(AssistantMessageEvent::ToolCallStart {
                    content_index: JsNumber::from(index),
                    partial: self.partial.clone(),
                    // `{ ...event, partial }` keeps the wire's own `id` and `toolName` on the event.
                    extra: extra_of(event, &["type", "contentIndex"]),
                })
            }
            "toolcall_delta" => {
                let index = index.expect("a content event carries an index");
                let delta = event
                    .get("delta")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_string();
                if let Some(arguments) = self.tool_arguments.get_mut(&index) {
                    let partial_arguments = arguments.append(&delta);
                    if let Some(AssistantContent::ToolCall(call)) =
                        self.partial.content.get_mut(index)
                    {
                        call.arguments = partial_arguments;
                    }
                }
                Ok(AssistantMessageEvent::ToolCallDelta {
                    content_index: JsNumber::from(index),
                    delta,
                    partial: self.partial.clone(),
                    extra: extra_of(event, &["type", "contentIndex", "delta"]),
                })
            }
            "toolcall_end" => {
                let index = index.expect("a content event carries an index");
                let Some(wire_call) = event.get("toolCall") else {
                    return Err("pi-messages toolcall_end without a toolCall".to_string());
                };
                let serialized = wire_call.to_json_text();
                let call: ToolCall = serde_json::from_str(&serialized)
                    .map_err(|error| format!("Invalid pi-messages toolCall: {error}"))?;
                if let Some(AssistantContent::ToolCall(block)) = self.partial.content.get_mut(index)
                {
                    *block = call;
                }
                self.tool_arguments.remove(&index);
                let Some(AssistantContent::ToolCall(call)) =
                    self.partial.content.get(index).cloned()
                else {
                    return Err("pi-messages toolcall_end without a tool call block".to_string());
                };
                Ok(AssistantMessageEvent::ToolCallEnd {
                    content_index: JsNumber::from(index),
                    tool_call: call,
                    partial: self.partial.clone(),
                    extra: Extra::new(),
                })
            }
            other => Err(format!("Unported pi-messages event kind {other:?}")),
        }
    }

    /// Appends the `dpi_messages_rewrite` diagnostic.
    fn append_rewrite(&mut self, rewrite: &JsonValue) {
        let Some(details) = rewrite.as_object() else {
            return;
        };
        let mut message_details = JsonObject::new();
        for (key, value) in details.iter() {
            message_details.insert(key, value.clone());
        }
        let mut diagnostics = self.partial.diagnostics.take().unwrap_or_default();
        diagnostics.push(AssistantMessageDiagnostic {
            kind: "dpi_messages_rewrite".to_string(),
            timestamp: JsNumber::new(0.0),
            error: None,
            details: Some(message_details),
            extra: Extra::new(),
        });
        self.partial.diagnostics = Some(diagnostics);
    }

    /// Rejects an index the content array cannot take, and returns it as a `usize`.
    ///
    /// The index comes from the wire and keys the content array: `__proto__` would reach
    /// `Array.prototype`, and a huge index would make a sparse array of billions of holes. A `_start`
    /// adds the next block; any other event needs one to exist.
    fn validate_content_index(&self, event: &JsonValue, kind: &str) -> Result<usize, String> {
        let index = event.get("contentIndex");
        // The original's limit is `content.length` for a start and `content.length - 1` otherwise,
        // so with no blocks a non-start event's limit is -1 and no index is valid. A signed compare
        // keeps that: an unsigned `- 1` would wrap and admit index 0.
        let length = self.partial.content.len() as i64;
        let limit = if kind.ends_with("_start") {
            length
        } else {
            length - 1
        };
        let number = index.and_then(JsonValue::as_number);
        let valid = number
            .filter(|number| number.get() >= 0.0 && number.get().fract() == 0.0)
            .is_some_and(|number| number.get() <= limit as f64);
        if !valid {
            let shown = index
                .map(JsonValue::to_json_text)
                .unwrap_or_else(|| "undefined".to_string());
            return Err(format!(
                "Invalid contentIndex {shown} in pi-messages {kind} event"
            ));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Ok(number.expect("validated").get() as usize)
    }
}

/// The members of a wire event the port does not model, for an event that carries them.
fn extra_of(event: &JsonValue, known: &[&str]) -> Extra {
    let mut extra = Extra::new();
    if let Some(members) = event.as_object() {
        for (key, value) in members.iter() {
            if !known.contains(&key) {
                extra.insert(key, value.clone());
            }
        }
    }
    extra
}

fn parse_usage(value: &JsonValue) -> Result<Usage, String> {
    serde_json::from_str(&value.to_json_text())
        .map_err(|error| format!("Invalid pi-messages usage: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;
    use dpi_ai_core::Message;
    use dpi_ai_core::json::OrderedMap;

    fn model() -> Model {
        let mut model: Model = serde_json::from_str(
            r#"{"id":"auto","name":"Radius Auto","api":"pi-messages","provider":"radius",
                "baseUrl":"http://127.0.0.1:1/v1","input":["text"],
                "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0.2},
                "reasoning":false,"contextWindow":128000,"maxTokens":16384}"#,
        )
        .expect("model");
        model.extra = Extra::new();
        model
    }

    fn context() -> Context {
        Context {
            system_prompt: None,
            messages: vec![Message::User(dpi_ai_core::UserMessage {
                role: dpi_ai_core::message::UserRole::User,
                content: dpi_ai_core::message::UserContent::Text("Hello".to_string()),
                timestamp: JsNumber::from(1_700_000_000_000i64),
                extra: Extra::new(),
            })],
            tools: None,
            extra: Extra::new(),
        }
    }

    fn options() -> DpiMessagesOptions {
        DpiMessagesOptions {
            api_key: Some("test-key".to_string()),
            session_id: Some("session-1".to_string()),
            tool_choice: Some(DpiMessagesToolChoice::Preset(
                CompletionsToolChoicePreset::Auto,
            )),
            max_tokens: Some(JsNumber::from(100i64)),
            headers: {
                let mut headers = OrderedMap::new();
                headers.insert("x-custom", Some("1".to_string()));
                Some(headers)
            },
            ..DpiMessagesOptions::default()
        }
    }

    #[test]
    fn the_request_is_one_post_with_the_bearer_key_and_ordered_headers() {
        let hooks = RequestHooks::default();
        let request =
            build_request(&model(), &context(), Some(&options()), &hooks, None).expect("request");
        assert_eq!(request.url, "http://127.0.0.1:1/v1/messages");
        assert_eq!(request.method, "POST");
        let names: Vec<&str> = request.headers.keys().collect();
        assert_eq!(
            names,
            vec![
                "User-Agent",
                "authorization",
                "accept",
                "content-type",
                "x-custom"
            ]
        );
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer test-key")
        );
        assert_eq!(
            request.headers.get("accept").map(String::as_str),
            Some("text/event-stream")
        );
        assert_eq!(
            request.body,
            r#"{"model":"auto","context":{"messages":[{"role":"user","content":"Hello","timestamp":1700000000000}]},"options":{"maxTokens":100,"sessionId":"session-1","toolChoice":"auto"}}"#
        );
    }

    #[test]
    fn a_missing_api_key_is_the_original_message() {
        let hooks = RequestHooks::default();
        let error = build_request(&model(), &context(), None, &hooks, None).unwrap_err();
        assert_eq!(error, "No API key provided for provider \"radius\"");
    }

    #[test]
    fn debug_adds_the_query_parameter_and_nulls_remove_a_header() {
        let mut options = options();
        options.debug = Some(true);
        let mut headers = OrderedMap::new();
        headers.insert("x-custom", None);
        options.headers = Some(headers);
        let request = build_request(
            &model(),
            &context(),
            Some(&options),
            &RequestHooks::default(),
            None,
        )
        .expect("request");
        assert_eq!(request.url, "http://127.0.0.1:1/v1/messages?debug=1");
        assert_eq!(request.headers.get("x-custom"), None);
    }

    #[test]
    fn a_content_index_beyond_the_next_block_is_rejected() {
        let converter_partial = pending_message(&model(), JsNumber::from(0i64));
        let mut converter = EventConverter::new(converter_partial);
        let event = JsonValue::parse(r#"{"type":"text_start","contentIndex":7}"#).expect("event");
        let error = converter.convert(&event).unwrap_err();
        assert_eq!(
            error,
            "Invalid contentIndex 7 in pi-messages text_start event"
        );
    }

    #[test]
    fn a_delta_without_a_block_is_rejected() {
        let mut converter = EventConverter::new(pending_message(&model(), JsNumber::from(0i64)));
        let event = JsonValue::parse(r#"{"type":"text_delta","contentIndex":0,"delta":"x"}"#)
            .expect("event");
        let error = converter.convert(&event).unwrap_err();
        assert_eq!(
            error,
            "Invalid contentIndex 0 in pi-messages text_delta event"
        );
    }

    #[test]
    fn text_and_tool_events_build_the_partial_message() {
        let mut converter = EventConverter::new(pending_message(&model(), JsNumber::from(0i64)));
        for wire in [
            r#"{"type":"start"}"#,
            r#"{"type":"text_start","contentIndex":0}"#,
            r#"{"type":"text_delta","contentIndex":0,"delta":"Hel"}"#,
            r#"{"type":"text_delta","contentIndex":0,"delta":"lo"}"#,
            r#"{"type":"text_end","contentIndex":0,"content":"Hello"}"#,
            r#"{"type":"toolcall_start","contentIndex":1,"id":"call_1","toolName":"read"}"#,
            r#"{"type":"toolcall_delta","contentIndex":1,"delta":"{\"path\":"}"#,
            r#"{"type":"toolcall_delta","contentIndex":1,"delta":"\"a.txt\"}"}"#,
            r#"{"type":"toolcall_end","contentIndex":1,"toolCall":{"type":"toolCall","id":"call_1","name":"read","arguments":{"path":"a.txt"}}}"#,
        ] {
            let event = JsonValue::parse(wire).expect("event");
            converter.convert(&event).expect("converted");
        }
        let done = JsonValue::parse(
            r#"{"type":"done","reason":"toolUse","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":15,"cost":{"input":0.1,"output":0.2,"cacheRead":0,"cacheWrite":0,"total":0.3}},"responseId":"resp_1","responseModel":"claude-opus-5-5","providerThinkingLevel":"high"}"#,
        )
        .expect("done");
        let event = converter.convert(&done).expect("converted");
        let message = event.terminal_message().expect("terminal");
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.response_id.as_deref(), Some("resp_1"));
        assert_eq!(message.response_model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(message.provider_thinking_level.as_deref(), Some("high"));
        assert_eq!(
            serde_json::to_string(&message.content).unwrap(),
            r#"[{"type":"text","text":"Hello"},{"type":"toolCall","id":"call_1","name":"read","arguments":{"path":"a.txt"}}]"#
        );
    }

    #[test]
    fn the_clock_is_the_message_timestamp() {
        let fixed = FixedClock::new(1_700_000_000_123.0);
        let message = pending_message(&model(), fixed.clock().now());
        assert_eq!(message.timestamp.get(), 1_700_000_000_123.0);
    }
}
