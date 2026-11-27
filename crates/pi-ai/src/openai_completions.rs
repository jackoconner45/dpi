// The OpenAI chat-completions adapter: `api/openai-completions.ts`.
//
// The original talks to the API through the official `openai` SDK, so the wire form has two layers:
// the adapter's own parameter object (built by `buildParams`) and the SDK's request construction
// (URL join, header merge, SSE framing). Both are observable, so both are reproduced here.
//
// ## The request
//
// ```text
// POST <baseUrl>/chat/completions
// accept: application/json
// authorization: Bearer ***            (absent when the caller supplied only header auth)
// content-type: application/json
// user-agent: <identity>
// x-stainless-arch|lang|os|package-version|retry-count|runtime|runtime-version
// [x-stainless-timeout: <timeoutMs / 1000, truncated>]
// <attribution headers>
// <model.headers, then copilot headers, then session affinity, then options.headers>
//
// {"model":…,"messages":[…],"stream":true,[prompt_cache_key],[prompt_cache_retention],
//  [stream_options],[store],[max_completion_tokens],"temperature":…,[tools],[tool_choice],
//  [priority],[thinking fields],[thinking_token_budget],[provider],[providerOptions],<sampling>}
// ```
//
// Four details are easy to lose:
//
//   * **The URL is a plain concatenation, not a resolution.** The SDK does
//     `new URL(baseURL + (baseURL.endsWith("/") && path.startsWith("/") ? path.slice(1) : path))`, so
//     `https://x/v1` and `https://x/v1/` both yield `https://x/v1/chat/completions` while
//     `https://x/v1//` yields `https://x/v1//chat/completions`.
//   * **The header set is a `Headers`, so it is sorted by lowercased name.** The SDK builds its own
//     defaults first, then the adapter's `defaultHeaders`, then its body headers, so an adapter
//     header never loses to `accept` and always loses to `content-type`.
//   * **The body's member order is the parameter object's declaration order**, with the thinking
//     fields occupying one slot before the generic `reasoning_effort`, and the sampling parameters
//     appended last. `serde_json`'s map sorts, so the body is assembled member by member.
//   * **`messages` is not a plain remap.** Assistant content is a *string* (an array of text parts is
//     non-standard and makes some models mirror the block structure), thinking becomes a
//     `reasoning_content`/`reasoning`/`reasoning_text` field or a `reasoning_details` array, and a
//     tool result's images are re-sent in a following user message.
//
// ## Where this port deliberately differs
//
//   * **The SDK's retry log and `x-stainless-retry-count` are constant.** The original's retry loop
//     issues a fresh SDK request per attempt, so the header stays `0`; the port sends the same
//     constant. Retries themselves go through [`crate::retry`], the same policy.
//   * **`options.fetch` is [`HttpClient`].** See `crate::http`.
//   * **`AbortSignal` is [`pi_ai_core::CancelToken`].** It is honoured before the request and between
//     body chunks, which covers the abort paths the original's `signal.aborted` checks take.
//   * **The stainless platform headers read a [`Runtime`].** The SDK reads `process.platform`,
//     `process.arch` and `process.version`; `docs/PLAN.md` forbids a library from reading those, so
//     the caller supplies the same [`Runtime`] the `User-Agent` already needs. The SDK's own package
//     version is [`OPENAI_SDK_VERSION`], a constant, because that is what the pinned dependency is.
//
// ## `partial` in a streaming event
//
// The original pushes one mutable `output` object into every event and its consumer copies on
// dequeue, so a recorded `partial` carries state the turn wrote after the push. The port pushes owned
// values, so its `partial` is the state at push time. `openai_completions_oracle` names the cases
// whose recording is affected in `PARTIAL_ALIASING_CASES`, exactly as `mistral_oracle` does.

use std::collections::HashMap;

use pi_ai_core::content::{
    AssistantContent, TextKind, ThinkingKind, ToolCall, ToolCallKind, UserContentBlock,
};
use pi_ai_core::json::{JsonObject, JsonValue, OrderedMap};
use pi_ai_core::message::{Message, UserContent};
use pi_ai_core::model::{Model, ModelInputModality, ModelThinkingLevel};
use pi_ai_core::provider_options::{
    CompletionsReasoningEffort, CompletionsToolChoice, CompletionsToolChoicePreset,
};
use pi_ai_core::stream::{AssistantMessageEventStream, ErrorReason, StreamTiming};
use pi_ai_core::tool::Tool;
use pi_ai_core::{
    Api, AssistantMessage, AssistantMessageEvent, CacheRetention, Context, DoneReason, Extra,
    JsNumber, OpenAICompletionsOptions, ProviderId, ProviderResponse, RequestHooks, Runtime,
    StopReason, StreamSender, TextContent, ThinkingContent, TranscriptContext, Usage, UsageCost,
};

use crate::clock::Clock;
use crate::constrained_sampling::{StrictDecision, json_schema_tool_parameters, strict_mode_error};
use crate::headers::Headers;
use crate::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use crate::identity::{get_identity_headers, target_of};
use crate::js;
use crate::models::{calculate_cost, clamp_thinking_level};
use crate::retry::{Jitter, ProviderRetryOptions, TokioSleeper, retry_provider_request};
use crate::sse::SseDecoder;

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "openai-completions";

/// The pinned `openai` SDK version, which its `x-stainless-package-version` header reports.
pub const OPENAI_SDK_VERSION: &str = "7.59.0";

/// `OPENAI_PROMPT_CACHE_KEY_MAX_LENGTH`: OpenAI rejects a longer key.
const PROMPT_CACHE_KEY_MAX_LENGTH: usize = 64;

/// Everything one request needs besides the model, the context and the options.
#[derive(Clone)]
pub struct OpenAICompletionsRequest {
    /// The client to send through.
    pub http: std::sync::Arc<dyn HttpClient>,
    /// The clock for the message timestamp.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description: the `User-Agent` and the SDK's platform headers both read it.
    pub runtime: Option<Runtime>,
}

impl std::fmt::Debug for OpenAICompletionsRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenAICompletionsRequest")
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
    options: Option<&OpenAICompletionsOptions>,
    request: &OpenAICompletionsRequest,
) -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    let producer = sender.clone();
    let task_model = model.clone();
    let task_context = context.clone();
    let task_options = options.cloned();
    let task_request = request.clone();
    let body = async move {
        // The original builds one `output` before the request and pushes it into the error event
        // too, so a failure carries whatever the turn had accumulated. The state is therefore
        // created here, not inside `execute`.
        let mut state = StreamState::new(
            &task_model,
            task_request.clock.now(),
            grammar_input_properties(&task_model, &task_context),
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
            if !state.finished {
                state.apply_streamed_reasoning_details();
                producer.push(failure_event(&failure, &task_request, state.output));
            }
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

/// `streamSimple`: the neutral options mapped onto the completions fields.
///
/// The only decisions are the clamped reasoning level (an `off` level sends no `reasoning_effort`) and
/// the token budget, which reaches the body through the model's `thinkingTokenBudgetField` or a
/// `chat_template_kwargs` variable.
#[must_use]
pub fn simple_options(
    model: &Model,
    options: &pi_ai_core::SimpleStreamOptions,
    api_key: Option<String>,
    estimated_input_tokens: f64,
) -> OpenAICompletionsOptions {
    let base =
        crate::models::build_base_options(model, estimated_input_tokens, Some(options), api_key);
    let clamped = options
        .reasoning
        .map(|level| clamp_thinking_level(model, crate::models::as_model_thinking_level(level)));
    let reasoning_effort = clamped
        .filter(|level| *level != ModelThinkingLevel::Off)
        .map(|level| match level {
            ModelThinkingLevel::Off => CompletionsReasoningEffort::Minimal,
            ModelThinkingLevel::Minimal => CompletionsReasoningEffort::Minimal,
            ModelThinkingLevel::Low => CompletionsReasoningEffort::Low,
            ModelThinkingLevel::Medium => CompletionsReasoningEffort::Medium,
            ModelThinkingLevel::High => CompletionsReasoningEffort::High,
            ModelThinkingLevel::Xhigh => CompletionsReasoningEffort::Xhigh,
            ModelThinkingLevel::Max => CompletionsReasoningEffort::Max,
        });
    OpenAICompletionsOptions {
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
            pi_ai_core::ToolChoice::None => {
                CompletionsToolChoice::Preset(CompletionsToolChoicePreset::None)
            }
            pi_ai_core::ToolChoice::Auto => {
                CompletionsToolChoice::Preset(CompletionsToolChoicePreset::Auto)
            }
        }),
        reasoning_effort,
        thinking_budgets: options.thinking_budgets.clone(),
        extra: Extra::new(),
    }
}

/// `getClientApiKey`: the caller's key, `"unused"` when a header carries auth, else the failure.
///
/// `hasHeader` ignores an empty value, so a blank `authorization` does not count as auth.
fn client_api_key(
    provider: &str,
    api_key: Option<&str>,
    headers: Option<&OrderedMap<Option<String>>>,
) -> Result<String, String> {
    if let Some(api_key) = api_key {
        return Ok(api_key.to_string());
    }
    let has = |target: &str| {
        headers.is_some_and(|headers| {
            headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case(target)
                    && value
                        .as_ref()
                        .is_some_and(|value| !js::trim(value).is_empty())
            })
        })
    };
    if has("authorization") || has("cf-aig-authorization") {
        return Ok("unused".to_string());
    }
    Err(format!("No API key for provider: {provider}"))
}

/// The grammar input property per declared tool, from the caller's transcript.
fn grammar_input_properties(model: &Model, context: &Context) -> HashMap<String, String> {
    let compat = get_compat(model);
    let normalized = pi_ai_core::transcript::resolve_transcript(
        &TranscriptContext::normalize(context.clone()),
        Some(compat.supports_mid_convo_system_messages),
    );
    crate::constrained_sampling::create_grammar_tool_input_properties(
        &pi_ai_core::transcript::get_declared_tools(&normalized.messages),
        compat.supports_open_ai_grammar_tools,
    )
}

/// The compat settings a request path reads, `getCompat`'s resolved form.
#[derive(Clone, Debug)]
pub struct Compat {
    /// Whether the `store` field is sent.
    pub supports_store: bool,
    /// Whether a reasoning model's instruction messages use the `developer` role.
    pub supports_developer_role: bool,
    /// Whether `reasoning_effort` is understood.
    pub supports_reasoning_effort: bool,
    /// Whether `stream_options.include_usage` is sent.
    pub supports_usage_in_streaming: bool,
    /// Whether streamed chunks carry `finish_reason`.
    pub supports_finish_reason: bool,
    /// Which field carries the output cap.
    pub max_tokens_field: MaxTokensField,
    /// Whether a tool result carries `name`.
    pub requires_tool_result_name: bool,
    /// Whether a user message after tool results needs an assistant message in between.
    pub requires_assistant_after_tool_result: bool,
    /// Whether an assistant message's empty content is `""` rather than `null`.
    pub requires_non_null_assistant_content: bool,
    /// Whether a request without tools still sends `tools: []` when the transcript has tool history.
    pub requires_tools_with_tool_history: bool,
    /// Whether thinking blocks become text blocks.
    pub requires_thinking_as_text: bool,
    /// Whether every replayed assistant message carries an empty `reasoning_content`.
    pub requires_reasoning_content_on_assistant_messages: bool,
    /// How reasoning is expressed in the body.
    pub thinking_format: ThinkingFormat,
    /// OpenRouter provider routing.
    pub open_router_routing: Option<JsonObject>,
    /// Vercel AI Gateway provider routing.
    pub vercel_gateway_routing: Option<JsonObject>,
    /// `chat_template_kwargs` variable map.
    pub chat_template_kwargs: Option<JsonObject>,
    /// `chat_template_args` variable map.
    pub chat_template_args: Option<JsonObject>,
    /// Whether a tool declaration is streamed as a tool (`zai`).
    pub zai_tool_stream: bool,
    /// Whether a top-level thinking budget field is supported.
    pub supports_thinking_token_budget: bool,
    /// The field a thinking budget is sent in.
    pub thinking_token_budget_field: Option<String>,
    /// Whether strict JSON-schema tools are supported.
    pub supports_strict_mode: bool,
    /// Whether grammar-constrained tools are supported.
    pub supports_open_ai_grammar_tools: bool,
    /// Whether a system message may appear after the conversation started.
    pub supports_mid_convo_system_messages: bool,
    /// Whether a tool may be added after the conversation started.
    pub supports_mid_convo_tool_additions: bool,
    /// Whether `cache_control` markers are sent, and in which format.
    pub cache_control_format: Option<CacheControlFormat>,
    /// Whether the session id becomes an affinity header.
    pub send_session_affinity_headers: bool,
    /// The affinity header layout.
    pub session_affinity_format: SessionAffinityFormat,
    /// Whether the 24h prompt-cache tier exists.
    pub supports_long_cache_retention: bool,
    /// How `prompt_cache_key` is decided.
    pub prompt_cache_key_mode: PromptCacheKeyMode,
    /// An explicit vLLM `priority` value.
    pub vllm_priority: Option<JsNumber>,
}

/// `maxTokensField`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxTokensField {
    /// `max_completion_tokens`, the OpenAI field.
    MaxCompletionTokens,
    /// `max_tokens`, the deprecated field several compatible providers only accept.
    MaxTokens,
}

/// `thinkingFormat`: how the body asks for reasoning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingFormat {
    /// `reasoning_effort`.
    OpenAi,
    /// A nested `reasoning: { effort }`.
    OpenRouter,
    /// `thinking: { type }` plus `reasoning_effort`.
    DeepSeek,
    /// `reasoning: { enabled }` plus `reasoning_effort`.
    Together,
    /// `chat_template_args` plus `reasoning_effort`.
    Baseten,
    /// `thinking: { type, clear_thinking }` plus `reasoning_effort`.
    Zai,
    /// `enable_thinking` plus `reasoning_effort`.
    Qwen,
    /// `chat_template_kwargs` from the model's variable map.
    ChatTemplate,
    /// `chat_template_kwargs: { enable_thinking, preserve_thinking }`.
    QwenChatTemplate,
    /// `thinking` as a bare string.
    StringThinking,
}

/// `cacheControlFormat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheControlFormat {
    /// Anthropic's `{ type: "ephemeral", ttl? }` marker.
    Anthropic,
}

/// `sessionAffinityFormat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAffinityFormat {
    /// `session_id`, `x-client-request-id` and `x-session-affinity`.
    OpenAi,
    /// A single `x-session-id`.
    OpenRouter,
}

/// `promptCacheKeyMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptCacheKeyMode {
    /// Send the key only to api.openai.com, or with a long-retention capable endpoint.
    Auto,
    /// Always send it.
    Enabled,
}

fn compat_bool(compat: &JsonObject, key: &str) -> Option<bool> {
    compat.get(key).and_then(JsonValue::as_bool)
}

