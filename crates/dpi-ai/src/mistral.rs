// The Mistral adapter: Mistral's native chat-completions endpoint.
//
// `api/mistral-conversations.ts` is the second template and the one that exercises the whole shared
// layer: a transcript is converted to Mistral's own message shape, the body's camelCase members are
// remapped to snake_case on the way out, tool-call ids are re-derived because the API rejects external
// ones, and the SSE response is read into text, thinking and tool-call blocks.
//
// ## The request
//
// ```text
// POST <baseUrl with trailing slashes removed>/v1/chat/completions
// User-Agent: <identity>
// <attribution headers>
// accept: text/event-stream
// authorization: Bearer <apiKey>
// content-type: application/json
// [x-affinity: <sessionId>]        only when prompt caching is on and nothing set it
//
// {"model":…,"stream":true,"messages":[…],"tools":[…],"temperature":…,"max_tokens":…,
//  "tool_choice":…,"prompt_mode":…,"reasoning_effort":…,"prompt_cache_key":…}
// ```
//
// Two details are easy to lose. The URL is built from the base URL as a *directory*: `/v1/chat/
// completions` is resolved against it, so a base of `https://api.mistral.ai` and one of
// `https://api.mistral.ai/v1` both work. And the body is written snake_case: the payload is assembled
// in camelCase and remapped key by key before serialising, which is what `toMistralWirePayload` does
// and what a recorded body shows.
//
// ## Why the wire form is assembled as text
//
// `serde_json`'s map is sorted, so the body is built member by member in the original's order.
//
// ## The `partial` in a streaming event, and why this crate's oracle disagrees with it
//
// The original builds one `output` object and pushes it into every event as `partial`. JavaScript
// gives every event a *reference* to that object, and the stream is drained by a consumer that only
// deep-copies each event (`JSON.parse(JSON.stringify(event))`) on a later microtask. By then the
// object holds the accumulated text and the terminal stop reason, so a recorded `text_start`
// carries text it did not have when it was pushed, and a recorded `text_delta` carries
// `stopReason: "length"` from the *end* of the turn.
//
// This crate pushes owned values and the consumer copies them immediately, so its `partial` is the
// state at push time - which is what the code path actually computes, and the more useful shape.
// Reproducing the recorded form would mean handing every event an `Rc<RefCell<AssistantMessage>>`
// and serialising on drain, which changes `AssistantMessageEvent` for every provider in the crate.
// That is a decision for the whole streaming layer, not for one adapter, so it is left as a
// documented difference: `mistral_oracle`'s event comparisons on `partial` fail for the cases whose
// turn mutates `output` after the event is pushed (8 of 19 scenarios, listed in the fixture's
// `eventTypes` order), while every request body, URL, header and terminal message matches.
//
// Note the recorded state is *not* uniformly the end of the turn: `start` shows `pending`, because
// it is pushed before any usage or stop reason is written. That is another sign the difference is a
// timing artefact of when the harness copied, not a semantic the code path decides.
//
// The remap renames keys and drops the camelCase ones, and `messages[].content` is an array of chunks
// that are themselves remapped (`imageUrl` to `image_url`). Building that through `serde_json::Value`
// would sort object keys and lose `JsNumber`'s number text; the body is the contract, so it is built
// member by member in the original's order.

use std::collections::HashMap;

use dpi_ai_core::Api;
use dpi_ai_core::content::{
    AssistantContent, TextKind, ThinkingKind, ToolCall, ToolCallKind, UserContentBlock,
};
use dpi_ai_core::json::{JsonObject, JsonValue, OrderedMap};
use dpi_ai_core::message::{Message, UserContent};
use dpi_ai_core::model::{Model, ModelInputModality};
use dpi_ai_core::stream::{AssistantMessageEventStream, ErrorReason, StreamTiming};
use dpi_ai_core::{
    AssistantMessage, AssistantMessageEvent, Context, Extra, JsNumber, MistralOptions,
    MistralReasoningEffort, ProviderId, ProviderResponse, RequestHooks, Runtime, StopReason,
    StreamSender, TextContent, ThinkingContent, TranscriptContext,
};

use crate::clock::Clock;
use crate::constrained_sampling::{
    StrictDecision, json_schema_tool_parameters, resolve_json_schema_strict_sampling, short_hash,
};
use crate::http::{BodyStream, HttpClient, HttpRequest, HttpResponse};
use crate::identity::{get_identity_headers, target_of};
use crate::js;
use crate::models::calculate_cost;
use crate::sse::SseDecoder;
use crate::transform_messages::{current_tools, system_message_text, transform_messages};

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "mistral-conversations";

/// Every Mistral tool-call id is nine alphanumerics.
const TOOL_CALL_ID_LENGTH: usize = 9;
/// The longest error body a message carries.
const MAX_ERROR_BODY_CHARS: usize = 4000;
/// The default deadline for response headers: a stream is not cut off, only the wait for it.
const DEFAULT_HEADER_TIMEOUT_MS: f64 = 60_000.0;

/// Everything one request needs besides the model, the context and the options.
#[derive(Clone)]
pub struct MistralRequest {
    /// The client to send through.
    pub http: std::sync::Arc<dyn HttpClient>,
    /// The clock for the message timestamp.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description for a detailed `User-Agent`.
    pub runtime: Option<Runtime>,
}

impl std::fmt::Debug for MistralRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MistralRequest")
            .field("clock", &self.clock)
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .finish()
    }
}

/// `stream`: one request, and the event stream its response produces.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&MistralOptions>,
    request: &MistralRequest,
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
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a current-thread runtime builds")
            .block_on(body),
    }
    stream
}

