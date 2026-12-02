// The Anthropic Messages adapter: `api/anthropic-messages.ts`.
//
// The original talks to `api.anthropic.com` through the official `@anthropic-ai/sdk`, so two wire
// layers are observable and both are reproduced: the parameter object `buildParams` assembles, and
// the request the SDK builds around it.
//
// ## The request
//
// ```text
// POST <baseUrl, one trailing slash dropped>/v1/messages?beta=true
// accept: application/json
// anthropic-dangerous-direct-browser-access: true
// anthropic-version: 2023-06-01
// content-type: application/json
// user-agent: <identity, or claude-cli/<version> for an OAuth token>
// x-api-key: <key>                     (or `authorization: Bearer <token>` for OAuth and Copilot)
// x-stainless-<arch|lang|os|package-version|retry-count|runtime|runtime-version|timeout>
// [anthropic-beta: <comma-joined betas>]
// [x-app: cli]                         (OAuth only)
// [x-initiator, openai-intent, copilot-vision-request]   (Copilot only)
// [x-session-id | x-session-affinity: <sessionId>]       (session affinity)
//
// {"model":…,"messages":[…],"max_tokens":…,"stream":true,[system],[temperature],[tools],
//  [thinking],[output_config],[metadata],[tool_choice],[fallbacks],[thread]}
// ```
//
// Four details are easy to lose:
//
//   * **`betas` never reaches the body.** The SDK destructures it out of the parameters
//     (`const { betas, ...body } = modifiedParams`) and puts it in the `anthropic-beta` header,
//     comma-joined. So a recorded body has no `betas` member at all.
//   * **The header list is a `Headers`, so it is sorted by lowercased name**, and the SDK's own
//     defaults (`anthropic-version`, `x-stainless-*`, `x-stainless-timeout` at
//     `trunc(timeout / 1000)`) merge *before* the adapter's record, so an adapter header wins over
//     one of the same name while `content-type` and `anthropic-beta` (the body headers) win over
//     everything.
//   * **The body's member order is `buildParams`'s assignment order**, with `system`, `temperature`,
//     `tools`, `thinking`, `output_config`, `metadata`, `tool_choice` and `fallbacks` assigned after
//     the literal and `thread` appended last by the request builder.
//   * **`max_tokens` is always present** (`options.maxTokens ?? model.maxTokens`), and `thinking` is
//     omitted entirely unless `thinkingEnabled` is true (or false on a reasoning model, which sends
//     `{"type":"disabled"}`).
//
// ## The response
//
// Anthropic's stream is event-typed: `message_start` carries the usage and the response id,
// `content_block_start`/`_delta`/`_stop` open, extend and close one block at a wire index,
// `message_delta` carries the stop reason and the closing usage, and `message_stop` ends it. The
// reader keeps a map from the wire index to a content index, because the wire indexes every block
// (including ones the adapter skips) while `content` only holds the blocks it emitted. A tool call's
// arguments arrive as `input_json_delta` fragments, reassembled by
// [`dpi_ai_core::streaming_json`]'s parser.
//
// ## Where this port deliberately differs
//
//   * **The SDK's request construction is reproduced, not imported.** The URL join, the `Headers`
//     merge and the `x-stainless-*` telemetry are observable in a request, and the telemetry values
//     come from the caller's [`Runtime`] because the SDK reads `process.platform`/`arch`, which a
//     library in this workspace must not read.
//   * **`AbortSignal` is [`dpi_ai_core::CancelToken`]**, honoured before the request and between body
//     chunks.
//   * **Message threads and the strict-tool downgrade keep their state in [`SessionState`]**, which a
//     caller passes in the request, instead of the original's module-level `Map`s. A hidden global
//     would leak one session's thread into another and would make the adapter untestable in one
//     process.
//   * **Workload identity federation is not ported.** The SDK performs an OIDC token exchange over
//     its own HTTP client and caches the token; a model that would use it fails with the no-key
//     error rather than a fabricated request.
//   * **`options.client` is absent.** Injecting a live SDK client is a hook, not data, and the port
//     has no SDK to inject.
//
// ## `partial` in a streaming event
//
// The original pushes one mutable `output` object into every event and its consumer copies on
// dequeue, so a recorded `partial` carries state the turn wrote after the push. The port pushes owned
// values, so its `partial` is the state at push time. `anthropic_oracle`'s `PARTIAL_ALIASING_CASES` is
// empty: no scenario here differs, because Anthropic's events each describe one block and the
// original's `output` had already reached that state when the event was pushed. The list is asserted
// in both directions, so a future case that starts differing fails instead of being absorbed.

use std::collections::HashMap;

use dpi_ai_core::content::{
    AssistantContent, TextKind, ThinkingKind, ToolCall, ToolCallKind, UserContentBlock,
};
use dpi_ai_core::diagnostics::{AssistantMessageDiagnostic, DiagnosticErrorInfo};
use dpi_ai_core::json::{JsonObject, JsonValue, OrderedMap};
use dpi_ai_core::message::{Message, UserContent};
use dpi_ai_core::model::Model;
use dpi_ai_core::provider_options::{
    AnthropicEffort, AnthropicOptions, AnthropicThinkingDisplay, AnthropicToolChoice,
    AnthropicToolChoicePreset,
};
use dpi_ai_core::stream::{AssistantMessageEventStream, DoneReason, ErrorReason, StreamTiming};
use dpi_ai_core::tool::Tool;
use dpi_ai_core::{
    Api, AssistantMessage, AssistantMessageEvent, CacheRetention, Context, Extra, JsNumber,
    ProviderId, ProviderResponse, RequestHooks, Runtime, StopReason, StreamSender, TextContent,
    ThinkingContent, TranscriptContext,
};

use crate::clock::Clock;
use crate::headers::Headers;
use crate::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use crate::identity::{get_identity_headers, target_of};
use crate::js;
use crate::models::calculate_cost;
use crate::retry::{Jitter, ProviderRetryOptions, TokioSleeper, retry_provider_request};
use crate::sse::SseDecoder;

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "anthropic-messages";

/// The pinned `@anthropic-ai/sdk` version, which its `x-stainless-package-version` header reports.
pub const ANTHROPIC_SDK_VERSION: &str = "0.129.0";

/// The API version the SDK's `anthropic-version` header names.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// The SDK client's default timeout, which `x-stainless-timeout` divides by 1000.
const DEFAULT_TIMEOUT_MS: f64 = 600_000.0;

/// The Claude Code version the OAuth `user-agent` names, so the request looks like the CLI's.
const CLAUDE_CODE_VERSION: &str = "2.1.322";

/// The `anthropic-beta` values this adapter can request itself.
const FINE_GRAINED_TOOL_STREAMING_BETA: &str = "fine-grained-tool-streaming-2025-05-14";
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";
const SERVER_SIDE_FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
const MID_CONVERSATION_OUTPUT_CONFIG_BETA: &str = "mid-conversation-output-config-2026-07-01";
const THINKING_BINDING_CONTROLS_BETA: &str = "thinking-binding-controls-2026-08-01";
const INLINE_TOOLS_BETA: &str = "inline-tools-2026-09-15";
const MESSAGE_THREADS_BETA: &str = "message-threads-2026-08-12";

/// The identity prompt an OAuth request must carry, verbatim.
const OAUTH_SYSTEM_PROMPT: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

/// `claudeCodeTools`: the Claude Code 2.x tool names, whose canonical casing a stealth request uses.
const CLAUDE_CODE_TOOLS: [&str; 17] = [
    "Read",
    "Write",
    "Edit",
    "Bash",
    "Grep",
    "Glob",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "KillShell",
    "NotebookEdit",
    "Skill",
    "Task",
    "TaskOutput",
    "TodoWrite",
    "WebFetch",
    "WebSearch",
];

/// The most sessions whose thread or strict-tool state is remembered, as the original caps them.
const MAX_SESSION_STATE_ENTRIES: usize = 10_000;

/// The keywords Anthropic's strict tool use rejects with a 400 for the whole request.
const ANTHROPIC_STRICT_UNSUPPORTED_KEYWORDS: [&str; 11] = [
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "maxItems",
    "uniqueItems",
    "minContains",
    "maxContains",
    "minProperties",
    "maxProperties",
];

/// The string formats Anthropic's strict tool use accepts.
const ANTHROPIC_STRICT_STRING_FORMATS: [&str; 10] = [
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

/// Everything one request needs besides the model, the context and the options.
#[derive(Clone)]
pub struct AnthropicRequest {
    /// The client to send through.
    pub http: std::sync::Arc<dyn HttpClient>,
    /// The clock for the message timestamp.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description for a detailed `User-Agent`.
    pub runtime: Option<Runtime>,
    /// Per-session continuation and strict-tool state, shared across a conversation's requests.
    pub sessions: SessionState,
}

impl Default for AnthropicRequest {
    fn default() -> Self {
        Self {
            http: std::sync::Arc::new(crate::http::NoHttpClient),
            clock: Clock::from_fns(|| 0.0, || 0.0),
            hooks: RequestHooks::default(),
            runtime: None,
            sessions: SessionState::new(),
        }
    }
}

impl std::fmt::Debug for AnthropicRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AnthropicRequest")
            .field("clock", &self.clock)
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .finish()
    }
}

/// One session's continuation state: where the next request may continue, and whether its strict
/// tools were rejected for exceeding Claude's limits.
///
/// The original keeps two module-level `Map`s. They are per-session here, and the caller owns them,
/// so two sessions in one process cannot see each other's state and a test starts from empty. See the
/// module's deviation list.
#[derive(Clone, Debug, Default)]
pub struct SessionState {
    inner: std::sync::Arc<std::sync::Mutex<SessionStateInner>>,
}

#[derive(Debug, Default)]
struct SessionStateInner {
    /// Newest last, so the cap drops the oldest, as the original's re-inserted `Map` order does.
    threads: OrderedMap<ThreadState>,
    /// Sessions whose strict tools Claude rejected for exceeding its limits.
    strict_tool_limits: Vec<String>,
}

/// Where a session's next request can continue.
#[derive(Clone, Debug, Default)]
enum ThreadState {
    /// The endpoint rejected threads for this session; requests send no `thread`.
    #[default]
    Off,
    /// A reply that a later request may continue from.
    Entry(ThreadEntry),
}

/// One continuable reply.
#[derive(Clone, Debug)]
struct ThreadEntry {
    /// Messages in the last full request as sent, plus the converted reply.
    prefix_count: usize,
    /// The hash of the request's settings and those messages.
    prefix_hash: String,
    /// The id of the reply to continue from.
    reply_id: String,
}

impl SessionState {
    /// A fresh, empty state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with<R>(&self, body: impl FnOnce(&mut SessionStateInner) -> R) -> R {
        let mut guard = self.inner.lock().expect("session state is never poisoned");
        body(&mut guard)
    }
}

impl SessionStateInner {
    fn thread(&self, session_id: &str) -> Option<&ThreadState> {
        self.threads.get(session_id)
    }

    fn set_thread(&mut self, session_id: &str, value: ThreadState) {
        // Re-inserting keeps the map oldest-first for the cap, as the original's `delete`/`set` does.
        self.threads.remove(session_id);
        self.threads.insert(session_id, value);
        while self.threads.len() > MAX_SESSION_STATE_ENTRIES {
            let oldest = self.threads.keys().next().map(str::to_string);
            match oldest {
                Some(oldest) => {
                    self.threads.remove(&oldest);
                }
                None => break,
            }
        }
    }

    fn exceeds_strict_tool_limits(&self, session_id: &str) -> bool {
        self.strict_tool_limits
            .iter()
            .any(|known| known == session_id)
    }

    fn mark_strict_tool_limits(&mut self, session_id: &str) {
        if self.exceeds_strict_tool_limits(session_id) {
            return;
        }
        self.strict_tool_limits.push(session_id.to_string());
        if self.strict_tool_limits.len() > MAX_SESSION_STATE_ENTRIES {
            self.strict_tool_limits.remove(0);
        }
    }
}