fn compat_str(compat: &JsonObject, key: &str) -> Option<String> {
    compat
        .get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

fn compat_object(compat: &JsonObject, key: &str) -> Option<JsonObject> {
    compat.get(key).and_then(JsonValue::as_object).cloned()
}

/// `detectCompat`: the settings implied by the provider id and base URL.
#[must_use]
pub fn detect_compat(model: &Model) -> Compat {
    let provider = model.provider.as_str();
    let base_url = model.base_url.as_str();
    let lowered = base_url.to_lowercase();

    let is_zai = provider == "zai"
        || provider == "zai-coding-cn"
        || base_url.contains("api.z.ai")
        || base_url.contains("open.bigmodel.cn");
    let is_together = provider == "together"
        || base_url.contains("api.together.ai")
        || base_url.contains("api.together.xyz");
    let is_moonshot = provider == "moonshotai"
        || provider == "moonshotai-cn"
        || base_url.contains("api.moonshot.");
    let is_open_router = provider == "openrouter" || base_url.contains("openrouter.ai");
    let is_cloudflare_workers_ai =
        provider == "cloudflare-workers-ai" || base_url.contains("api.cloudflare.com");
    let is_cloudflare_ai_gateway =
        provider == "cloudflare-ai-gateway" || base_url.contains("gateway.ai.cloudflare.com");
    let is_nvidia = provider == "nvidia" || base_url.contains("integrate.api.nvidia.com");
    let is_ant_ling = provider == "ant-ling" || base_url.contains("api.ant-ling.com");
    let is_cerebras = provider == "cerebras" || base_url.contains("cerebras.ai");
    let is_deepseek = provider == "deepseek" || lowered.contains("deepseek.com");

    let is_non_standard = is_nvidia
        || is_cerebras
        || provider == "xai"
        || base_url.contains("api.x.ai")
        || is_together
        || base_url.contains("chutes.ai")
        || is_deepseek
        || is_zai
        || is_moonshot
        || provider == "opencode"
        || base_url.contains("opencode.ai")
        || is_cloudflare_workers_ai
        || is_cloudflare_ai_gateway
        || is_ant_ling;

    let use_max_tokens = base_url.contains("chutes.ai")
        || is_deepseek
        || is_moonshot
        || is_cloudflare_ai_gateway
        || is_together
        || is_nvidia
        || is_ant_ling
        || is_zai;

    let is_grok = provider == "xai" || base_url.contains("api.x.ai");
    let is_open_ai = provider == "openai" || base_url.contains("api.openai.com");
    let cache_control_format = if provider == "openrouter" && model.id.starts_with("anthropic/") {
        Some(CacheControlFormat::Anthropic)
    } else {
        None
    };

    Compat {
        supports_store: !is_non_standard,
        supports_developer_role: is_open_ai,
        supports_reasoning_effort: !is_grok
            && !is_zai
            && !is_moonshot
            && !is_together
            && !is_cloudflare_ai_gateway
            && !is_nvidia
            && !is_ant_ling,
        supports_usage_in_streaming: true,
        supports_finish_reason: true,
        max_tokens_field: if use_max_tokens {
            MaxTokensField::MaxTokens
        } else {
            MaxTokensField::MaxCompletionTokens
        },
        requires_tool_result_name: false,
        requires_assistant_after_tool_result: false,
        requires_non_null_assistant_content: false,
        requires_tools_with_tool_history: false,
        requires_thinking_as_text: false,
        requires_reasoning_content_on_assistant_messages: is_deepseek,
        thinking_format: if is_deepseek || is_ant_ling {
            ThinkingFormat::DeepSeek
        } else if is_zai {
            ThinkingFormat::Zai
        } else if is_together {
            ThinkingFormat::Together
        } else if is_open_router {
            ThinkingFormat::OpenRouter
        } else {
            ThinkingFormat::OpenAi
        },
        open_router_routing: Some(JsonObject::new()),
        vercel_gateway_routing: Some(JsonObject::new()),
        chat_template_kwargs: Some(JsonObject::new()),
        chat_template_args: Some(JsonObject::new()),
        zai_tool_stream: false,
        supports_thinking_token_budget: false,
        thinking_token_budget_field: None,
        supports_strict_mode: false,
        supports_open_ai_grammar_tools: false,
        supports_mid_convo_system_messages: false,
        supports_mid_convo_tool_additions: false,
        cache_control_format,
        send_session_affinity_headers: is_open_router,
        session_affinity_format: if is_open_router {
            SessionAffinityFormat::OpenRouter
        } else {
            SessionAffinityFormat::OpenAi
        },
        supports_long_cache_retention: !(is_together
            || is_cloudflare_workers_ai
            || is_cloudflare_ai_gateway
            || is_nvidia
            || is_ant_ling),
        prompt_cache_key_mode: PromptCacheKeyMode::Auto,
        vllm_priority: None,
    }
}

/// `getCompat`: the detected settings with the model's explicit overrides applied.
#[must_use]
pub fn get_compat(model: &Model) -> Compat {
    let detected = detect_compat(model);
    let Some(compat) = model.compat.as_ref() else {
        return detected;
    };
    let or = |key: &str, fallback: bool| compat_bool(compat, key).unwrap_or(fallback);
    Compat {
        supports_store: or("supportsStore", detected.supports_store),
        supports_developer_role: or("supportsDeveloperRole", detected.supports_developer_role),
        supports_reasoning_effort: or(
            "supportsReasoningEffort",
            detected.supports_reasoning_effort,
        ),
        supports_usage_in_streaming: or(
            "supportsUsageInStreaming",
            detected.supports_usage_in_streaming,
        ),
        supports_finish_reason: or("supportsFinishReason", detected.supports_finish_reason),
        max_tokens_field: match compat_str(compat, "maxTokensField").as_deref() {
            Some("max_tokens") => MaxTokensField::MaxTokens,
            Some("max_completion_tokens") => MaxTokensField::MaxCompletionTokens,
            _ => detected.max_tokens_field,
        },
        requires_tool_result_name: or("requiresToolResultName", detected.requires_tool_result_name),
        requires_assistant_after_tool_result: or(
            "requiresAssistantAfterToolResult",
            detected.requires_assistant_after_tool_result,
        ),
        requires_non_null_assistant_content: or(
            "requiresNonNullAssistantContent",
            detected.requires_non_null_assistant_content,
        ),
        requires_tools_with_tool_history: or(
            "requiresToolsWithToolHistory",
            detected.requires_tools_with_tool_history,
        ),
        requires_thinking_as_text: or("requiresThinkingAsText", detected.requires_thinking_as_text),
        requires_reasoning_content_on_assistant_messages: or(
            "requiresReasoningContentOnAssistantMessages",
            detected.requires_reasoning_content_on_assistant_messages,
        ),
        thinking_format: match compat_str(compat, "thinkingFormat").as_deref() {
            Some("openai") => ThinkingFormat::OpenAi,
            Some("openrouter") => ThinkingFormat::OpenRouter,
            Some("deepseek") => ThinkingFormat::DeepSeek,
            Some("together") => ThinkingFormat::Together,
            Some("baseten") => ThinkingFormat::Baseten,
            Some("zai") => ThinkingFormat::Zai,
            Some("qwen") => ThinkingFormat::Qwen,
            Some("chat-template") => ThinkingFormat::ChatTemplate,
            Some("qwen-chat-template") => ThinkingFormat::QwenChatTemplate,
            Some("string-thinking") => ThinkingFormat::StringThinking,
            _ => detected.thinking_format,
        },
        open_router_routing: compat_object(compat, "openRouterRouting")
            .or(detected.open_router_routing),
        vercel_gateway_routing: compat_object(compat, "vercelGatewayRouting")
            .or(detected.vercel_gateway_routing),
        chat_template_kwargs: compat_object(compat, "chatTemplateKwargs")
            .or(detected.chat_template_kwargs),
        chat_template_args: compat_object(compat, "chatTemplateArgs")
            .or(detected.chat_template_args),
        zai_tool_stream: or("zaiToolStream", detected.zai_tool_stream),
        supports_thinking_token_budget: or(
            "supportsThinkingTokenBudget",
            detected.supports_thinking_token_budget,
        ),
        thinking_token_budget_field: compat_str(compat, "thinkingTokenBudgetField")
            .or(detected.thinking_token_budget_field),
        supports_strict_mode: or("supportsStrictMode", detected.supports_strict_mode),
        supports_open_ai_grammar_tools: or(
            "supportsOpenAIGrammarTools",
            detected.supports_open_ai_grammar_tools,
        ),
        supports_mid_convo_system_messages: or(
            "supportsMidConvoSystemMessages",
            detected.supports_mid_convo_system_messages,
        ),
        supports_mid_convo_tool_additions: or(
            "supportsMidConvoToolAdditions",
            detected.supports_mid_convo_tool_additions,
        ),
        cache_control_format: match compat_str(compat, "cacheControlFormat").as_deref() {
            Some("anthropic") => Some(CacheControlFormat::Anthropic),
            _ => detected.cache_control_format,
        },
        send_session_affinity_headers: or(
            "sendSessionAffinityHeaders",
            detected.send_session_affinity_headers,
        ),
        session_affinity_format: match compat_str(compat, "sessionAffinityFormat").as_deref() {
            Some("openrouter") => SessionAffinityFormat::OpenRouter,
            Some("openai") => SessionAffinityFormat::OpenAi,
            _ => detected.session_affinity_format,
        },
        supports_long_cache_retention: or(
            "supportsLongCacheRetention",
            detected.supports_long_cache_retention,
        ),
        prompt_cache_key_mode: match compat_str(compat, "promptCacheKeyMode").as_deref() {
            Some("enabled") => PromptCacheKeyMode::Enabled,
            _ => PromptCacheKeyMode::Auto,
        },
        vllm_priority: compat.get("vllmPriority").and_then(JsonValue::as_number),
    }
}

/// `resolveCacheRetention`: the caller's value, else the legacy opt-in, else `short`.
#[must_use]
pub fn resolve_cache_retention(
    cache_retention: Option<CacheRetention>,
    env: Option<&pi_ai_core::ProviderEnv>,
) -> CacheRetention {
    if let Some(retention) = cache_retention {
        return retention;
    }
    if crate::pi_messages::provider_env_value("PI_CACHE_RETENTION", env).as_deref() == Some("long")
    {
        return CacheRetention::Long;
    }
    CacheRetention::Short
}

/// `clampOpenAIPromptCacheKey`: OpenAI rejects a key longer than 64 code points.
#[must_use]
pub fn clamp_prompt_cache_key(key: Option<&str>) -> Option<String> {
    let key = key?;
    let characters: Vec<char> = key.chars().collect();
    if characters.len() <= PROMPT_CACHE_KEY_MAX_LENGTH {
        return Some(key.to_string());
    }
    Some(characters[..PROMPT_CACHE_KEY_MAX_LENGTH].iter().collect())
}

/// The cache-control marker a message or tool carries when the format is Anthropic's.
fn cache_control_json(compat: &Compat, retention: CacheRetention) -> Option<JsonValue> {
    if compat.cache_control_format != Some(CacheControlFormat::Anthropic)
        || retention == CacheRetention::None
    {
        return None;
    }
    let mut marker = JsonObject::new();
    marker.insert("type", JsonValue::from("ephemeral"));
    if retention == CacheRetention::Long && compat.supports_long_cache_retention {
        marker.insert("ttl", JsonValue::from("1h"));
    }
    Some(JsonValue::Object(marker))
}

/// `addCacheControlToTextContent`: mark the message's last text part, converting a string content.
///
/// Returns whether a part was marked, which decides whether the caller keeps looking further back.
fn add_cache_control_to_text_content(content: &mut JsonValue, marker: &JsonValue) -> bool {
    match content {
        JsonValue::String(text) => {
            if text.is_empty() {
                return false;
            }
            let mut part = JsonObject::new();
            part.insert("type", JsonValue::from("text"));
            part.insert("text", JsonValue::from(text.clone()));
            part.insert("cache_control", marker.clone());
            *content = JsonValue::Array(vec![JsonValue::Object(part)]);
            true
        }
        JsonValue::Array(parts) => {
            for part in parts.iter_mut().rev() {
                if let JsonValue::Object(fields) = part
                    && fields.get("type").and_then(JsonValue::as_str) == Some("text")
                {
                    fields.insert("cache_control", marker.clone());
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// The role a converted message was built with, which the cache-control pass re-reads.
fn role_of(message: &JsonObject) -> Option<&str> {
    message.get("role").and_then(JsonValue::as_str)
}

fn set_message_content(message: &mut JsonObject, content: JsonValue) {
    message.insert("content", content);
}

/// `applyAnthropicCacheControl`: the system prompt, the last conversation message and the last tool.
fn apply_anthropic_cache_control(
    messages: &mut [JsonObject],
    tools: Option<&mut Vec<JsonValue>>,
    marker: &JsonValue,
) {
    for message in messages.iter_mut() {
        if matches!(role_of(message), Some("system" | "developer")) {
            if let Some(content) = message.get("content").cloned() {
                let mut content = content;
                if add_cache_control_to_text_content(&mut content, marker) {
                    set_message_content(message, content);
                }
            }
            break;
        }
    }
    if let Some(tools) = tools
        && let Some(last) = tools.last_mut()
        && let JsonValue::Object(fields) = last
    {
        fields.insert("cache_control", marker.clone());
    }
    for message in messages.iter_mut().rev() {
        if !matches!(role_of(message), Some("user" | "assistant" | "tool")) {
            continue;
        }
        if let Some(content) = message.get("content").cloned() {
            let mut content = content;
            if add_cache_control_to_text_content(&mut content, marker) {
                set_message_content(message, content);
                return;
            }
        }
    }
}

/// `hasToolHistory`: whether the transcript holds a tool result or an assistant tool call.
fn has_tool_history(messages: &[Message]) -> bool {
    messages.iter().any(|message| match message {
        Message::ToolResult(_) => true,
        Message::Assistant(assistant) => assistant
            .content
            .iter()
            .any(|block| matches!(block, AssistantContent::ToolCall(_))),
        _ => false,
    })
}

/// `normalizeToolCallId`: a chat-completions-acceptable id.
///
/// A `|` means the id came from the Responses API: `{call_id}|{item_id}` with both halves sanitised,
/// joined when the item part is non-empty and shortened with a hash when the join is over 40 chars.
/// OpenAI's own ids are truncated at 40; every other provider's are left alone.
#[must_use]
pub fn normalize_tool_call_id(provider: &str, id: &str) -> String {
    if let Some(separator) = id.find('|') {
        let call_id: String = id[..separator]
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                    character
                } else {
                    '_'
                }
            })
            .collect();
        let item_id: String = id[separator + 1..]
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                    character
                } else {
                    '_'
                }
            })
            .collect();
        let combined = if item_id.is_empty() {
            call_id.clone()
        } else {
            format!("{call_id}_{item_id}")
        };
        if combined.len() <= 40 {
            return combined;
        }
        let hash: String = crate::constrained_sampling::short_hash(id)
            .chars()
            .take(8)
            .collect();
        let prefix_length = std::cmp::max(1, 40 - hash.len() - 1);
        let prefix: String = call_id.chars().take(prefix_length).collect();
        return format!("{prefix}_{hash}");
    }
    if provider == "openai" && id.len() > 40 {
        return id.chars().take(40).collect();
    }
    id.to_string()
}

/// `parseOpenAIReasoningDetails`: the replay metadata stored in a thinking block's signature.
///
/// Only a non-empty array whose every member is a well-formed detail counts; anything else is not
/// replay metadata, which is what keeps a plain signature (Anthropic's, say) from being dropped.
fn parse_reasoning_details(signature: Option<&str>) -> Option<Vec<JsonValue>> {
    let signature = signature.filter(|text| !text.is_empty())?;
    let parsed = JsonValue::parse(signature).ok()?;
    let JsonValue::Array(details) = parsed else {
        return None;
    };
    if details.is_empty() || !details.iter().all(is_reasoning_detail) {
        return None;
    }
    Some(details)
}