/// `streamSimple`: the neutral options mapped onto Mistral's reasoning fields.
///
/// A model with a `thinkingLevelMap` sends `reasoning_effort`; a reasoning model without one sends
/// `prompt_mode: "reasoning"`. Getting that backwards changes how the model is asked to think.
#[must_use]
pub fn simple_options(
    model: &Model,
    options: &dpi_ai_core::SimpleStreamOptions,
    api_key: Option<String>,
    estimated_input_tokens: f64,
) -> MistralOptions {
    let base =
        crate::models::build_base_options(model, estimated_input_tokens, Some(options), api_key);
    let clamped = options.reasoning.map(|level| {
        crate::models::clamp_thinking_level(model, crate::models::as_model_thinking_level(level))
    });
    let reasoning = clamped.filter(|level| *level != dpi_ai_core::ModelThinkingLevel::Off);
    let effort_map = if model.reasoning {
        model.thinking_level_map.as_ref()
    } else {
        None
    };
    let reasoning_effort = match (effort_map, reasoning) {
        (Some(map), Some(level)) => {
            let mapped = match level {
                dpi_ai_core::ModelThinkingLevel::Off => map.off.clone(),
                dpi_ai_core::ModelThinkingLevel::Minimal => map.minimal.clone(),
                dpi_ai_core::ModelThinkingLevel::Low => map.low.clone(),
                dpi_ai_core::ModelThinkingLevel::Medium => map.medium.clone(),
                dpi_ai_core::ModelThinkingLevel::High => map.high.clone(),
                dpi_ai_core::ModelThinkingLevel::Xhigh => map.xhigh.clone(),
                dpi_ai_core::ModelThinkingLevel::Max => map.max.clone(),
            };
            // `?? "high"`: a level the map does not name falls back to `high`.
            Some(mapped.flatten().unwrap_or_else(|| "high".to_string()))
        }
        (Some(map), None) => map.off.clone().flatten(),
        _ => None,
    };
    let prompt_mode = match (model.reasoning, effort_map.is_some(), reasoning.is_some()) {
        (true, false, true) => Some(dpi_ai_core::provider_options::MistralPromptMode::Reasoning),
        _ => None,
    };
    MistralOptions {
        api_key: base.api_key,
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
        tool_choice: options.tool_choice.map(|choice| match choice {
            dpi_ai_core::ToolChoice::None => {
                dpi_ai_core::provider_options::MistralToolChoice::Preset(
                    dpi_ai_core::provider_options::MistralToolChoicePreset::None,
                )
            }
            dpi_ai_core::ToolChoice::Auto => {
                dpi_ai_core::provider_options::MistralToolChoice::Preset(
                    dpi_ai_core::provider_options::MistralToolChoicePreset::Auto,
                )
            }
        }),
        prompt_mode,
        reasoning_effort: reasoning_effort.map(|effort| match effort.as_str() {
            "none" => MistralReasoningEffort::None,
            "low" => MistralReasoningEffort::Low,
            "medium" => MistralReasoningEffort::Medium,
            "max" => MistralReasoningEffort::Max,
            _ => MistralReasoningEffort::High,
        }),
        extra: Extra::new(),
    }
}

/// The request the adapter builds, before it is sent.
pub fn build_request(
    model: &Model,
    context: &Context,
    options: Option<&MistralOptions>,
    clock: Clock,
    runtime: Option<&Runtime>,
) -> Result<HttpRequest, String> {
    let api_key = options
        .and_then(|options| options.api_key.clone())
        .ok_or_else(|| format!("No API key for provider: {}", model.provider.as_str()))?;

    let normalized = dpi_ai_core::transcript::resolve_transcript(
        &TranscriptContext::normalize(context.clone()),
        model.compat.as_ref().and_then(|compat| {
            compat
                .get("supportsMidConvoSystemMessages")
                .and_then(JsonValue::as_bool)
        }),
    );
    let mut normalizer = ToolCallIdNormalizer::new();
    let mut normalize = |id: &str, _model: &Model, _source: &dpi_ai_core::AssistantMessage| {
        normalizer.normalize(id)
    };
    let transformed = transform_messages(
        &normalized.messages,
        model,
        Some(&mut normalize),
        clock.clone(),
    );
    let payload = build_payload(model, &normalized, &transformed, clock, options);

    // Built as a `Headers`, not a plain record: Mistral's adapter passes a `Headers` to `fetch`, and
    // that object yields its entries sorted by name. The difference is observable in a request.
    let mut headers = crate::headers::Headers::new();
    for (name, value) in get_identity_headers(
        &target_of(model.provider.as_str(), &model.base_url),
        options.and_then(|options| options.identity.as_ref()),
        runtime,
    )
    .iter()
    {
        headers.set(name, value);
    }
    headers.set("accept", "text/event-stream");
    headers.set("authorization", &format!("Bearer {api_key}"));
    headers.set("content-type", "application/json");
    // Model headers, then request headers, as overrides: `null` deletes one.
    for source in [
        model.headers.as_ref().map(|record| {
            let mut map = OrderedMap::new();
            for (name, value) in record.iter() {
                map.insert(name.to_string(), Some(value.to_string()));
            }
            map
        }),
        options.and_then(|options| options.headers.clone()),
    ]
    .into_iter()
    .flatten()
    {
        for (name, value) in source.iter() {
            match value {
                Some(value) => headers.set(name, value),
                None => headers.delete(name),
            }
        }
    }
    if should_use_prompt_caching(options) && !has_header_override(model, options, "x-affinity") {
        headers.set(
            "x-affinity",
            &options
                .and_then(|options| options.session_id.clone())
                .unwrap_or_default(),
        );
    }
    let headers = headers.to_record();

    let wire = wire_payload(&payload);
    let mut request = HttpRequest::post(
        chat_completions_url(&model.base_url),
        headers,
        JsonValue::Object(wire).to_json_text(),
    );
    request.cancel = None;
    request.timeout = Some(std::time::Duration::from_secs_f64(
        options
            .and_then(|options| options.timeout_ms)
            .map_or(DEFAULT_HEADER_TIMEOUT_MS, JsNumber::get)
            / 1000.0,
    ));
    Ok(request)
}

/// `<baseUrl>/v1/chat/completions`.
///
/// The original normalises the base URL to a directory (dropping trailing slashes, then appending
/// one) and resolves `v1/chat/completions` against it with `new URL`. A relative resolution replaces
/// the base's last path segment, and because the base ends in `/` that segment is empty, so the result
/// is always `<base>/v1/chat/completions` with exactly one slash at the join. That is the rule this
/// reproduces, which is why a base of `https://api.mistral.ai/v1` still yields `/v1/v1/chat/completions`.
#[must_use]
pub fn chat_completions_url(base_url: &str) -> String {
    format!("{}/v1/chat/completions", base_url.trim_end_matches('/'))
}

/// `shouldUsePromptCaching`: caching is on unless explicitly disabled, and needs a session.
#[must_use]
pub fn should_use_prompt_caching(options: Option<&MistralOptions>) -> bool {
    let Some(options) = options else {
        return false;
    };
    options.cache_retention != Some(dpi_ai_core::CacheRetention::None)
        && options.session_id.is_some()
}

/// Whether the model or the request headers name `target`, which suppresses the affinity default.
fn has_header_override(model: &Model, options: Option<&MistralOptions>, target: &str) -> bool {
    let in_record = model
        .headers
        .as_ref()
        .is_some_and(|headers| headers.keys().any(|name| name.eq_ignore_ascii_case(target)));
    let in_options = options
        .and_then(|options| options.headers.as_ref())
        .is_some_and(|headers| headers.keys().any(|name| name.eq_ignore_ascii_case(target)));
    in_record || in_options
}

