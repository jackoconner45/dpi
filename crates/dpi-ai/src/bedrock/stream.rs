// The ConverseStream request path: config in, one signed request out, the reply's events pushed.
//
// What the original delegates and this module therefore owns:
//
//   * **The client configuration.** Region, endpoint, credentials and the bearer-token branch, in the
//     order `bedrock-converse-stream.ts` resolves them (see [`super::credentials`]).
//   * **The request.** The body from [`super::request`], the header list in the order the SDK's
//     middleware stack produces it, the SigV4 signature (or the bearer header), and the URL the
//     endpoint resolver builds.
//   * **The reply.** Read through [`super::response`]'s decoder, with each item offered to
//     `onProviderStreamEvent` and applied to the message.
//   * **The failures.** A non-2xx response becomes a service exception with the prefix
//     `formatBedrockError` gives it; a mid-stream exception keeps its own shape; the diagnostic the
//     session records carries status, code and request id.
//   * **The adapter's own retry.** Bedrock validates tool schemas before it streams, so a rejection
//     about strict-tool limits is resent once with the preferred-strict tools downgraded, and the
//     session remembers it. This is not the SDK's transport retry: that one is in [`super::retry`].
//
// Deliberately not ported, each named where it would apply:
//
//   * **The proxy handler and `AWS_BEDROCK_FORCE_HTTP1`.** Both exist to give the SDK's HTTP/2 handler
//     a proxy; the caller's `HttpClient` owns the transport here, so the port reads neither value.
//   * **The SDK's credential chain beyond static keys.** SSO, assume-role, `credential_process`,
//     IMDS and the container endpoint are gaps at the point they are reached, in
//     [`super::credentials`].
//   * **`user-agent`.** The port sends the crate's own identity instead of naming the JS runtime and
//     the host kernel. `x-amz-user-agent` is reproduced exactly, because it is signed.
//   * **The `onResponse` fallback for a raw response.** The original adds a deserialize middleware to
//     see a gateway's own headers, and falls back to `$metadata` when the middleware did not run. The
//     port's response *is* the raw one, so the observer is called with the status and every header.

use std::sync::Arc;

use dpi_ai_core::identity::{UserAgentMode, UserAgentPreset};
use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::model::Model;
use dpi_ai_core::stream::{
    AssistantMessageEvent, AssistantMessageEventStream, DoneReason, ErrorReason, StreamSender,
    StreamTiming,
};
use dpi_ai_core::{
    AssistantMessage, AssistantMessageDiagnostic, BedrockOptions, CancelToken, Context,
    DiagnosticErrorInfo, Extra, JsNumber, ProviderResponse, RequestHooks, Runtime,
    SimpleStreamOptions, StopReason,
};

use crate::bedrock::credentials::{BedrockAuth, ClientConfig, resolve_config};
use crate::bedrock::eventstream::EventStreamDecoder;
use crate::bedrock::request::{
    CommandInput, build_command_input, is_anthropic_claude_model, operation_path,
    resolve_cache_retention, serialize_body,
};
use crate::bedrock::response::{DecodedFrame, StreamFailure, StreamState, decode_frame};
use crate::bedrock::retry;
use crate::bedrock::sigv4::{self, SignableRequest};
use crate::bedrock_capabilities;
use crate::clock::Clock;
use crate::headers::{Headers, provider_headers_to_record};
use crate::http::{BodyStream, HttpClient, HttpError, HttpRequest};
use crate::simple_options::{
    adjust_max_tokens_for_thinking, build_base_options, clamp_max_tokens_to_context,
    clamp_reasoning, clamp_thinking_budget_to_answer_room,
};
use crate::strict_tool_limits::{is_strict_tool_limit_error_message, strict_tool_limit_sessions};

/// Over-long diagnostic values are dropped rather than truncated: a truncated request id is not a
/// request id.
pub const MAX_DIAGNOSTIC_VALUE_CHARS: usize = 200;

/// The `@aws-sdk/client-bedrock-runtime` version this port reproduces the wire shape of.
///
/// It is the client's own `version` constant, and it appears in `x-amz-user-agent`, which SigV4 signs.
pub const AWS_SDK_CLIENT_VERSION: &str = "3.1126.0";