/// `isOpenAIReasoningDetail`: whether a value is one of the three detail shapes.
fn is_reasoning_detail(detail: &JsonValue) -> bool {
    let Some(object) = detail.as_object() else {
        return false;
    };
    // `id` may be absent, null or a string; `format` absent or a string; `index` absent or a number.
    match object.get("id") {
        None | Some(JsonValue::Null) | Some(JsonValue::String(_)) => {}
        Some(_) => return false,
    }
    match object.get("format") {
        None | Some(JsonValue::String(_)) => {}
        Some(_) => return false,
    }
    match object.get("index") {
        None | Some(JsonValue::Number(_)) => {}
        Some(_) => return false,
    }
    match object.get("type").and_then(JsonValue::as_str) {
        Some("reasoning.summary") => object.get("summary").and_then(JsonValue::as_str).is_some(),
        Some("reasoning.encrypted") => object.get("data").and_then(JsonValue::as_str).is_some(),
        Some("reasoning.text") => {
            object.get("text").and_then(JsonValue::as_str).is_some()
                && match object.get("signature") {
                    None | Some(JsonValue::Null) | Some(JsonValue::String(_)) => true,
                    Some(_) => false,
                }
        }
        _ => false,
    }
}

/// `parseLegacyEncryptedReasoningDetail`: a tool call's `thoughtSignature` holding one encrypted detail.
fn parse_legacy_encrypted_detail(signature: Option<&str>) -> Option<JsonValue> {
    let signature = signature.filter(|text| !text.is_empty())?;
    let parsed = JsonValue::parse(signature).ok()?;
    if !is_reasoning_detail(&parsed)
        || parsed.get("type").and_then(JsonValue::as_str) != Some("reasoning.encrypted")
    {
        return None;
    }
    let id = parsed.get("id").and_then(JsonValue::as_str).unwrap_or("");
    let data = parsed.get("data").and_then(JsonValue::as_str).unwrap_or("");
    if id.is_empty() || data.is_empty() {
        return None;
    }
    Some(parsed)
}

/// `appendOpenAIReasoningDetail`: append a streamed detail, merging consecutive text and summary deltas.
fn append_reasoning_detail(details: &mut Vec<JsonValue>, detail: &JsonValue) {
    let kind = detail.get("type").and_then(JsonValue::as_str);
    if let Some(JsonValue::Object(last)) = details.last_mut() {
        match (kind, last.get("type").and_then(JsonValue::as_str)) {
            (Some("reasoning.text"), Some("reasoning.text")) => {
                let text = detail.get("text").and_then(JsonValue::as_str).unwrap_or("");
                let existing = last
                    .get("text")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                last.insert("text", JsonValue::from(format!("{existing}{text}")));
                if last.get("signature").is_none()
                    && let Some(signature) = detail.get("signature")
                {
                    last.insert("signature", signature.clone());
                }
                fill_missing_detail_fields(last, detail);
                return;
            }
            (Some("reasoning.summary"), Some("reasoning.summary")) => {
                let summary = detail
                    .get("summary")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("");
                let existing = last
                    .get("summary")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_string();
                last.insert("summary", JsonValue::from(format!("{existing}{summary}")));
                fill_missing_detail_fields(last, detail);
                return;
            }
            _ => {}
        }
    }
    details.push(detail.clone());
}

/// `fillMissingCommonReasoningDetailFields`: `??=`/`||=` for the three common members.
fn fill_missing_detail_fields(target: &mut JsonObject, source: &JsonValue) {
    for key in ["id", "format", "index"] {
        let missing = match target.get(key) {
            None | Some(JsonValue::Null) => true,
            // `format ||=`, so an empty string is also filled.
            Some(JsonValue::String(text)) => key == "format" && text.is_empty(),
            Some(_) => false,
        };
        if missing && let Some(value) = source.get(key) {
            target.insert(key, value.clone());
        }
    }
}

/// `OPENAI_COMPLETIONS_REASONING_FIELDS`: the fields a replayed thinking block may become.
const REASONING_FIELDS: [&str; 3] = ["reasoning", "reasoning_content", "reasoning_text"];

/// `toFunctionTools`: the tool declarations, strict schemas and grammar tools included.
fn convert_tools(tools: &[Tool], compat: &Compat) -> Result<Vec<JsonValue>, String> {
    let mut converted = Vec::with_capacity(tools.len());
    for tool in tools {
        if let Some(grammar) = crate::constrained_sampling::resolve_grammar_constrained_sampling(
            tool,
            compat.supports_open_ai_grammar_tools,
        )? {
            let mut grammar_fields = JsonObject::new();
            grammar_fields.insert("syntax", JsonValue::from(grammar.format.as_str()));
            grammar_fields.insert("definition", JsonValue::from(grammar.definition.clone()));
            let mut format = JsonObject::new();
            format.insert("type", JsonValue::from("grammar"));
            format.insert("grammar", JsonValue::Object(grammar_fields));
            let mut custom = JsonObject::new();
            custom.insert("name", JsonValue::from(tool.name.clone()));
            custom.insert("description", JsonValue::from(tool.description.clone()));
            custom.insert("format", JsonValue::Object(format));
            let mut declaration = JsonObject::new();
            declaration.insert("type", JsonValue::from("custom"));
            declaration.insert("custom", JsonValue::Object(custom));
            converted.push(JsonValue::Object(declaration));
            continue;
        }
        let strict = match crate::constrained_sampling::resolve_json_schema_strict_sampling(
            tool,
            compat.supports_strict_mode,
        ) {
            StrictDecision::Strict => Some(true),
            // `strict: "prefer"` on a schema the strict mode cannot take is not an error; a
            // `strict: "require"` tool that cannot have it is.
            StrictDecision::NotStrict => None,
            StrictDecision::Impossible => {
                return Err(strict_mode_error(tool, compat.supports_strict_mode, None));
            }
        };
        let parameters = json_schema_tool_parameters(tool, strict == Some(true));
        let mut function = JsonObject::new();
        function.insert("name", JsonValue::from(tool.name.clone()));
        function.insert("description", JsonValue::from(tool.description.clone()));
        function.insert("parameters", JsonValue::Object(parameters));
        // Only sent when the provider is known to accept it: some reject an unknown member.
        if compat.supports_strict_mode {
            function.insert("strict", JsonValue::Bool(strict == Some(true)));
        }
        let mut declaration = JsonObject::new();
        declaration.insert("type", JsonValue::from("function"));
        declaration.insert("function", JsonValue::Object(function));
        converted.push(JsonValue::Object(declaration));
    }
    Ok(converted)
}

/// `convertMessages`: the transcript as the chat-completions message list.
fn convert_messages(
    model: &Model,
    messages: &[Message],
    compat: &Compat,
    grammar_input_properties: &HashMap<String, String>,
    clock: Clock,
) -> Result<Vec<JsonObject>, String> {
    let transcript_tools = pi_ai_core::transcript_tools::resolve_transcript_tools(
        messages,
        if compat.supports_mid_convo_system_messages && compat.supports_mid_convo_tool_additions {
            pi_ai_core::transcript_tools::TranscriptToolSupport::Additions
        } else {
            pi_ai_core::transcript_tools::TranscriptToolSupport::None
        },
    );
    let mut provider = |id: &str, _model: &Model, _source: &pi_ai_core::AssistantMessage| {
        normalize_tool_call_id(model.provider.as_str(), id)
    };
    let transformed =
        crate::transform_messages::transform_messages(messages, model, Some(&mut provider), clock);
    let instruction_role = if model.reasoning && compat.supports_developer_role {
        "developer"
    } else {
        "system"
    };

    let mut params: Vec<JsonObject> = Vec::new();
    let mut last_role: Option<&str> = None;
    let mut system_index = 0usize;

    let mut index = 0usize;
    while index < transformed.len() {
        let message = &transformed[index];
        // Some providers reject a user message directly after tool results, so a synthetic
        // assistant turn bridges the gap.
        if compat.requires_assistant_after_tool_result
            && last_role == Some("toolResult")
            && matches!(message, Message::User(_))
        {
            let mut bridge = JsonObject::new();
            bridge.insert("role", JsonValue::from("assistant"));
            bridge.insert(
                "content",
                JsonValue::from("I have processed the tool results."),
            );
            params.push(bridge);
        }
        match message {
            Message::System(system) => {
                let added_tools = if system_index >= transcript_tools.folded_system_messages {
                    system.tools_added.clone().unwrap_or_default()
                } else {
                    Vec::new()
                };
                system_index += 1;
                if !added_tools.is_empty() {
                    // A later system message's tool change is sent as a `system` message that carries
                    // only `tools`, which is what a Kimi-style host accepts in place.
                    let mut tool_message = JsonObject::new();
                    tool_message.insert("role", JsonValue::from("system"));
                    tool_message.insert(
                        "tools",
                        JsonValue::Array(convert_tools(&added_tools, compat)?),
                    );
                    params.push(tool_message);
                }
                let text = if index == 0 {
                    crate::transform_messages::system_message_text(system)
                } else {
                    pi_ai_core::text::render_system_message_update(system)
                };
                if !text.is_empty() {
                    let mut message = JsonObject::new();
                    message.insert("role", JsonValue::from(instruction_role));
                    message.insert("content", JsonValue::from(sanitize_surrogates(&text)));
                    params.push(message);
                }
                last_role = Some("system");
                index += 1;
            }
            Message::User(user) => {
                match &user.content {
                    UserContent::Text(text) => {
                        let mut message = JsonObject::new();
                        message.insert("role", JsonValue::from("user"));
                        message.insert("content", JsonValue::from(sanitize_surrogates(text)));
                        params.push(message);
                    }
                    UserContent::Blocks(blocks) => {
                        let content: Vec<JsonValue> = blocks
                            .iter()
                            .filter(|block| match block {
                                UserContentBlock::Text(text) => !text.text.is_empty(),
                                UserContentBlock::Image(_) => true,
                            })
                            .map(|block| match block {
                                UserContentBlock::Text(text) => object([
                                    ("type", JsonValue::from("text")),
                                    ("text", JsonValue::from(sanitize_surrogates(&text.text))),
                                ]),
                                UserContentBlock::Image(image) => object([
                                    ("type", JsonValue::from("image_url")),
                                    (
                                        "image_url",
                                        object([(
                                            "url",
                                            JsonValue::from(format!(
                                                "data:{};base64,{}",
                                                image.mime_type, image.data
                                            )),
                                        )]),
                                    ),
                                ]),
                            })
                            .collect();
                        if !content.is_empty() {
                            let mut message = JsonObject::new();
                            message.insert("role", JsonValue::from("user"));
                            message.insert("content", JsonValue::Array(content));
                            params.push(message);
                        }
                    }
                }
                last_role = Some("user");
                index += 1;
            }
            Message::Assistant(assistant) => {
                if let Some(message) =
                    convert_assistant(model, assistant, compat, grammar_input_properties)?
                {
                    params.push(message);
                }
                last_role = Some("assistant");
                index += 1;
            }
            Message::ToolResult(_) => {
                let mut images: Vec<JsonValue> = Vec::new();
                let mut cursor = index;
                while cursor < transformed.len() {
                    let Message::ToolResult(result) = &transformed[cursor] else {
                        break;
                    };
                    let text_result: String = result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            UserContentBlock::Text(text) => Some(text.text.clone()),
                            UserContentBlock::Image(_) => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    let has_images = result
                        .content
                        .iter()
                        .any(|block| matches!(block, UserContentBlock::Image(_)));
                    let tool_result_text = if !js::trim(&text_result).is_empty() {
                        text_result
                    } else if has_images {
                        "(see attached image)".to_string()
                    } else {
                        "(no tool output)".to_string()
                    };
                    let mut message = JsonObject::new();
                    message.insert("role", JsonValue::from("tool"));
                    message.insert(
                        "content",
                        JsonValue::from(sanitize_surrogates(&tool_result_text)),
                    );
                    message.insert("tool_call_id", JsonValue::from(result.tool_call_id.clone()));
                    if compat.requires_tool_result_name && !result.tool_name.is_empty() {
                        message.insert("name", JsonValue::from(result.tool_name.clone()));
                    }
                    params.push(message);
                    if has_images && model.input.contains(&ModelInputModality::Image) {
                        for block in &result.content {
                            if let UserContentBlock::Image(image) = block {
                                images.push(object([
                                    ("type", JsonValue::from("image_url")),
                                    (
                                        "image_url",
                                        object([(
                                            "url",
                                            JsonValue::from(format!(
                                                "data:{};base64,{}",
                                                image.mime_type, image.data
                                            )),
                                        )]),
                                    ),
                                ]));
                            }
                        }
                    }
                    cursor += 1;
                }
                index = cursor;
                if images.is_empty() {
                    last_role = Some("toolResult");
                } else {
                    if compat.requires_assistant_after_tool_result {
                        let mut bridge = JsonObject::new();
                        bridge.insert("role", JsonValue::from("assistant"));
                        bridge.insert(
                            "content",
                            JsonValue::from("I have processed the tool results."),
                        );
                        params.push(bridge);
                    }
                    let mut content = vec![object([
                        ("type", JsonValue::from("text")),
                        (
                            "text",
                            JsonValue::from("Attached image(s) from tool result:"),
                        ),
                    ])];
                    content.extend(images);
                    let mut message = JsonObject::new();
                    message.insert("role", JsonValue::from("user"));
                    message.insert("content", JsonValue::Array(content));
                    params.push(message);
                    last_role = Some("user");
                }
            }
        }
    }
    Ok(params)
}