/// `stream`: one request, and the event stream its response produces.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&AnthropicOptions>,
    request: &AnthropicRequest,
) -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    let producer = sender.clone();
    let task_model = model.clone();
    let task_context = context.clone();
    let task_options = options.cloned();
    let task_request = request.clone();
    let body = async move {
        let mut state = StreamState::new(
            &task_model,
            task_request.clock.now(),
            &dpi_ai_core::transcript::resolve_transcript(
                &TranscriptContext::normalize(task_context.clone()),
                Some(get_compat(&task_model).supports_mid_convo_system_messages),
            ),
        );
        if let Err(failure) = execute(
            &task_model,
            &task_context,
            task_options.as_ref(),
            &task_request,
            &producer,
            &mut state,
        )
        .await
        {
            producer.push(failure_event(&failure, &task_request, state.output.clone()));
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

/// `streamSimple`: the neutral options mapped onto Anthropic's thinking fields.
///
/// Without `reasoning` the call disables thinking; on an adaptive-thinking model the level becomes an
/// effort; otherwise the level becomes a token budget, and both the ceiling and the budget are
/// clamped so an answer still fits.
#[must_use]
pub fn simple_options(
    model: &Model,
    options: &dpi_ai_core::SimpleStreamOptions,
    api_key: Option<String>,
    estimated_input_tokens: f64,
) -> AnthropicOptions {
    let base =
        crate::models::build_base_options(model, estimated_input_tokens, Some(options), api_key);
    let mut result = AnthropicOptions {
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
        thinking_enabled: None,
        thinking_budget_tokens: None,
        effort: None,
        thinking_display: None,
        interleaved_thinking: None,
        tool_choice: options.tool_choice.map(|choice| match choice {
            dpi_ai_core::ToolChoice::None => {
                AnthropicToolChoice::Preset(AnthropicToolChoicePreset::None)
            }
            dpi_ai_core::ToolChoice::Auto => {
                AnthropicToolChoice::Preset(AnthropicToolChoicePreset::Auto)
            }
        }),
        extra: Extra::new(),
    };
    let Some(reasoning) = options.reasoning else {
        result.thinking_enabled = Some(false);
        return result;
    };
    if compat_flag(model, "forceAdaptiveThinking") == Some(true) {
        result.thinking_enabled = Some(true);
        result.effort = Some(map_thinking_level_to_effort(model, reasoning));
        return result;
    }
    let base_max_tokens = result.max_tokens.map(JsNumber::get);
    let (adjusted_max_tokens, thinking_budget) = crate::models::adjust_max_tokens_for_thinking(
        base_max_tokens,
        model.max_tokens.get(),
        reasoning,
        options.thinking_budgets.as_ref(),
    );
    let max_tokens = crate::models::clamp_max_tokens_to_context(
        model,
        estimated_input_tokens,
        adjusted_max_tokens,
    );
    result.max_tokens = Some(JsNumber::new(max_tokens));
    result.thinking_enabled = Some(true);
    result.thinking_budget_tokens = Some(JsNumber::new(
        thinking_budget.min((max_tokens - crate::models::MIN_ANSWER_TOKENS).max(0.0)),
    ));
    result
}

/// `mapThinkingLevelToEffort`: the model's own mapping, else the level collapsed onto Anthropic's set.
fn map_thinking_level_to_effort(
    model: &Model,
    level: dpi_ai_core::ThinkingLevel,
) -> AnthropicEffort {
    if let Some(map) = model.thinking_level_map.as_ref() {
        let mapped = match level {
            dpi_ai_core::ThinkingLevel::Minimal => map.minimal.clone(),
            dpi_ai_core::ThinkingLevel::Low => map.low.clone(),
            dpi_ai_core::ThinkingLevel::Medium => map.medium.clone(),
            dpi_ai_core::ThinkingLevel::High => map.high.clone(),
            dpi_ai_core::ThinkingLevel::Xhigh => map.xhigh.clone(),
            dpi_ai_core::ThinkingLevel::Max => map.max.clone(),
        };
        if let Some(Some(text)) = mapped {
            return match text.as_str() {
                "low" => AnthropicEffort::Low,
                "medium" => AnthropicEffort::Medium,
                "xhigh" => AnthropicEffort::Xhigh,
                "max" => AnthropicEffort::Max,
                _ => AnthropicEffort::High,
            };
        }
    }
    match level {
        dpi_ai_core::ThinkingLevel::Minimal | dpi_ai_core::ThinkingLevel::Low => {
            AnthropicEffort::Low
        }
        dpi_ai_core::ThinkingLevel::Medium => AnthropicEffort::Medium,
        _ => AnthropicEffort::High,
    }
}

/// `getAnthropicCompat`'s resolved form: the settings a request path reads.
#[derive(Clone, Debug)]
pub struct Compat {
    /// Whether the endpoint streams tool input eagerly; when not, the beta is requested.
    pub supports_eager_tool_input_streaming: bool,
    /// Whether the 1h cache tier exists.
    pub supports_long_cache_retention: bool,
    /// Whether the session id becomes an affinity header.
    pub send_session_affinity_headers: bool,
    /// Whether that header is OpenRouter's `x-session-id`.
    pub session_affinity_openrouter: bool,
    /// Whether tool declarations carry a cache marker.
    pub supports_cache_control_on_tools: bool,
    /// Whether `temperature` is accepted.
    pub supports_temperature: bool,
    /// Whether an empty thinking signature is sent back as a thinking block.
    pub allow_empty_signature: bool,
    /// Whether strict tool schemas are supported.
    pub supports_strict_tools: bool,
    /// Whether a system message may appear after the conversation started.
    pub supports_mid_convo_system_messages: bool,
    /// Whether tools may change mid-conversation, as `tool_addition`/`tool_removal` blocks.
    pub supports_mid_convo_tool_changes: bool,
    /// Whether the endpoint stores threads, so a request may send `thread`.
    pub supports_message_threads: bool,
}

fn compat_flag(model: &Model, key: &str) -> Option<bool> {
    model
        .compat
        .as_ref()
        .and_then(|compat| compat.get(key))
        .and_then(JsonValue::as_bool)
}

/// `getAnthropicCompat`: the defaults the model's `compat` overrides.
#[must_use]
pub fn get_compat(model: &Model) -> Compat {
    let is_open_router =
        model.provider.as_str() == "openrouter" || model.base_url.contains("openrouter.ai");
    Compat {
        supports_eager_tool_input_streaming: compat_flag(model, "supportsEagerToolInputStreaming")
            .unwrap_or(true),
        supports_long_cache_retention: compat_flag(model, "supportsLongCacheRetention")
            .unwrap_or(true),
        send_session_affinity_headers: compat_flag(model, "sendSessionAffinityHeaders")
            .unwrap_or(is_open_router),
        session_affinity_openrouter: match model
            .compat
            .as_ref()
            .and_then(|compat| compat.get("sessionAffinityFormat"))
            .and_then(JsonValue::as_str)
        {
            Some("openrouter") => true,
            Some(_) => false,
            None => is_open_router,
        },
        supports_cache_control_on_tools: compat_flag(model, "supportsCacheControlOnTools")
            .unwrap_or(true),
        supports_temperature: compat_flag(model, "supportsTemperature").unwrap_or(true),
        allow_empty_signature: compat_flag(model, "allowEmptySignature").unwrap_or(false),
        supports_strict_tools: compat_flag(model, "supportsStrictTools").unwrap_or(false),
        supports_mid_convo_system_messages: compat_flag(model, "supportsMidConvoSystemMessages")
            .unwrap_or(false),
        supports_mid_convo_tool_changes: compat_flag(model, "supportsMidConvoToolChanges")
            .unwrap_or(false),
        supports_message_threads: compat_flag(model, "supportsMessageThreads")
            .unwrap_or_else(|| model.base_url.contains("api.anthropic.com")),
    }
}

/// `resolveCacheRetention`: the caller's value, else the legacy opt-in, else `short`.
#[must_use]
pub fn resolve_cache_retention(
    cache_retention: Option<CacheRetention>,
    env: Option<&dpi_ai_core::ProviderEnv>,
) -> CacheRetention {
    if let Some(retention) = cache_retention {
        return retention;
    }
    if crate::dpi_messages::provider_env_value("DPI_CACHE_RETENTION", env).as_deref()
        == Some("long")
    {
        return CacheRetention::Long;
    }
    CacheRetention::Short
}

/// `getCacheControl`: the marker a message or tool carries.
fn cache_control_json(model: &Model, retention: CacheRetention) -> Option<JsonValue> {
    if retention == CacheRetention::None {
        return None;
    }
    let mut marker = JsonObject::new();
    marker.insert("type", JsonValue::from("ephemeral"));
    if retention == CacheRetention::Long && get_compat(model).supports_long_cache_retention {
        marker.insert("ttl", JsonValue::from("1h"));
    }
    Some(JsonValue::Object(marker))
}

/// `toClaudeCodeName`: the canonical Claude Code casing for a tool name, when it matches.
#[must_use]
pub fn to_claude_code_name(name: &str) -> String {
    let lowered = name.to_lowercase();
    for tool in CLAUDE_CODE_TOOLS {
        if tool.to_lowercase() == lowered {
            return tool.to_string();
        }
    }
    name.to_string()
}

/// `fromClaudeCodeName`: the caller's own spelling of a tool the model named.
fn from_claude_code_name(name: &str, tools: &[Tool]) -> String {
    let lowered = name.to_lowercase();
    for tool in tools {
        if tool.name.to_lowercase() == lowered {
            return tool.name.clone();
        }
    }
    name.to_string()
}

/// `convertImageBlock`: an image as Anthropic's base64 source.
fn convert_image_block(image: &dpi_ai_core::ImageContent) -> JsonValue {
    object([
        ("type", JsonValue::from("image")),
        (
            "source",
            object([
                ("type", JsonValue::from("base64")),
                ("media_type", JsonValue::from(image.mime_type.clone())),
                ("data", JsonValue::from(image.data.clone())),
            ]),
        ),
    ])
}

/// `convertContentBlocks`: the tool result content, as a joined string when it holds no image.
fn convert_content_blocks(content: &[UserContentBlock]) -> JsonValue {
    let has_images = content
        .iter()
        .any(|block| matches!(block, UserContentBlock::Image(_)));
    if !has_images {
        let text: String = content
            .iter()
            .map(|block| match block {
                UserContentBlock::Text(text) => sanitize_surrogates(&text.text),
                UserContentBlock::Image(_) => String::new(),
            })
            .collect::<Vec<String>>()
            .join("\n");
        return JsonValue::from(text);
    }
    let mut blocks: Vec<JsonValue> = content
        .iter()
        .map(|block| match block {
            UserContentBlock::Text(text) => object([
                ("type", JsonValue::from("text")),
                ("text", JsonValue::from(sanitize_surrogates(&text.text))),
            ]),
            UserContentBlock::Image(image) => convert_image_block(image),
        })
        .collect();
    if !blocks
        .iter()
        .any(|block| block.get("type").and_then(JsonValue::as_str) == Some("text"))
    {
        blocks.insert(
            0,
            object([
                ("type", JsonValue::from("text")),
                ("text", JsonValue::from("(see attached image)")),
            ]),
        );
    }
    JsonValue::Array(blocks)
}

/// A JSON object from pairs, which keeps the written order.
fn object<const N: usize>(pairs: [(&str, JsonValue); N]) -> JsonValue {
    let mut object = JsonObject::new();
    for (key, value) in pairs {
        object.insert(key, value);
    }
    JsonValue::Object(object)
}

/// `sanitizeSurrogates`: drop unpaired UTF-16 surrogates, which providers reject.
///
/// A Rust `String` cannot hold one, so the only source would be a `\ud800` escape in wire JSON, which
/// `JsonValue` already replaced. The function is a pass-through that documents why.
#[must_use]
pub fn sanitize_surrogates(text: &str) -> String {
    text.to_string()
}

/// `normalizeToolCallId`: Anthropic accepts `[a-zA-Z0-9_-]{1,64}`.
#[must_use]
pub fn normalize_tool_call_id(id: &str) -> String {
    id.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .take(64)
        .collect()
}

/// `isAnthropicStrictUnsupportedKeyword`: the keywords Anthropic's strict mode rejects.
fn is_strict_unsupported_keyword(key: &str, value: &JsonValue) -> bool {
    if ANTHROPIC_STRICT_UNSUPPORTED_KEYWORDS.contains(&key) {
        return true;
    }
    if key == "minItems" {
        return !matches!(value.as_number().map(JsNumber::get), Some(0.0) | Some(1.0));
    }
    if key == "format" {
        return value
            .as_str()
            .is_none_or(|format| !ANTHROPIC_STRICT_STRING_FORMATS.contains(&format));
    }
    false
}

/// The tool-conversion settings `convertTools` reads.
struct ToolFlags {
    is_oauth: bool,
    supports_eager_tool_input_streaming: bool,
    supports_strict_tools: bool,
    cache_control: Option<JsonValue>,
    disable_preferred_strict_tools: bool,
}

/// `convertTools`: the tool declarations, strict schemas and cache markers included.
fn convert_tools(tools: &[Tool], flags: &ToolFlags) -> Result<Vec<JsonValue>, String> {
    let mut converted = Vec::with_capacity(tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let check = |key: &str, value: &JsonValue| is_strict_unsupported_keyword(key, value);
        let decision = if flags.disable_preferred_strict_tools
            && crate::constrained_sampling::prefers_json_schema_strict_sampling(tool)
        {
            crate::constrained_sampling::StrictDecision::NotStrict
        } else {
            crate::constrained_sampling::resolve_json_schema_strict_sampling_with(
                tool,
                flags.supports_strict_tools,
                Some(&check),
            )
        };
        let strict = match decision {
            crate::constrained_sampling::StrictDecision::Strict => true,
            crate::constrained_sampling::StrictDecision::NotStrict => false,
            crate::constrained_sampling::StrictDecision::Impossible => {
                // The original re-runs the rewrite to recover the reason the schema is unsupported.
                let reason = crate::constrained_sampling::make_strict_json_schema_with(
                    &tool.parameters,
                    Some(&check),
                )
                .err();
                return Err(crate::constrained_sampling::strict_mode_error(
                    tool,
                    flags.supports_strict_tools,
                    reason.as_ref(),
                ));
            }
        };
        let parameters = crate::constrained_sampling::json_schema_tool_parameters(tool, strict);
        // The root keywords Anthropic accepts: a dialect marker, shared definitions and the object
        // shape. Root `anyOf`/`oneOf`/`allOf` are rejected, so nothing else is copied through.
        let mut legacy = JsonObject::new();
        legacy.insert("type", JsonValue::from("object"));
        legacy.insert(
            "properties",
            parameters
                .get("properties")
                .cloned()
                .unwrap_or_else(|| JsonValue::Object(JsonObject::new())),
        );
        legacy.insert(
            "required",
            parameters
                .get("required")
                .cloned()
                .unwrap_or_else(|| JsonValue::Array(Vec::new())),
        );
        for key in ["additionalProperties", "$schema", "$defs", "definitions"] {
            if let Some(value) = parameters.get(key) {
                legacy.insert(key, value.clone());
            }
        }
        let input_schema = if strict {
            let mut merged = parameters.clone();
            for (key, value) in legacy.iter() {
                merged.insert(key, value.clone());
            }
            merged
        } else {
            legacy
        };

        let mut declaration = JsonObject::new();
        declaration.insert(
            "name",
            JsonValue::from(if flags.is_oauth {
                to_claude_code_name(&tool.name)
            } else {
                tool.name.clone()
            }),
        );
        declaration.insert("description", JsonValue::from(tool.description.clone()));
        if flags.supports_eager_tool_input_streaming {
            declaration.insert("eager_input_streaming", JsonValue::Bool(true));
        }
        if strict {
            declaration.insert("strict", JsonValue::Bool(true));
        }
        declaration.insert("input_schema", JsonValue::Object(input_schema));
        if let Some(marker) = &flags.cache_control
            && index == tools.len() - 1
        {
            declaration.insert("cache_control", marker.clone());
        }
        converted.push(JsonValue::Object(declaration));
    }
    Ok(converted)
}

/// Whether any declaration is strict for a tool that asked for it only when possible.
fn any_preferred_strict_tool(definitions: &[JsonValue], tools: &[Tool]) -> bool {
    definitions.iter().enumerate().any(|(index, definition)| {
        definition.get("strict").and_then(JsonValue::as_bool) == Some(true)
            && tools
                .get(index)
                .is_some_and(crate::constrained_sampling::prefers_json_schema_strict_sampling)
    })
}

/// The `output_config.effort` of a managed-effort message, for the hash and the wire form.
fn effort_name(effort: AnthropicEffort) -> &'static str {
    match effort {
        AnthropicEffort::Low => "low",
        AnthropicEffort::Medium => "medium",
        AnthropicEffort::High => "high",
        AnthropicEffort::Xhigh => "xhigh",
        AnthropicEffort::Max => "max",
    }
}

/// `isAnthropicEffort`: whether a recorded level is one Anthropic accepts.
fn is_anthropic_effort(value: &str) -> Option<AnthropicEffort> {
    Some(match value {
        "low" => AnthropicEffort::Low,
        "medium" => AnthropicEffort::Medium,
        "high" => AnthropicEffort::High,
        "xhigh" => AnthropicEffort::Xhigh,
        "max" => AnthropicEffort::Max,
        _ => return None,
    })
}

/// A converted message list, and the effort each assistant message was recorded with.
struct ConvertedMessages {
    messages: Vec<JsonObject>,
    assistant_levels: Vec<(usize, AnthropicEffort)>,
    /// Whether an added tool was sent strict although it only prefers strict mode.
    has_preferred_strict_tools: bool,
}

/// The message conversion's inputs.
struct ConvertInput<'a> {
    is_oauth: bool,
    cache_control: Option<&'a JsonValue>,
    allow_empty_signature: bool,
    managed_provider: Option<&'a str>,
    /// Present when tool changes are sent as native `tool_addition`/`tool_removal` blocks.
    tool_flags: Option<&'a ToolFlags>,
}