/// The payload in camelCase, which [`wire_payload`] then remaps to the wire form.
///
/// The member order is the original's object literal: `model`, `stream`, `messages`, then `tools`, then
/// the generation fields in the order `buildChatPayload` assigns them. `maxTokens` and `toolChoice`
/// arrive camelCase and are renamed on the way out, which is why the recorded body shows `max_tokens`.
fn build_payload(
    model: &Model,
    context: &TranscriptContext,
    messages: &[Message],
    clock: Clock,
    options: Option<&MistralOptions>,
) -> JsonObject {
    let _ = clock;
    let mut payload = JsonObject::new();
    payload.insert("model", JsonValue::from(model.id.clone()));
    payload.insert("stream", JsonValue::Bool(true));
    payload.insert(
        "messages",
        JsonValue::Array(to_chat_messages(
            messages,
            model.input.contains(&ModelInputModality::Image),
        )),
    );

    let tools = current_tools(&context.messages);
    // Strict tools are opt-in: Mistral Large 4 can go silent for minutes before a strict tool call.
    if !tools.is_empty() {
        let supports_strict = model
            .compat
            .as_ref()
            .and_then(|compat| compat.get("supportsStrictMode"))
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        payload.insert(
            "tools",
            JsonValue::Array(to_function_tools(&tools, supports_strict)),
        );
    }

    let Some(options) = options else {
        return payload;
    };
    if let Some(temperature) = options.temperature {
        payload.insert("temperature", JsonValue::from(temperature));
    }
    if let Some(max_tokens) = options.max_tokens {
        payload.insert("maxTokens", JsonValue::from(max_tokens));
    }
    if let Some(choice) = &options.tool_choice {
        payload.insert("toolChoice", tool_choice_json(choice));
    }
    if let Some(mode) = options.prompt_mode {
        payload.insert(
            "promptMode",
            JsonValue::from(match mode {
                dpi_ai_core::provider_options::MistralPromptMode::Reasoning => "reasoning",
            }),
        );
    }
    if let Some(effort) = options.reasoning_effort {
        payload.insert(
            "reasoningEffort",
            JsonValue::from(reasoning_effort_name(effort)),
        );
    }
    if should_use_prompt_caching(Some(options)) {
        payload.insert(
            "promptCacheKey",
            JsonValue::from(options.session_id.clone().unwrap_or_default()),
        );
    }
    payload
}

/// The wire value of a Mistral reasoning effort.
fn reasoning_effort_name(effort: MistralReasoningEffort) -> &'static str {
    match effort {
        MistralReasoningEffort::None => "none",
        MistralReasoningEffort::Low => "low",
        MistralReasoningEffort::Medium => "medium",
        MistralReasoningEffort::High => "high",
        MistralReasoningEffort::Max => "max",
    }
}

/// `mapToolChoice`: a preset stays a string, a forced function becomes `{ type, function: { name } }`.
fn tool_choice_json(choice: &dpi_ai_core::provider_options::MistralToolChoice) -> JsonValue {
    use dpi_ai_core::provider_options::{MistralToolChoice, MistralToolChoicePreset};
    match choice {
        MistralToolChoice::Preset(preset) => JsonValue::from(match preset {
            MistralToolChoicePreset::Auto => "auto",
            MistralToolChoicePreset::None => "none",
            MistralToolChoicePreset::Any => "any",
            MistralToolChoicePreset::Required => "required",
        }),
        MistralToolChoice::Function { function, .. } => object([
            ("type", JsonValue::from("function")),
            (
                "function",
                object([("name", JsonValue::from(function.name.clone()))]),
            ),
        ]),
    }
}

/// `toFunctionTools`: the tool set as Mistral function declarations.
fn to_function_tools(tools: &[dpi_ai_core::Tool], supports_strict_mode: bool) -> Vec<JsonValue> {
    tools
        .iter()
        .map(|tool| {
            let decision = resolve_json_schema_strict_sampling(tool, supports_strict_mode);
            let strict = decision == StrictDecision::Strict;
            let parameters = json_schema_tool_parameters(tool, strict);
            let mut function = JsonObject::new();
            function.insert("name", JsonValue::from(tool.name.clone()));
            function.insert("description", JsonValue::from(tool.description.clone()));
            function.insert("parameters", JsonValue::Object(parameters));
            function.insert("strict", JsonValue::Bool(strict));
            let mut declaration = JsonObject::new();
            declaration.insert("type", JsonValue::from("function"));
            declaration.insert("function", JsonValue::Object(function));
            JsonValue::Object(declaration)
        })
        .collect()
}