/// One assistant message as a chat-completions message, or `None` when there is nothing to send.
fn convert_assistant(
    model: &Model,
    assistant: &pi_ai_core::AssistantMessage,
    compat: &Compat,
    grammar_input_properties: &HashMap<String, String>,
) -> Result<Option<JsonObject>, String> {
    let mut message = JsonObject::new();
    message.insert("role", JsonValue::from("assistant"));
    // Some providers reject a null content on an assistant message, so they get `""`.
    message.insert(
        "content",
        if compat.requires_assistant_after_tool_result || compat.requires_non_null_assistant_content
        {
            JsonValue::from("")
        } else {
            JsonValue::Null
        },
    );

    let assistant_text_parts: Vec<String> = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Text(text) if !js::trim(&text.text).is_empty() => {
                Some(sanitize_surrogates(&text.text))
            }
            _ => None,
        })
        .collect();
    let assistant_text = assistant_text_parts.join("");

    let thinking_blocks: Vec<&pi_ai_core::ThinkingContent> = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::Thinking(thinking) => Some(thinking),
            _ => None,
        })
        .collect();
    let tool_calls: Vec<&ToolCall> = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            AssistantContent::ToolCall(call) => Some(call),
            _ => None,
        })
        .collect();

    let signed_details = thinking_blocks
        .iter()
        .find_map(|block| parse_reasoning_details(block.thinking_signature.as_deref()));
    let legacy_details: Vec<JsonValue> = tool_calls
        .iter()
        .filter_map(|call| parse_legacy_encrypted_detail(call.thought_signature.as_deref()))
        .collect();
    let preserved_details = signed_details.or(if legacy_details.is_empty() {
        None
    } else {
        Some(legacy_details)
    });

    let non_empty_thinking: Vec<&&pi_ai_core::ThinkingContent> = thinking_blocks
        .iter()
        .filter(|block| !js::trim(&block.thinking).is_empty())
        .collect();
    if !non_empty_thinking.is_empty() {
        if compat.requires_thinking_as_text {
            // Plain text, with no tags: a model shown `<thinking>` starts writing them itself.
            let thinking_text = non_empty_thinking
                .iter()
                .map(|block| sanitize_surrogates(&block.thinking))
                .collect::<Vec<_>>()
                .join("\n\n");
            let mut content = vec![object([
                ("type", JsonValue::from("text")),
                ("text", JsonValue::from(thinking_text)),
            ])];
            content.extend(assistant_text_parts.iter().map(|text| {
                object([
                    ("type", JsonValue::from("text")),
                    ("text", JsonValue::from(text.clone())),
                ])
            }));
            message.insert("content", JsonValue::Array(content));
        } else {
            // A plain string, never an array of text parts: some models mirror the block structure.
            if !assistant_text.is_empty() {
                message.insert("content", JsonValue::from(assistant_text.clone()));
            }
            if preserved_details.is_none() {
                let mut signature = non_empty_thinking[0].thinking_signature.clone();
                if model.provider.as_str() == "opencode-go"
                    && signature.as_deref() == Some("reasoning")
                {
                    signature = Some("reasoning_content".to_string());
                }
                if let Some(signature) = signature
                    && REASONING_FIELDS.contains(&signature.as_str())
                {
                    message.insert(
                        signature,
                        JsonValue::from(
                            non_empty_thinking
                                .iter()
                                .map(|block| block.thinking.clone())
                                .collect::<Vec<_>>()
                                .join("\n"),
                        ),
                    );
                }
            }
        }
    } else if !assistant_text.is_empty() {
        message.insert("content", JsonValue::from(assistant_text));
    }

    if !tool_calls.is_empty() {
        let mut converted = Vec::with_capacity(tool_calls.len());
        for call in &tool_calls {
            if let Some(property) = grammar_input_properties.get(&call.name) {
                let input = crate::constrained_sampling::get_grammar_tool_input(
                    &call.name,
                    &call.arguments,
                    property,
                )?;
                converted.push(object([
                    ("id", JsonValue::from(call.id.clone())),
                    ("type", JsonValue::from("custom")),
                    (
                        "custom",
                        object([
                            ("name", JsonValue::from(call.name.clone())),
                            ("input", JsonValue::from(sanitize_surrogates(&input))),
                        ]),
                    ),
                ]));
                continue;
            }
            converted.push(object([
                ("id", JsonValue::from(call.id.clone())),
                ("type", JsonValue::from("function")),
                (
                    "function",
                    object([
                        ("name", JsonValue::from(call.name.clone())),
                        (
                            "arguments",
                            JsonValue::from(
                                JsonValue::Object(call.arguments.clone()).to_json_text(),
                            ),
                        ),
                    ]),
                ),
            ]));
        }
        message.insert("tool_calls", JsonValue::Array(converted));
    }
    if let Some(details) = preserved_details {
        message.insert("reasoning_details", JsonValue::Array(details));
    }
    if compat.requires_reasoning_content_on_assistant_messages
        && model.reasoning
        && !message.contains_key("reasoning_content")
    {
        message.insert("reasoning_content", JsonValue::from(""));
    }
    // An assistant message with neither content nor calls is dropped: some providers reject it, and
    // it can only come from a turn that was aborted before it wrote anything.
    let has_content = match message.get("content") {
        Some(JsonValue::String(text)) => !text.is_empty(),
        Some(JsonValue::Array(parts)) => !parts.is_empty(),
        _ => false,
    };
    if !has_content && !message.contains_key("tool_calls") {
        return Ok(None);
    }
    Ok(Some(message))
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
/// A Rust `String` cannot hold one, so this is a pass-through that documents why: the only source
/// would be a `\ud800` escape in wire JSON, which `JsonValue` already replaced.
#[must_use]
pub fn sanitize_surrogates(text: &str) -> String {
    text.to_string()
}

/// The body builder's inputs, gathered so the function matches `buildParams`'s signature.
struct BuildInput<'a> {
    model: &'a Model,
    context: &'a TranscriptContext,
    options: Option<&'a OpenAICompletionsOptions>,
    compat: &'a Compat,
    cache_retention: CacheRetention,
    grammar_input_properties: &'a HashMap<String, String>,
    clock: Clock,
}

/// `buildParams`: the request body, in the parameter object's declaration order.
fn build_params(input: &BuildInput<'_>) -> Result<JsonObject, String> {
    let BuildInput {
        model,
        context,
        options,
        compat,
        cache_retention,
        grammar_input_properties,
        clock: clock_ref,
    } = input;
    let mut messages = convert_messages(
        model,
        &context.messages,
        compat,
        grammar_input_properties,
        clock_ref.clone(),
    )?;
    let cache_control = cache_control_json(compat, *cache_retention);
    let supports_prompt_cache_key = match compat.prompt_cache_key_mode {
        PromptCacheKeyMode::Enabled => true,
        PromptCacheKeyMode::Auto => {
            model.base_url.contains("api.openai.com")
                || (*cache_retention == CacheRetention::Long
                    && compat.supports_long_cache_retention)
        }
    };

    let transcript_tools = pi_ai_core::transcript_tools::resolve_transcript_tools(
        &context.messages,
        if compat.supports_mid_convo_system_messages && compat.supports_mid_convo_tool_additions {
            pi_ai_core::transcript_tools::TranscriptToolSupport::Additions
        } else {
            pi_ai_core::transcript_tools::TranscriptToolSupport::None
        },
    );
    let mut tools: Option<Vec<JsonValue>> = None;
    if !transcript_tools.request_tools.is_empty() {
        tools = Some(convert_tools(&transcript_tools.request_tools, compat)?);
    } else if compat.requires_tools_with_tool_history && has_tool_history(&context.messages) {
        tools = Some(Vec::new());
    }
    // Applied after both lists exist, because the marker goes on the last tool as well as on the
    // first instruction message and the last conversation message.
    if let Some(marker) = &cache_control {
        apply_anthropic_cache_control(&mut messages, tools.as_mut(), marker);
    }

    let mut params = JsonObject::new();
    params.insert("model", JsonValue::from(model.id.clone()));
    params.insert(
        "messages",
        JsonValue::Array(messages.into_iter().map(JsonValue::Object).collect()),
    );
    params.insert("stream", JsonValue::Bool(true));
    if let Some(key) = clamp_prompt_cache_key(
        options
            .filter(|_| *cache_retention != CacheRetention::None && supports_prompt_cache_key)
            .and_then(|options| options.session_id.as_deref()),
    ) {
        params.insert("prompt_cache_key", JsonValue::from(key));
    }
    if *cache_retention == CacheRetention::Long && compat.supports_long_cache_retention {
        params.insert("prompt_cache_retention", JsonValue::from("24h"));
    }
    if compat.supports_usage_in_streaming {
        let mut stream_options = JsonObject::new();
        stream_options.insert("include_usage", JsonValue::Bool(true));
        params.insert("stream_options", JsonValue::Object(stream_options));
    }
    if compat.supports_store {
        params.insert("store", JsonValue::Bool(false));
    }
    if let Some(max_tokens) = options.and_then(|options| options.max_tokens) {
        params.insert(
            match compat.max_tokens_field {
                MaxTokensField::MaxTokens => "max_tokens",
                MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
            },
            JsonValue::from(max_tokens),
        );
    }
    if let Some(temperature) = options.and_then(|options| options.temperature) {
        params.insert("temperature", JsonValue::from(temperature));
    }
    if let Some(tools) = tools {
        if !tools.is_empty() && compat.zai_tool_stream {
            params.insert("tool_stream", JsonValue::Bool(true));
        }
        params.insert("tools", JsonValue::Array(tools));
    }
    if let Some(choice) = options.and_then(|options| options.tool_choice.as_ref()) {
        params.insert("tool_choice", tool_choice_json(choice));
    }
    if let Some(priority) = compat.vllm_priority {
        params.insert("priority", JsonValue::from(priority));
    }

    let budget_field = thinking_token_budget_field(compat);
    let thinking_budget = clamped_thinking_budget(model, *options, &params);
    let reasoning_effort = options.and_then(|options| options.reasoning_effort);
    if model.reasoning {
        match compat.thinking_format {
            ThinkingFormat::Zai => {
                let mut thinking = JsonObject::new();
                if reasoning_effort.is_some() {
                    thinking.insert("type", JsonValue::from("enabled"));
                    thinking.insert("clear_thinking", JsonValue::Bool(false));
                } else {
                    thinking.insert("type", JsonValue::from("disabled"));
                }
                params.insert("thinking", JsonValue::Object(thinking));
                if let Some(effort) = reasoning_effort
                    && compat.supports_reasoning_effort
                {
                    let mapped = mapped_effort(model, effort);
                    if let Some(mapped) = mapped {
                        params.insert("reasoning_effort", JsonValue::from(mapped));
                    }
                }
            }
            ThinkingFormat::Qwen => {
                params.insert(
                    "enable_thinking",
                    JsonValue::Bool(reasoning_effort.is_some()),
                );
                if let Some(effort) = reasoning_effort
                    && compat.supports_reasoning_effort
                    && let Some(mapped) = mapped_effort(model, effort)
                {
                    params.insert("reasoning_effort", JsonValue::from(mapped));
                }
            }
            ThinkingFormat::QwenChatTemplate => {
                let mut kwargs = JsonObject::new();
                kwargs.insert(
                    "enable_thinking",
                    JsonValue::Bool(reasoning_effort.is_some()),
                );
                kwargs.insert("preserve_thinking", JsonValue::Bool(true));
                params.insert("chat_template_kwargs", JsonValue::Object(kwargs));
            }
            ThinkingFormat::ChatTemplate => {
                if let Some(values) = build_chat_template_values(
                    model,
                    *options,
                    compat.chat_template_kwargs.as_ref(),
                    thinking_budget,
                ) {
                    params.insert("chat_template_kwargs", JsonValue::Object(values));
                }
            }
            ThinkingFormat::Baseten => {
                if let Some(values) = build_chat_template_values(
                    model,
                    *options,
                    compat.chat_template_args.as_ref(),
                    thinking_budget,
                ) {
                    params.insert("chat_template_args", JsonValue::Object(values));
                }
                if compat.supports_reasoning_effort {
                    let mapped = match reasoning_effort {
                        Some(effort) => mapped_effort(model, effort),
                        None => model
                            .thinking_level_map
                            .as_ref()
                            .and_then(|map| map.off.clone())
                            .flatten(),
                    };
                    let effort = match mapped {
                        Some(mapped) => Some(mapped),
                        None => reasoning_effort.map(|effort| effort_name(effort).to_string()),
                    };
                    if let Some(effort) = effort {
                        params.insert("reasoning_effort", JsonValue::from(effort));
                    }
                }
            }
            ThinkingFormat::DeepSeek => {
                if reasoning_effort.is_some() {
                    let mut thinking = JsonObject::new();
                    thinking.insert("type", JsonValue::from("enabled"));
                    params.insert("thinking", JsonValue::Object(thinking));
                } else if off_is_visible(model) {
                    let mut thinking = JsonObject::new();
                    thinking.insert("type", JsonValue::from("disabled"));
                    params.insert("thinking", JsonValue::Object(thinking));
                }
                if let Some(effort) = reasoning_effort
                    && compat.supports_reasoning_effort
                {
                    let value = mapped_effort(model, effort)
                        .unwrap_or_else(|| effort_name(effort).to_string());
                    params.insert("reasoning_effort", JsonValue::from(value));
                }
            }
            ThinkingFormat::OpenRouter => {
                let mut reasoning = JsonObject::new();
                match reasoning_effort {
                    Some(effort) => {
                        let value = mapped_effort(model, effort)
                            .unwrap_or_else(|| effort_name(effort).to_string());
                        reasoning.insert("effort", JsonValue::from(value));
                    }
                    None if off_is_visible(model) => {
                        let value = off_value(model).unwrap_or_else(|| "none".to_string());
                        reasoning.insert("effort", JsonValue::from(value));
                    }
                    None => {}
                }
                if !reasoning.is_empty() {
                    params.insert("reasoning", JsonValue::Object(reasoning));
                }
            }
            ThinkingFormat::Together => {
                let mut reasoning = JsonObject::new();
                reasoning.insert("enabled", JsonValue::Bool(reasoning_effort.is_some()));
                params.insert("reasoning", JsonValue::Object(reasoning));
                if let Some(effort) = reasoning_effort
                    && compat.supports_reasoning_effort
                {
                    let value = mapped_effort(model, effort)
                        .unwrap_or_else(|| effort_name(effort).to_string());
                    params.insert("reasoning_effort", JsonValue::from(value));
                }
            }
            ThinkingFormat::StringThinking => match reasoning_effort {
                Some(effort) => {
                    let value = mapped_effort(model, effort)
                        .unwrap_or_else(|| effort_name(effort).to_string());
                    params.insert("thinking", JsonValue::from(value));
                }
                None if off_is_visible(model) => {
                    let value = off_value(model).unwrap_or_else(|| "none".to_string());
                    params.insert("thinking", JsonValue::from(value));
                }
                None => {}
            },
            ThinkingFormat::OpenAi => {
                if let Some(effort) = reasoning_effort {
                    if compat.supports_reasoning_effort {
                        let value = mapped_effort(model, effort)
                            .unwrap_or_else(|| effort_name(effort).to_string());
                        params.insert("reasoning_effort", JsonValue::from(value));
                    }
                } else if compat.supports_reasoning_effort
                    && let Some(value) = off_value(model)
                {
                    params.insert("reasoning_effort", JsonValue::from(value));
                }
            }
        }
    }

    if let Some(field) = budget_field
        && let Some(budget) = thinking_budget
    {
        params.insert(field, JsonValue::from(budget));
    }

    if let Some(routing) = compat.open_router_routing.as_ref()
        && !routing.is_empty()
    {
        params.insert("provider", JsonValue::Object(routing.clone()));
    }
    if let Some(routing) = compat.vercel_gateway_routing.as_ref() {
        let mut gateway = JsonObject::new();
        if let Some(only) = routing.get("only").cloned() {
            gateway.insert("only", only);
        }
        if let Some(order) = routing.get("order").cloned() {
            gateway.insert("order", order);
        }
        if !gateway.is_empty() {
            let mut options_object = JsonObject::new();
            options_object.insert("gateway", JsonValue::Object(gateway));
            params.insert("providerOptions", JsonValue::Object(options_object));
        }
    }

    // Last, so a model's sampling defaults and the request's overrides win over named fields.
    let level = reasoning_effort
        .map(level_of_effort)
        .unwrap_or(ModelThinkingLevel::Off);
    if let Some(sampling) = crate::models::resolve_sampling_params(
        model,
        level,
        options.and_then(|options| options.sampling_params.as_ref()),
    ) {
        for (key, value) in sampling.iter_in_property_order() {
            params.insert(key, value.clone());
        }
    }
    Ok(params)
}

/// `resolveThinkingTokenBudgetField`.
fn thinking_token_budget_field(compat: &Compat) -> Option<&'static str> {
    if let Some(field) = compat.thinking_token_budget_field.as_deref() {
        return Some(match field {
            "thinking_token_budget" => "thinking_token_budget",
            "reasoning_budget" => "reasoning_budget",
            _ => "thinking_token_budget",
        });
    }
    if compat.supports_thinking_token_budget {
        return Some("thinking_token_budget");
    }
    None
}