/// `convertMessages`: the transcript as Anthropic's message list.
fn convert_messages(
    transformed_messages: &[Message],
    input: &ConvertInput<'_>,
) -> Result<ConvertedMessages, String> {
    let mut params: Vec<JsonObject> = Vec::new();
    let mut assistant_levels: Vec<(usize, AnthropicEffort)> = Vec::new();
    let mut has_preferred_strict_tools = false;
    // A later system message is held back and emitted directly before the next assistant message
    // that is sent, so an update cannot land between a `tool_use` and its `tool_result`.
    let mut pending: Vec<JsonObject> = Vec::new();

    let mut index = 0usize;
    while index < transformed_messages.len() {
        let message = &transformed_messages[index];
        match message {
            Message::System(system) => {
                let text = dpi_ai_core::text::render_system_message_update(system);
                let mut blocks: Vec<JsonValue> = Vec::new();
                if !text.is_empty() {
                    blocks.push(object([
                        ("type", JsonValue::from("text")),
                        ("text", JsonValue::from(sanitize_surrogates(&text))),
                    ]));
                }
                if let Some(flags) = input.tool_flags {
                    let added = system.tools_added.as_deref().unwrap_or_default();
                    for tool in system.tools_removed.iter().flatten() {
                        if added.iter().any(|known| known.name == tool.name) {
                            continue;
                        }
                        blocks.push(object([
                            ("type", JsonValue::from("tool_removal")),
                            (
                                "tool",
                                object([
                                    ("type", JsonValue::from("tool_reference")),
                                    (
                                        "name",
                                        JsonValue::from(if flags.is_oauth {
                                            to_claude_code_name(&tool.name)
                                        } else {
                                            tool.name.clone()
                                        }),
                                    ),
                                ]),
                            ),
                        ]));
                    }
                    // An added tool carries no cache marker: only the request-level list is
                    // anchored, so `convertToolDefinitions(added)` is called without one.
                    let added_flags = ToolFlags {
                        is_oauth: flags.is_oauth,
                        supports_eager_tool_input_streaming: flags
                            .supports_eager_tool_input_streaming,
                        supports_strict_tools: flags.supports_strict_tools,
                        cache_control: None,
                        disable_preferred_strict_tools: flags.disable_preferred_strict_tools,
                    };
                    let definitions = convert_tools(added, &added_flags)?;
                    if any_preferred_strict_tool(&definitions, added) {
                        has_preferred_strict_tools = true;
                    }
                    for definition in definitions {
                        blocks.push(object([
                            ("type", JsonValue::from("tool_addition")),
                            (
                                "tool",
                                object([
                                    ("type", JsonValue::from("tool_definition")),
                                    ("definition", definition),
                                ]),
                            ),
                        ]));
                    }
                }
                if !blocks.is_empty() {
                    let mut message = JsonObject::new();
                    message.insert("role", JsonValue::from("system"));
                    message.insert("content", JsonValue::Array(blocks));
                    pending.push(message);
                }
                index += 1;
            }
            Message::User(user) => {
                match &user.content {
                    UserContent::Text(text) => {
                        if !js::trim(text).is_empty() {
                            let mut message = JsonObject::new();
                            message.insert("role", JsonValue::from("user"));
                            message.insert("content", JsonValue::from(sanitize_surrogates(text)));
                            params.push(message);
                        }
                    }
                    UserContent::Blocks(blocks) => {
                        let filtered: Vec<JsonValue> = blocks
                            .iter()
                            .filter_map(|block| match block {
                                UserContentBlock::Text(text) => {
                                    if js::trim(&text.text).is_empty() {
                                        return None;
                                    }
                                    Some(object([
                                        ("type", JsonValue::from("text")),
                                        ("text", JsonValue::from(sanitize_surrogates(&text.text))),
                                    ]))
                                }
                                UserContentBlock::Image(image) => Some(convert_image_block(image)),
                            })
                            .collect();
                        if !filtered.is_empty() {
                            let mut message = JsonObject::new();
                            message.insert("role", JsonValue::from("user"));
                            message.insert("content", JsonValue::Array(filtered));
                            params.push(message);
                        }
                    }
                }
                index += 1;
            }
            Message::Assistant(assistant) => {
                let mut blocks: Vec<JsonValue> = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            if js::trim(&text.text).is_empty() {
                                continue;
                            }
                            blocks.push(object([
                                ("type", JsonValue::from("text")),
                                ("text", JsonValue::from(sanitize_surrogates(&text.text))),
                            ]));
                        }
                        AssistantContent::Thinking(thinking) => {
                            if thinking.redacted == Some(true) {
                                // Redacted reasoning goes back as the opaque payload, unchanged.
                                blocks.push(object([
                                    ("type", JsonValue::from("redacted_thinking")),
                                    (
                                        "data",
                                        JsonValue::from(
                                            thinking.thinking_signature.clone().unwrap_or_default(),
                                        ),
                                    ),
                                ]));
                                continue;
                            }
                            let signature = thinking.thinking_signature.clone().unwrap_or_default();
                            let has_signature = !signature.trim().is_empty();
                            if js::trim(&thinking.thinking).is_empty() && !has_signature {
                                continue;
                            }
                            if !has_signature {
                                // A block without a signature (an aborted turn) is only valid as a
                                // thinking block for a provider that marked it acceptable.
                                blocks.push(if input.allow_empty_signature {
                                    object([
                                        ("type", JsonValue::from("thinking")),
                                        (
                                            "thinking",
                                            JsonValue::from(sanitize_surrogates(
                                                &thinking.thinking,
                                            )),
                                        ),
                                        ("signature", JsonValue::from("")),
                                    ])
                                } else {
                                    object([
                                        ("type", JsonValue::from("text")),
                                        (
                                            "text",
                                            JsonValue::from(sanitize_surrogates(
                                                &thinking.thinking,
                                            )),
                                        ),
                                    ])
                                });
                            } else {
                                blocks.push(object([
                                    ("type", JsonValue::from("thinking")),
                                    (
                                        "thinking",
                                        JsonValue::from(sanitize_surrogates(&thinking.thinking)),
                                    ),
                                    ("signature", JsonValue::from(signature)),
                                ]));
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            blocks.push(object([
                                ("type", JsonValue::from("tool_use")),
                                ("id", JsonValue::from(call.id.clone())),
                                (
                                    "name",
                                    JsonValue::from(if input.is_oauth {
                                        to_claude_code_name(&call.name)
                                    } else {
                                        call.name.clone()
                                    }),
                                ),
                                ("input", JsonValue::Object(call.arguments.clone())),
                            ]));
                        }
                    }
                }
                if blocks.is_empty() {
                    index += 1;
                    continue;
                }
                params.append(&mut pending);
                let position = params.len();
                let mut message = JsonObject::new();
                message.insert("role", JsonValue::from("assistant"));
                message.insert("content", JsonValue::Array(blocks));
                params.push(message);
                if let Some(provider) = input.managed_provider
                    && assistant.api.as_str() == API
                    && assistant.provider.as_str() == provider
                    && let Some(level) = assistant
                        .provider_thinking_level
                        .as_deref()
                        .and_then(is_anthropic_effort)
                {
                    assistant_levels.push((position, level));
                }
                index += 1;
            }
            Message::ToolResult(_) => {
                let mut tool_results: Vec<JsonValue> = Vec::new();
                // An error result's images follow every tool result of the turn, because Anthropic
                // rejects an error result that carries anything but text.
                let mut error_images: Vec<JsonValue> = Vec::new();
                let mut cursor = index;
                while cursor < transformed_messages.len() {
                    let Message::ToolResult(result) = &transformed_messages[cursor] else {
                        break;
                    };
                    let split = crate::transform_messages::split_error_tool_result_images(result);
                    let content = match &split {
                        Some(split) => convert_content_blocks(
                            &split
                                .content
                                .iter()
                                .cloned()
                                .map(UserContentBlock::Text)
                                .collect::<Vec<_>>(),
                        ),
                        None => convert_content_blocks(&result.content),
                    };
                    let mut block = JsonObject::new();
                    block.insert("type", JsonValue::from("tool_result"));
                    block.insert("tool_use_id", JsonValue::from(result.tool_call_id.clone()));
                    block.insert("content", content);
                    block.insert("is_error", JsonValue::Bool(result.is_error));
                    tool_results.push(JsonValue::Object(block));
                    if let Some(split) = split {
                        error_images.push(object([
                            ("type", JsonValue::from("text")),
                            ("text", JsonValue::from(split.caption.clone())),
                        ]));
                        for image in &split.images {
                            error_images.push(convert_image_block(image));
                        }
                    }
                    cursor += 1;
                }
                index = cursor;
                tool_results.extend(error_images);
                let mut message = JsonObject::new();
                message.insert("role", JsonValue::from("user"));
                message.insert("content", JsonValue::Array(tool_results));
                params.push(message);
            }
        }
    }
    params.append(&mut pending);

    // `cache_control` on the last user or system message, so the conversation history is cached.
    if let Some(marker) = input.cache_control
        && let Some(last) = params.last_mut()
    {
        let role = last.get("role").and_then(JsonValue::as_str).unwrap_or("");
        if role == "user" || role == "system" {
            match last.get("content").cloned() {
                Some(JsonValue::Array(blocks)) => {
                    let mut blocks = blocks;
                    if let Some(last_block) = blocks.last_mut()
                        && let JsonValue::Object(fields) = last_block
                        && matches!(
                            fields.get("type").and_then(JsonValue::as_str),
                            Some(
                                "text" | "image" | "tool_result" | "tool_addition" | "tool_removal"
                            )
                        )
                    {
                        fields.insert("cache_control", marker.clone());
                    }
                    last.insert("content", JsonValue::Array(blocks));
                }
                Some(JsonValue::String(text)) => {
                    last.insert(
                        "content",
                        JsonValue::Array(vec![object([
                            ("type", JsonValue::from("text")),
                            ("text", JsonValue::from(text)),
                            ("cache_control", marker.clone()),
                        ])]),
                    );
                }
                _ => {}
            }
        }
    }

    Ok(ConvertedMessages {
        messages: params,
        assistant_levels,
        has_preferred_strict_tools,
    })
}

/// `insertThinkingLevelMessages`: one `output_config` system message per recorded effort, and the
/// active one at the end.
fn insert_thinking_level_messages(
    converted: &ConvertedMessages,
    active_effort: AnthropicEffort,
) -> Vec<JsonObject> {
    let mut messages: Vec<JsonObject> = Vec::with_capacity(converted.messages.len() + 1);
    for (index, message) in converted.messages.iter().enumerate() {
        if let Some((_, level)) = converted
            .assistant_levels
            .iter()
            .find(|(position, _)| *position == index)
        {
            messages.push(effort_marker(*level));
        }
        messages.push(message.clone());
    }
    messages.push(effort_marker(active_effort));
    messages
}

/// One effort marker: a system message with no content and an `output_config`.
fn effort_marker(effort: AnthropicEffort) -> JsonObject {
    let mut output_config = JsonObject::new();
    output_config.insert("effort", JsonValue::from(effort_name(effort)));
    let mut message = JsonObject::new();
    message.insert("role", JsonValue::from("system"));
    message.insert("content", JsonValue::Array(Vec::new()));
    message.insert("output_config", JsonValue::Object(output_config));
    message
}

/// `getBetaFeatures`: the `anthropic-beta` values for this request.
fn beta_features(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&AnthropicOptions>,
    is_oauth: bool,
    native_tool_changes: bool,
    message_threads: bool,
) -> Vec<String> {
    // A caller-configured `anthropic-beta` wins, and `null` suppresses the header entirely.
    let mut configured: Option<Option<String>> = None;
    for source in [
        model.headers.as_ref().map(|headers| {
            headers
                .iter()
                .map(|(name, value)| (name.to_string(), Some(value.clone())))
                .collect::<Vec<(String, Option<String>)>>()
        }),
        options.and_then(|options| {
            options.headers.as_ref().map(|headers| {
                headers
                    .iter()
                    .map(|(name, value)| (name.to_string(), value.clone()))
                    .collect::<Vec<(String, Option<String>)>>()
            })
        }),
    ]
    .into_iter()
    .flatten()
    {
        for (name, value) in source {
            if name.eq_ignore_ascii_case("anthropic-beta") {
                configured = Some(value);
            }
        }
    }
    match configured {
        Some(None) => return Vec::new(),
        Some(Some(value)) => {
            let mut features: Vec<String> = Vec::new();
            for feature in value.split(',') {
                let feature = feature.trim();
                if !feature.is_empty() && !features.iter().any(|known| known == feature) {
                    features.push(feature.to_string());
                }
            }
            return features;
        }
        None => {}
    }

    let compat = get_compat(model);
    let mut features: Vec<String> = Vec::new();
    let mut push = |feature: &str| {
        if !features.iter().any(|known| known == feature) {
            features.push(feature.to_string());
        }
    };
    if is_oauth {
        push("claude-code-20250219");
        push("oauth-2025-04-20");
    }
    if !crate::transform_messages::current_tools(&context.messages).is_empty()
        && !compat.supports_eager_tool_input_streaming
    {
        push(FINE_GRAINED_TOOL_STREAMING_BETA);
    }
    if model.reasoning
        && options.and_then(|options| options.thinking_enabled) == Some(true)
        && options
            .and_then(|options| options.interleaved_thinking)
            .unwrap_or(true)
        && compat_flag(model, "forceAdaptiveThinking") != Some(true)
    {
        push(INTERLEAVED_THINKING_BETA);
    }
    if fallback_models(model).next().is_some() {
        push(SERVER_SIDE_FALLBACK_BETA);
    }
    if compat_flag(model, "supportsMidConvoEffort") == Some(true) {
        push(MID_CONVERSATION_OUTPUT_CONFIG_BETA);
        push(THINKING_BINDING_CONTROLS_BETA);
    }
    if native_tool_changes {
        push(INLINE_TOOLS_BETA);
    }
    if message_threads {
        push(MESSAGE_THREADS_BETA);
    }
    features
}