/// The `bedrock:CallWithBearerToken` header's scheme.
const BEARER_SCHEME: &str = "Bearer";

/// The response header the SDK reads as `$metadata.requestId`.
const REQUEST_ID_HEADER: &str = "x-amzn-requestid";

/// The header the SDK names a modeled exception by.
const ERROR_TYPE_HEADER: &str = "x-amzn-errortype";

/// The provider's own name for a failure whose code nothing names, which the SDK's `throwDefaultError`
/// also uses.
const UNKNOWN_ERROR: &str = "Unknown";

/// The body's member the SDK reads as an error message, in the order it tries them.
const ERROR_MESSAGE_MEMBERS: [&str; 2] = ["message", "Message"];

/// The generator behind `amz-sdk-invocation-id`, which the SDK draws from `crypto.randomUUID`.
///
/// It is a seam for the same reason the clock is: the id is signed, so a recorded signature is only
/// reproducible when the id is. [`RequestIds::random`] is the production value.
#[derive(Clone)]
pub struct RequestIds {
    generator: Arc<dyn Fn() -> String + Send + Sync>,
}

impl RequestIds {
    /// Ids from the host's entropy, as `crypto.randomUUID` produces them.
    #[must_use]
    pub fn random() -> Self {
        Self {
            generator: Arc::new(random_uuid),
        }
    }

    /// One fixed id, for a caller that records the request.
    #[must_use]
    pub fn fixed(id: &str) -> Self {
        let id = id.to_string();
        Self {
            generator: Arc::new(move || id.clone()),
        }
    }

    /// The next invocation id.
    #[must_use]
    pub fn next(&self) -> String {
        (self.generator)()
    }
}

impl Default for RequestIds {
    fn default() -> Self {
        Self::random()
    }
}

impl std::fmt::Debug for RequestIds {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RequestIds").finish_non_exhaustive()
    }
}

/// Everything one request needs besides the model, the context and the options.
#[derive(Clone)]
pub struct BedrockRequest {
    /// The client to send through.
    pub http: Arc<dyn HttpClient>,
    /// The clock for the message timestamp and the signing date.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description for the crate's own `user-agent`.
    pub runtime: Option<Runtime>,
    /// The invocation-id generator, which the SDK draws from `crypto.randomUUID`.
    pub ids: RequestIds,
}

impl Default for BedrockRequest {
    fn default() -> Self {
        Self {
            http: Arc::new(crate::http::NoHttpClient),
            clock: Clock::from_fns(|| 0.0, || 0.0),
            hooks: RequestHooks::default(),
            runtime: None,
            ids: RequestIds::random(),
        }
    }
}

impl std::fmt::Debug for BedrockRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BedrockRequest")
            .field("clock", &self.clock)
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .field("ids", &self.ids)
            .finish()
    }
}