/// `resolveClampedThinkingBudget`: the budget, capped so an answer still fits under the ceiling.
fn clamped_thinking_budget(
    model: &Model,
    options: Option<&OpenAICompletionsOptions>,
    params: &JsonObject,
) -> Option<f64> {
    let effort = options.and_then(|options| options.reasoning_effort)?;
    if !model.reasoning {
        return None;
    }
    let ceiling = params
        .get("max_tokens")
        .and_then(JsonValue::as_number)
        .or_else(|| {
            params
                .get("max_completion_tokens")
                .and_then(JsonValue::as_number)
        })
        .map_or(model.max_tokens.get(), JsNumber::get);
    let budget = crate::models::clamp_thinking_budget_to_answer_room(
        crate::models::thinking_budget_for_level(
            thinking_level_of_effort(effort),
            options.and_then(|options| options.thinking_budgets.as_ref()),
        ),
        ceiling,
    );
    if budget > 0.0 { Some(budget) } else { None }
}

/// `buildChatTemplateValues`: the resolved `chat_template_kwargs`/`args` map.
fn build_chat_template_values(
    model: &Model,
    options: Option<&OpenAICompletionsOptions>,
    values: Option<&JsonObject>,
    thinking_budget: Option<f64>,
) -> Option<JsonObject> {
    let values = values?;
    let mut resolved = JsonObject::new();
    for (key, value) in values.iter() {
        if let Some(value) = resolve_chat_template_value(model, options, value, thinking_budget) {
            resolved.insert(key, value);
        }
    }
    if resolved.is_empty() {
        return None;
    }
    Some(resolved)
}

/// `resolveChatTemplateKwargValue`: one variable, or `None` when it is omitted.
fn resolve_chat_template_value(
    model: &Model,
    options: Option<&OpenAICompletionsOptions>,
    value: &JsonValue,
    thinking_budget: Option<f64>,
) -> Option<JsonValue> {
    let Some(object) = value.as_object() else {
        // A scalar passes through, including `null` and `false`.
        return Some(value.clone());
    };
    let effort = options.and_then(|options| options.reasoning_effort);
    if effort.is_none() && object.get("omitWhenOff").and_then(JsonValue::as_bool) == Some(true) {
        return None;
    }
    match object.get("$var").and_then(JsonValue::as_str) {
        Some("thinking.enabled") => return Some(JsonValue::Bool(effort.is_some())),
        Some("thinking.budget") => return thinking_budget.map(JsonValue::from),
        _ => {}
    }
    let mapped = match effort {
        Some(effort) => mapped_effort(model, effort),
        None => off_value(model),
    };
    match mapped {
        Some(mapped) => Some(JsonValue::from(mapped)),
        None => effort.map(|effort| JsonValue::from(effort_name(effort))),
    }
}

/// The model's `thinkingLevelMap` value for a requested effort, when it names one.
fn mapped_effort(model: &Model, effort: CompletionsReasoningEffort) -> Option<String> {
    let map = model.thinking_level_map.as_ref()?;
    match effort {
        CompletionsReasoningEffort::Minimal => map.minimal.clone(),
        CompletionsReasoningEffort::Low => map.low.clone(),
        CompletionsReasoningEffort::Medium => map.medium.clone(),
        CompletionsReasoningEffort::High => map.high.clone(),
        CompletionsReasoningEffort::Xhigh => map.xhigh.clone(),
        CompletionsReasoningEffort::Max => map.max.clone(),
    }
    .flatten()
}

/// The model's `thinkingLevelMap.off`, when the map names one.
fn off_value(model: &Model) -> Option<String> {
    model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.off.clone())
        .flatten()
}

/// `thinkingLevelMap.off !== null`: whether the map does not explicitly hide the off level.
fn off_is_visible(model: &Model) -> bool {
    match model.thinking_level_map.as_ref() {
        Some(map) => !matches!(map.off, Some(None)),
        None => true,
    }
}

/// A requested effort's wire name.
fn effort_name(effort: CompletionsReasoningEffort) -> &'static str {
    match effort {
        CompletionsReasoningEffort::Minimal => "minimal",
        CompletionsReasoningEffort::Low => "low",
        CompletionsReasoningEffort::Medium => "medium",
        CompletionsReasoningEffort::High => "high",
        CompletionsReasoningEffort::Xhigh => "xhigh",
        CompletionsReasoningEffort::Max => "max",
    }
}

fn level_of_effort(effort: CompletionsReasoningEffort) -> ModelThinkingLevel {
    match effort {
        CompletionsReasoningEffort::Minimal => ModelThinkingLevel::Minimal,
        CompletionsReasoningEffort::Low => ModelThinkingLevel::Low,
        CompletionsReasoningEffort::Medium => ModelThinkingLevel::Medium,
        CompletionsReasoningEffort::High => ModelThinkingLevel::High,
        CompletionsReasoningEffort::Xhigh => ModelThinkingLevel::Xhigh,
        CompletionsReasoningEffort::Max => ModelThinkingLevel::Max,
    }
}

/// A requested effort as the model-level thinking level, which is what sampling params read.
fn thinking_level_of_effort(effort: CompletionsReasoningEffort) -> pi_ai_core::ThinkingLevel {
    match effort {
        CompletionsReasoningEffort::Minimal => pi_ai_core::ThinkingLevel::Minimal,
        CompletionsReasoningEffort::Low => pi_ai_core::ThinkingLevel::Low,
        CompletionsReasoningEffort::Medium => pi_ai_core::ThinkingLevel::Medium,
        CompletionsReasoningEffort::High => pi_ai_core::ThinkingLevel::High,
        CompletionsReasoningEffort::Xhigh => pi_ai_core::ThinkingLevel::Xhigh,
        CompletionsReasoningEffort::Max => pi_ai_core::ThinkingLevel::Max,
    }
}

/// `mapToolChoice`: a preset is a string, a named target an object.
fn tool_choice_json(choice: &CompletionsToolChoice) -> JsonValue {
    match choice {
        CompletionsToolChoice::Preset(preset) => JsonValue::from(match preset {
            CompletionsToolChoicePreset::None => "none",
            CompletionsToolChoicePreset::Auto => "auto",
            CompletionsToolChoicePreset::Required => "required",
        }),
        CompletionsToolChoice::Function { function, .. } => object([
            ("type", JsonValue::from("function")),
            (
                "function",
                object([("name", JsonValue::from(function.name.clone()))]),
            ),
        ]),
        CompletionsToolChoice::Custom { custom, .. } => object([
            ("type", JsonValue::from("custom")),
            (
                "custom",
                object([("name", JsonValue::from(custom.name.clone()))]),
            ),
        ]),
        CompletionsToolChoice::Allowed { allowed_tools, .. } => object([
            ("type", JsonValue::from("allowed_tools")),
            (
                "allowed_tools",
                JsonValue::Object(allowed_tools_json(allowed_tools)),
            ),
        ]),
    }
}

/// `ChatCompletionAllowedTools`: `{ mode, tools }`.
fn allowed_tools_json(
    allowed: &pi_ai_core::provider_options::CompletionsAllowedTools,
) -> JsonObject {
    let mut object = JsonObject::new();
    object.insert(
        "mode",
        JsonValue::from(match allowed.mode {
            pi_ai_core::provider_options::AllowedToolsMode::Auto => "auto",
            pi_ai_core::provider_options::AllowedToolsMode::Required => "required",
        }),
    );
    object.insert(
        "tools",
        JsonValue::Array(
            allowed
                .tools
                .iter()
                .map(|tool| JsonValue::Object(tool.clone()))
                .collect(),
        ),
    );
    object
}