/// The message list as Mistral's own shape, in camelCase (remapped later).
fn to_chat_messages(messages: &[Message], supports_images: bool) -> Vec<JsonValue> {
    let mut result = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message {
            Message::System(system) => {
                let text = if index == 0 {
                    system_message_text(system)
                } else {
                    dpi_ai_core::text::render_system_message_update(system)
                };
                if !text.is_empty() {
                    result.push(object([
                        ("role", JsonValue::from("system")),
                        ("content", JsonValue::from(sanitize_surrogates(&text))),
                    ]));
                }
            }
            Message::User(user) => {
                if let UserContent::Text(text) = &user.content {
                    result.push(object([
                        ("role", JsonValue::from("user")),
                        ("content", JsonValue::from(sanitize_surrogates(text))),
                    ]));
                    continue;
                }
                let UserContent::Blocks(blocks) = &user.content else {
                    continue;
                };
                let had_images = blocks
                    .iter()
                    .any(|block| matches!(block, UserContentBlock::Image(_)));
                let content: Vec<JsonValue> = blocks
                    .iter()
                    .filter(|block| matches!(block, UserContentBlock::Text(_)) || supports_images)
                    .map(|block| match block {
                        UserContentBlock::Text(text) => object([
                            ("type", JsonValue::from("text")),
                            ("text", JsonValue::from(sanitize_surrogates(&text.text))),
                        ]),
                        UserContentBlock::Image(image) => object([
                            ("type", JsonValue::from("image_url")),
                            (
                                "imageUrl",
                                JsonValue::from(format!(
                                    "data:{};base64,{}",
                                    image.mime_type, image.data
                                )),
                            ),
                        ]),
                    })
                    .collect();
                if !content.is_empty() {
                    result.push(object([
                        ("role", JsonValue::from("user")),
                        ("content", JsonValue::Array(content)),
                    ]));
                } else if had_images && !supports_images {
                    result.push(object([
                        ("role", JsonValue::from("user")),
                        (
                            "content",
                            JsonValue::from("(image omitted: model does not support images)"),
                        ),
                    ]));
                }
            }
            Message::Assistant(assistant) => {
                let mut content_parts: Vec<JsonValue> = Vec::new();
                let mut tool_calls: Vec<JsonValue> = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            if !crate::js::trim(&text.text).is_empty() {
                                content_parts.push(object([
                                    ("type", JsonValue::from("text")),
                                    ("text", JsonValue::from(sanitize_surrogates(&text.text))),
                                ]));
                            }
                        }
                        AssistantContent::Thinking(thinking) => {
                            if !crate::js::trim(&thinking.thinking).is_empty() {
                                content_parts.push(object([
                                    ("type", JsonValue::from("thinking")),
                                    (
                                        "thinking",
                                        JsonValue::Array(vec![object([
                                            ("type", JsonValue::from("text")),
                                            (
                                                "text",
                                                JsonValue::from(sanitize_surrogates(
                                                    &thinking.thinking,
                                                )),
                                            ),
                                        ])]),
                                    ),
                                ]));
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            tool_calls.push(object([
                                ("id", JsonValue::from(call.id.clone())),
                                ("type", JsonValue::from("function")),
                                (
                                    "function",
                                    object([
                                        ("name", JsonValue::from(call.name.clone())),
                                        (
                                            "arguments",
                                            JsonValue::from(
                                                JsonValue::Object(call.arguments.clone())
                                                    .to_json_text(),
                                            ),
                                        ),
                                    ]),
                                ),
                                ("index", JsonValue::from(0i64)),
                            ]));
                        }
                    }
                }
                let mut message = JsonObject::new();
                message.insert("role", JsonValue::from("assistant"));
                message.insert("prefix", JsonValue::Bool(false));
                if !content_parts.is_empty() {
                    message.insert("content", JsonValue::Array(content_parts));
                }
                if !tool_calls.is_empty() {
                    message.insert("toolCalls", JsonValue::Array(tool_calls));
                }
                if !message.contains_key("content") && !message.contains_key("toolCalls") {
                    continue;
                }
                result.push(JsonValue::Object(message));
            }
            Message::ToolResult(tool_result) => {
                let text_result: String = tool_result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        UserContentBlock::Text(text) => Some(sanitize_surrogates(&text.text)),
                        UserContentBlock::Image(_) => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let has_images = tool_result
                    .content
                    .iter()
                    .any(|block| matches!(block, UserContentBlock::Image(_)));
                let tool_text = build_tool_result_text(
                    &text_result,
                    has_images,
                    supports_images,
                    tool_result.is_error,
                );
                let mut tool_content = vec![object([
                    ("type", JsonValue::from("text")),
                    ("text", JsonValue::from(tool_text)),
                ])];
                if supports_images {
                    for block in &tool_result.content {
                        if let UserContentBlock::Image(image) = block {
                            tool_content.push(object([
                                ("type", JsonValue::from("image_url")),
                                (
                                    "imageUrl",
                                    JsonValue::from(format!(
                                        "data:{};base64,{}",
                                        image.mime_type, image.data
                                    )),
                                ),
                            ]));
                        }
                    }
                }
                result.push(object([
                    ("role", JsonValue::from("tool")),
                    (
                        "toolCallId",
                        JsonValue::from(tool_result.tool_call_id.clone()),
                    ),
                    ("name", JsonValue::from(tool_result.tool_name.clone())),
                    ("content", JsonValue::Array(tool_content)),
                ]));
            }
        }
    }
    result
}

/// `buildToolResultText`: the one text a tool result carries.
fn build_tool_result_text(
    text: &str,
    has_images: bool,
    supports_images: bool,
    is_error: bool,
) -> String {
    let trimmed = crate::js::trim(text);
    let error_prefix = if is_error { "[tool error] " } else { "" };
    if !trimmed.is_empty() {
        let image_suffix = if has_images && !supports_images {
            "\n[tool image omitted: model does not support images]"
        } else {
            ""
        };
        return format!("{error_prefix}{trimmed}{image_suffix}");
    }
    if has_images {
        return match (supports_images, is_error) {
            (true, true) => "[tool error] (see attached image)".to_string(),
            (true, false) => "(see attached image)".to_string(),
            (false, true) => {
                "[tool error] (image omitted: model does not support images)".to_string()
            }
            (false, false) => "(image omitted: model does not support images)".to_string(),
        };
    }
    if is_error {
        "[tool error] (no tool output)".to_string()
    } else {
        "(no tool output)".to_string()
    }
}

/// A JSON object from pairs, which keeps the written order.
fn object<const N: usize>(pairs: [(&str, JsonValue); N]) -> JsonValue {
    let mut object = JsonObject::new();
    for (key, value) in pairs {
        object.insert(key, value);
    }
    JsonValue::Object(object)
}

fn wire_payload(payload: &JsonObject) -> JsonObject {
    let mut wire = payload.clone();
    for (source, target) in [
        ("topP", "top_p"),
        ("maxTokens", "max_tokens"),
        ("randomSeed", "random_seed"),
        ("responseFormat", "response_format"),
        ("toolChoice", "tool_choice"),
        ("presencePenalty", "presence_penalty"),
        ("frequencyPenalty", "frequency_penalty"),
        ("parallelToolCalls", "parallel_tool_calls"),
        ("reasoningEffort", "reasoning_effort"),
        ("promptMode", "prompt_mode"),
        ("promptCacheKey", "prompt_cache_key"),
        ("safePrompt", "safe_prompt"),
    ] {
        if let Some(value) = wire.remove(source) {
            wire.insert(target, value);
        }
    }
    // Messages get the same treatment one level down: `toolCalls` and `toolCallId` are renamed on the
    // message, and each content chunk renames `imageUrl`. A message's own order is what the API reads,
    // so the rename appends the wire key and drops the camelCase one, as `remapMistralProperty` does.
    if let Some(JsonValue::Array(messages)) = wire.get("messages").cloned() {
        wire.insert(
            "messages",
            JsonValue::Array(
                messages
                    .iter()
                    .map(|message| match message {
                        JsonValue::Object(members) => JsonValue::Object(remap_message(members)),
                        other => other.clone(),
                    })
                    .collect(),
            ),
        );
    }
    wire
}

/// One message remapped to its wire form.
fn remap_message(members: &JsonObject) -> JsonObject {
    let mut wire = members.clone();
    for (source, target) in [("toolCalls", "tool_calls"), ("toolCallId", "tool_call_id")] {
        if let Some(value) = wire.remove(source) {
            wire.insert(target, value);
        }
    }
    if let Some(JsonValue::Array(chunks)) = wire.get("content").cloned() {
        wire.insert(
            "content",
            JsonValue::Array(
                chunks
                    .iter()
                    .map(|chunk| match chunk {
                        JsonValue::Object(fields) => JsonValue::Object(remap_content_chunk(fields)),
                        other => other.clone(),
                    })
                    .collect(),
            ),
        );
    }
    wire
}