/// `stream`: one request, and the event stream its response produces.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&BedrockOptions>,
    request: &BedrockRequest,
) -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    let producer = sender.clone();
    let task_model = model.clone();
    let task_context = context.clone();
    let task_options = options.cloned();
    let task_request = request.clone();
    let body = async move {
        let mut state = StreamState::new(&task_model, task_request.clock.now());
        // Outside the loop and outside the failure, so a mid-stream failure can still be correlated
        // with the response that answered: an exception delivered as a stream event has no HTTP
        // metadata of its own.
        let mut response_request_id: Option<String> = None;
        if let Err(failure) = execute(
            &task_model,
            &task_context,
            task_options.as_ref(),
            &task_request,
            &producer,
            &mut state,
            &mut response_request_id,
        )
        .await
        {
            let aborted = cancelled(&task_request.hooks);
            // A stream can settle without stopping every block, so the blocks are finalised here too.
            state.flush_open_blocks();
            let output = state.output_mut();
            output.stop_reason = if aborted {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            output.error_message = Some(failure.formatted());
            if output.stop_reason == StopReason::Error {
                append_failure_diagnostic(
                    output,
                    &failure,
                    response_request_id.as_deref(),
                    task_request.clock.now(),
                );
            }
            let message = state.output().clone();
            producer.push(AssistantMessageEvent::Error {
                reason: if aborted {
                    ErrorReason::Aborted
                } else {
                    ErrorReason::Error
                },
                error: message,
                extra: Extra::new(),
            });
            producer.end(None);
        }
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

/// `streamSimple`: the neutral options mapped onto Bedrock's thinking fields.
///
/// Without `reasoning` the call sends nothing extra. An adaptive-thinking Claude model passes the
/// level through; any other Claude model turns it into a budget, raises `maxTokens` to fit it, and
/// clamps the budget so an answer still fits under the same ceiling. The key comes from the simple
/// options, because the original's `buildBaseOptions` call passes `apiKey` as `undefined`.
#[must_use]
pub fn simple_options(
    model: &Model,
    options: &SimpleStreamOptions,
    estimated_input_tokens: f64,
) -> BedrockOptions {
    let base = build_base_options(model, estimated_input_tokens, Some(options), None);
    let mut result = BedrockOptions {
        api_key: base.api_key.clone().or_else(|| options.api_key.clone()),
        env: base.env,
        headers: base.headers,
        identity: base.identity,
        timeout_ms: base.timeout_ms,
        max_retries: base.max_retries,
        max_retry_delay_ms: base.max_retry_delay_ms,
        temperature: base.temperature,
        sampling_params: base.sampling_params,
        max_tokens: base.max_tokens,
        transport: base.transport,
        cache_retention: base.cache_retention,
        session_id: base.session_id,
        disable_continuation: base.disable_continuation,
        websocket_connect_timeout_ms: base.websocket_connect_timeout_ms,
        metadata: base.metadata,
        // `region` and `profile` are Bedrock-only members of the options; the neutral simple options
        // carry neither, so a `streamSimple` call takes them from the environment.
        region: None,
        profile: None,
        tool_choice: options.tool_choice.map(tool_choice_of),
        reasoning: options.reasoning,
        thinking_budgets: options.thinking_budgets.clone(),
        interleaved_thinking: None,
        thinking_display: None,
        request_metadata: None,
        bearer_token: None,
        extra: Extra::new(),
    };
    let Some(reasoning) = options.reasoning else {
        return result;
    };
    if !is_anthropic_claude_model(model) {
        return result;
    }
    if bedrock_capabilities::supports_adaptive_thinking(&model.id, Some(&model.name)) {
        return result;
    }

    // `base.maxTokens` is the ceiling the caller asked for; the helper fits the budget under it.
    let base_max_tokens = result.max_tokens.map(JsNumber::get);
    let (adjusted_max_tokens, thinking_budget) = adjust_max_tokens_for_thinking(
        base_max_tokens,
        model.max_tokens.get(),
        reasoning,
        options.thinking_budgets.as_ref(),
    );
    let max_tokens =
        clamp_max_tokens_to_context(model, estimated_input_tokens, adjusted_max_tokens);
    result.max_tokens = Some(JsNumber::new(max_tokens));
    let mut budgets = options.thinking_budgets.clone().unwrap_or_default();
    let clamped = clamp_reasoning(Some(reasoning)).unwrap_or(reasoning);
    let budget = clamp_thinking_budget_to_answer_room(thinking_budget, max_tokens);
    match clamped {
        dpi_ai_core::ThinkingLevel::Minimal => budgets.minimal = Some(JsNumber::new(budget)),
        dpi_ai_core::ThinkingLevel::Low => budgets.low = Some(JsNumber::new(budget)),
        dpi_ai_core::ThinkingLevel::Medium => budgets.medium = Some(JsNumber::new(budget)),
        dpi_ai_core::ThinkingLevel::High
        | dpi_ai_core::ThinkingLevel::Xhigh
        | dpi_ai_core::ThinkingLevel::Max => budgets.high = Some(JsNumber::new(budget)),
    }
    result.thinking_budgets = Some(budgets);
    result
}

/// The neutral tool choice as Bedrock's own union, which is Anthropic's.
fn tool_choice_of(
    choice: dpi_ai_core::ToolChoice,
) -> dpi_ai_core::provider_options::AnthropicToolChoice {
    use dpi_ai_core::provider_options::{AnthropicToolChoice, AnthropicToolChoicePreset};
    match choice {
        dpi_ai_core::ToolChoice::None => {
            AnthropicToolChoice::Preset(AnthropicToolChoicePreset::None)
        }
        dpi_ai_core::ToolChoice::Auto => {
            AnthropicToolChoice::Preset(AnthropicToolChoicePreset::Auto)
        }
    }
}

/// One request's resolved state: the client configuration and the session id.
struct Session {
    config: ClientConfig,
    resolved_cache_retention: dpi_ai_core::CacheRetention,
    max_tokens: Option<f64>,
}

/// The request loop: build, sign, send, decode, and the adapter's own strict-tool retry.
async fn execute(
    model: &Model,
    context: &Context,
    options: Option<&BedrockOptions>,
    request: &BedrockRequest,
    sender: &StreamSender,
    state: &mut StreamState,
    response_request_id: &mut Option<String>,
) -> Result<(), StreamFailure> {
    let env = options.and_then(|options| options.env.as_ref());
    let normalized = dpi_ai_core::transcript::collapse_system_messages(
        &dpi_ai_core::TranscriptContext::normalize(context.clone()),
    );
    let config = resolve_config(model, options).map_err(StreamFailure::Message)?;
    let resolved_cache_retention =
        resolve_cache_retention(options.and_then(|options| options.cache_retention), env);
    let max_tokens = options
        .and_then(|options| options.max_tokens)
        .map(JsNumber::get)
        .or_else(|| {
            if is_anthropic_claude_model(model) {
                Some(model.max_tokens.get())
            } else {
                None
            }
        });
    let session = Session {
        config,
        resolved_cache_retention,
        max_tokens,
    };
    let session_id = options.and_then(|options| options.session_id.as_deref());
    let strict_limits = strict_tool_limit_sessions();
    let mut disable_preferred_strict_tools = strict_limits.has_exceeded(session_id);

    let response = loop {
        let mut command = build_command_input(
            model,
            &CommandInput {
                context: &normalized,
                cache_retention: session.resolved_cache_retention,
                max_tokens: session.max_tokens,
                disable_preferred_strict_tools,
            },
            options,
            request.clock.clone(),
        )
        .map_err(StreamFailure::Message)?;
        if let Some(inspect) = &request.hooks.on_payload {
            if let Some(replacement) = inspect(&command) {
                command = replacement;
            }
        }
        let body = serialize_body(&command);
        let outcome = send(model, options, request, &session, &body).await;
        match outcome {
            Ok(response) => {
                *response_request_id = response
                    .headers
                    .get(REQUEST_ID_HEADER)
                    .and_then(normalize_diagnostic_value);
                observe_response(&response, request);
                break response;
            }
            Err(failure) => {
                let aborted = cancelled(&request.hooks);
                let retryable_tool_limits = !aborted
                    && !disable_preferred_strict_tools
                    && matches!(
                        &failure,
                        StreamFailure::Service { name, message, .. }
                            if name == "ValidationException"
                                && is_strict_tool_limit_error_message(message)
                    );
                if !retryable_tool_limits {
                    return Err(failure);
                }
                disable_preferred_strict_tools = true;
                strict_limits.mark_exceeded(session_id);
                append_diagnostic(
                    state.output_mut(),
                    AssistantMessageDiagnostic {
                        kind: "bedrock_strict_tools_fallback".to_string(),
                        timestamp: request.clock.now(),
                        error: Some(DiagnosticErrorInfo {
                            name: None,
                            message: failure.core(),
                            stack: None,
                            code: None,
                            extra: Extra::new(),
                        }),
                        details: Some({
                            let mut details = JsonObject::new();
                            details
                                .insert("reason", JsonValue::from("strict_tool_limits_exceeded"));
                            details
                        }),
                        extra: Extra::new(),
                    },
                );
            }
        }
    };

    let mut response = response;
    read_stream(&mut response.body, request, sender, state).await?;

    if cancelled(&request.hooks) {
        return Err(StreamFailure::Message("Request was aborted".to_string()));
    }
    if state.output().stop_reason == StopReason::Pending {
        return Err(StreamFailure::Message(
            "Bedrock stream ended without a stop reason".to_string(),
        ));
    }
    if matches!(
        state.output().stop_reason,
        StopReason::Error | StopReason::Aborted
    ) {
        return Err(StreamFailure::Message(
            state
                .output()
                .error_message
                .clone()
                .unwrap_or_else(|| "An unknown error occurred".to_string()),
        ));
    }

    // A stream can settle without stopping every block, so finalise here too.
    state.flush_open_blocks();
    sender.push(AssistantMessageEvent::Done {
        reason: DoneReason::from_stop_reason(state.output().stop_reason)
            .unwrap_or(DoneReason::Stop),
        message: state.output().clone(),
        extra: Extra::new(),
    });
    sender.end(None);
    Ok(())
}

/// Reads the event stream, offering every item to the observer before applying it.
async fn read_stream(
    body: &mut BodyStream,
    request: &BedrockRequest,
    sender: &StreamSender,
    state: &mut StreamState,
) -> Result<(), StreamFailure> {
    let mut decoder = EventStreamDecoder::new();
    loop {
        let chunk = match body.recv().await {
            Some(Ok(chunk)) => chunk,
            Some(Err(HttpError::Aborted)) => {
                return Err(StreamFailure::Message("Request was aborted".to_string()));
            }
            Some(Err(error)) => return Err(StreamFailure::Transport(error.message())),
            None => break,
        };
        decoder.push(&chunk);
        while let Some(frame) = decoder
            .next_frame()
            .map_err(|error| StreamFailure::Message(error.to_string()))?
        {
            match decode_frame(&frame).map_err(StreamFailure::Message)? {
                DecodedFrame::Item(item) => {
                    if let Some(observe) = &request.hooks.on_provider_stream_event {
                        observe(&item.to_json());
                    }
                    state.apply(&item, sender).map_err(StreamFailure::Message)?;
                }
                // The SDK throws an exception frame from inside the iterator, so it reaches neither
                // the observer nor the message.
                DecodedFrame::Failure(failure) => return Err(failure),
            }
        }
    }
    decoder
        .finish()
        .map_err(|error| StreamFailure::Message(error.to_string()))?;
    Ok(())
}

/// Builds, signs and sends one request, retrying the way the SDK's standard strategy does.
async fn send(
    model: &Model,
    options: Option<&BedrockOptions>,
    request: &BedrockRequest,
    session: &Session,
    body: &str,
) -> Result<crate::http::HttpResponse, StreamFailure> {
    let operation = operation_path(&model.id);
    // SigV4 signs the URI as it is sent, which is the endpoint's path prefix followed by the
    // operation's path; `config.url` performs the same concatenation.
    let signed_path = format!("{}{}", session.config.endpoint.path, operation);
    let invocation_id = request.ids.next();
    let custom_headers =
        provider_headers_to_record(&[options.and_then(|options| options.headers.as_ref())]);
    let mut attempt = 1;
    loop {
        let mut headers = request_headers(
            &session.config,
            &HeaderInput {
                body_length: body.len(),
                attempt,
                invocation_id: &invocation_id,
                custom: custom_headers.as_ref(),
                identity: options.and_then(|options| options.identity.as_ref()),
                runtime: request.runtime.as_ref(),
            },
        );
        if let Some(credentials) = session.config.credentials() {
            let signable: Vec<(String, String)> = headers
                .iter()
                .map(|(n, v)| (n.clone(), v.clone()))
                .collect();
            let signed = sigv4::sign(
                &SignableRequest {
                    method: "POST",
                    path: &signed_path,
                    query: &[],
                    headers: &signable,
                },
                credentials,
                &session.config.region,
                body,
                request.clock.now_ms(),
            );
            headers.extend(signed.headers);
        } else if let BedrockAuth::Bearer(token) = &session.config.auth {
            headers.push((
                "Authorization".to_string(),
                format!("{BEARER_SCHEME} {token}"),
            ));
        }

        let mut record = dpi_ai_core::json::OrderedMap::new();
        for (name, value) in headers {
            record.insert(name, value);
        }
        let mut http_request =
            HttpRequest::post(session.config.url(&operation), record, body.to_string());
        http_request.timeout = options
            .and_then(|options| options.timeout_ms)
            .map(|milliseconds| std::time::Duration::from_secs_f64(milliseconds.get() / 1000.0));
        http_request.cancel = request.hooks.cancel.clone();

        // The hint a failed response carries is the SDK's, and it is read before the headers are
        // consumed by the failure's own composition.
        let (failure, server_hint) = match request.http.send(http_request).await {
            Ok(response) if response.is_ok() => return Ok(response),
            Ok(response) => {
                let status = response.status;
                let headers = response.headers.clone();
                let hint = retry::server_hint(&headers);
                let body = read_body_text(response.body).await;
                (service_failure(status, &headers, &body), hint)
            }
            Err(HttpError::Aborted) => {
                return Err(StreamFailure::Message("Request was aborted".to_string()));
            }
            Err(HttpError::Transport(message)) => (StreamFailure::Transport(message), None),
            Err(HttpError::Status {
                status,
                headers,
                body,
                ..
            }) => {
                let hint = retry::server_hint(&headers);
                (service_failure(status, &headers, &body), hint)
            }
        };

        let failure_kind = match &failure {
            StreamFailure::Service { name, status, .. } => {
                retry::Failure::response(Some(name.clone()), status.unwrap_or(0))
            }
            _ => retry::Failure::transport(),
        };
        if attempt >= retry::MAX_ATTEMPTS || !failure_kind.is_retryable() {
            return Err(failure);
        }
        if cancelled(&request.hooks) {
            return Err(failure);
        }
        let delay = retry::retry_delay_ms(
            attempt,
            retry::delay_base_ms(&failure_kind),
            server_hint,
            crate::retry::Jitter::Random.value(),
        );
        // The SDK waits uninterruptibly; the port's sleep is not, so a cancelled turn stops here.
        tokio::time::sleep(std::time::Duration::from_secs_f64(delay / 1000.0)).await;
        attempt += 1;
    }
}

/// The per-attempt inputs of a header list.
struct HeaderInput<'a> {
    body_length: usize,
    attempt: u32,
    invocation_id: &'a str,
    custom: Option<&'a dpi_ai_core::json::OrderedMap<String>>,
    identity: Option<&'a dpi_ai_core::ClientIdentity>,
    runtime: Option<&'a Runtime>,
}

/// The header list, in the order the SDK's middleware stack leaves it: the serialiser's, the user
/// agent's, the endpoint's `host`, the caller's own, then the retry middleware's two.
fn request_headers(config: &ClientConfig, input: &HeaderInput<'_>) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".to_string(), "application/json".to_string()),
        ("content-length".to_string(), input.body_length.to_string()),
        (
            "x-amz-user-agent".to_string(),
            amazon_user_agent(input.identity),
        ),
        (
            "user-agent".to_string(),
            dpi_ai_core::identity_headers::format_user_agent(input.identity, input.runtime),
        ),
        ("host".to_string(), config.endpoint.host_header()),
    ];
    if let Some(custom) = input.custom {
        for (name, value) in custom.iter() {
            // `host`, `authorization` and every `x-amz-*` name participate in the signature or carry
            // the auth, so the SDK's build-step middleware skips them case-insensitively.
            if is_reserved_header(name) {
                continue;
            }
            set_header(&mut headers, name, value);
        }
    }
    headers.push((
        "amz-sdk-invocation-id".to_string(),
        input.invocation_id.to_string(),
    ));
    headers.push((
        "amz-sdk-request".to_string(),
        retry::request_header(input.attempt, retry::MAX_ATTEMPTS),
    ));
    headers
}