/// `<baseUrl>/chat/completions`, joined the way the SDK's `buildURL` joins it.
///
/// `new URL(baseURL + (baseURL.endsWith("/") && path.startsWith("/") ? path.slice(1) : path))`: one
/// trailing slash is dropped and the path supplies its own, so `https://x/v1` and `https://x/v1/`
/// agree while `https://x/v1//` keeps both.
#[must_use]
pub fn chat_completions_url(base_url: &str) -> String {
    let path = "/chat/completions";
    if base_url.ends_with('/') {
        format!("{base_url}{}", &path[1..])
    } else {
        format!("{base_url}{path}")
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

/// `inferCopilotInitiator`: `agent` unless the last message is the user's.
fn copilot_initiator(messages: &[Message]) -> &'static str {
    match messages.last() {
        Some(Message::User(_)) | None => "user",
        Some(_) => "agent",
    }
}

/// The `x-stainless-*` headers the SDK adds, from the caller's [`Runtime`].
///
/// The SDK reads `process.platform`, `process.arch` and `process.version`, normalising the first two
/// to the names the header carries. `docs/PLAN.md` forbids a library from reading those globals, so
/// the caller's [`Runtime`] supplies them; a runtime that names none gets the SDK's `unknown` branch.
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
            OPENAI_SDK_VERSION.to_string(),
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

/// `createClient`'s header set, then the SDK's own defaults merged over it.
///
/// The SDK builds `buildHeaders([sdkDefaults, authentication, defaultHeaders, bodyHeaders,
/// requestHeaders])`, where `defaultHeaders` is the adapter's record. Later sources win per
/// lowercased name, so `content-type` comes from the body headers and `accept`/`user-agent` from the
/// SDK defaults *unless* the adapter set one, and the whole set is a `Headers`, which sorts.
fn build_headers(
    model: &Model,
    context: &TranscriptContext,
    api_key: &str,
    options: Option<&OpenAICompletionsOptions>,
    compat: &Compat,
    cache_session_id: Option<&str>,
    runtime: Option<&Runtime>,
) -> Headers {
    let mut headers = crate::headers::Headers::new();
    // Header names and order here only matter before the merge: the `Headers` sorts at the end.
    for (name, value) in get_identity_headers(
        &target_of(model.provider.as_str(), &model.base_url),
        options.and_then(|options| options.identity.as_ref()),
        runtime,
    )
    .iter()
    {
        headers.set(name, value);
    }
    if let Some(model_headers) = model.headers.as_ref() {
        for (name, value) in model_headers.iter() {
            headers.set(name, value);
        }
    }
    if model.provider.as_str() == "github-copilot" {
        headers.set("X-Initiator", copilot_initiator(&context.messages));
        headers.set("Openai-Intent", "conversation-edits");
        if copilot_has_vision_input(&context.messages) {
            headers.set("Copilot-Vision-Request", "true");
        }
    }
    if let Some(session_id) = cache_session_id
        && compat.send_session_affinity_headers
    {
        match compat.session_affinity_format {
            SessionAffinityFormat::OpenRouter => headers.set("x-session-id", session_id),
            SessionAffinityFormat::OpenAi => {
                headers.set("session_id", session_id);
                headers.set("x-client-request-id", session_id);
                headers.set("x-session-affinity", session_id);
            }
        }
    }
    if let Some(overrides) = options.and_then(|options| options.headers.as_ref()) {
        for (name, value) in overrides.iter_in_property_order() {
            match value {
                Some(value) => headers.set(name, value),
                None => headers.delete(name),
            }
        }
    }

    // The SDK's own defaults come *before* the adapter's record in its merge order, so a name the
    // adapter set wins; the body headers come after and win over both.
    let mut sdk = crate::headers::Headers::new();
    sdk.set("Accept", "application/json");
    // The SDK's `User-Agent` is its own product string; the adapter's identity one overrides it.
    if !headers.contains("user-agent") {
        sdk.set("User-Agent", "OpenAI/JS 7.59.0");
    }
    sdk.set("X-Stainless-Retry-Count", "0");
    if let Some(timeout) = options
        .and_then(|options| options.timeout_ms)
        .map(JsNumber::get)
        .filter(|timeout| *timeout > 0.0)
    {
        #[allow(clippy::cast_possible_truncation)]
        let seconds = (timeout / 1000.0).trunc() as i64;
        sdk.set("X-Stainless-Timeout", &seconds.to_string());
    }
    for (name, value) in stainless_headers(runtime) {
        sdk.set(name, &value);
    }
    let mut merged = sdk.clone();
    for (name, value) in headers.iter_insertion() {
        merged.set(name, value);
    }
    if !merged.contains("authorization") && !api_key.is_empty() {
        // `bearerAuth` is part of the SDK's merge, after its defaults and before the adapter's own
        // record, so an explicit `authorization` header still wins.
        merged.set("Authorization", &format!("Bearer {api_key}"));
    }
    // The body headers: `content-type` for a JSON body, which the SDK sets last.
    merged.set("Content-Type", "application/json");
    // A `null` override is applied to the *merged* set, not only to the adapter's record: the SDK's
    // `buildHeaders` deletes the name from the target as it iterates the override map, so
    // `accept: null` removes its own default. The content-type step is after that in the SDK's
    // order, which is why a nulled `content-type` is restored above rather than here.
    if let Some(overrides) = options.and_then(|options| options.headers.as_ref()) {
        for (name, value) in overrides.iter_in_property_order() {
            if value.is_none() && !name.eq_ignore_ascii_case("content-type") {
                merged.delete(name);
            }
        }
    }
    merged
}

/// The request the adapter builds, before it is sent.
pub fn build_request(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICompletionsOptions>,
    clock: Clock,
    runtime: Option<&Runtime>,
    hooks: &RequestHooks,
) -> Result<HttpRequest, String> {
    let api_key = client_api_key(
        model.provider.as_str(),
        options.and_then(|options| options.api_key.as_deref()),
        options.and_then(|options| options.headers.as_ref()),
    )?;
    let compat = get_compat(model);
    let normalized = pi_ai_core::transcript::resolve_transcript(
        &TranscriptContext::normalize(context.clone()),
        Some(compat.supports_mid_convo_system_messages),
    );
    let grammar_input_properties =
        crate::constrained_sampling::create_grammar_tool_input_properties(
            &pi_ai_core::transcript::get_declared_tools(&normalized.messages),
            compat.supports_open_ai_grammar_tools,
        );
    let cache_retention = resolve_cache_retention(
        options.and_then(|options| options.cache_retention),
        options.and_then(|options| options.env.as_ref()),
    );
    let cache_session_id = if cache_retention == CacheRetention::None {
        None
    } else {
        options.and_then(|options| options.session_id.as_deref())
    };
    let mut params = build_params(&BuildInput {
        model,
        context: &normalized,
        options,
        compat: &compat,
        cache_retention,
        grammar_input_properties: &grammar_input_properties,
        clock,
    })?;
    if let Some(inspect) = &hooks.on_payload
        && let Some(replacement) = inspect(&params)
    {
        params = replacement;
    }
    let headers = build_headers(
        model,
        &normalized,
        &api_key,
        options,
        &compat,
        cache_session_id,
        runtime,
    );
    let mut request = HttpRequest::post(
        chat_completions_url(&model.base_url),
        headers.to_record(),
        JsonValue::Object(params).to_json_text(),
    );
    request.cancel = hooks.cancel.clone();
    request.timeout = options
        .and_then(|options| options.timeout_ms)
        .map(|timeout| std::time::Duration::from_secs_f64(timeout.get() / 1000.0));
    Ok(request)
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
    /// The message a caller reads, which is `formatProviderError(normalizeProviderError(error))`
    /// applied to the error the original would have thrown.
    ///
    /// The SDK's status message has three shapes and they decide the composed text, so each is
    /// reproduced: `<status> <message>`, `<status> <body>`, and `<status> status code (no body)`.
    fn message(&self) -> String {
        match self {
            Self::Status { status, body } => {
                let trimmed = js::trim(body);
                if trimmed.is_empty() {
                    return format!("{status} status code (no body)");
                }
                match JsonValue::parse(trimmed) {
                    Ok(parsed) => {
                        // `error.error` is what the SDK keeps, and `normalizeProviderError` stringifies
                        // it as the body: `{"message":…}` for the usual shape, `"nope"` for a string.
                        let inner = parsed.get("error").cloned().unwrap_or(parsed);
                        format!("{status}: {}", inner.to_json_text())
                    }
                    Err(_) => format!("{status} {trimmed}"),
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

/// The `error` event: the turn's own message, with the stop reason and message a failure sets.
fn failure_event(
    failure: &StreamFailure,
    request: &OpenAICompletionsRequest,
    mut message: AssistantMessage,
) -> AssistantMessageEvent {
    let aborted = request
        .hooks
        .cancel
        .as_ref()
        .is_some_and(pi_ai_core::CancelToken::is_cancelled);
    message.stop_reason = if aborted {
        StopReason::Aborted
    } else {
        StopReason::Error
    };
    message.error_message = Some(if aborted {
        "Request aborted".to_string()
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

async fn execute(
    model: &Model,
    context: &Context,
    options: Option<&OpenAICompletionsOptions>,
    request: &OpenAICompletionsRequest,
    sender: &StreamSender,
    state: &mut StreamState,
) -> Result<(), StreamFailure> {
    // `streamSimple` checks the key before it builds anything, and `stream` checks it inside its own
    // try, so both paths fail with the same message and no `start` event.
    let http_request = build_request(
        model,
        context,
        options,
        request.clock.clone(),
        request.runtime.as_ref(),
        &request.hooks,
    )
    .map_err(StreamFailure::Message)?;

    let retry_options = ProviderRetryOptions {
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
        cancel: request.hooks.cancel.clone(),
        no_retry_statuses: Vec::new(),
    };
    let client = request.http.clone();
    let attempt = http_request.clone();
    let response = retry_provider_request(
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
        &retry_options,
        &TokioSleeper,
        Jitter::Random,
        |_| {},
    )
    .await;
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            if let Some(observe) = &request.hooks.on_response
                && let Some(status) = error.status()
            {
                // The SDK's own `onResponse` never fires for a rejected status, so the adapter passes
                // the failed response to the caller here.
                observe(&ProviderResponse {
                    status: JsNumber::from(i64::from(status)),
                    headers: error.headers().map(Headers::to_record).unwrap_or_default(),
                    extra: Extra::new(),
                });
            }
            return Err(match error {
                HttpError::Status { status, body, .. } => StreamFailure::Status { status, body },
                HttpError::Aborted => {
                    return Err(StreamFailure::Message("Request aborted".to_string()));
                }
                HttpError::Transport(message) => {
                    StreamFailure::Message(format!("Connection error.: {message}"))
                }
            });
        }
    };
    if let Some(observe) = &request.hooks.on_response {
        observe(&ProviderResponse {
            status: JsNumber::from(i64::from(response.status)),
            headers: response.headers.to_record(),
            extra: Extra::new(),
        });
    }

    let mut body: BodyStream = response.body;
    let mut decoder = SseDecoder::new();
    sender.push(AssistantMessageEvent::Start {
        partial: state.output.clone(),
        extra: Extra::new(),
    });
    let mut native_finish_reason: Option<String> = None;
    loop {
        let chunk = match body.recv().await {
            None => break,
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => return Err(StreamFailure::Message(error.message())),
        };
        if state.consume(
            decoder.push(&chunk),
            &mut native_finish_reason,
            request,
            sender,
        )? {
            break;
        }
    }
    let _ = state.consume(decoder.end(), &mut native_finish_reason, request, sender)?;
    state.finish_all(sender);

    if request
        .hooks
        .cancel
        .as_ref()
        .is_some_and(pi_ai_core::CancelToken::is_cancelled)
        || state.output.stop_reason == StopReason::Aborted
    {
        return Err(StreamFailure::Message("Request aborted".to_string()));
    }
    // A provider without `finish_reason` support never sends one, so the epilogue infers it.
    if !state.has_finish_reason && !state.compat.supports_finish_reason {
        state.output.stop_reason = if state
            .output
            .content
            .iter()
            .any(|block| matches!(block, AssistantContent::ToolCall(_)))
        {
            StopReason::ToolUse
        } else {
            StopReason::Stop
        };
    }
    if let Some(native) = &native_finish_reason {
        flag_open_router_empty_stop(&mut state.output, native);
    }
    if state.output.stop_reason == StopReason::Error {
        return Err(StreamFailure::Message(
            state
                .output
                .error_message
                .clone()
                .unwrap_or_else(|| "Provider returned an error stop reason".to_string()),
        ));
    }
    if (state.compat.supports_finish_reason && !state.has_finish_reason)
        || state.output.stop_reason == StopReason::Pending
    {
        return Err(StreamFailure::Message(
            "Stream ended without finish_reason".to_string(),
        ));
    }
    sender.push(AssistantMessageEvent::Done {
        reason: DoneReason::from_stop_reason(state.output.stop_reason).expect("a done reason"),
        message: state.output.clone(),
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

/// The live state of one response: the message being built, the open blocks and the tool calls.
struct StreamState {
    /// The model, for pricing a usage record and for the opencode-go signature quirk.
    model: Model,
    /// The compat settings the epilogue reads.
    compat: Compat,
    output: AssistantMessage,
    /// The open text block's content index.
    text_block: Option<usize>,
    /// The open thinking block's content index.
    thinking_block: Option<usize>,
    /// Whether any chunk carried a `finish_reason`.
    has_finish_reason: bool,
    /// Reasoning details accumulated off the block, serialised into its signature when it closes.
    streamed_reasoning_details: Option<Vec<JsonValue>>,
    /// Tool-call state per content index.
    tool_states: HashMap<usize, ToolCallState>,
    /// Which content index a streaming tool call belongs to, keyed by its index and by its id.
    tool_by_wire_index: HashMap<i64, usize>,
    tool_by_id: HashMap<String, usize>,
    /// The grammar input property per declared tool, which a `custom` stream decodes into.
    grammar_input_properties: HashMap<String, String>,
    /// Whether the turn already pushed its terminal event, so the caller must not push another.
    finished: bool,
}

/// One tool call's streaming state: its wire index and the input being assembled.
struct ToolCallState {
    /// The wire index the provider first reported, when it reported one.
    stream_index: Option<i64>,
    /// The assembled input.
    input: ToolCallInput,
}

/// How a tool call's input arrives: as JSON argument text, or as one grammar-constrained string.
enum ToolCallInput {
    /// JSON argument text. Boxed because its streaming parser is much larger than the grammar
    /// buffer, and one tool call per content block makes the indirection free in practice.
    Json(Box<pi_ai_core::streaming_json::ToolCallArgumentsStream>),
    /// A grammar tool's single string property.
    Custom {
        /// The property the string lands in.
        property: String,
        /// The assembled JSON text and its opening marker.
        buffer: crate::constrained_sampling::GrammarToolInputJsonBuffer,
    },
}

impl StreamState {
    fn new(
        model: &Model,
        timestamp: JsNumber,
        grammar_input_properties: HashMap<String, String>,
    ) -> Self {
        Self {
            model: model.clone(),
            compat: get_compat(model),
            output: pending_message(model, timestamp),
            text_block: None,
            thinking_block: None,
            has_finish_reason: false,
            streamed_reasoning_details: None,
            tool_states: HashMap::new(),
            tool_by_wire_index: HashMap::new(),
            tool_by_id: HashMap::new(),
            grammar_input_properties,
            finished: false,
        }
    }

    /// Feeds decoded events through; `true` when the sentinel ended the stream.
    fn consume(
        &mut self,
        events: Vec<crate::sse::ServerSentEvent>,
        native_finish_reason: &mut Option<String>,
        request: &OpenAICompletionsRequest,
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
            let parsed = JsonValue::parse(data).map_err(|_| {
                StreamFailure::Message(
                    "Error reading response: malformed server-sent event JSON.".to_string(),
                )
            })?;
            // The SDK throws on an `error` payload instead of yielding it, and the catch block turns
            // that into the turn's message.
            if let Some(error) = parsed.get("error") {
                let message = error
                    .get("message")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| error.to_json_text());
                return Err(StreamFailure::Message(message));
            }
            if let Some(observe) = &request.hooks.on_provider_stream_event
                && let Some(members) = parsed.as_object()
            {
                let mut object = JsonObject::new();
                for (key, value) in members.iter() {
                    object.insert(key, value.clone());
                }
                observe(&object);
            }
            self.chunk(&parsed, native_finish_reason, sender);
        }
        Ok(false)
    }

    fn chunk(
        &mut self,
        chunk: &JsonValue,
        native_finish_reason: &mut Option<String>,
        sender: &StreamSender,
    ) {
        // `output.responseId ||= chunk.id`: a non-empty id wins, and an empty one is still recorded.
        if !self
            .output
            .response_id
            .as_ref()
            .is_some_and(|id| !id.is_empty())
            && let Some(id) = chunk.get("id").and_then(JsonValue::as_str)
        {
            self.output.response_id = Some(id.to_string());
        }
        if let Some(model) = chunk.get("model").and_then(JsonValue::as_str)
            && !model.is_empty()
            && model != self.model.id
            && self.output.response_model.is_none()
        {
            self.output.response_model = Some(model.to_string());
        }
        let mut usage_seen = false;
        if let Some(usage) = chunk.get("usage").filter(|usage| !usage.is_null()) {
            self.output.usage = parse_chunk_usage(&self.model, usage);
            usage_seen = true;
        }
        let Some(choices) = chunk.get("choices").and_then(JsonValue::as_array) else {
            return;
        };
        let Some(choice) = choices.first() else {
            return;
        };
        // Some providers report usage on the choice rather than the chunk.
        if !usage_seen && let Some(usage) = choice.get("usage").filter(|usage| !usage.is_null()) {
            self.output.usage = parse_chunk_usage(&self.model, usage);
        }
        let is_open_router = is_open_router_model(&self.model);
        if is_open_router {
            if let Some(native) = choice
                .get("native_finish_reason")
                .and_then(JsonValue::as_str)
                .filter(|native| !native.is_empty())
            {
                *native_finish_reason = Some(native.to_string());
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(JsonValue::as_str) {
            self.output.raw_stop_reason = Some(reason.to_string());
            let (stop_reason, error_message) = map_stop_reason(reason);
            self.output.stop_reason = stop_reason;
            if let Some(error_message) = error_message {
                self.output.error_message = Some(error_message);
            }
            if let Some(native) = native_finish_reason.as_deref() {
                apply_open_router_native_finish_reason(&mut self.output, reason, native);
            }
            self.has_finish_reason = true;
        }
        let Some(delta) = choice.get("delta").and_then(JsonValue::as_object) else {
            return;
        };
        self.reasoning(delta, sender);
        self.reasoning_details(delta, sender);
        if let Some(content) = delta.get("content").and_then(JsonValue::as_str)
            && !content.is_empty()
        {
            let index = self.ensure_text_block(sender);
            if let Some(AssistantContent::Text(block)) = self.output.content.get_mut(index) {
                block.text.push_str(content);
            }
            sender.push(AssistantMessageEvent::TextDelta {
                content_index: JsNumber::from(index),
                delta: content.to_string(),
                partial: self.output.clone(),
                extra: Extra::new(),
            });
        }
        if let Some(calls) = delta.get("tool_calls").and_then(JsonValue::as_array) {
            let calls = calls.to_vec();
            for call in &calls {
                self.tool_call(call, sender);
            }
        }
    }

    /// `reasoning_content`, `reasoning` or `reasoning_text`, whichever comes first non-empty.
    fn reasoning(&mut self, delta: &JsonObject, sender: &StreamSender) {
        let found = ["reasoning_content", "reasoning", "reasoning_text"]
            .into_iter()
            .find(|field| {
                delta
                    .get(field)
                    .and_then(JsonValue::as_str)
                    .is_some_and(|value| !value.is_empty())
            });
        let Some(field) = found else {
            return;
        };
        let value = delta
            .get(field)
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        // `opencode-go` sends `reasoning`, but its replay field is `reasoning_content`.
        let signature = if self.model.provider.as_str() == "opencode-go" && field == "reasoning" {
            "reasoning_content"
        } else {
            field
        };
        let index = self.ensure_thinking_block(signature, sender);
        if let Some(AssistantContent::Thinking(block)) = self.output.content.get_mut(index) {
            block.thinking.push_str(&value);
        }
        sender.push(AssistantMessageEvent::ThinkingDelta {
            content_index: JsNumber::from(index),
            delta: value,
            partial: self.output.clone(),
            extra: Extra::new(),
        });
    }

    /// `reasoning_details`: replay metadata, accumulated off the block and serialised on close.
    fn reasoning_details(&mut self, delta: &JsonObject, sender: &StreamSender) {
        let Some(details) = delta.get("reasoning_details").and_then(JsonValue::as_array) else {
            return;
        };
        let details = details.to_vec();
        for detail in &details {
            if !is_reasoning_detail(detail) {
                continue;
            }
            self.ensure_thinking_block("", sender);
            let collected = self.streamed_reasoning_details.get_or_insert_with(Vec::new);
            append_reasoning_detail(collected, detail);
        }
    }

    fn ensure_text_block(&mut self, sender: &StreamSender) -> usize {
        if let Some(index) = self.text_block {
            return index;
        }
        self.output
            .content
            .push(AssistantContent::Text(TextContent {
                kind: TextKind::Text,
                text: String::new(),
                text_signature: None,
                extra: Extra::new(),
            }));
        let index = self.output.content.len() - 1;
        self.text_block = Some(index);
        sender.push(AssistantMessageEvent::TextStart {
            content_index: JsNumber::from(index),
            partial: self.output.clone(),
            extra: Extra::new(),
        });
        index
    }

    fn ensure_thinking_block(&mut self, signature: &str, sender: &StreamSender) -> usize {
        if let Some(index) = self.thinking_block {
            return index;
        }
        self.output
            .content
            .push(AssistantContent::Thinking(ThinkingContent {
                kind: ThinkingKind::Thinking,
                thinking: String::new(),
                // Written even when empty: the original's object literal always has the member,
                // and a recorded block shows `"thinkingSignature": ""`.
                thinking_signature: Some(signature.to_string()),
                redacted: None,
                extra: Extra::new(),
            }));
        let index = self.output.content.len() - 1;
        self.thinking_block = Some(index);
        sender.push(AssistantMessageEvent::ThinkingStart {
            content_index: JsNumber::from(index),
            partial: self.output.clone(),
            extra: Extra::new(),
        });
        index
    }

    /// `ensureToolCallBlock`: find or create the block a streamed delta belongs to.
    fn ensure_tool_call(&mut self, call: &JsonValue, sender: &StreamSender) -> usize {
        let stream_index = call
            .get("index")
            .and_then(JsonValue::as_number)
            .and_then(|index| {
                let value = index.get();
                if value.fract() == 0.0 {
                    Some(value as i64)
                } else {
                    None
                }
            });
        let name = call
            .get("function")
            .and_then(|function| function.get("name"))
            .or_else(|| call.get("custom").and_then(|custom| custom.get("name")))
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string();
        let wire_id = call
            .get("id")
            .and_then(JsonValue::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        let existing = stream_index
            .and_then(|index| self.tool_by_wire_index.get(&index).copied())
            .or_else(|| {
                wire_id
                    .as_ref()
                    .and_then(|id| self.tool_by_id.get(id).copied())
            });
        let index = match existing {
            Some(index) => index,
            None => {
                // A `custom` delta with no `function` is a grammar tool: its input lands in the one
                // property the declaration named, else `input`.
                let custom_property =
                    if call.get("custom").is_some() && call.get("function").is_none() {
                        self.grammar_property(&name)
                    } else {
                        None
                    };
                self.output
                    .content
                    .push(AssistantContent::ToolCall(ToolCall {
                        kind: ToolCallKind::ToolCall,
                        id: wire_id.clone().unwrap_or_default(),
                        name: name.clone(),
                        arguments: match &custom_property {
                            Some(property) => object([(property.as_str(), JsonValue::from(""))])
                                .as_object()
                                .cloned()
                                .unwrap_or_default(),
                            None => JsonObject::new(),
                        },
                        thought_signature: None,
                        namespace: None,
                        arguments_error: None,
                        extra: Extra::new(),
                    }));
                let index = self.output.content.len() - 1;
                self.tool_states.insert(
                    index,
                    ToolCallState {
                        stream_index,
                        input: match &custom_property {
                            Some(property) => ToolCallInput::Custom {
                                property: property.clone(),
                                buffer:
                                    crate::constrained_sampling::GrammarToolInputJsonBuffer::new(),
                            },
                            None => ToolCallInput::Json(Box::new(
                                pi_ai_core::streaming_json::ToolCallArgumentsStream::new(),
                            )),
                        },
                    },
                );
                if let Some(stream_index) = stream_index {
                    self.tool_by_wire_index.insert(stream_index, index);
                }
                if let Some(id) = &wire_id {
                    self.tool_by_id.insert(id.clone(), index);
                }
                sender.push(AssistantMessageEvent::ToolCallStart {
                    content_index: JsNumber::from(index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                index
            }
        };
        let state = self
            .tool_states
            .get_mut(&index)
            .expect("every block has state");
        if let Some(stream_index) = stream_index {
            if state.stream_index.is_none() {
                state.stream_index = Some(stream_index);
            }
            self.tool_by_wire_index.insert(stream_index, index);
        }
        if let Some(id) = &wire_id {
            self.tool_by_id.insert(id.clone(), index);
        }
        if let Some(AssistantContent::ToolCall(block)) = self.output.content.get_mut(index) {
            if block.name.is_empty() && !name.is_empty() {
                block.name = name;
            }
            if wire_id.as_ref().is_some_and(|_| block.id.is_empty()) {
                block.id = wire_id.clone().unwrap_or_default();
            }
        }
        // A grammar delta arriving after a JSON one switches the block over, which happens when the
        // first chunk named the tool by `function` and a later one described it as `custom`.
        if call.get("custom").is_some() && call.get("function").is_none() {
            let is_json = matches!(
                self.tool_states.get(&index).map(|state| &state.input),
                Some(ToolCallInput::Json(_))
            );
            if is_json {
                let property = self
                    .grammar_property(
                        self.output
                            .content
                            .get(index)
                            .and_then(|block| match block {
                                AssistantContent::ToolCall(call) => Some(call.name.clone()),
                                _ => None,
                            })
                            .unwrap_or_default()
                            .as_str(),
                    )
                    .unwrap_or_else(|| "input".to_string());
                if let Some(AssistantContent::ToolCall(block)) = self.output.content.get_mut(index)
                {
                    block.arguments = object([(property.as_str(), JsonValue::from(""))])
                        .as_object()
                        .cloned()
                        .unwrap_or_default();
                }
                self.tool_states.insert(
                    index,
                    ToolCallState {
                        stream_index,
                        input: ToolCallInput::Custom {
                            property,
                            buffer: crate::constrained_sampling::GrammarToolInputJsonBuffer::new(),
                        },
                    },
                );
            }
        }
        index
    }

    /// The input property a declared grammar tool decodes into, when the transcript declared one.
    fn grammar_property(&self, name: &str) -> Option<String> {
        self.grammar_input_properties.get(name).cloned()
    }

    fn tool_call(&mut self, call: &JsonValue, sender: &StreamSender) {
        let index = self.ensure_tool_call(call, sender);
        let field = |name: &str| {
            call.get(name)
                .and_then(JsonValue::as_object)
                .and_then(|object| object.get("input").or_else(|| object.get("arguments")))
                .and_then(JsonValue::as_str)
                .map(str::to_string)
        };
        let arguments_delta = field("function");
        let input_delta = field("custom");
        let mut delta = String::new();
        match self
            .tool_states
            .get_mut(&index)
            .map(|state| &mut state.input)
        {
            Some(ToolCallInput::Json(stream)) => {
                if let Some(arguments) = arguments_delta {
                    delta = arguments.clone();
                    let partial = stream.append(&arguments);
                    if let Some(AssistantContent::ToolCall(block)) =
                        self.output.content.get_mut(index)
                    {
                        block.arguments = partial;
                    }
                }
            }
            Some(ToolCallInput::Custom { property, buffer }) => {
                if let Some(input) = input_delta {
                    let text = crate::constrained_sampling::append_grammar_tool_input_json_delta(
                        buffer, property, &input,
                    )
                    .unwrap_or_default()
                    .unwrap_or_default();
                    delta = text;
                    let arguments = buffer.input.clone();
                    let property = property.clone();
                    if let Some(AssistantContent::ToolCall(block)) =
                        self.output.content.get_mut(index)
                    {
                        block.arguments = object([(property.as_str(), JsonValue::from(arguments))])
                            .as_object()
                            .cloned()
                            .unwrap_or_default();
                    }
                }
            }
            None => return,
        }
        sender.push(AssistantMessageEvent::ToolCallDelta {
            content_index: JsNumber::from(index),
            delta,
            partial: self.output.clone(),
            extra: Extra::new(),
        });
    }
}

impl StreamState {
    /// `applyStreamedReasoningDetails` over every thinking block, which the catch block runs.
    fn apply_streamed_reasoning_details(&mut self) {
        let Some(details) = &self.streamed_reasoning_details else {
            return;
        };
        let signature = JsonValue::Array(details.clone()).to_json_text();
        for block in &mut self.output.content {
            if let AssistantContent::Thinking(thinking) = block {
                thinking.thinking_signature = Some(signature.clone());
            }
        }
    }

    /// `for (const block of blocks) finishBlock(block)`: close every open block, in content order.
    fn finish_all(&mut self, sender: &StreamSender) {
        let blocks = self.output.content.len();
        for index in 0..blocks {
            match self.output.content.get(index).cloned() {
                Some(AssistantContent::Text(block)) => {
                    if self.text_block != Some(index) {
                        continue;
                    }
                    self.text_block = None;
                    sender.push(AssistantMessageEvent::TextEnd {
                        content_index: JsNumber::from(index),
                        content: block.text,
                        partial: self.output.clone(),
                        extra: Extra::new(),
                    });
                }
                Some(AssistantContent::Thinking(block)) => {
                    if self.thinking_block != Some(index) {
                        continue;
                    }
                    self.thinking_block = None;
                    if let Some(details) = &self.streamed_reasoning_details
                        && let Some(AssistantContent::Thinking(block)) =
                            self.output.content.get_mut(index)
                    {
                        block.thinking_signature =
                            Some(JsonValue::Array(details.clone()).to_json_text());
                    }
                    let content = self
                        .output
                        .content
                        .get(index)
                        .and_then(|block| match block {
                            AssistantContent::Thinking(thinking) => Some(thinking.thinking.clone()),
                            _ => None,
                        })
                        .unwrap_or(block.thinking);
                    sender.push(AssistantMessageEvent::ThinkingEnd {
                        content_index: JsNumber::from(index),
                        content,
                        partial: self.output.clone(),
                        extra: Extra::new(),
                    });
                }
                Some(AssistantContent::ToolCall(_)) => {
                    let Some(state) = self.tool_states.remove(&index) else {
                        continue;
                    };
                    match state.input {
                        ToolCallInput::Custom {
                            property,
                            mut buffer,
                        } => {
                            if let Ok(Some(delta)) =
                                crate::constrained_sampling::close_grammar_tool_input_json(
                                    &mut buffer,
                                    &property,
                                    None,
                                )
                            {
                                sender.push(AssistantMessageEvent::ToolCallDelta {
                                    content_index: JsNumber::from(index),
                                    delta,
                                    partial: self.output.clone(),
                                    extra: Extra::new(),
                                });
                            }
                            if let Some(AssistantContent::ToolCall(block)) =
                                self.output.content.get_mut(index)
                            {
                                block.arguments =
                                    object([(property.as_str(), JsonValue::from(buffer.input))])
                                        .as_object()
                                        .cloned()
                                        .unwrap_or_default();
                            }
                        }
                        ToolCallInput::Json(stream) => {
                            let parsed = stream.finish();
                            if let Some(AssistantContent::ToolCall(block)) =
                                self.output.content.get_mut(index)
                            {
                                block.arguments = parsed.arguments;
                                block.arguments_error = parsed.arguments_error;
                            }
                        }
                    }
                    let Some(AssistantContent::ToolCall(block)) =
                        self.output.content.get(index).cloned()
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
                None => {}
            }
        }
    }
}

/// `isOpenRouterModel`: by provider id, which survives a base-URL override, or by host.
#[must_use]
pub fn is_open_router_model(model: &Model) -> bool {
    model.provider.as_str() == "openrouter" || model.base_url.contains("openrouter.ai")
}

/// `isValidCost`: a finite, non-negative number.
fn is_valid_cost(value: Option<&JsonValue>) -> Option<f64> {
    value
        .and_then(JsonValue::as_number)
        .map(JsNumber::get)
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

/// `applyOpenRouterReportedCost`: replace the catalog total with OpenRouter's billed cost.
fn apply_open_router_reported_cost(usage: &mut Usage, reported: &JsonObject) {
    let Some(cost) = is_valid_cost(reported.get("cost")) else {
        return;
    };
    match reported.get("is_byok").and_then(JsonValue::as_bool) {
        Some(false) => {
            usage.cost.total = JsNumber::new(cost);
            usage.cost.total_from_provider = Some(true);
        }
        Some(true) => {
            let Some(details) = reported.get("cost_details").and_then(JsonValue::as_object) else {
                return;
            };
            let upstream = match details.get("upstream_inference_cost") {
                Some(JsonValue::Null) | None => {
                    let prompt = is_valid_cost(details.get("upstream_inference_prompt_cost"));
                    let completions =
                        is_valid_cost(details.get("upstream_inference_completions_cost"));
                    match (prompt, completions) {
                        (Some(prompt), Some(completions)) => prompt + completions,
                        _ => return,
                    }
                }
                value => match is_valid_cost(value) {
                    Some(cost) => cost,
                    None => return,
                },
            };
            usage.cost.total = JsNumber::new(cost + upstream);
            usage.cost.total_from_provider = Some(true);
        }
        None => {}
    }
}

/// `parseChunkUsage`: the usage a chunk reports, priced from the model's rates.
fn parse_chunk_usage(model: &Model, raw: &JsonValue) -> Usage {
    let number = |value: Option<&JsonValue>| {
        value
            .and_then(JsonValue::as_number)
            .map_or(0.0, JsNumber::get)
    };
    let prompt_tokens = number(raw.get("prompt_tokens"));
    let details = raw
        .get("prompt_tokens_details")
        .and_then(JsonValue::as_object);
    let cache_read_tokens = details
        .and_then(|details| details.get("cached_tokens"))
        .and_then(JsonValue::as_number)
        .map(JsNumber::get)
        .or_else(|| {
            raw.get("prompt_cache_hit_tokens")
                .and_then(JsonValue::as_number)
                .map(JsNumber::get)
        })
        .or_else(|| {
            raw.get("cached_tokens")
                .and_then(JsonValue::as_number)
                .map(JsNumber::get)
        })
        .unwrap_or(0.0);
    let cache_write_tokens = number(
        details
            .and_then(|details| details.get("cache_write_tokens"))
            .or(None),
    );
    let input = (prompt_tokens - cache_read_tokens - cache_write_tokens).max(0.0);
    let output_tokens = number(raw.get("completion_tokens"));
    let reasoning_tokens = raw
        .get("completion_tokens_details")
        .and_then(JsonValue::as_object)
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(JsonValue::as_number)
        .map(JsNumber::get)
        .or_else(|| {
            raw.get("reasoning_tokens")
                .and_then(JsonValue::as_number)
                .map(JsNumber::get)
        })
        .unwrap_or(0.0);
    let mut usage = Usage {
        input: JsNumber::new(input),
        output: JsNumber::new(output_tokens),
        cache_read: JsNumber::new(cache_read_tokens),
        cache_write: JsNumber::new(cache_write_tokens),
        cache_write1h: None,
        // `reasoning_tokens || reasoning_tokens || 0`, so the member is always written.
        reasoning: Some(JsNumber::new(reasoning_tokens)),
        total_tokens: JsNumber::new(input + output_tokens + cache_read_tokens + cache_write_tokens),
        cost: UsageCost::default(),
        extra: Extra::new(),
    };
    calculate_cost(model, &mut usage);
    if is_open_router_model(model) {
        apply_open_router_reported_cost(&mut usage, raw.as_object().expect("a usage object"));
    }
    usage
}

/// `mapStopReason`: the stop reason, and the message an error finish carries.
#[must_use]
pub fn map_stop_reason(reason: &str) -> (StopReason, Option<String>) {
    match reason {
        "stop" | "end" => (StopReason::Stop, None),
        "length" => (StopReason::Length, None),
        "function_call" | "tool_calls" => (StopReason::ToolUse, None),
        other => (
            StopReason::Error,
            Some(format!("Provider finish_reason: {other}")),
        ),
    }
}

/// `readOpenRouterNativeFinishReason`'s effect: the raw stop reason and the error suffix.
fn apply_open_router_native_finish_reason(
    message: &mut AssistantMessage,
    finish_reason: &str,
    native_reason: &str,
) {
    if native_reason == finish_reason {
        return;
    }
    message.raw_stop_reason = Some(format!("{finish_reason}.{native_reason}"));
    if message.stop_reason == StopReason::Error
        && let Some(error_message) = message.error_message.as_mut()
    {
        // Appended, not replaced: retry matching reads the `finish_reason` prefix.
        error_message.push_str(&format!(" (native_finish_reason: {native_reason})"));
    }
}

/// `CLEAN_STOP_NATIVE_REASONS`: the upstream reasons OpenRouter treats as a clean stop.
const CLEAN_STOP_NATIVE_REASONS: [&str; 9] = [
    "stop",
    "end_turn",
    "stop_sequence",
    "eos",
    "complete",
    "completed",
    "pause_turn",
    "compaction",
    "end_of_stream",
];

/// `flagOpenRouterEmptyStop`: turn an empty `stop` whose native reason is not a clean one into an error.
fn flag_open_router_empty_stop(message: &mut AssistantMessage, native_reason: &str) {
    if message.stop_reason != StopReason::Stop
        || CLEAN_STOP_NATIVE_REASONS
            .iter()
            .any(|clean| clean.eq_ignore_ascii_case(native_reason))
    {
        return;
    }
    let has_visible_output = message.content.iter().any(|block| match block {
        AssistantContent::ToolCall(_) => true,
        AssistantContent::Text(text) => !js::trim(&text.text).is_empty(),
        AssistantContent::Thinking(_) => false,
    });
    if has_visible_output {
        return;
    }
    message.stop_reason = StopReason::Error;
    message.error_message = Some(format!(
        "OpenRouter returned an empty response (native_finish_reason: {native_reason})"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;
    use pi_ai_core::json::OrderedMap;
    use pi_ai_core::message::{UserContent, UserMessage, UserRole};

    fn model(json: &str) -> Model {
        serde_json::from_str(json).expect("model")
    }

    fn gpt5() -> Model {
        model(
            r#"{"id":"gpt-5","name":"GPT-5","api":"openai-completions","provider":"openai",
                "baseUrl":"https://api.openai.com/v1","input":["text","image"],
                "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
                "reasoning":false,"contextWindow":400000,"maxTokens":128000}"#,
        )
    }

    fn context() -> Context {
        Context {
            system_prompt: None,
            messages: vec![Message::User(UserMessage {
                role: UserRole::User,
                content: UserContent::Text("Hello".to_string()),
                timestamp: JsNumber::from(1_700_000_000_000i64),
                extra: Extra::new(),
            })],
            tools: None,
            extra: Extra::new(),
        }
    }

    fn options() -> OpenAICompletionsOptions {
        OpenAICompletionsOptions {
            api_key: Some("test-key".to_string()),
            max_tokens: Some(JsNumber::from(100i64)),
            ..OpenAICompletionsOptions::default()
        }
    }

    fn build(model: &Model, options: Option<&OpenAICompletionsOptions>) -> HttpRequest {
        build_request(
            model,
            &context(),
            options,
            FixedClock::new(0.0).clock(),
            Some(&runtime()),
            &RequestHooks::default(),
        )
        .expect("request")
    }

    fn runtime() -> Runtime {
        Runtime::new("linux", "x64", Some(("node", "v26.7.0")))
    }

    #[test]
    fn the_url_is_the_sdks_concatenation() {
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        // One trailing slash is dropped, so both spellings agree.
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/chat/completions"
        );
        // Two are not: only one is dropped, and the path supplies its own.
        assert_eq!(
            chat_completions_url("https://api.openai.com/v1//"),
            "https://api.openai.com/v1//chat/completions"
        );
    }

    #[test]
    fn the_headers_are_sorted_and_carry_the_sdk_set() {
        let request = build(&gpt5(), Some(&options()));
        // A `Headers` sorts by lowercased name, so `accept` leads although the SDK set it last.
        let names: Vec<&str> = request.headers.keys().collect();
        assert_eq!(
            names,
            vec![
                "accept",
                "authorization",
                "content-type",
                "user-agent",
                "x-stainless-arch",
                "x-stainless-lang",
                "x-stainless-os",
                "x-stainless-package-version",
                "x-stainless-retry-count",
                "x-stainless-runtime",
                "x-stainless-runtime-version"
            ]
        );
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer test-key")
        );
        assert_eq!(
            request.headers.get("user-agent").map(String::as_str),
            Some("pi/1.6.1 (linux; node/v26.7.0; x64)")
        );
        assert_eq!(
            request.headers.get("x-stainless-os").map(String::as_str),
            Some("Linux")
        );
    }

    #[test]
    fn a_timeout_adds_the_stainless_timeout_header_in_whole_seconds() {
        let mut options = options();
        options.timeout_ms = Some(JsNumber::from(4500i64));
        let request = build(&gpt5(), Some(&options));
        assert_eq!(
            request
                .headers
                .get("x-stainless-timeout")
                .map(String::as_str),
            Some("4")
        );
    }

    #[test]
    fn a_custom_header_overrides_the_sdk_default_but_not_the_content_type() {
        let mut options = options();
        let mut headers = OrderedMap::new();
        headers.insert("Authorization", Some("Bearer mine".to_string()));
        headers.insert("Content-Type", Some("text/plain".to_string()));
        headers.insert("accept", None);
        options.headers = Some(headers);
        let request = build(&gpt5(), Some(&options));
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer mine")
        );
        // The SDK sets the body headers after the adapter's record, so `content-type` wins.
        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(request.headers.get("accept"), None);
    }

    #[test]
    fn a_null_user_agent_removes_the_identity_header() {
        // `user-agent: null` deletes the name after the merge, so the SDK's own default is removed
        // too and the request carries none. `content-type` is the exception: the body headers set it
        // after the override map, which is the SDK's order.
        let mut options = options();
        let mut headers = OrderedMap::new();
        headers.insert("user-agent", None);
        headers.insert("content-type", None);
        options.headers = Some(headers);
        let request = build(&gpt5(), Some(&options));
        assert_eq!(request.headers.get("user-agent"), None);
        assert_eq!(
            request.headers.get("content-type").map(String::as_str),
            Some("application/json")
        );
    }

    #[test]
    fn an_auth_header_is_enough_and_a_missing_key_is_the_original_message() {
        let mut headers = OrderedMap::new();
        headers.insert("authorization", Some("Bearer x".to_string()));
        let options = OpenAICompletionsOptions {
            headers: Some(headers),
            ..OpenAICompletionsOptions::default()
        };
        let request = build(&gpt5(), Some(&options));
        // `getClientApiKey` substitutes `unused` when a header carries auth.
        assert_eq!(
            request.headers.get("authorization").map(String::as_str),
            Some("Bearer x")
        );

        let error = build_request(
            &gpt5(),
            &context(),
            None,
            FixedClock::new(0.0).clock(),
            None,
            &RequestHooks::default(),
        )
        .unwrap_err();
        assert_eq!(error, "No API key for provider: openai");
    }

    #[test]
    fn the_body_order_is_the_parameter_objects_declaration_order() {
        let request = build(&gpt5(), Some(&options()));
        assert_eq!(
            request.body,
            r#"{"model":"gpt-5","messages":[{"role":"user","content":"Hello"}],"stream":true,"stream_options":{"include_usage":true},"store":false,"max_completion_tokens":100}"#
        );
    }

    #[test]
    fn a_prompt_cache_key_is_clamped_to_sixty_four_code_points() {
        assert_eq!(clamp_prompt_cache_key(None), None);
        assert_eq!(
            clamp_prompt_cache_key(Some("short")),
            Some("short".to_string())
        );
        let long = "a".repeat(100);
        assert_eq!(
            clamp_prompt_cache_key(Some(&long)).map(|key| key.len()),
            Some(64)
        );
        // Code points, not bytes: an emoji is one character and four bytes.
        let emoji = "🙈".repeat(70);
        assert_eq!(
            clamp_prompt_cache_key(Some(&emoji)).map(|key| key.chars().count()),
            Some(64)
        );
    }

    #[test]
    fn a_pipe_id_is_sanitised_and_shortened_with_a_hash() {
        assert_eq!(normalize_tool_call_id("openai", "call_1"), "call_1");
        // `{call_id}|{item_id}` with both halves sanitised.
        assert_eq!(
            normalize_tool_call_id("openai", "call_a|item/b"),
            "call_a_item_b"
        );
        // An empty item part leaves the call id alone.
        assert_eq!(normalize_tool_call_id("openai", "call_a|"), "call_a");
        // Over 40 characters it is shortened to `prefix_8chars`.
        let long = format!("call_a|{}", "i".repeat(60));
        let renamed = normalize_tool_call_id("openai", &long);
        assert!(renamed.len() <= 40, "{renamed}");
        assert_eq!(renamed.rfind('_'), Some(renamed.len() - 9));
        // Only OpenAI truncates a plain id at 40; another provider's is left alone.
        let plain = "a".repeat(50);
        assert_eq!(normalize_tool_call_id("openai", &plain).len(), 40);
        assert_eq!(normalize_tool_call_id("groq", &plain).len(), 50);
    }

    #[test]
    fn stop_reasons_map_and_an_unknown_one_reports_itself() {
        assert_eq!(map_stop_reason("stop"), (StopReason::Stop, None));
        assert_eq!(map_stop_reason("end"), (StopReason::Stop, None));
        assert_eq!(map_stop_reason("length"), (StopReason::Length, None));
        assert_eq!(map_stop_reason("tool_calls"), (StopReason::ToolUse, None));
        assert_eq!(
            map_stop_reason("function_call"),
            (StopReason::ToolUse, None)
        );
        assert_eq!(
            map_stop_reason("content_filter"),
            (
                StopReason::Error,
                Some("Provider finish_reason: content_filter".to_string())
            )
        );
    }

    #[test]
    fn usage_subtracts_both_cache_counts_and_always_reports_reasoning() {
        let model = gpt5();
        let raw = JsonValue::parse(
            r#"{"prompt_tokens":100,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":30,"cache_write_tokens":10},"completion_tokens_details":{"reasoning_tokens":5}}"#,
        )
        .expect("usage");
        let usage = parse_chunk_usage(&model, &raw);
        assert_eq!(usage.input.get(), 60.0);
        assert_eq!(usage.output.get(), 20.0);
        assert_eq!(usage.cache_read.get(), 30.0);
        assert_eq!(usage.cache_write.get(), 10.0);
        assert_eq!(usage.reasoning.map(JsNumber::get), Some(5.0));
        assert_eq!(usage.total_tokens.get(), 120.0);
        assert_eq!(usage.cost.total_from_provider, Some(false));

        // No breakdown at all still writes `reasoning: 0`, which the original's object literal does.
        let bare = JsonValue::parse(r#"{"prompt_tokens":1,"completion_tokens":2}"#).expect("usage");
        assert_eq!(
            parse_chunk_usage(&model, &bare)
                .reasoning
                .map(JsNumber::get),
            Some(0.0)
        );
    }

    #[test]
    fn an_openrouter_cost_replaces_the_estimate_only_when_it_is_complete() {
        let model = model(
            r#"{"id":"m","name":"M","api":"openai-completions","provider":"openrouter",
                "baseUrl":"https://openrouter.ai/api/v1","input":["text"],
                "cost":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0},
                "reasoning":false,"contextWindow":1000,"maxTokens":100}"#,
        );
        let direct = JsonValue::parse(
            r#"{"prompt_tokens":10,"completion_tokens":5,"cost":0.002,"is_byok":false}"#,
        )
        .expect("usage");
        let usage = parse_chunk_usage(&model, &direct);
        assert_eq!(usage.cost.total.get(), 0.002);
        assert_eq!(usage.cost.total_from_provider, Some(true));

        // A BYOK report sums the upstream halves when the total is null.
        let byok = JsonValue::parse(
            r#"{"prompt_tokens":10,"completion_tokens":5,"cost":0.002,"is_byok":true,
                "cost_details":{"upstream_inference_cost":null,
                "upstream_inference_prompt_cost":0.0005,
                "upstream_inference_completions_cost":0.0005}}"#,
        )
        .expect("usage");
        assert_eq!(parse_chunk_usage(&model, &byok).cost.total.get(), 0.003);

        // A negative cost is not valid accounting, so the catalog estimate stands.
        let invalid = JsonValue::parse(
            r#"{"prompt_tokens":10,"completion_tokens":5,"cost":-1,"is_byok":false}"#,
        )
        .expect("usage");
        let usage = parse_chunk_usage(&model, &invalid);
        assert_eq!(usage.cost.total_from_provider, Some(false));
        // 10 input at $1/M plus 5 output at $2/M, the catalog estimate, with the same float
        // last bits JavaScript produces.
        assert_eq!(
            usage.cost.total.get(),
            (1.0 / 1_000_000.0) * 10.0 + (2.0 / 1_000_000.0) * 5.0
        );
    }

    #[test]
    fn a_cached_prompt_detail_wins_over_the_deepseek_field() {
        let model = gpt5();
        let both = JsonValue::parse(
            r#"{"prompt_tokens":10,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":4},"prompt_cache_hit_tokens":7}"#,
        )
        .expect("usage");
        assert_eq!(parse_chunk_usage(&model, &both).cache_read.get(), 4.0);
        let deepseek = JsonValue::parse(
            r#"{"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":7}"#,
        )
        .expect("usage");
        assert_eq!(parse_chunk_usage(&model, &deepseek).cache_read.get(), 7.0);
        let kimi =
            JsonValue::parse(r#"{"prompt_tokens":10,"completion_tokens":1,"cached_tokens":3}"#)
                .expect("usage");
        assert_eq!(parse_chunk_usage(&model, &kimi).cache_read.get(), 3.0);
    }

    #[test]
    fn compat_is_detected_from_the_provider_and_url() {
        let zai = model(
            r#"{"id":"glm","name":"G","api":"openai-completions","provider":"zai",
                "baseUrl":"https://api.z.ai/v1","input":["text"],
                "cost":{"input":1,"output":2,"cacheRead":0,"cacheWrite":0},
                "reasoning":true,"contextWindow":1000,"maxTokens":100}"#,
        );
        let compat = get_compat(&zai);
        assert_eq!(compat.max_tokens_field, MaxTokensField::MaxTokens);
        assert_eq!(compat.thinking_format, ThinkingFormat::Zai);
        assert!(!compat.supports_reasoning_effort);
        assert!(!compat.supports_store);

        // An explicit override wins over the detection, in both directions.
        let mut overridden = zai.clone();
        overridden.compat = Some(
            serde_json::from_str(
                r#"{"maxTokensField":"max_completion_tokens","thinkingFormat":"openai"}"#,
            )
            .expect("compat"),
        );
        let compat = get_compat(&overridden);
        assert_eq!(compat.max_tokens_field, MaxTokensField::MaxCompletionTokens);
        assert_eq!(compat.thinking_format, ThinkingFormat::OpenAi);
    }

    #[test]
    fn the_developer_role_is_openais_alone() {
        let mut reasoning = gpt5();
        reasoning.reasoning = true;
        let mut context = context();
        context.system_prompt = Some("sys".to_string());
        let request = build_request(
            &reasoning,
            &context,
            Some(&options()),
            FixedClock::new(0.0).clock(),
            None,
            &RequestHooks::default(),
        )
        .expect("request");
        assert!(
            request
                .body
                .contains(r#"{"role":"developer","content":"sys"}"#),
            "{}",
            request.body
        );

        // Another host's chat template rejects `developer`, so it gets `system`.
        let mut other = reasoning.clone();
        other.provider = ProviderId::from("groq".to_string());
        other.base_url = "https://api.groq.com/openai/v1".to_string();
        let request = build_request(
            &other,
            &context,
            Some(&options()),
            FixedClock::new(0.0).clock(),
            None,
            &RequestHooks::default(),
        )
        .expect("request");
        assert!(
            request
                .body
                .contains(r#"{"role":"system","content":"sys"}"#),
            "{}",
            request.body
        );
    }

    #[test]
    fn a_streamed_text_block_opens_once_and_closes_with_its_text() {
        let model = gpt5();
        let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
        let mut state = StreamState::new(&model, JsNumber::from(0i64), HashMap::new());
        state.chunk(
            &JsonValue::parse(r#"{"id":"c","choices":[{"index":0,"delta":{"content":"Hel"}}]}"#)
                .expect("chunk"),
            &mut None,
            &sender,
        );
        state.chunk(
            &JsonValue::parse(
                r#"{"id":"c","choices":[{"index":0,"delta":{"content":"lo"},"finish_reason":"stop"}]}"#,
            )
            .expect("chunk"),
            &mut None,
            &sender,
        );
        state.finish_all(&sender);
        // The events are queued, so they are read with the stream's own `next`.
        let mut types: Vec<&str> = Vec::new();
        while let Some(event) = stream.next() {
            types.push(event.type_name());
        }
        assert_eq!(
            types,
            vec!["text_start", "text_delta", "text_delta", "text_end"]
        );
        assert_eq!(state.output.stop_reason, StopReason::Stop);
    }

    #[test]
    fn the_clock_is_the_message_timestamp() {
        let fixed = FixedClock::new(1_700_000_000_123.0);
        let message = pending_message(&gpt5(), fixed.clock().now());
        assert_eq!(message.timestamp.get(), 1_700_000_000_123.0);
    }
}