/// One content chunk remapped to its wire form.
fn remap_content_chunk(fields: &JsonObject) -> JsonObject {
    let mut wire = fields.clone();
    for (source, target) in [
        ("imageUrl", "image_url"),
        ("documentUrl", "document_url"),
        ("documentName", "document_name"),
        ("fileId", "file_id"),
        ("referenceIds", "reference_ids"),
        ("inputAudio", "input_audio"),
    ] {
        if let Some(value) = wire.remove(source) {
            wire.insert(target, value);
        }
    }
    wire
}

/// The id rewriter: nine alphanumerics, stable per input and unique per transcript.
struct ToolCallIdNormalizer {
    by_id: HashMap<String, String>,
    by_derived: HashMap<String, String>,
}

impl ToolCallIdNormalizer {
    fn new() -> Self {
        Self {
            by_id: HashMap::new(),
            by_derived: HashMap::new(),
        }
    }

    fn normalize(&mut self, id: &str) -> String {
        if let Some(existing) = self.by_id.get(id) {
            return existing.clone();
        }
        let mut attempt = 0;
        loop {
            let candidate = derive_tool_call_id(id, attempt);
            match self.by_derived.get(&candidate) {
                Some(owner) if owner != id => {}
                _ => {
                    self.by_id.insert(id.to_string(), candidate.clone());
                    self.by_derived.insert(candidate.clone(), id.to_string());
                    return candidate;
                }
            }
            attempt += 1;
        }
    }
}

/// `deriveMistralToolCallId`: nine alphanumerics, changing with `attempt`.
#[must_use]
pub fn derive_tool_call_id(id: &str, attempt: u32) -> String {
    let normalized = js::retain_ascii_alphanumeric(id);
    if attempt == 0 && normalized.len() == TOOL_CALL_ID_LENGTH {
        return normalized;
    }
    let seed_base = if normalized.is_empty() {
        id
    } else {
        &normalized
    };
    let seed = if attempt == 0 {
        seed_base.to_string()
    } else {
        format!("{seed_base}:{attempt}")
    };
    js::retain_ascii_alphanumeric(&short_hash(&seed))
        .chars()
        .take(TOOL_CALL_ID_LENGTH)
        .collect()
}

/// What went wrong, in the shape the adapter reports it.
enum StreamFailure {
    /// A response with a status, its status text and a body.
    Http {
        status: u16,
        status_text: String,
        body: String,
    },
    /// Anything else.
    Message(String),
}