/// The model's `compat.allowedFallbackModels` entries.
fn fallback_models(model: &Model) -> impl Iterator<Item = JsonObject> + '_ {
    model
        .compat
        .as_ref()
        .and_then(|compat| compat.get("allowedFallbackModels"))
        .and_then(JsonValue::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(JsonValue::as_object)
                .cloned()
                .collect::<Vec<JsonObject>>()
        })
        .unwrap_or_default()
        .into_iter()
}

/// The body builder's inputs.
struct BuildInput<'a> {
    model: &'a Model,
    context: &'a TranscriptContext,
    is_oauth: bool,
    options: Option<&'a AnthropicOptions>,
    disable_preferred_strict_tools: bool,
    message_threads: bool,
}

/// `buildParams`'s result.
struct BuiltParams {
    /// The parameter object, in the original's assignment order.
    params: JsonObject,
    /// The converted message list, which the thread hash reads.
    messages: Vec<JsonValue>,
    /// Whether a `strict: "prefer"` tool was sent strict.
    has_preferred_strict_tools: bool,
    /// The effort recorded on the reply, for replay.
    provider_thinking_level: Option<AnthropicEffort>,
}

/// `buildParams`: the request body, in the original's assignment order.
fn build_params(input: &BuildInput<'_>) -> Result<BuiltParams, String> {
    let BuildInput {
        model,
        context,
        is_oauth,
        options,
        disable_preferred_strict_tools,
        message_threads,
    } = input;
    let compat = get_compat(model);
    let cache_retention = resolve_cache_retention(
        options.and_then(|options| options.cache_retention),
        options.and_then(|options| options.env.as_ref()),
    );
    let cache_control = cache_control_json(model, cache_retention);
    let initial_system = dpi_ai_core::transcript::get_initial_system_message(&context.messages);
    let initial_system_text = initial_system
        .map(dpi_ai_core::text::system_message_text)
        .unwrap_or_default();
    let transformed = crate::transform_messages::transform_messages(
        &context.messages,
        model,
        Some(&mut |id, _model, _source| normalize_tool_call_id(id)),
        Clock::from_fns(|| 0.0, || 0.0),
    );
    let conversation: &[Message] = if initial_system.is_some() {
        &transformed[1..]
    } else {
        &transformed
    };

    let initial_tools: Vec<Tool> = initial_system
        .and_then(|system| system.tools_added.clone())
        .unwrap_or_default();
    let native_tool_changes = compat.supports_mid_convo_system_messages
        && compat.supports_mid_convo_tool_changes
        && !initial_tools.is_empty();
    let thinking_disabled = model.reasoning
        && options.and_then(|options| options.thinking_enabled) == Some(false)
        && !matches!(
            model
                .thinking_level_map
                .as_ref()
                .and_then(|map| map.off.clone()),
            Some(None)
        );
    // Effort cannot change between messages while thinking is disabled.
    let effort_messages =
        compat_flag(model, "supportsMidConvoEffort") == Some(true) && !thinking_disabled;

    let tool_cache_control = if compat.supports_cache_control_on_tools {
        cache_control.clone()
    } else {
        None
    };
    let tool_flags = ToolFlags {
        is_oauth: *is_oauth,
        supports_eager_tool_input_streaming: compat.supports_eager_tool_input_streaming,
        supports_strict_tools: compat.supports_strict_tools,
        cache_control: tool_cache_control.clone(),
        disable_preferred_strict_tools: *disable_preferred_strict_tools,
    };

    let converted = convert_messages(
        conversation,
        &ConvertInput {
            is_oauth: *is_oauth,
            cache_control: cache_control.as_ref(),
            allow_empty_signature: compat.allow_empty_signature,
            managed_provider: effort_messages.then_some(model.provider.as_str()),
            tool_flags: native_tool_changes.then_some(&tool_flags),
        },
    )?;
    let active_effort = options
        .and_then(|options| options.effort)
        .unwrap_or(AnthropicEffort::High);
    let betas = beta_features(
        model,
        context,
        *options,
        *is_oauth,
        native_tool_changes,
        *message_threads,
    );
    let messages = if effort_messages {
        insert_thinking_level_messages(&converted, active_effort)
    } else {
        converted.messages
    };

    let mut params = JsonObject::new();
    params.insert("model", JsonValue::from(model.id.clone()));
    let messages_json: Vec<JsonValue> = messages.into_iter().map(JsonValue::Object).collect();
    params.insert("messages", JsonValue::Array(messages_json.clone()));
    params.insert(
        "max_tokens",
        JsonValue::from(
            options
                .and_then(|options| options.max_tokens)
                .unwrap_or(model.max_tokens),
        ),
    );
    params.insert("stream", JsonValue::Bool(true));
    if !betas.is_empty() {
        params.insert(
            "betas",
            JsonValue::Array(
                betas
                    .iter()
                    .map(|beta| JsonValue::from(beta.clone()))
                    .collect(),
            ),
        );
    }

    if *is_oauth {
        let mut blocks: Vec<JsonValue> = Vec::new();
        let mut identity = JsonObject::new();
        identity.insert("type", JsonValue::from("text"));
        identity.insert("text", JsonValue::from(OAUTH_SYSTEM_PROMPT));
        if let Some(marker) = &cache_control {
            identity.insert("cache_control", marker.clone());
        }
        blocks.push(JsonValue::Object(identity));
        if !initial_system_text.is_empty() {
            let mut block = JsonObject::new();
            block.insert("type", JsonValue::from("text"));
            block.insert(
                "text",
                JsonValue::from(sanitize_surrogates(&initial_system_text)),
            );
            if let Some(marker) = &cache_control {
                block.insert("cache_control", marker.clone());
            }
            blocks.push(JsonValue::Object(block));
        }
        params.insert("system", JsonValue::Array(blocks));
    } else if !initial_system_text.is_empty() {
        let mut block = JsonObject::new();
        block.insert("type", JsonValue::from("text"));
        block.insert(
            "text",
            JsonValue::from(sanitize_surrogates(&initial_system_text)),
        );
        if let Some(marker) = &cache_control {
            block.insert("cache_control", marker.clone());
        }
        params.insert("system", JsonValue::Array(vec![JsonValue::Object(block)]));
    }

    // Temperature is incompatible with extended thinking and unsupported on the newest models.
    if let Some(temperature) = options.and_then(|options| options.temperature)
        && options.and_then(|options| options.thinking_enabled) != Some(true)
        && compat_flag(model, "supportsMidConvoEffort") != Some(true)
        && compat.supports_temperature
    {
        params.insert("temperature", JsonValue::from(temperature));
    }

    let mut preferred_strict = converted.has_preferred_strict_tools;
    if native_tool_changes {
        let definitions = convert_tools(&initial_tools, &tool_flags)?;
        if any_preferred_strict_tool(&definitions, &initial_tools) {
            preferred_strict = true;
        }
        let mut declarations = definitions;
        // A deferred placeholder from the first request keeps Anthropic's hidden scaffolding in the
        // cached prefix, so the first tool change does not invalidate the cache.
        declarations.push(object([
            ("name", JsonValue::from("__pi_deferred_placeholder__")),
            (
                "description",
                JsonValue::from("Reserved placeholder. Never available. Never call this."),
            ),
            ("input_schema", empty_object_schema()),
            ("defer_loading", JsonValue::Bool(true)),
        ]));
        params.insert("tools", JsonValue::Array(declarations));
    } else {
        let tools = crate::transform_messages::current_tools(&context.messages);
        if !tools.is_empty() {
            let definitions = convert_tools(&tools, &tool_flags)?;
            if any_preferred_strict_tool(&definitions, &tools) {
                preferred_strict = true;
            }
            params.insert("tools", JsonValue::Array(definitions));
        }
    }

    if thinking_disabled {
        let mut thinking = JsonObject::new();
        thinking.insert("type", JsonValue::from("disabled"));
        params.insert("thinking", JsonValue::Object(thinking));
    } else if effort_messages {
        // Managed effort models think adaptively, so a prefix mismatch drops the block instead of
        // surfacing as a persistent 400.
        let mut block_binding = JsonObject::new();
        block_binding.insert("prefix_mismatch_behavior", JsonValue::from("drop_block"));
        let mut thinking = JsonObject::new();
        thinking.insert("type", JsonValue::from("adaptive"));
        thinking.insert(
            "display",
            JsonValue::from(thinking_display_name(
                options.and_then(|options| options.thinking_display),
            )),
        );
        thinking.insert("block_binding", JsonValue::Object(block_binding));
        params.insert("thinking", JsonValue::Object(thinking));
        // The top-level effort is part of the cached prompt, so it stays fixed at the lowest level;
        // organizations can cap effort and reject a request naming a higher one.
        let mut output_config = JsonObject::new();
        output_config.insert("effort", JsonValue::from("low"));
        params.insert("output_config", JsonValue::Object(output_config));
    } else if model.reasoning && options.and_then(|options| options.thinking_enabled) == Some(true)
    {
        let display = thinking_display_name(options.and_then(|options| options.thinking_display));
        if compat_flag(model, "forceAdaptiveThinking") == Some(true) {
            let mut thinking = JsonObject::new();
            thinking.insert("type", JsonValue::from("adaptive"));
            thinking.insert("display", JsonValue::from(display));
            params.insert("thinking", JsonValue::Object(thinking));
            if let Some(effort) = options.and_then(|options| options.effort) {
                let mut output_config = JsonObject::new();
                output_config.insert("effort", JsonValue::from(effort_name(effort)));
                params.insert("output_config", JsonValue::Object(output_config));
            }
        } else {
            let mut thinking = JsonObject::new();
            thinking.insert("type", JsonValue::from("enabled"));
            let budget = options
                .and_then(|options| options.thinking_budget_tokens)
                .map(JsNumber::get)
                .filter(|budget| *budget != 0.0)
                .unwrap_or(1024.0);
            thinking.insert("budget_tokens", JsonValue::from(budget));
            thinking.insert("display", JsonValue::from(display));
            params.insert("thinking", JsonValue::Object(thinking));
        }
    }

    if let Some(user_id) = options
        .and_then(|options| options.metadata.as_ref())
        .and_then(|metadata| metadata.get("user_id"))
        .and_then(JsonValue::as_str)
    {
        let mut metadata = JsonObject::new();
        metadata.insert("user_id", JsonValue::from(user_id.to_string()));
        params.insert("metadata", JsonValue::Object(metadata));
    }

    if let Some(choice) = options.and_then(|options| options.tool_choice.as_ref()) {
        params.insert("tool_choice", tool_choice_json(choice));
    }

    let fallbacks: Vec<JsonValue> = fallback_models(model)
        .filter_map(|entry| {
            entry.get("model").and_then(JsonValue::as_str).map(|name| {
                let mut fallback = JsonObject::new();
                fallback.insert("model", JsonValue::from(name.to_string()));
                JsonValue::Object(fallback)
            })
        })
        .collect();
    if !fallbacks.is_empty() {
        params.insert("fallbacks", JsonValue::Array(fallbacks));
    }

    Ok(BuiltParams {
        params,
        messages: messages_json,
        has_preferred_strict_tools: preferred_strict,
        provider_thinking_level: effort_messages.then_some(active_effort),
    })
}

/// The empty object schema the deferred placeholder declares.
fn empty_object_schema() -> JsonValue {
    let mut schema = JsonObject::new();
    schema.insert("type", JsonValue::from("object"));
    schema.insert("properties", JsonValue::Object(JsonObject::new()));
    schema.insert("required", JsonValue::Array(Vec::new()));
    JsonValue::Object(schema)
}

/// `AnthropicThinkingDisplay`'s wire name, defaulting to `summarized`.
fn thinking_display_name(display: Option<AnthropicThinkingDisplay>) -> &'static str {
    match display {
        Some(AnthropicThinkingDisplay::Omitted) => "omitted",
        _ => "summarized",
    }
}

/// `mapToolChoice`: a preset is `{ type }`, a named tool passes through.
fn tool_choice_json(choice: &AnthropicToolChoice) -> JsonValue {
    match choice {
        AnthropicToolChoice::Preset(preset) => {
            let mut object = JsonObject::new();
            object.insert(
                "type",
                JsonValue::from(match preset {
                    AnthropicToolChoicePreset::Auto => "auto",
                    AnthropicToolChoicePreset::Any => "any",
                    AnthropicToolChoicePreset::None => "none",
                }),
            );
            JsonValue::Object(object)
        }
        AnthropicToolChoice::Tool(named) => {
            let mut object = JsonObject::new();
            object.insert("type", JsonValue::from("tool"));
            object.insert("name", JsonValue::from(named.name.clone()));
            JsonValue::Object(object)
        }
    }
}

/// `<baseUrl>/v1/messages?beta=true`, joined the way the SDK's `buildURL` joins it.
#[must_use]
pub fn messages_url(base_url: &str) -> String {
    let path = "/v1/messages?beta=true";
    if base_url.ends_with('/') {
        format!("{base_url}{}", &path[1..])
    } else {
        format!("{base_url}{path}")
    }
}

/// `getIdentityHeaders(model, identity)`, as the pair list [`merge_header_records`] takes.
fn identity_pairs(
    model: &Model,
    options: Option<&AnthropicOptions>,
    runtime: Option<&Runtime>,
) -> Vec<(String, Option<String>)> {
    get_identity_headers(
        &target_of(model.provider.as_str(), &model.base_url),
        options.and_then(|options| options.identity.as_ref()),
        runtime,
    )
    .iter()
    .map(|(name, value)| (name.to_string(), Some(value.clone())))
    .collect()
}

/// `mergeHeaders`: a plain `Object.assign` over header records, where `null` overwrites a name.
fn merge_header_records(
    sources: &[Vec<(String, Option<String>)>],
) -> Vec<(String, Option<String>)> {
    let mut merged: Vec<(String, Option<String>)> = Vec::new();
    for source in sources {
        for (name, value) in source {
            match merged
                .iter_mut()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
            {
                Some(entry) => {
                    entry.0 = name.clone();
                    entry.1 = value.clone();
                }
                None => merged.push((name.clone(), value.clone())),
            }
        }
    }
    merged
}