/// `x-amz-user-agent`: the SDK's own product token plus the caller's identity pairs.
///
/// This one is signed, so it is reproduced exactly; `user-agent` is not signed and carries the crate's
/// own identity instead (see the module docs).
#[must_use]
pub fn amazon_user_agent(identity: Option<&dpi_ai_core::ClientIdentity>) -> String {
    let pairs = match identity.and_then(|identity| identity.user_agent.clone()) {
        Some(UserAgentMode::Custom { custom }) => custom,
        Some(UserAgentMode::Named(UserAgentPreset::Short)) => "dpi".to_string(),
        _ => format!(
            "dpi/{}",
            dpi_ai_core::identity_headers::get_client_version(identity)
        ),
    };
    format!("aws-sdk-js/{AWS_SDK_CLIENT_VERSION} {pairs}")
}

/// `isReservedHeader`: the names the caller may not override.
fn is_reserved_header(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with("x-amz-") || matches!(lower.as_str(), "authorization" | "host")
}

/// Sets a header, replacing a same-named one in place and appending otherwise.
fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: &str) {
    match headers.iter_mut().find(|(candidate, _)| candidate == name) {
        Some((_, existing)) => *existing = value.to_string(),
        None => headers.push((name.to_string(), value.to_string())),
    }
}

/// The service exception a non-2xx response produces.
///
/// The SDK names it from `x-amzn-errortype` (or the body's `code`/`__type`), takes its message from
/// the body, and reports the status and request id in `$metadata`.
fn service_failure(status: u16, headers: &Headers, body: &str) -> StreamFailure {
    let parsed = JsonValue::parse(body).ok();
    let name = headers
        .get(ERROR_TYPE_HEADER)
        .map(sanitize_error_code)
        .or_else(|| {
            parsed.as_ref().and_then(|parsed| {
                ["code", "Code", "__type"]
                    .iter()
                    .find_map(|member| parsed.get(member).and_then(JsonValue::as_str))
                    .map(sanitize_error_code)
            })
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| UNKNOWN_ERROR.to_string());
    let message = parsed
        .as_ref()
        .and_then(|parsed| {
            ERROR_MESSAGE_MEMBERS
                .iter()
                .find_map(|member| parsed.get(member).and_then(JsonValue::as_str))
        })
        .unwrap_or_default()
        .to_string();
    StreamFailure::Service {
        name,
        message,
        status: Some(status),
        request_id: headers
            .get(REQUEST_ID_HEADER)
            .and_then(normalize_diagnostic_value),
    }
}

/// `sanitizeErrorCode`: a code up to the first `,`, `:` or after `#`.
fn sanitize_error_code(value: &str) -> String {
    let value = value.split(',').next().unwrap_or(value);
    let value = value.split(':').next().unwrap_or(value);
    value
        .split('#')
        .next_back()
        .unwrap_or(value)
        .trim()
        .to_string()
}

/// `normalizeDiagnosticValue`: a trimmed, non-empty value under the length cap.
fn normalize_diagnostic_value(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_DIAGNOSTIC_VALUE_CHARS {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Observes the response the way the original's deserialize middleware does.
fn observe_response(response: &crate::http::HttpResponse, request: &BedrockRequest) {
    if let Some(observe) = &request.hooks.on_response {
        observe(&ProviderResponse {
            status: JsNumber::from(i64::from(response.status)),
            headers: response.headers.to_record(),
            extra: Extra::new(),
        });
    }
}

/// `appendAssistantMessageDiagnostic`.
fn append_diagnostic(output: &mut AssistantMessage, diagnostic: AssistantMessageDiagnostic) {
    output
        .diagnostics
        .get_or_insert_with(Vec::new)
        .push(diagnostic);
}

/// `appendBedrockFailureDiagnostic`: status, code and request id, when any of them is known.
fn append_failure_diagnostic(
    output: &mut AssistantMessage,
    failure: &StreamFailure,
    fallback_request_id: Option<&str>,
    now: JsNumber,
) {
    let mut details = JsonObject::new();
    if let Some(status) = failure.status() {
        details.insert("status", JsonValue::from(i64::from(status)));
    }
    if let Some(code) = failure
        .diagnostic_code()
        .and_then(normalize_diagnostic_value)
    {
        details.insert("errorCode", JsonValue::from(code));
    }
    if let Some(request_id) = failure
        .diagnostic_request_id(fallback_request_id)
        .and_then(normalize_diagnostic_value)
    {
        details.insert("requestId", JsonValue::from(request_id));
    }
    if details.is_empty() {
        return;
    }
    append_diagnostic(
        output,
        AssistantMessageDiagnostic {
            kind: "bedrock_response_failure".to_string(),
            timestamp: now,
            error: None,
            details: Some(details),
            extra: Extra::new(),
        },
    );
}

/// Whether the caller cancelled, which decides between `aborted` and `error`.
fn cancelled(hooks: &RequestHooks) -> bool {
    hooks.cancel.as_ref().is_some_and(CancelToken::is_cancelled)
}

/// Reads a response body into text, for the message of a failed status.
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

/// A UUID version 4, as `crypto.randomUUID` produces one.
fn random_uuid() -> String {
    let mut bytes: [u8; 16] = rand::random();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = |slice: &[u8]| {
        slice
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    format!(
        "{}-{}-{}-{}-{}",
        hex(&bytes[0..4]),
        hex(&bytes[4..6]),
        hex(&bytes[6..8]),
        hex(&bytes[8..10]),
        hex(&bytes[10..16])
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_amazon_user_agent_is_the_sdk_product_plus_the_identity() {
        assert_eq!(
            amazon_user_agent(None),
            format!(
                "aws-sdk-js/{AWS_SDK_CLIENT_VERSION} dpi/{}",
                dpi_ai_core::DPI_AI_VERSION
            )
        );
        let identity: dpi_ai_core::ClientIdentity =
            serde_json::from_str(r#"{"userAgent":"short"}"#).expect("identity");
        assert_eq!(
            amazon_user_agent(Some(&identity)),
            format!("aws-sdk-js/{AWS_SDK_CLIENT_VERSION} dpi")
        );
    }

    #[test]
    fn the_reserved_names_are_skipped() {
        for name in [
            "authorization",
            "Authorization",
            "HOST",
            "x-amz-date",
            "X-Amz-Date",
        ] {
            assert!(is_reserved_header(name), "{name}");
        }
        for name in ["x-custom", "content-type", "x-amzn-trace-id"] {
            assert!(!is_reserved_header(name), "{name}");
        }
    }

    #[test]
    fn a_supplied_header_replaces_an_existing_one_in_place() {
        let mut headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("host".to_string(), "h".to_string()),
        ];
        set_header(&mut headers, "content-type", "text/plain");
        set_header(&mut headers, "x-custom", "v");
        assert_eq!(
            headers,
            vec![
                ("content-type".to_string(), "text/plain".to_string()),
                ("host".to_string(), "h".to_string()),
                ("x-custom".to_string(), "v".to_string()),
            ]
        );
    }

    #[test]
    fn an_error_code_is_sanitized_and_its_message_read_from_the_body() {
        let headers = Headers::from_pairs([(
            "x-amzn-errortype",
            "ValidationException:http://internal.amazon.com/coral/",
        )]);
        let failure = service_failure(
            400,
            &headers,
            r#"{"message":"Too many strict tools (21 > 20)"}"#,
        );
        let StreamFailure::Service { name, message, .. } = &failure else {
            panic!("a service failure");
        };
        assert_eq!(name, "ValidationException");
        assert_eq!(message, "Too many strict tools (21 > 20)");
        assert!(is_strict_tool_limit_error_message(message));
    }

    #[test]
    fn a_response_without_an_error_type_is_named_by_its_body_or_unknown() {
        let failure = service_failure(500, &Headers::new(), r#"{"code":"InternalFailure"}"#);
        let StreamFailure::Service { name, .. } = &failure else {
            panic!("a service failure");
        };
        assert_eq!(name, "InternalFailure");

        let failure = service_failure(500, &Headers::new(), "");
        let StreamFailure::Service { name, message, .. } = &failure else {
            panic!("a service failure");
        };
        assert_eq!(name, UNKNOWN_ERROR);
        assert_eq!(message, "");
    }

    #[test]
    fn an_over_long_diagnostic_value_is_dropped_not_truncated() {
        assert_eq!(
            normalize_diagnostic_value("  req-1  "),
            Some("req-1".to_string())
        );
        assert_eq!(normalize_diagnostic_value("   "), None);
        assert_eq!(normalize_diagnostic_value(&"R".repeat(201)), None);
    }

    #[test]
    fn a_generated_invocation_id_is_a_version_four_uuid() {
        let id = random_uuid();
        assert_eq!(id.len(), 36);
        assert_eq!(id.as_bytes()[14], b'4');
        assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        assert_ne!(id, random_uuid());
    }
}