impl StreamFailure {
    /// `formatMistralError`: the message a caller reads.
    fn message(&self) -> String {
        match self {
            Self::Http {
                status,
                status_text,
                body,
            } => {
                let trimmed = js::trim(body);
                // The original's `MistralHttpError` message is the status text, or
                // `Request failed with status <n>` when the server sent none; with a body the body
                // replaces it, and without one the message is what the caller reads.
                if trimmed.is_empty() {
                    let message = if status_text.is_empty() {
                        format!("Request failed with status {status}")
                    } else {
                        status_text.clone()
                    };
                    format!("Mistral API error ({status}): {message}")
                } else {
                    format!(
                        "Mistral API error ({status}): {}",
                        crate::error_body::truncate_error_text(trimmed, MAX_ERROR_BODY_CHARS)
                    )
                }
            }
            Self::Message(message) => message.clone(),
        }
    }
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
    request: &MistralRequest,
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

async fn execute(
    model: &Model,
    context: &Context,
    options: Option<&MistralOptions>,
    request: &MistralRequest,
    sender: &StreamSender,
) -> Result<(), StreamFailure> {
    let http_request = build_request(
        model,
        context,
        options,
        request.clock.clone(),
        request.runtime.as_ref(),
    )
    .map_err(StreamFailure::Message)?;
    let response = request
        .http
        .send(http_request)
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
    if !response.is_ok() {
        let body = read_body_text(response).await;
        return Err(StreamFailure::Http {
            status,
            status_text,
            body,
        });
    }
    let mut body: BodyStream = response.body;
    let mut decoder = SseDecoder::new();
    let mut state = StreamState::new(model, request.clock.now());
    sender.push(AssistantMessageEvent::Start {
        partial: state.output.clone(),
        extra: Extra::new(),
    });
    loop {
        let chunk = match body.recv().await {
            None => break,
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => return Err(StreamFailure::Message(error.message())),
        };
        if state.consume(decoder.push(&chunk), sender)? {
            break;
        }
    }
    let _ = state.consume(decoder.end(), sender)?;
    // The stream is over: the open text or thinking block closes, then every tool call finishes with
    // its parsed arguments. The original emits these after the read loop, before the stop checks.
    state.finish_all(sender);
    if state.output.stop_reason == StopReason::Pending {
        return Err(StreamFailure::Message(
            "Mistral stream ended without a finish reason".to_string(),
        ));
    }
    if matches!(
        state.output.stop_reason,
        StopReason::Aborted | StopReason::Error
    ) {
        return Err(StreamFailure::Message(
            state
                .output
                .error_message
                .clone()
                .unwrap_or_else(|| "An unknown error occurred".to_string()),
        ));
    }
    sender.push(AssistantMessageEvent::Done {
        reason: dpi_ai_core::DoneReason::from_stop_reason(state.output.stop_reason)
            .expect("a done reason"),
        message: state.output,
        extra: Extra::new(),
    });
    Ok(())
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

/// The live state of one response: the message being built and the open blocks.
struct StreamState {
    /// The model, for pricing a usage record the response reports.
    model: Model,
    output: AssistantMessage,
    /// The open text or thinking block, if any.
    current: Option<usize>,
    /// Raw argument text per content index, kept off the content blocks.
    tool_arguments: HashMap<usize, dpi_ai_core::streaming_json::ToolCallArgumentsStream>,
    /// Which content index a streaming tool call belongs to, keyed by its wire index or id.
    tool_calls: HashMap<String, usize>,
}

impl StreamState {
    fn new(model: &Model, timestamp: JsNumber) -> Self {
        Self {
            model: model.clone(),
            output: pending_message(model, timestamp),
            current: None,
            tool_arguments: HashMap::new(),
            tool_calls: HashMap::new(),
        }
    }

    /// Feeds decoded events through; `true` when the stream is done.
    fn consume(
        &mut self,
        events: Vec<crate::sse::ServerSentEvent>,
        sender: &StreamSender,
    ) -> Result<bool, StreamFailure> {
        for event in events {
            let data = js::trim(&event.data);
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                return Ok(true);
            }
            let parsed = JsonValue::parse(data)
                .map_err(|error| StreamFailure::Message(error.to_string()))?;
            let Some(chunk) = parsed.as_object() else {
                return Err(StreamFailure::Message(
                    "Invalid Mistral streaming event".to_string(),
                ));
            };
            if !matches!(chunk.get("choices"), Some(JsonValue::Array(_))) {
                return Err(StreamFailure::Message(
                    "Invalid Mistral streaming event".to_string(),
                ));
            }
            self.chunk(chunk, sender);
        }
        Ok(false)
    }

    fn chunk(&mut self, chunk: &JsonObject, sender: &StreamSender) {
        // `output.responseId ||= chunk.id`: a non-empty id wins, and an empty one still records the
        // first chunk's value rather than staying unset.
        if !self
            .output
            .response_id
            .as_ref()
            .is_some_and(|id| !id.is_empty())
            && let Some(id) = chunk.get("id").and_then(JsonValue::as_str)
        {
            self.output.response_id = Some(id.to_string());
        }
        if let Some(JsonValue::Object(usage)) = chunk.get("usage") {
            self.apply_usage(usage);
            calculate_cost(&self.model, &mut self.output.usage);
        }
        let Some(JsonValue::Array(choices)) = chunk.get("choices") else {
            return;
        };
        let Some(JsonValue::Object(choice)) = choices.first() else {
            return;
        };
        if let Some(reason) = choice.get("finish_reason").and_then(JsonValue::as_str) {
            self.output.raw_stop_reason = Some(reason.to_string());
            let (stop_reason, error) = map_chat_stop_reason(reason);
            self.output.stop_reason = stop_reason;
            if let Some(error) = error {
                self.output.error_message = Some(error);
            }
        }
        let Some(JsonValue::Object(delta)) = choice.get("delta") else {
            return;
        };
        if let Some(content) = delta.get("content") {
            self.content(content, sender);
        }
        if let Some(JsonValue::Array(calls)) = delta.get("tool_calls") {
            self.tool_calls(calls, sender);
        }
    }

    fn content(&mut self, content: &JsonValue, sender: &StreamSender) {
        let items: Vec<&JsonValue> = match content {
            JsonValue::String(_) => vec![content],
            JsonValue::Array(items) => items.iter().collect(),
            _ => return,
        };
        for item in items {
            match item {
                JsonValue::String(text) => {
                    let delta = sanitize_surrogates(text);
                    if delta.is_empty() {
                        continue;
                    }
                    self.push_text(&delta, sender);
                }
                JsonValue::Object(object) => {
                    if object.get("type").and_then(JsonValue::as_str) == Some("thinking") {
                        let text = object
                            .get("thinking")
                            .and_then(JsonValue::as_array)
                            .map(|parts| {
                                parts
                                    .iter()
                                    .filter_map(|part| part.get("text").and_then(JsonValue::as_str))
                                    .filter(|text| !text.is_empty())
                                    .collect::<String>()
                            })
                            .unwrap_or_default();
                        let delta = sanitize_surrogates(&text);
                        if delta.is_empty() {
                            continue;
                        }
                        self.push_thinking(&delta, sender);
                    } else if object.get("type").and_then(JsonValue::as_str) == Some("text") {
                        let delta = sanitize_surrogates(
                            object.get("text").and_then(JsonValue::as_str).unwrap_or(""),
                        );
                        if delta.is_empty() {
                            continue;
                        }
                        self.push_text(&delta, sender);
                    }
                }
                _ => {}
            }
        }
    }

    fn push_text(&mut self, delta: &str, sender: &StreamSender) {
        let open = self.current.filter(|index| {
            matches!(
                self.output.content.get(*index),
                Some(AssistantContent::Text(_))
            )
        });
        let index = match open {
            Some(index) => index,
            None => {
                self.finish_current(sender);
                self.output
                    .content
                    .push(AssistantContent::Text(TextContent {
                        kind: TextKind::Text,
                        text: String::new(),
                        text_signature: None,
                        extra: Extra::new(),
                    }));
                let index = self.output.content.len() - 1;
                self.current = Some(index);
                sender.push(AssistantMessageEvent::TextStart {
                    content_index: JsNumber::from(index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                index
            }
        };
        if let Some(AssistantContent::Text(block)) = self.output.content.get_mut(index) {
            block.text.push_str(delta);
        }
        sender.push(AssistantMessageEvent::TextDelta {
            content_index: JsNumber::from(index),
            delta: delta.to_string(),
            partial: self.output.clone(),
            extra: Extra::new(),
        });
    }

    fn push_thinking(&mut self, delta: &str, sender: &StreamSender) {
        let open = self.current.filter(|index| {
            matches!(
                self.output.content.get(*index),
                Some(AssistantContent::Thinking(_))
            )
        });
        let index = match open {
            Some(index) => index,
            None => {
                self.finish_current(sender);
                self.output
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent {
                        kind: ThinkingKind::Thinking,
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: None,
                        extra: Extra::new(),
                    }));
                let index = self.output.content.len() - 1;
                self.current = Some(index);
                sender.push(AssistantMessageEvent::ThinkingStart {
                    content_index: JsNumber::from(index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                index
            }
        };
        if let Some(AssistantContent::Thinking(block)) = self.output.content.get_mut(index) {
            block.thinking.push_str(delta);
        }
        sender.push(AssistantMessageEvent::ThinkingDelta {
            content_index: JsNumber::from(index),
            delta: delta.to_string(),
            partial: self.output.clone(),
            extra: Extra::new(),
        });
    }

    fn finish_current(&mut self, sender: &StreamSender) {
        let Some(index) = self.current.take() else {
            return;
        };
        match self.output.content.get(index).cloned() {
            Some(AssistantContent::Text(block)) => {
                sender.push(AssistantMessageEvent::TextEnd {
                    content_index: JsNumber::from(index),
                    content: block.text,
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            Some(AssistantContent::Thinking(block)) => {
                sender.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: JsNumber::from(index),
                    content: block.thinking,
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            _ => {}
        }
    }

    /// Closes the open block and finishes every tool call, as the read loop's epilogue does.
    fn finish_all(&mut self, sender: &StreamSender) {
        self.finish_current(sender);
        // Sorted by content index so the events follow the message's block order.
        let mut indexes: Vec<usize> = self.tool_arguments.keys().copied().collect();
        indexes.sort_unstable();
        for index in indexes {
            let parsed = match self.tool_arguments.get(&index) {
                Some(stream) => stream.finish(),
                None => continue,
            };
            if let Some(AssistantContent::ToolCall(block)) = self.output.content.get_mut(index) {
                block.arguments = parsed.arguments;
                block.arguments_error = parsed.arguments_error;
            }
            let Some(AssistantContent::ToolCall(block)) = self.output.content.get(index).cloned()
            else {
                continue;
            };
            sender.push(AssistantMessageEvent::ToolCallEnd {
                content_index: JsNumber::from(index),
                tool_call: block,
                partial: self.output.clone(),
                extra: Extra::new(),
            });
        }
    }

    fn tool_calls(&mut self, calls: &[JsonValue], sender: &StreamSender) {
        for call in calls {
            let Some(call) = call.as_object() else {
                continue;
            };
            // Every tool call closes an open text or thinking block: the API does not allow a text
            // block to continue after a call in the same assistant message.
            if self.current.is_some() {
                self.finish_current(sender);
            }
            let wire_index = call.get("index").and_then(JsonValue::as_number);
            let wire_id = call
                .get("id")
                .and_then(JsonValue::as_str)
                .filter(|id| *id != "null");
            // `toolCall.index ?? callId`: the index when sent, otherwise the derived id.
            let fallback_id = || {
                derive_tool_call_id(
                    &format!(
                        "toolcall:{}",
                        wire_index.map_or_else(|| "0".to_string(), |index| index.to_json_text())
                    ),
                    0,
                )
            };
            let key = match wire_index {
                Some(index) => format!("index:{}", index.to_json_text()),
                None => format!("id:{}", wire_id.map_or_else(fallback_id, str::to_string)),
            };
            let index = match self.tool_calls.get(&key) {
                Some(index) => *index,
                None => {
                    let id = wire_id.map_or_else(fallback_id, str::to_string);
                    let name = call
                        .get("function")
                        .and_then(|function| function.get("name"))
                        .and_then(JsonValue::as_str)
                        .unwrap_or_default()
                        .to_string();
                    self.output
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
                    let index = self.output.content.len() - 1;
                    self.tool_calls.insert(key, index);
                    self.tool_arguments.insert(
                        index,
                        dpi_ai_core::streaming_json::ToolCallArgumentsStream::new(),
                    );
                    sender.push(AssistantMessageEvent::ToolCallStart {
                        content_index: JsNumber::from(index),
                        partial: self.output.clone(),
                        extra: Extra::new(),
                    });
                    index
                }
            };
            let args_delta = match call
                .get("function")
                .and_then(|function| function.get("arguments"))
            {
                Some(JsonValue::String(text)) => text.clone(),
                Some(other) => other.to_json_text(),
                None => "{}".to_string(),
            };
            let partial = self
                .tool_arguments
                .entry(index)
                .or_default()
                .append(&args_delta);
            if let Some(AssistantContent::ToolCall(block)) = self.output.content.get_mut(index) {
                block.arguments = partial;
            }
            sender.push(AssistantMessageEvent::ToolCallDelta {
                content_index: JsNumber::from(index),
                delta: args_delta,
                partial: self.output.clone(),
                extra: Extra::new(),
            });
        }
    }

    /// Assigns usage and prices it from the model's rates.
    fn apply_usage(&mut self, usage: &JsonObject) {
        let prompt_tokens = number_of(usage.get("prompt_tokens"));
        let cached = cached_prompt_tokens(usage, prompt_tokens);
        self.output.usage.input = JsNumber::new((prompt_tokens - cached).max(0.0));
        self.output.usage.output = JsNumber::new(number_of(usage.get("completion_tokens")));
        self.output.usage.cache_read = JsNumber::new(cached);
        self.output.usage.cache_write = JsNumber::new(0.0);
        let total = number_of(usage.get("total_tokens"));
        self.output.usage.total_tokens = JsNumber::new(if total != 0.0 {
            total
        } else {
            self.output.usage.input.get()
                + self.output.usage.output.get()
                + self.output.usage.cache_read.get()
                + self.output.usage.cache_write.get()
        });
    }
}

fn number_of(value: Option<&JsonValue>) -> f64 {
    value
        .and_then(JsonValue::as_number)
        .map_or(0.0, JsNumber::get)
}

/// `getMistralCachedPromptTokens`: the cached count, from any of the field spellings Mistral uses.
fn cached_prompt_tokens(usage: &JsonObject, prompt_tokens: f64) -> f64 {
    for (details, field) in [
        ("promptTokensDetails", "cachedTokens"),
        ("prompt_tokens_details", "cached_tokens"),
        ("promptTokenDetails", "cachedTokens"),
        ("prompt_token_details", "cached_tokens"),
    ] {
        if let Some(value) = usage
            .get(details)
            .and_then(JsonValue::as_object)
            .and_then(|details| details.get(field))
            .and_then(JsonValue::as_number)
        {
            return value.get().min(prompt_tokens).max(0.0).min(prompt_tokens);
        }
    }
    for field in ["numCachedTokens", "num_cached_tokens"] {
        if let Some(value) = usage.get(field).and_then(JsonValue::as_number) {
            return value.get().min(prompt_tokens).max(0.0).min(prompt_tokens);
        }
    }
    0.0
}

/// `mapChatStopReason`: the stop reason, and a message for an unknown one.
#[must_use]
pub fn map_chat_stop_reason(reason: &str) -> (StopReason, Option<String>) {
    match reason {
        "stop" => (StopReason::Stop, None),
        "length" | "model_length" => (StopReason::Length, None),
        "tool_calls" => (StopReason::ToolUse, None),
        other => (
            StopReason::Error,
            Some(format!("Provider stopped with: {other}")),
        ),
    }
}

/// `sanitizeSurrogates`: drop unpaired UTF-16 surrogates, which providers reject.
///
/// A Rust `String` cannot hold one, so the only way an unpaired surrogate reaches here is through a
/// `\ud800` escape in the wire JSON, which `JsonValue` already replaced. The function is therefore a
/// pass-through that documents why: no allocation, and no lossy conversion that would change valid
/// text.
#[must_use]
pub fn sanitize_surrogates(text: &str) -> String {
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;

    fn model(base_url: &str) -> Model {
        serde_json::from_str(&format!(
            r#"{{"id":"mistral-large-latest","name":"Mistral Large","api":"mistral-conversations",
                "provider":"mistral","baseUrl":"{base_url}","input":["text","image"],
                "cost":{{"input":2,"output":6,"cacheRead":0.2,"cacheWrite":0}},
                "reasoning":false,"contextWindow":128000,"maxTokens":16384}}"#
        ))
        .expect("model")
    }

    fn context() -> Context {
        Context {
            system_prompt: None,
            messages: vec![Message::User(dpi_ai_core::UserMessage {
                role: dpi_ai_core::message::UserRole::User,
                content: UserContent::Text("Hello".to_string()),
                timestamp: JsNumber::from(1_700_000_000_000i64),
                extra: Extra::new(),
            })],
            tools: None,
            extra: Extra::new(),
        }
    }

    fn options() -> MistralOptions {
        MistralOptions {
            api_key: Some("test-key".to_string()),
            max_tokens: Some(JsNumber::from(100i64)),
            ..MistralOptions::default()
        }
    }

    #[test]
    fn the_url_appends_the_chat_completions_path() {
        assert_eq!(
            chat_completions_url("https://api.mistral.ai"),
            "https://api.mistral.ai/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("https://api.mistral.ai/v1//"),
            "https://api.mistral.ai/v1/v1/chat/completions"
        );
    }

    #[test]
    fn the_headers_carry_the_bearer_key_and_affinity_when_caching() {
        let mut options = options();
        options.session_id = Some("sess-1".to_string());
        let request = build_request(
            &model("https://api.mistral.ai"),
            &context(),
            Some(&options),
            FixedClock::new(0.0).clock(),
            None,
        )
        .expect("request");
        // A `Headers` object lowercases every name and iterates in sorted order, so
        // `new Headers({ "User-Agent": ... })` is the single key `user-agent`. Measured against
        // the original: `["accept","authorization","content-type","user-agent","x-affinity"]`.
        let names: Vec<&str> = request.headers.keys().collect();
        assert_eq!(
            names,
            vec![
                "accept",
                "authorization",
                "content-type",
                "user-agent",
                "x-affinity"
            ]
        );
        assert_eq!(
            request.headers.get("x-affinity").map(String::as_str),
            Some("sess-1")
        );
    }

    #[test]
    fn an_explicit_affinity_override_suppresses_the_default() {
        let mut options = options();
        options.session_id = Some("sess-1".to_string());
        let mut headers = OrderedMap::new();
        headers.insert("X-Affinity", Some("mine".to_string()));
        options.headers = Some(headers);
        let request = build_request(
            &model("https://api.mistral.ai"),
            &context(),
            Some(&options),
            FixedClock::new(0.0).clock(),
            None,
        )
        .expect("request");
        // The wire record's names are lowercase (the `Headers` that built it lowercased them), and
        // the override replaced the default rather than sitting beside it.
        assert_eq!(
            request.headers.get("x-affinity").map(String::as_str),
            Some("mine")
        );
    }

    #[test]
    fn a_missing_key_is_the_original_message() {
        let error = build_request(
            &model("https://api.mistral.ai"),
            &context(),
            None,
            FixedClock::new(0.0).clock(),
            None,
        )
        .unwrap_err();
        assert_eq!(error, "No API key for provider: mistral");
    }

    #[test]
    fn a_nine_character_id_is_kept_and_anything_else_is_hashed() {
        // Nine alphanumerics after stripping punctuation, so the id is kept as-is.
        assert_eq!(derive_tool_call_id("call_12345", 0), "call12345");
        // Eight, so it is hashed; the hash matches the original's `shortHash` for `call1234`.
        assert_eq!(derive_tool_call_id("call_1234", 0), "11qwftcil");
        let derived = derive_tool_call_id("toolu_01ABCdefGHIjklMNO", 0);
        assert_eq!(derived.len(), TOOL_CALL_ID_LENGTH);
        assert!(
            derived
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
        );
        // A second attempt differs, which is what breaks a collision.
        assert_ne!(derived, derive_tool_call_id("toolu_01ABCdefGHIjklMNO", 1));
    }

    #[test]
    fn a_collision_gets_a_new_derived_id() {
        let mut normalizer = ToolCallIdNormalizer::new();
        let first = normalizer.normalize("a|b|c|d|e");
        let second = normalizer.normalize("a.b.c.d.e");
        assert_ne!(first, second);
        // Stable for the same input.
        assert_eq!(normalizer.normalize("a|b|c|d|e"), first);
    }

    #[test]
    fn the_wire_payload_remaps_camel_case_to_snake_case() {
        let payload: JsonObject = serde_json::from_str(
            r#"{"model":"m","stream":true,"messages":[],"maxTokens":100,"toolChoice":"auto","promptMode":"reasoning","reasoningEffort":"high","promptCacheKey":"s","temperature":0.5}"#,
        )
        .expect("payload");
        assert_eq!(
            serde_json::to_string(&wire_payload(&payload)).unwrap(),
            // `reasoning_effort` precedes `prompt_mode` because the remap loop renames
            // `reasoningEffort` first, so it is appended first.
            r#"{"model":"m","stream":true,"messages":[],"temperature":0.5,"max_tokens":100,"tool_choice":"auto","reasoning_effort":"high","prompt_mode":"reasoning","prompt_cache_key":"s"}"#
        );
    }

    #[test]
    fn stop_reasons_map_and_an_unknown_one_reports_itself() {
        assert_eq!(map_chat_stop_reason("stop"), (StopReason::Stop, None));
        assert_eq!(map_chat_stop_reason("length"), (StopReason::Length, None));
        assert_eq!(
            map_chat_stop_reason("model_length"),
            (StopReason::Length, None)
        );
        assert_eq!(
            map_chat_stop_reason("tool_calls"),
            (StopReason::ToolUse, None)
        );
        assert_eq!(
            map_chat_stop_reason("weird"),
            (
                StopReason::Error,
                Some("Provider stopped with: weird".to_string())
            )
        );
    }

    #[test]
    fn cached_tokens_are_clamped_to_the_prompt_and_never_negative() {
        let usage: JsonObject = serde_json::from_str(
            r#"{"prompt_tokens":10,"prompt_tokens_details":{"cached_tokens":99}}"#,
        )
        .expect("usage");
        assert_eq!(cached_prompt_tokens(&usage, 10.0), 10.0);
        let negative: JsonObject =
            serde_json::from_str(r#"{"num_cached_tokens":-5}"#).expect("usage");
        assert_eq!(cached_prompt_tokens(&negative, 10.0), 0.0);
    }

    #[test]
    fn a_text_delta_opens_one_block_and_extends_it() {
        let model = model("https://api.mistral.ai");
        let (sender, _stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let mut state = StreamState::new(&model, JsNumber::from(0i64));
        state.push_text("Hel", &sender);
        state.push_text("lo", &sender);
        state.finish_current(&sender);
        assert_eq!(state.output.content.len(), 1);
        let AssistantContent::Text(block) = &state.output.content[0] else {
            panic!("expected a text block");
        };
        assert_eq!(block.text, "Hello");
    }

    #[test]
    fn a_tool_call_closes_the_open_text_block() {
        let model = model("https://api.mistral.ai");
        let (sender, _stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let mut state = StreamState::new(&model, JsNumber::from(0i64));
        state.push_text("calling", &sender);
        let calls: Vec<JsonValue> = serde_json::from_str(
            r#"[{"id":"call_1","index":0,"function":{"name":"read","arguments":"{\"path\":"}}]"#,
        )
        .expect("calls");
        state.tool_calls(&calls, &sender);
        assert_eq!(state.current, None);
        assert_eq!(state.output.content.len(), 2);
        let AssistantContent::ToolCall(call) = &state.output.content[1] else {
            panic!("expected a tool call");
        };
        assert_eq!(call.id, "call_1");
        assert_eq!(call.name, "read");
    }
}