/// An override map as the pair vector [`merge_header_records`] takes.
fn override_pairs(headers: Option<&OrderedMap<Option<String>>>) -> Vec<(String, Option<String>)> {
    headers
        .map(|headers| {
            headers
                .iter()
                .map(|(name, value)| (name.to_string(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// The record a model's own headers make, where every value is present.
fn record_pairs(headers: Option<&OrderedMap<String>>) -> Vec<(String, Option<String>)> {
    headers
        .map(|headers| {
            headers
                .iter()
                .map(|(name, value)| (name.to_string(), Some(value.clone())))
                .collect()
        })
        .unwrap_or_default()
}

/// `hasHeader`: whether a record names `target` with a non-blank value.
fn has_header(headers: Option<&OrderedMap<Option<String>>>, target: &str) -> bool {
    headers.is_some_and(|headers| {
        headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case(target)
                && value
                    .as_ref()
                    .is_some_and(|value| !js::trim(value).is_empty())
        })
    })
}

/// `hasRequestAuth`: a key, or a header that carries auth.
fn has_request_auth(api_key: Option<&str>, headers: Option<&OrderedMap<Option<String>>>) -> bool {
    api_key.is_some()
        || has_header(headers, "authorization")
        || has_header(headers, "x-api-key")
        || has_header(headers, "cf-aig-authorization")
}

/// `assertRequestAuth`.
fn assert_request_auth(
    provider: &str,
    api_key: Option<&str>,
    headers: Option<&OrderedMap<Option<String>>>,
) -> Result<(), String> {
    if has_request_auth(api_key, headers) {
        Ok(())
    } else {
        Err(format!("No API key for provider: {provider}"))
    }
}

/// `getAnthropicFederation`: whether the workload-identity path would apply.
///
/// The exchange itself is not ported (see the module's deviations); this reports that it would, so
/// the request fails with a message naming the unsupported path instead of a fabricated header set.
fn federation_requested(model: &Model, options: Option<&AnthropicOptions>) -> bool {
    if model.provider.as_str() != "anthropic"
        || has_request_auth(
            options.and_then(|options| options.api_key.as_deref()),
            options.and_then(|options| options.headers.as_ref()),
        )
    {
        return false;
    }
    let env = options.and_then(|options| options.env.as_ref());
    let read = |name: &str| crate::dpi_messages::provider_env_value(name, env);
    read("ANTHROPIC_FEDERATION_RULE_ID").is_some()
        && read("ANTHROPIC_ORGANIZATION_ID").is_some()
        && read("ANTHROPIC_IDENTITY_TOKEN_FILE").is_some()
}

/// `isOAuthToken`: a Claude Code OAuth access token.
#[must_use]
pub fn is_oauth_token(api_key: &str) -> bool {
    api_key.contains("sk-ant-oat")
}

/// The `x-stainless-*` headers the SDK adds, from the caller's [`Runtime`].
fn stainless_headers(runtime: Option<&Runtime>) -> Vec<(&'static str, String)> {
    let platform = runtime.map(|runtime| normalize_platform(&runtime.platform));
    let arch = runtime.map(|runtime| normalize_arch(&runtime.arch));
    let runtime_name = runtime
        .and_then(|runtime| runtime.runtime.as_ref())
        .map(|(name, _)| name.clone());
    let runtime_version = runtime
        .and_then(|runtime| runtime.runtime.as_ref())
        .map(|(_, version)| version.clone());
    vec![
        ("X-Stainless-Lang", "js".to_string()),
        (
            "X-Stainless-Package-Version",
            ANTHROPIC_SDK_VERSION.to_string(),
        ),
        (
            "X-Stainless-OS",
            platform.unwrap_or_else(|| "Unknown".to_string()),
        ),
        (
            "X-Stainless-Arch",
            arch.unwrap_or_else(|| "unknown".to_string()),
        ),
        (
            "X-Stainless-Runtime",
            runtime_name.unwrap_or_else(|| "unknown".to_string()),
        ),
        (
            "X-Stainless-Runtime-Version",
            runtime_version.unwrap_or_else(|| "unknown".to_string()),
        ),
    ]
}

/// `normalizePlatform`: `process.platform` as the SDK's header carries it.
fn normalize_platform(platform: &str) -> String {
    let lowered = platform.to_lowercase();
    if lowered.contains("ios") {
        return "iOS".to_string();
    }
    match lowered.as_str() {
        "android" => "Android".to_string(),
        "darwin" => "MacOS".to_string(),
        "win32" => "Windows".to_string(),
        "freebsd" => "FreeBSD".to_string(),
        "openbsd" => "OpenBSD".to_string(),
        "linux" => "Linux".to_string(),
        "" => "Unknown".to_string(),
        other => format!("Other:{other}"),
    }
}

/// `normalizeArch`: `process.arch` as the SDK's header carries it.
fn normalize_arch(arch: &str) -> String {
    match arch {
        "x32" => "x32".to_string(),
        "x86_64" | "x64" => "x64".to_string(),
        "arm" => "arm".to_string(),
        "aarch64" | "arm64" => "arm64".to_string(),
        "" => "unknown".to_string(),
        other => format!("other:{other}"),
    }
}

/// `inferCopilotInitiator`: `agent` unless the last message is the user's.
fn copilot_initiator(messages: &[Message]) -> &'static str {
    match messages.last() {
        Some(Message::User(_)) | None => "user",
        Some(_) => "agent",
    }
}

/// `hasCopilotVisionInput`: whether any user or tool-result message carries an image.
fn copilot_has_vision_input(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::User(user) => match &user.content {
            UserContent::Blocks(blocks) => blocks
                .iter()
                .any(|block| matches!(block, UserContentBlock::Image(_))),
            UserContent::Text(_) => false,
        },
        Message::ToolResult(result) => result
            .content
            .iter()
            .any(|block| matches!(block, UserContentBlock::Image(_))),
        _ => false,
    })
}

/// A built request, plus the parts of the build a caller or the stream needs.
pub struct PreparedRequest {
    /// The request as the SDK would send it.
    pub request: HttpRequest,
    /// The parameter object with `betas`, before the `thread` member and before the SDK removes
    /// `betas`.
    pub params: JsonObject,
    /// The converted message list, which the thread hash reads.
    pub messages: Vec<JsonValue>,
    /// Whether a `strict: "prefer"` tool was sent strict, so a rejection can be downgraded.
    pub has_preferred_strict_tools: bool,
    /// The effort recorded on the reply, which the turn copies onto its message.
    pub provider_thinking_level: Option<String>,
}

/// What `build_params` plus the payload hook and the transcript resolution produce.
struct BuiltRequest {
    params: JsonObject,
    messages: Vec<JsonValue>,
    has_preferred_strict_tools: bool,
    provider_thinking_level: Option<AnthropicEffort>,
    normalized: TranscriptContext,
}

/// `buildParams` behind the auth check and the payload hook, shared by the send loop and
/// [`build_request`].
fn build_all(
    model: &Model,
    context: &Context,
    options: Option<&AnthropicOptions>,
    hooks: &RequestHooks,
    disable_preferred_strict_tools: bool,
) -> Result<BuiltRequest, String> {
    let api_key = options.and_then(|options| options.api_key.clone());
    if federation_requested(model, options) {
        return Err(format!(
            "Anthropic workload identity federation is not supported by this port (provider: {})",
            model.provider.as_str()
        ));
    }
    assert_request_auth(
        model.provider.as_str(),
        api_key.as_deref(),
        options.and_then(|options| options.headers.as_ref()),
    )?;
    let is_oauth = api_key.as_deref().is_some_and(is_oauth_token);
    let compat = get_compat(model);
    let normalized = dpi_ai_core::transcript::resolve_transcript(
        &TranscriptContext::normalize(context.clone()),
        Some(compat.supports_mid_convo_system_messages),
    );
    let cache_retention = resolve_cache_retention(
        options.and_then(|options| options.cache_retention),
        options.and_then(|options| options.env.as_ref()),
    );
    let cache_session_id = if cache_retention == CacheRetention::None {
        None
    } else {
        options.and_then(|options| options.session_id.clone())
    };
    let message_threads = compat.supports_message_threads
        && cache_session_id.is_some()
        && options.and_then(|options| options.disable_continuation) != Some(true);
    let built = build_params(&BuildInput {
        model,
        context: &normalized,
        is_oauth,
        options,
        disable_preferred_strict_tools,
        message_threads,
    })?;
    let mut params = built.params;
    if let Some(inspect) = &hooks.on_payload
        && let Some(replacement) = inspect(&params)
    {
        params = replacement;
        params.insert("stream", JsonValue::Bool(true));
    }
    Ok(BuiltRequest {
        params,
        messages: built.messages,
        has_preferred_strict_tools: built.has_preferred_strict_tools,
        provider_thinking_level: built.provider_thinking_level,
        normalized,
    })
}

/// The session whose requests may carry a `thread`, when threads apply.
fn thread_session_of(model: &Model, options: Option<&AnthropicOptions>) -> Option<String> {
    let compat = get_compat(model);
    if !compat.supports_message_threads {
        return None;
    }
    let cache_retention = resolve_cache_retention(
        options.and_then(|options| options.cache_retention),
        options.and_then(|options| options.env.as_ref()),
    );
    if cache_retention == CacheRetention::None {
        return None;
    }
    options.and_then(|options| options.session_id.clone())
}

/// `assemble_request`: the headers the SDK merges around the adapter's record, and the body.
fn assemble_request(
    model: &Model,
    normalized: &TranscriptContext,
    options: Option<&AnthropicOptions>,
    params: &JsonObject,
    runtime: Option<&Runtime>,
    hooks: &RequestHooks,
) -> HttpRequest {
    let api_key = options.and_then(|options| options.api_key.clone());
    let is_oauth = api_key.as_deref().is_some_and(is_oauth_token);
    let is_copilot = model.provider.as_str() == "github-copilot";
    let compat = get_compat(model);
    let cache_retention = resolve_cache_retention(
        options.and_then(|options| options.cache_retention),
        options.and_then(|options| options.env.as_ref()),
    );
    let cache_session_id = if cache_retention == CacheRetention::None {
        None
    } else {
        options.and_then(|options| options.session_id.as_deref())
    };
    let overrides = options.and_then(|options| options.headers.as_ref());

    let mut headers = Headers::new();
    if is_copilot {
        let mut dynamic: Vec<(String, Option<String>)> = vec![
            (
                "X-Initiator".to_string(),
                Some(copilot_initiator(&normalized.messages).to_string()),
            ),
            (
                "Openai-Intent".to_string(),
                Some("conversation-edits".to_string()),
            ),
        ];
        if copilot_has_vision_input(&normalized.messages) {
            dynamic.push((
                "Copilot-Vision-Request".to_string(),
                Some("true".to_string()),
            ));
        }
        let merged = merge_header_records(&[
            identity_pairs(model, options, runtime),
            vec![
                ("accept".to_string(), Some("application/json".to_string())),
                (
                    "anthropic-dangerous-direct-browser-access".to_string(),
                    Some("true".to_string()),
                ),
            ],
            record_pairs(model.headers.as_ref()),
            dynamic,
            override_pairs(overrides),
        ]);
        apply_record(&mut headers, &merged);
    } else if is_oauth {
        let merged = merge_header_records(&[
            vec![
                ("accept".to_string(), Some("application/json".to_string())),
                (
                    "anthropic-dangerous-direct-browser-access".to_string(),
                    Some("true".to_string()),
                ),
                (
                    "user-agent".to_string(),
                    Some(format!("claude-cli/{CLAUDE_CODE_VERSION}")),
                ),
                ("x-app".to_string(), Some("cli".to_string())),
            ],
            record_pairs(model.headers.as_ref()),
            override_pairs(overrides),
        ]);
        apply_record(&mut headers, &merged);
    } else {
        let mut sources: Vec<Vec<(String, Option<String>)>> = vec![
            identity_pairs(model, options, runtime),
            vec![
                ("accept".to_string(), Some("application/json".to_string())),
                (
                    "anthropic-dangerous-direct-browser-access".to_string(),
                    Some("true".to_string()),
                ),
            ],
        ];
        let mut affinity: Vec<(String, Option<String>)> = Vec::new();
        if let Some(session_id) = cache_session_id
            && compat.send_session_affinity_headers
        {
            affinity.push((
                if compat.session_affinity_openrouter {
                    "x-session-id".to_string()
                } else {
                    "x-session-affinity".to_string()
                },
                Some(session_id.to_string()),
            ));
        }
        sources.push(affinity);
        sources.push(record_pairs(model.headers.as_ref()));
        sources.push(override_pairs(overrides));
        let merged = merge_header_records(&sources);
        apply_record(&mut headers, &merged);
    }

    // The SDK's own defaults come before the adapter's record in its merge order, so an adapter
    // header of the same name wins, and the body headers win over both.
    let timeout_ms = options
        .and_then(|options| options.timeout_ms)
        .map(JsNumber::get)
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    let mut merged = Headers::new();
    merged.set("Accept", "application/json");
    merged.set(
        "User-Agent",
        &format!("Anthropic/JS {ANTHROPIC_SDK_VERSION}"),
    );
    merged.set("X-Stainless-Retry-Count", "0");
    #[allow(clippy::cast_possible_truncation)]
    let seconds = (timeout_ms / 1000.0).trunc() as i64;
    merged.set("X-Stainless-Timeout", &seconds.to_string());
    for (name, value) in stainless_headers(runtime) {
        merged.set(name, &value);
    }
    merged.set("anthropic-dangerous-direct-browser-access", "true");
    merged.set("anthropic-version", ANTHROPIC_VERSION);
    // `authHeaders`: an API key sends `x-api-key`, a bearer token sends `authorization`.
    match api_key.as_deref() {
        Some(key) if is_copilot || is_oauth => {
            merged.set("Authorization", &format!("Bearer {key}"));
        }
        Some(key) => {
            merged.set("X-Api-Key", key);
        }
        None => {}
    }
    for (name, value) in headers.iter_insertion() {
        merged.set(name, value);
    }
    // A `null` override deletes the name from the merged set, the SDK's own defaults included.
    for (name, value) in &override_pairs(overrides) {
        if value.is_none() {
            merged.delete(name);
        }
    }
    merged.set("Content-Type", "application/json");
    if let Some(JsonValue::Array(betas)) = params.get("betas") {
        let joined = betas
            .iter()
            .filter_map(JsonValue::as_str)
            .collect::<Vec<&str>>()
            .join(",");
        merged.set("anthropic-beta", &joined);
    }
    // `betas` is destructured out of the body by the SDK.
    let mut body = params.clone();
    body.remove("betas");

    let mut request = HttpRequest::post(
        messages_url(&model.base_url),
        merged.to_record(),
        JsonValue::Object(body).to_json_text(),
    );
    request.cancel = hooks.cancel.clone();
    request.timeout = options
        .and_then(|options| options.timeout_ms)
        .map(|timeout| std::time::Duration::from_secs_f64(timeout.get() / 1000.0));
    request
}

/// The request the adapter builds, before it is sent.
///
/// The send loop needs the pieces separately, because a thread request re-assembles the body, so
/// this is the convenience wrapper for a caller that only wants the request.
pub fn build_request(
    model: &Model,
    context: &Context,
    options: Option<&AnthropicOptions>,
    runtime: Option<&Runtime>,
    hooks: &RequestHooks,
    disable_preferred_strict_tools: bool,
) -> Result<PreparedRequest, String> {
    let built = build_all(
        model,
        context,
        options,
        hooks,
        disable_preferred_strict_tools,
    )?;
    let request = assemble_request(
        model,
        &built.normalized,
        options,
        &built.params,
        runtime,
        hooks,
    );
    Ok(PreparedRequest {
        request,
        params: built.params,
        messages: built.messages,
        has_preferred_strict_tools: built.has_preferred_strict_tools,
        provider_thinking_level: built
            .provider_thinking_level
            .map(|level| effort_name(level).to_string()),
    })
}

/// Applies a merged record to a `Headers`: `Some` sets, `None` deletes.
fn apply_record(headers: &mut Headers, record: &[(String, Option<String>)]) {
    for (name, value) in record {
        match value {
            Some(value) => headers.set(name, value),
            None => headers.delete(name),
        }
    }
}

/// The SDK's status message, `APIError.makeMessage`.
///
/// Three shapes: `<status> <message>` when the parsed body has one, `<status> <body>` when it parses
/// without one, and `<status> status code (no body)` when it does not parse or is empty.
fn sdk_status_message(status: u16, body: &str) -> String {
    let trimmed = js::trim(body);
    if trimmed.is_empty() {
        return format!("{status} status code (no body)");
    }
    match JsonValue::parse(trimmed) {
        Ok(parsed) if js_truthy(&parsed) => match parsed.get("message") {
            Some(message) if js_truthy(message) => {
                let text = match message {
                    JsonValue::String(text) => text.clone(),
                    other => other.to_json_text(),
                };
                format!("{status} {text}")
            }
            _ => format!("{status} {}", parsed.to_json_text()),
        },
        _ => format!("{status} {trimmed}"),
    }
}

/// JavaScript truthiness, for the two places the SDK's message depends on it.
fn js_truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(value) => *value,
        JsonValue::Number(number) => {
            let number = number.get();
            number != 0.0 && !number.is_nan()
        }
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// What went wrong, in the shape the adapter reports it.
enum StreamFailure {
    /// A non-2xx response: the status and the body the SDK would have folded into its message.
    Status {
        /// The HTTP status.
        status: u16,
        /// The body text, already read.
        body: String,
    },
    /// Anything else: no key, a transport failure, an unusable stream.
    Message(String),
}

impl StreamFailure {
    fn message(&self) -> String {
        match self {
            Self::Status { status, body } => sdk_status_message(*status, body),
            Self::Message(message) => message.clone(),
        }
    }

    /// The parsed body, when the failure was a status with a JSON body.
    fn body_json(&self) -> Option<JsonValue> {
        match self {
            Self::Status { body, .. } => JsonValue::parse(js::trim(body)).ok(),
            Self::Message(_) => None,
        }
    }

    fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Message(_) => None,
        }
    }

    /// The `type` of the parsed body, e.g. `"invalid_request_error"`.
    fn body_type(&self) -> Option<String> {
        self.body_json()
            .as_ref()
            .and_then(|body| body.get("type"))
            .and_then(JsonValue::as_str)
            .map(str::to_string)
    }
}

/// `isStrictToolLimitErrorMessage`: the messages Anthropic sends when a strict schema or tool count
/// exceeds what its compiler accepts.
#[must_use]
pub fn is_strict_tool_limit_message(message: &str) -> bool {
    message.contains("The compiled grammar is too large")
        || message.contains("Too many strict tools (")
        || message.contains("Schemas contains too many parameters with union types (")
}

fn pending_message(model: &Model, timestamp: JsNumber) -> AssistantMessage {
    AssistantMessage::pending(
        Api::from(API),
        ProviderId::from(model.provider.as_str().to_string()),
        model.id.clone(),
        timestamp,
    )
}

/// The `error` event: the turn's own message, with the stop reason and message a failure sets.
fn failure_event(
    failure: &StreamFailure,
    request: &AnthropicRequest,
    mut message: AssistantMessage,
) -> AssistantMessageEvent {
    let aborted = request
        .hooks
        .cancel
        .as_ref()
        .is_some_and(dpi_ai_core::CancelToken::is_cancelled);
    message.stop_reason = if aborted {
        StopReason::Aborted
    } else {
        StopReason::Error
    };
    message.error_message = Some(if aborted {
        "Request was aborted".to_string()
    } else {
        failure.message()
    });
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

/// `mapStopReason`: Anthropic's stop reasons collapsed onto dpi's four, and refusals to errors.
///
/// An unknown value throws, which the turn's catch reports; guessing `stop` would silently accept a
/// truncated answer.
fn map_stop_reason(
    reason: &str,
    stop_details: Option<&JsonObject>,
) -> Result<(StopReason, Option<String>), StreamFailure> {
    Ok(match reason {
        "end_turn" | "pause_turn" | "stop_sequence" => (StopReason::Stop, None),
        "max_tokens" => (StopReason::Length, None),
        "tool_use" => (StopReason::ToolUse, None),
        "refusal" => (
            StopReason::Error,
            Some(
                stop_details
                    .and_then(|details| details.get("explanation"))
                    .and_then(JsonValue::as_str)
                    .filter(|explanation| !explanation.is_empty())
                    .map_or_else(
                        || "The model refused to complete the request".to_string(),
                        str::to_string,
                    ),
            ),
        ),
        "sensitive" => (
            StopReason::Error,
            Some("Provider stopped with: sensitive".to_string()),
        ),
        other => {
            return Err(StreamFailure::Message(format!(
                "Unhandled stop reason: {other}"
            )));
        }
    })
}

/// `appendAssistantMessageDiagnostic`.
fn append_diagnostic(output: &mut AssistantMessage, diagnostic: AssistantMessageDiagnostic) {
    output
        .diagnostics
        .get_or_insert_with(Vec::new)
        .push(diagnostic);
}

/// The thread request for this session, if one applies.
#[derive(Clone, Debug)]
struct PreparedThread {
    /// The session the state belongs to.
    session_id: String,
    /// The body to send, including its `thread` member.
    body: JsonObject,
}

/// `prepareThreadRequest`: continue the session's thread when nothing earlier changed, else create.
fn prepare_thread_request(
    model: &Model,
    session_id: &str,
    params: &JsonObject,
    messages: &[JsonValue],
    sessions: &SessionState,
) -> Option<PreparedThread> {
    let state = sessions.with(|state| state.thread(session_id).cloned());
    let Some(state) = state else {
        return Some(create_thread_request(session_id, params));
    };
    let ThreadState::Entry(entry) = state else {
        // The endpoint rejected threads for this session; requests send no `thread`.
        return None;
    };
    if messages.len() > entry.prefix_count
        && hash_thread_prefix(model, params, &messages[..entry.prefix_count]) == entry.prefix_hash
    {
        // Each reply can be continued once; forgetting it also keeps a concurrent request from trying.
        sessions.with(|state| state.threads.remove(session_id));
        let mut body = params.clone();
        body.remove("system");
        body.remove("tools");
        let rest = messages[entry.prefix_count..].to_vec();
        body.insert("messages", JsonValue::Array(rest));
        let mut thread = JsonObject::new();
        thread.insert("type", JsonValue::from("continue"));
        thread.insert(
            "previous_message_id",
            JsonValue::from(entry.reply_id.clone()),
        );
        body.insert("thread", JsonValue::Object(thread));
        return Some(PreparedThread {
            session_id: session_id.to_string(),
            body,
        });
    }
    Some(create_thread_request(session_id, params))
}

/// `createThreadRequest`: the full request plus `thread: { type: "create" }`.
fn create_thread_request(session_id: &str, params: &JsonObject) -> PreparedThread {
    let mut thread = JsonObject::new();
    thread.insert("type", JsonValue::from("create"));
    let mut body = params.clone();
    body.insert("thread", JsonValue::Object(thread));
    PreparedThread {
        session_id: session_id.to_string(),
        body,
    }
}

/// `hashThreadPrefix`: a hash of the fixed settings and the messages a `continue` builds on.
///
/// Messages are normalised first: a cache marker does not change what a message means and moves
/// between requests, and the newest user message's string content is sent as one text block when it
/// carries that marker, so `"hi"` and `[{ "type": "text", "text": "hi" }]` must hash alike.
fn hash_thread_prefix(model: &Model, params: &JsonObject, messages: &[JsonValue]) -> String {
    let member = |key: &str| params.get(key).cloned().unwrap_or(JsonValue::Null);
    let settings = JsonValue::Array(vec![
        JsonValue::from(model.provider.as_str()),
        JsonValue::from(model.base_url.clone()),
        member("model"),
        member("system"),
        member("tools"),
        member("thinking"),
        member("output_config"),
        member("tool_choice"),
        member("betas"),
        member("fallbacks"),
    ])
    .to_json_text();
    let conversation = JsonValue::Array(messages.to_vec())
        .normalised_for_thread_hash()
        .to_json_text();
    crate::constrained_sampling::short_hash(&format!("{settings}{conversation}"))
}

/// The thread hash's message normalisation, applied as `JSON.stringify`'s replacer applies it.
trait NormaliseForThreadHash {
    fn normalised_for_thread_hash(self) -> JsonValue;
}

impl NormaliseForThreadHash for JsonValue {
    fn normalised_for_thread_hash(self) -> JsonValue {
        match self {
            JsonValue::Array(items) => JsonValue::Array(
                items
                    .into_iter()
                    .map(NormaliseForThreadHash::normalised_for_thread_hash)
                    .collect(),
            ),
            JsonValue::Object(fields) => {
                let mut normalised = JsonObject::new();
                for (key, value) in fields.iter() {
                    if key == "cache_control" {
                        continue;
                    }
                    if key == "content"
                        && let JsonValue::String(text) = value
                    {
                        normalised.insert(
                            "content",
                            JsonValue::Array(vec![object([
                                ("type", JsonValue::from("text")),
                                ("text", JsonValue::from(text.clone())),
                            ])]),
                        );
                        continue;
                    }
                    normalised.insert(key, value.clone().normalised_for_thread_hash());
                }
                JsonValue::Object(normalised)
            }
            other => other,
        }
    }
}

/// The `error_code` Anthropic puts in `error.details` of a thread rejection.
fn thread_error_code(failure: &StreamFailure) -> Option<String> {
    failure
        .body_json()
        .as_ref()
        .and_then(|body| body.get("error"))
        .and_then(|error| error.get("details"))
        .and_then(|details| details.get("error_code"))
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

/// The request a thread reply is recorded against: what was sent, and how the reply converts.
struct ThreadReply<'a> {
    /// The request's parameter object, whose settings the hash covers.
    params: &'a JsonObject,
    /// The messages the request sent.
    messages: &'a [JsonValue],
    /// The reply.
    output: &'a AssistantMessage,
    /// Whether the request authenticated with an OAuth token.
    is_oauth: bool,
    /// Whether an empty thinking signature may be replayed as a thinking block.
    allow_empty_signature: bool,
}

/// `recordThreadReply`: where the session's next request can continue.
fn record_thread_reply(
    model: &Model,
    thread: &PreparedThread,
    request: &ThreadReply<'_>,
    sessions: &SessionState,
) {
    // A fallback model's reply is set only when one answered, and the server does not store those,
    // so they cannot be continued.
    let Some(reply_id) = request.output.response_id.clone() else {
        return;
    };
    if request.output.response_model.is_some() {
        return;
    }
    let reply: Vec<Message> = vec![Message::Assistant(request.output.clone())];
    let transformed = crate::transform_messages::transform_messages(
        &reply,
        model,
        Some(&mut |id, _model, _source| normalize_tool_call_id(id)),
        Clock::from_fns(|| 0.0, || 0.0),
    );
    let converted = convert_messages(
        &transformed,
        &ConvertInput {
            is_oauth: request.is_oauth,
            cache_control: None,
            allow_empty_signature: request.allow_empty_signature,
            managed_provider: None,
            tool_flags: None,
        },
    );
    let Ok(converted) = converted else {
        return;
    };
    let mut prefix: Vec<JsonValue> = request.messages.to_vec();
    prefix.extend(
        converted
            .messages
            .into_iter()
            .filter(|message| message.get("role").and_then(JsonValue::as_str) == Some("assistant"))
            .map(JsonValue::Object),
    );
    let prefix_hash = hash_thread_prefix(model, request.params, &prefix);
    sessions.with(|state| {
        state.set_thread(
            &thread.session_id,
            ThreadState::Entry(ThreadEntry {
                prefix_count: prefix.len(),
                prefix_hash,
                reply_id,
            }),
        );
    });
}

/// The retry policy the adapter asks for.
fn retry_options(options: Option<&AnthropicOptions>, hooks: &RequestHooks) -> ProviderRetryOptions {
    ProviderRetryOptions {
        max_retries: options
            .and_then(|options| options.max_retries)
            .map_or(0, |retries| {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let retries = retries.get().max(0.0) as u32;
                retries
            }),
        max_retry_delay_ms: options
            .and_then(|options| options.max_retry_delay_ms)
            .map(JsNumber::get),
        cancel: hooks.cancel.clone(),
        no_retry_statuses: Vec::new(),
    }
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

/// `send(body)`: one request through the retry policy, with the body already assembled.
async fn send_params(
    model: &Model,
    normalized: &TranscriptContext,
    options: Option<&AnthropicOptions>,
    request: &AnthropicRequest,
    params: &JsonObject,
) -> Result<HttpResponse, HttpError> {
    let http_request = assemble_request(
        model,
        normalized,
        options,
        params,
        request.runtime.as_ref(),
        &request.hooks,
    );
    let policy = retry_options(options, &request.hooks);
    let client = request.http.clone();
    let attempt = http_request.clone();
    retry_provider_request(
        move || {
            let client = client.clone();
            let attempt = attempt.clone();
            async move {
                let response = client.send(attempt).await?;
                // The SDK rejects a non-2xx by reading the body, so the retry policy sees a status
                // error and the body is already consumed when the failure is reported.
                if !response.is_ok() {
                    let status = response.status;
                    let status_text = response.status_text.clone();
                    let headers = response.headers.clone();
                    let body = read_body_text(response).await;
                    return Err(HttpError::Status {
                        status,
                        status_text,
                        headers,
                        body,
                    });
                }
                Ok(response)
            }
        },
        &policy,
        &TokioSleeper,
        Jitter::Random,
        |_| {},
    )
    .await
}

/// Turns a transport failure into the shape the adapter reports, observing a failed response first.
fn send_failure(error: HttpError, request: &AnthropicRequest) -> StreamFailure {
    if let Some(observe) = &request.hooks.on_response
        && let Some(status) = error.status()
    {
        // The SDK's own `onResponse` never fires for a rejected status, so the adapter passes the
        // failed response to the caller here.
        observe(&ProviderResponse {
            status: JsNumber::from(i64::from(status)),
            headers: error.headers().map(Headers::to_record).unwrap_or_default(),
            extra: Extra::new(),
        });
    }
    match error {
        HttpError::Status { status, body, .. } => StreamFailure::Status { status, body },
        HttpError::Aborted => StreamFailure::Message("Request was aborted".to_string()),
        HttpError::Transport(message) => {
            StreamFailure::Message(format!("Connection error.: {message}"))
        }
    }
}

/// `sendThreadRequest`: a thread rejection is resent once, as a new thread or without `thread`.
///
/// Only a rejection about the thread is resent; a prompt-too-long or strict-tool error would fail
/// the same way again.
async fn send_thread_request(
    model: &Model,
    normalized: &TranscriptContext,
    options: Option<&AnthropicOptions>,
    request: &AnthropicRequest,
    thread: &PreparedThread,
    params: &JsonObject,
    output: &mut AssistantMessage,
) -> Result<(HttpResponse, Option<PreparedThread>), StreamFailure> {
    match send_params(model, normalized, options, request, &thread.body).await {
        Ok(response) => Ok((response, Some(thread.clone()))),
        Err(error) => {
            let aborted = request
                .hooks
                .cancel
                .as_ref()
                .is_some_and(dpi_ai_core::CancelToken::is_cancelled);
            let failure = send_failure(error, request);
            if aborted || failure.status().is_none() {
                return Err(failure);
            }
            let code = thread_error_code(&failure);
            let start_new_thread = code
                .as_deref()
                .is_some_and(|code| NEW_THREAD_ERRORS.contains(&code));
            // The endpoint cannot use threads: it rejects this request's `thread`, or does not know
            // the field at all and answers 400 without a code.
            let message = failure.message();
            let threads_unsupported = code.as_deref() == Some("thread_unsupported_request")
                || (code.is_none() && failure.status() == Some(400) && message.contains("thread"));
            if !start_new_thread && !threads_unsupported {
                return Err(failure);
            }
            // Recorded before the resend, so a failed resend keeps it.
            append_diagnostic(
                output,
                AssistantMessageDiagnostic {
                    kind: "anthropic_thread_fallback".to_string(),
                    timestamp: request.clock.now(),
                    error: Some(DiagnosticErrorInfo {
                        name: None,
                        message,
                        stack: None,
                        code: None,
                        extra: Extra::new(),
                    }),
                    details: Some({
                        let mut details = JsonObject::new();
                        details.insert(
                            "reason",
                            JsonValue::from(code.unwrap_or_else(|| {
                                failure
                                    .status()
                                    .map_or_else(String::new, |status| status.to_string())
                            })),
                        );
                        details
                    }),
                    extra: Extra::new(),
                },
            );
            if start_new_thread {
                let created = create_thread_request(&thread.session_id, params);
                let response = send_params(model, normalized, options, request, &created.body)
                    .await
                    .map_err(|error| send_failure(error, request))?;
                return Ok((response, Some(created)));
            }
            // With the threads beta, a request without `thread` is an ordinary request.
            let response = send_params(model, normalized, options, request, params)
                .await
                .map_err(|error| send_failure(error, request))?;
            request
                .sessions
                .with(|state| state.set_thread(&thread.session_id, ThreadState::Off));
            Ok((response, None))
        }
    }
}

/// The thread rejection codes a new thread fixes: expired, raced, or a fixed setting changed.
const NEW_THREAD_ERRORS: [&str; 4] = [
    "thread_not_found",
    "thread_already_continued",
    "thread_continue_in_flight",
    "thread_fingerprint_mismatch",
];

/// The `anthropic-beta` values a request of this session carries, whether or not it sends `thread`.
const ANTHROPIC_MESSAGE_EVENTS: [&str; 6] = [
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
];

/// The live state of one response: the message being built and the open content blocks.
struct StreamState {
    /// The model, for pricing a usage record and for the fallback price.
    model: Model,
    /// The message as it stands, which every event's `partial` is a copy of.
    output: AssistantMessage,
    /// The open block per wire index: where it landed in `content`, and its argument stream.
    open_blocks: HashMap<i64, OpenBlock>,
    /// The model the usage is priced with, which a fallback reply replaces.
    usage_model: Model,
    /// `input_transformations` from the last event that carried some.
    input_transformations: Option<Vec<JsonValue>>,
    /// The tools as the request declared them, for mapping an OAuth tool name back.
    current_tools: Vec<Tool>,
    /// Whether the request authenticated with an OAuth token.
    is_oauth: bool,
    /// Whether an empty thinking signature may be replayed as a thinking block.
    allow_empty_signature: bool,
    /// Whether a `message_start` arrived.
    saw_start: bool,
    /// Whether a `message_stop` arrived.
    saw_end: bool,
}

/// One open content block.
#[derive(Debug)]
struct OpenBlock {
    /// Its index in `content`.
    content_index: usize,
    /// The argument stream of an open tool call.
    arguments: Option<dpi_ai_core::streaming_json::ToolCallArgumentsStream>,
}

impl StreamState {
    fn new(model: &Model, timestamp: JsNumber, context: &TranscriptContext) -> Self {
        Self {
            model: model.clone(),
            output: pending_message(model, timestamp),
            open_blocks: HashMap::new(),
            usage_model: model.clone(),
            input_transformations: None,
            current_tools: crate::transform_messages::current_tools(&context.messages),
            is_oauth: false,
            allow_empty_signature: false,
            saw_start: false,
            saw_end: false,
        }
    }

    /// Handles one parsed event.
    fn handle_event(
        &mut self,
        event: &JsonObject,
        sender: &StreamSender,
    ) -> Result<(), StreamFailure> {
        let kind = event.get("type").and_then(JsonValue::as_str).unwrap_or("");
        match kind {
            "message_start" => self.message_start(event),
            "content_block_start" => self.content_block_start(event, sender)?,
            "content_block_delta" => self.content_block_delta(event, sender),
            "content_block_stop" => self.content_block_stop(event, sender),
            "message_delta" => self.message_delta(event)?,
            // `message_stop` carries nothing; it only marks the stream as complete.
            "message_stop" => self.saw_end = true,
            _ => {}
        }
        Ok(())
    }

    /// `message_start`: the response id, the reported model and the opening usage.
    fn message_start(&mut self, event: &JsonObject) {
        self.saw_start = true;
        let Some(message) = event.get("message").and_then(JsonValue::as_object) else {
            return;
        };
        if let Some(id) = message.get("id").and_then(JsonValue::as_str) {
            self.output.response_id = Some(id.to_string());
        }
        if let Some(JsonValue::Array(transformations)) = message.get("input_transformations") {
            self.input_transformations = Some(transformations.clone());
        }
        let response_model = message
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        if let Some(response_model) = &response_model
            && response_model != &self.model.id
        {
            self.output.response_model = Some(response_model.clone());
        }
        let fallback_cost = match &response_model {
            Some(response_model) if response_model != &self.model.id => {
                fallback_cost(&self.model, response_model)
            }
            _ => None,
        };
        self.usage_model = match fallback_cost {
            Some(cost) => {
                let mut model = self.model.clone();
                model.id = response_model.unwrap_or_else(|| self.model.id.clone());
                model.cost = cost;
                model
            }
            None => self.model.clone(),
        };
        let usage = message.get("usage").and_then(JsonValue::as_object);
        let number = |key: &str| {
            usage
                .and_then(|usage| usage.get(key))
                .and_then(JsonValue::as_number)
                .map_or(0.0, JsNumber::get)
        };
        self.output.usage.input = JsNumber::new(number("input_tokens"));
        self.output.usage.output = JsNumber::new(number("output_tokens"));
        self.output.usage.cache_read = JsNumber::new(number("cache_read_input_tokens"));
        self.output.usage.cache_write = JsNumber::new(number("cache_creation_input_tokens"));
        self.output.usage.cache_write1h = Some(JsNumber::new(
            usage
                .and_then(|usage| usage.get("cache_creation"))
                .and_then(JsonValue::as_object)
                .and_then(|cache_creation| cache_creation.get("ephemeral_1h_input_tokens"))
                .and_then(JsonValue::as_number)
                .map_or(0.0, JsNumber::get),
        ));
        // Anthropic does not report a total, so it is computed from the components.
        self.output.usage.total_tokens = JsNumber::new(
            self.output.usage.input.get()
                + self.output.usage.output.get()
                + self.output.usage.cache_read.get()
                + self.output.usage.cache_write.get(),
        );
        self.output.usage.cost = calculate_cost(&self.usage_model, &mut self.output.usage);
    }

    /// `content_block_start`: open a text, thinking, redacted-thinking or tool-call block.
    fn content_block_start(
        &mut self,
        event: &JsonObject,
        sender: &StreamSender,
    ) -> Result<(), StreamFailure> {
        let Some(index) = event.get("index").and_then(JsonValue::as_number) else {
            return Ok(());
        };
        let index = index.get();
        let Some(block) = event.get("content_block").and_then(JsonValue::as_object) else {
            return Ok(());
        };
        let kind = block.get("type").and_then(JsonValue::as_str).unwrap_or("");
        match kind {
            "fallback" => {
                // A fallback can only switch models before output; mid-output it would corrupt the
                // message the caller already saw.
                if !self.output.content.is_empty() {
                    return Err(StreamFailure::Message(
                        "Anthropic performed an unsupported mid-output model fallback".to_string(),
                    ));
                }
            }
            "text" => {
                let text = block
                    .get("text")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                self.output
                    .content
                    .push(AssistantContent::Text(TextContent {
                        kind: TextKind::Text,
                        text,
                        text_signature: None,
                        extra: Extra::new(),
                    }));
                let content_index = self.output.content.len() - 1;
                #[allow(clippy::cast_possible_truncation)]
                self.open_blocks.insert(
                    index as i64,
                    OpenBlock {
                        content_index,
                        arguments: None,
                    },
                );
                sender.push(AssistantMessageEvent::TextStart {
                    content_index: JsNumber::from(content_index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            "thinking" => {
                let thinking = block
                    .get("thinking")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                let signature = block
                    .get("signature")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                self.output
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent {
                        kind: ThinkingKind::Thinking,
                        thinking,
                        thinking_signature: Some(signature),
                        redacted: None,
                        extra: Extra::new(),
                    }));
                let content_index = self.output.content.len() - 1;
                #[allow(clippy::cast_possible_truncation)]
                self.open_blocks.insert(
                    index as i64,
                    OpenBlock {
                        content_index,
                        arguments: None,
                    },
                );
                sender.push(AssistantMessageEvent::ThinkingStart {
                    content_index: JsNumber::from(content_index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            "redacted_thinking" => {
                let data = block
                    .get("data")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                self.output
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent {
                        kind: ThinkingKind::Thinking,
                        thinking: "[Reasoning redacted]".to_string(),
                        thinking_signature: Some(data),
                        redacted: Some(true),
                        extra: Extra::new(),
                    }));
                let content_index = self.output.content.len() - 1;
                #[allow(clippy::cast_possible_truncation)]
                self.open_blocks.insert(
                    index as i64,
                    OpenBlock {
                        content_index,
                        arguments: None,
                    },
                );
                sender.push(AssistantMessageEvent::ThinkingStart {
                    content_index: JsNumber::from(content_index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            "tool_use" => {
                let id = block
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = if self.is_oauth {
                    from_claude_code_name(&name, &self.current_tools)
                } else {
                    name
                };
                let arguments = block
                    .get("input")
                    .and_then(JsonValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                self.output
                    .content
                    .push(AssistantContent::ToolCall(ToolCall {
                        kind: ToolCallKind::ToolCall,
                        id,
                        name,
                        arguments,
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                        extra: Extra::new(),
                    }));
                let content_index = self.output.content.len() - 1;
                #[allow(clippy::cast_possible_truncation)]
                self.open_blocks.insert(
                    index as i64,
                    OpenBlock {
                        content_index,
                        arguments: Some(dpi_ai_core::streaming_json::ToolCallArgumentsStream::new()),
                    },
                );
                sender.push(AssistantMessageEvent::ToolCallStart {
                    content_index: JsNumber::from(content_index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// `content_block_delta`: append to the block the wire index opened.
    fn content_block_delta(&mut self, event: &JsonObject, sender: &StreamSender) {
        let Some(index) = event.get("index").and_then(JsonValue::as_number) else {
            return;
        };
        let index = index.get();
        #[allow(clippy::cast_possible_truncation)]
        let wire_index = index as i64;
        let Some(delta) = event.get("delta").and_then(JsonValue::as_object) else {
            return;
        };
        let kind = delta.get("type").and_then(JsonValue::as_str).unwrap_or("");
        let Some(open) = self.open_blocks.get_mut(&wire_index) else {
            return;
        };
        let content_index = open.content_index;
        let mut event_to_push: Option<AssistantMessageEvent> = None;
        match kind {
            "text_delta" => {
                let text = delta.get("text").and_then(JsonValue::as_str).unwrap_or("");
                if let Some(AssistantContent::Text(block)) =
                    self.output.content.get_mut(content_index)
                {
                    block.text.push_str(text);
                    event_to_push = Some(AssistantMessageEvent::TextDelta {
                        content_index: JsNumber::from(content_index),
                        delta: text.to_string(),
                        partial: self.output.clone(),
                        extra: Extra::new(),
                    });
                }
            }
            "thinking_delta" => {
                let text = delta
                    .get("thinking")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                if let Some(AssistantContent::Thinking(block)) =
                    self.output.content.get_mut(content_index)
                {
                    block.thinking.push_str(text);
                    event_to_push = Some(AssistantMessageEvent::ThinkingDelta {
                        content_index: JsNumber::from(content_index),
                        delta: text.to_string(),
                        partial: self.output.clone(),
                        extra: Extra::new(),
                    });
                }
            }
            "input_json_delta" => {
                let text = delta
                    .get("partial_json")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                if let Some(AssistantContent::ToolCall(block)) =
                    self.output.content.get_mut(content_index)
                    && let Some(stream) = open.arguments.as_mut()
                {
                    block.arguments = stream.append(text);
                    event_to_push = Some(AssistantMessageEvent::ToolCallDelta {
                        content_index: JsNumber::from(content_index),
                        delta: text.to_string(),
                        partial: self.output.clone(),
                        extra: Extra::new(),
                    });
                }
            }
            "signature_delta" => {
                let signature = delta
                    .get("signature")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                if let Some(AssistantContent::Thinking(block)) =
                    self.output.content.get_mut(content_index)
                {
                    let signature_text = block.thinking_signature.get_or_insert_with(String::new);
                    signature_text.push_str(signature);
                }
            }
            _ => {}
        }
        if let Some(event) = event_to_push {
            sender.push(event);
        }
    }

    /// `content_block_stop`: close the block and emit its end event.
    fn content_block_stop(&mut self, event: &JsonObject, sender: &StreamSender) {
        let Some(index) = event.get("index").and_then(JsonValue::as_number) else {
            return;
        };
        let index = index.get();
        #[allow(clippy::cast_possible_truncation)]
        let open = self.open_blocks.remove(&(index as i64));
        let Some(open) = open else {
            return;
        };
        let content_index = open.content_index;
        match self.output.content.get(content_index) {
            Some(AssistantContent::Text(block)) => {
                sender.push(AssistantMessageEvent::TextEnd {
                    content_index: JsNumber::from(content_index),
                    content: block.text.clone(),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            Some(AssistantContent::Thinking(block)) => {
                sender.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: JsNumber::from(content_index),
                    content: block.thinking.clone(),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            Some(AssistantContent::ToolCall(_)) => {
                if let Some(stream) = open.arguments {
                    let finished = stream.finish();
                    if let Some(AssistantContent::ToolCall(block)) =
                        self.output.content.get_mut(content_index)
                    {
                        block.arguments = finished.arguments;
                        block.arguments_error = finished.arguments_error;
                    }
                }
                if let Some(AssistantContent::ToolCall(block)) =
                    self.output.content.get(content_index)
                {
                    sender.push(AssistantMessageEvent::ToolCallEnd {
                        content_index: JsNumber::from(content_index),
                        tool_call: block.clone(),
                        partial: self.output.clone(),
                        extra: Extra::new(),
                    });
                }
            }
            None => {}
        }
    }

    /// `message_delta`: the stop reason and the closing usage.
    fn message_delta(&mut self, event: &JsonObject) -> Result<(), StreamFailure> {
        if let Some(JsonValue::Array(transformations)) = event.get("input_transformations") {
            self.input_transformations = Some(transformations.clone());
        }
        let delta = event.get("delta").and_then(JsonValue::as_object);
        if let Some(reason) = delta
            .and_then(|delta| delta.get("stop_reason"))
            .and_then(JsonValue::as_str)
        {
            self.output.raw_stop_reason = Some(reason.to_string());
            let details = delta
                .and_then(|delta| delta.get("stop_details"))
                .and_then(JsonValue::as_object);
            let (stop_reason, error_message) = map_stop_reason(reason, details)?;
            self.output.stop_reason = stop_reason;
            if let Some(message) = error_message {
                self.output.error_message = Some(message);
            }
        }
        // Only the fields present are updated: a proxy may omit `input_tokens` in the delta, and the
        // opening count is still the right one.
        if let Some(usage) = event.get("usage").and_then(JsonValue::as_object) {
            let number = |key: &str| {
                usage
                    .get(key)
                    .and_then(JsonValue::as_number)
                    .map(JsNumber::get)
            };
            if let Some(input) = number("input_tokens") {
                self.output.usage.input = JsNumber::new(input);
            }
            if let Some(output) = number("output_tokens") {
                self.output.usage.output = JsNumber::new(output);
            }
            if let Some(cache_read) = number("cache_read_input_tokens") {
                self.output.usage.cache_read = JsNumber::new(cache_read);
            }
            if let Some(cache_write) = number("cache_creation_input_tokens") {
                self.output.usage.cache_write = JsNumber::new(cache_write);
            }
            if let Some(cache_write1h) = usage
                .get("cache_creation")
                .and_then(JsonValue::as_object)
                .and_then(|cache_creation| cache_creation.get("ephemeral_1h_input_tokens"))
                .and_then(JsonValue::as_number)
            {
                self.output.usage.cache_write1h = Some(cache_write1h);
            }
            if let Some(thinking) = usage
                .get("output_tokens_details")
                .and_then(JsonValue::as_object)
                .and_then(|details| details.get("thinking_tokens"))
                .and_then(JsonValue::as_number)
            {
                self.output.usage.reasoning = Some(thinking);
            }
        }
        // Anthropic does not report a total, so it is computed from the components.
        self.output.usage.total_tokens = JsNumber::new(
            self.output.usage.input.get()
                + self.output.usage.output.get()
                + self.output.usage.cache_read.get()
                + self.output.usage.cache_write.get(),
        );
        self.output.usage.cost = calculate_cost(&self.usage_model, &mut self.output.usage);
        if is_open_router_model(&self.model)
            && let Some(usage) = event.get("usage").and_then(JsonValue::as_object)
        {
            // OpenRouter adds billing fields to streamed usage at runtime, although its schema and
            // the Anthropic SDK do not type them.
            crate::openai_completions::apply_open_router_reported_cost(
                &mut self.output.usage,
                usage,
            );
        }
        Ok(())
    }
}

/// `isOpenRouterModel`: whether the model is routed through OpenRouter.
fn is_open_router_model(model: &Model) -> bool {
    model.provider.as_str() == "openrouter" || model.base_url.contains("openrouter.ai")
}

/// The `cost` of a fallback model the response names, when the compat list has one.
fn fallback_cost(model: &Model, response_model: &str) -> Option<dpi_ai_core::ModelCost> {
    let provider = model.provider.as_str();
    for fallback in fallback_models(model) {
        let matches = fallback.get("provider").and_then(JsonValue::as_str) == Some(provider)
            && fallback.get("model").and_then(JsonValue::as_str) == Some(response_model);
        if !matches {
            continue;
        }
        let cost = fallback.get("cost")?;
        return serde_json::from_str::<dpi_ai_core::ModelCost>(&cost.to_json_text()).ok();
    }
    None
}

async fn execute(
    model: &Model,
    context: &Context,
    options: Option<&AnthropicOptions>,
    request: &AnthropicRequest,
    sender: &StreamSender,
    state: &mut StreamState,
) -> Result<(), StreamFailure> {
    let compat = get_compat(model);
    state.is_oauth = options
        .and_then(|options| options.api_key.as_deref())
        .is_some_and(is_oauth_token);
    state.allow_empty_signature = compat.allow_empty_signature;
    let thread_session = thread_session_of(model, options);
    let mut disable_preferred_strict_tools = options
        .and_then(|options| options.session_id.as_deref())
        .is_some_and(|session_id| {
            request
                .sessions
                .with(|state| state.exceeds_strict_tool_limits(session_id))
        });

    let (params, sent_messages, response, thread) = loop {
        if request
            .hooks
            .cancel
            .as_ref()
            .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
        {
            return Err(StreamFailure::Message("Request was aborted".to_string()));
        }
        let built = build_all(
            model,
            context,
            options,
            &request.hooks,
            disable_preferred_strict_tools,
        )
        .map_err(StreamFailure::Message)?;
        if let Some(level) = built.provider_thinking_level {
            state.output.provider_thinking_level = Some(effort_name(level).to_string());
        }
        let params = built.params.clone();
        let prepared = match thread_session.as_deref() {
            Some(session_id)
                if options.and_then(|options| options.disable_continuation) != Some(true) =>
            {
                prepare_thread_request(
                    model,
                    session_id,
                    &params,
                    &built.messages,
                    &request.sessions,
                )
            }
            _ => None,
        };
        let sent = match &prepared {
            Some(prepared) => {
                send_thread_request(
                    model,
                    &built.normalized,
                    options,
                    request,
                    prepared,
                    &params,
                    &mut state.output,
                )
                .await
            }
            None => send_params(model, &built.normalized, options, request, &params)
                .await
                .map(|response| (response, None))
                .map_err(|error| send_failure(error, request)),
        };
        match sent {
            Ok((sent, sent_thread)) => {
                break (params, built.messages, sent, sent_thread);
            }
            Err(failure) => {
                // Only a rejected request is downgraded, never one that already started streaming.
                let aborted = request
                    .hooks
                    .cancel
                    .as_ref()
                    .is_some_and(dpi_ai_core::CancelToken::is_cancelled);
                let downgradable = !aborted
                    && !disable_preferred_strict_tools
                    && built.has_preferred_strict_tools
                    && failure.status() == Some(400)
                    && failure.body_type().as_deref() == Some("invalid_request_error")
                    && is_strict_tool_limit_message(&failure.message());
                if !downgradable {
                    return Err(failure);
                }
                disable_preferred_strict_tools = true;
                if let Some(session_id) = options.and_then(|options| options.session_id.as_deref())
                {
                    request
                        .sessions
                        .with(|state| state.mark_strict_tool_limits(session_id));
                }
                append_diagnostic(
                    &mut state.output,
                    AssistantMessageDiagnostic {
                        kind: "anthropic_strict_tools_fallback".to_string(),
                        timestamp: request.clock.now(),
                        error: Some(DiagnosticErrorInfo {
                            name: None,
                            message: failure.message(),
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

    if let Some(observe) = &request.hooks.on_response {
        observe(&ProviderResponse {
            status: JsNumber::from(i64::from(response.status)),
            headers: response.headers.to_record(),
            extra: Extra::new(),
        });
    }
    sender.push(AssistantMessageEvent::Start {
        partial: state.output.clone(),
        extra: Extra::new(),
    });

    let mut body: BodyStream = response.body;
    let mut decoder = SseDecoder::new();
    loop {
        let chunk = match body.recv().await {
            None => break,
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => return Err(StreamFailure::Message(error.message())),
        };
        if request
            .hooks
            .cancel
            .as_ref()
            .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
        {
            return Err(StreamFailure::Message("Request was aborted".to_string()));
        }
        for event in decoder.push(&chunk) {
            read_event(&request.hooks, state, sender, event)?;
        }
    }
    for event in decoder.end() {
        read_event(&request.hooks, state, sender, event)?;
    }
    if state.saw_start && !state.saw_end {
        return Err(StreamFailure::Message(
            "Anthropic stream ended before message_stop".to_string(),
        ));
    }

    if request
        .hooks
        .cancel
        .as_ref()
        .is_some_and(dpi_ai_core::CancelToken::is_cancelled)
    {
        return Err(StreamFailure::Message("Request was aborted".to_string()));
    }
    if state.output.stop_reason == StopReason::Pending {
        return Err(StreamFailure::Message(
            "Anthropic stream ended without a stop reason".to_string(),
        ));
    }
    if state.output.stop_reason == StopReason::Aborted
        || state.output.stop_reason == StopReason::Error
    {
        return Err(StreamFailure::Message(
            state
                .output
                .error_message
                .clone()
                .unwrap_or_else(|| "An unknown error occurred".to_string()),
        ));
    }
    if let Some(thread) = &thread {
        record_thread_reply(
            model,
            thread,
            &ThreadReply {
                params: &params,
                messages: &sent_messages,
                output: &state.output,
                is_oauth: state.is_oauth,
                allow_empty_signature: state.allow_empty_signature,
            },
            &request.sessions,
        );
    }
    if let Some(transformations) = &state.input_transformations
        && !transformations.is_empty()
    {
        let mut details = JsonObject::new();
        details.insert(
            "transformations",
            JsonValue::Array(
                transformations
                    .iter()
                    .map(|transformation| {
                        let mut entry = JsonObject::new();
                        for key in ["type", "path", "reason"] {
                            if let Some(value) = transformation.get(key)
                                && !value.is_null()
                            {
                                entry.insert(key, value.clone());
                            }
                        }
                        JsonValue::Object(entry)
                    })
                    .collect(),
            ),
        );
        append_diagnostic(
            &mut state.output,
            AssistantMessageDiagnostic {
                kind: "anthropic_input_transformations".to_string(),
                timestamp: request.clock.now(),
                error: None,
                details: Some(details),
                extra: Extra::new(),
            },
        );
    }

    sender.push(AssistantMessageEvent::Done {
        reason: DoneReason::from_stop_reason(state.output.stop_reason)
            .expect("a done reason for a non-error stop"),
        message: state.output.clone(),
        extra: Extra::new(),
    });
    Ok(())
}

/// Reads one raw SSE frame.
///
/// A frame the adapter does not handle is skipped, an `event: error` frame's raw data is the
/// failure, and a frame whose data does not parse is reported with the frame in the message.
fn read_event(
    hooks: &RequestHooks,
    state: &mut StreamState,
    sender: &StreamSender,
    frame: crate::sse::ServerSentEvent,
) -> Result<(), StreamFailure> {
    if frame.event.as_deref() == Some("error") {
        return Err(StreamFailure::Message(frame.data));
    }
    // The gate is the SSE `event:` name, not the `type` inside the data: an unknown name is skipped
    // even when its payload looks like a known event.
    let Some(name) = frame.event.clone() else {
        return Ok(());
    };
    if !ANTHROPIC_MESSAGE_EVENTS.contains(&name.as_str()) {
        return Ok(());
    }
    let parsed = dpi_ai_core::json_parse::parse_json_with_repair(&frame.data).map_err(|error| {
        let detail = match error {
            dpi_ai_core::Error::Json(message) => message,
            other => other.to_string(),
        };
        StreamFailure::Message(format!(
            "Could not parse Anthropic SSE event {name}: {detail}; data={}; raw={}",
            frame.data,
            frame.raw.join("\\n"),
        ))
    })?;
    if let JsonValue::Object(event) = &parsed {
        if let Some(observe) = &hooks.on_provider_stream_event {
            observe(event);
        }
        state.handle_event(event, sender)?;
    }
    Ok(())
}
