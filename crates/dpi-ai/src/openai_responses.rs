// The OpenAI Responses adapter: `api/openai-responses.ts` and the shared half of
// `api/openai-responses-shared.ts`.
//
// The original talks to the API through the official `openai` SDK, so the wire form has two layers:
// the adapter's own parameter object (`buildParams`) and the SDK's request construction (URL join,
// header merge, SSE framing). Both are observable, so both are reproduced: the URL join, header
// merge and `x-stainless-*` telemetry come from [`crate::openai_sdk`], the same layer the
// chat-completions adapter uses.
//
// ## The request
//
// ```text
// POST <baseUrl>/responses
// accept: application/json
// authorization: Bearer ***            (absent when the caller supplied only header auth)
// content-type: application/json
// user-agent: <identity>
// [session-id, x-client-request-id]     (sessionAffinityFormat "openai")
// [x-session-id]                        (sessionAffinityFormat "openrouter")
// x-stainless-arch|lang|os|package-version|retry-count|runtime|runtime-version
// <attribution headers>, <model.headers>, <copilot headers>, then options.headers>
//
// {"model":…,"input":[…],"stream":true,[prompt_cache_key],[prompt_cache_retention],
//  [prompt_cache_options],"store":false,[max_output_tokens],[temperature],[service_tier],
//  [tools],[tool_choice],[reasoning],[include],<sampling parameters>}
// ```
//
// The body's member order is the parameter object's declaration order, then the sampling
// parameters, which `Object.assign` merges last so they win over every named field. `serde_json`'s
// map sorts, so the body is assembled member by member through
// [`dpi_ai_core::json::JsonObject`], which keeps insertion order, `JSON.stringify`'s integer-key
// rule and `JsNumber`'s number text.
//
// ## `input` is a list of items, not messages
//
// The Responses API takes an item list: `message`, `function_call`, `custom_tool_call`,
// `function_call_output`, `custom_tool_call_output`, `additional_tools`, `tool_search_call`,
// `tool_search_output`, `configuration_update`, and replayed `reasoning` items. Tool declarations
// live in a top-level `tools` field rather than being folded into a message. A replay therefore
// has to reconstruct each item *in the shape OpenAI returned it*: a reasoning block is replayed as
// the item its `thinkingSignature` holds, a text block as a `message` item whose id comes from its
// `textSignature`, and a tool call as a `function_call`/`custom_tool_call` pair whose id part must
// match the item type it is replayed as.
//
// ## The stream
//
// Text, reasoning and tool calls arrive as `response.*.delta` events and are finalised by
// `response.output_item.done`; `response.completed`/`response.incomplete` carry the terminal
// status, usage and output items. Two details are easy to lose:
//
//   * **A reasoning item's signature is the item text itself.** `backfillReasoningSignatures` then
//     re-serialises it with `encrypted_content` appended, because Azure can report that field only
//     in the terminal response.
//   * **`response.failed`, an `error` event and a stream that ends without a terminal event are
//     three different messages**, and an unfinished tool call is a fourth.
//
// ## Where this port deliberately differs
//
//   * **The SDK's retry loop is [`crate::retry`].** Each attempt is a fresh request, so
//     `x-stainless-retry-count` stays `0`, as in the original.
//   * **`options.fetch` is [`crate::http::HttpClient`], `AbortSignal` is
//     [`dpi_ai_core::CancelToken`], and the clock is [`crate::clock::Clock`]**; the hooks are
//     [`dpi_ai_core::RequestHooks`].
//   * **The stainless platform headers read a [`dpi_ai_core::Runtime`].** `docs/PLAN.md` forbids a
//     library from reading `process.platform`/`arch`/`version`.
//   * **`effortBaseline: "initial"` is implemented but unused here.** `buildParams` never sets it, so
//     this adapter's `configuration_update` items are emitted for each recorded thinking level. The
//     Codex adapter does set it, and the baseline branch lives in `render_responses_transcript` so a
//     second copy cannot drift.
//
// ## `partial` in a streaming event
//
// The original pushes one mutable `output` object into every event and its consumer copies on
// dequeue, so a recorded `partial` can carry state the turn wrote after the push. The port pushes
// owned values, so its `partial` is the state at push time. The Responses stream awaits nothing
// between a mutation and its push, and the recorded fixture's copies were taken at push time too,
// so every case matches; `openai_responses_oracle` asserts that its `PARTIAL_ALIASING_CASES` list
// stays empty rather than quietly tolerating a difference.

use std::collections::HashMap;

use dpi_ai_core::content::{
    AssistantContent, TextKind, ThinkingKind, ToolCall, ToolCallKind, UserContentBlock,
};
use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::message::{Message, UserContent};
use dpi_ai_core::model::{CacheRetention, Model, ModelInputModality, ModelThinkingLevel};
use dpi_ai_core::provider_options::{
    ReasoningSummarySetting, ResponsesReasoningEffort, ResponsesToolChoice,
    ResponsesToolChoicePreset, ServiceTier,
};
use dpi_ai_core::stream::{AssistantMessageEventStream, ErrorReason, StreamTiming};
use dpi_ai_core::tool::Tool;
use dpi_ai_core::{
    Api, AssistantMessage, AssistantMessageEvent, Context, DoneReason, Extra, JsNumber,
    OpenAIResponsesOptions, ProviderId, ProviderResponse, RequestHooks, Runtime, StopReason,
    StreamSender, TextContent, ThinkingContent, TranscriptContext, Usage, UsageCost,
};

use crate::clock::Clock;
use crate::constrained_sampling::{
    GrammarToolInputJsonBuffer, StrictDecision, append_grammar_tool_input_json_delta,
    close_grammar_tool_input_json, create_grammar_tool_input_properties, get_grammar_tool_input,
    json_schema_tool_parameters, resolve_grammar_constrained_sampling,
    resolve_json_schema_strict_sampling, short_hash, strict_mode_error,
};
use crate::error_body::MAX_PROVIDER_ERROR_BODY_CHARS;
use crate::headers::Headers;
use crate::http::{BodyStream, HttpClient, HttpError, HttpRequest, HttpResponse};
use crate::identity::{get_identity_headers, target_of};
use crate::js;
use crate::models::{calculate_cost, clamp_thinking_level, resolve_sampling_params};
use crate::openai_completions::sanitize_surrogates;
use crate::openai_prompt_cache::clamp_openai_prompt_cache_key;
use crate::openai_sdk;
use crate::retry::{Jitter, ProviderRetryOptions, TokioSleeper, retry_provider_request};
use crate::sse::SseDecoder;

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "openai-responses";

/// `OPENAI_TOOL_CALL_PROVIDERS`: the providers whose call ids carry the Responses item id form.
const OPENAI_TOOL_CALL_PROVIDERS: [&str; 3] = ["openai", "openai-codex", "opencode"];

/// `OPENAI_RESPONSES_MIN_OUTPUT_TOKENS`: the API rejects `max_output_tokens` below this.
const MIN_OUTPUT_TOKENS: f64 = 16.0;

/// Where a ChatGPT subscription's usage lives, appended to its limit error.
const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/settings/usage";

/// The workspace-limit hint, appended when the subscription's per-user workspace cap is hit.
const CHATGPT_WORKSPACE_LIMIT_HINT: &str = "You've reached your ChatGPT workspace's usage limit. Ask your workspace admin to increase it at admin.openai.com → Workspace → Usage limits.";

/// `CONFIGURATION_UPDATE_REQUEST_EFFORT`: the fixed `reasoning.effort` while
/// `configuration_update` items carry the thinking level.
const CONFIGURATION_UPDATE_REQUEST_EFFORT: &str = "medium";

/// `getResponsesToolSupport`'s "changes" notice, before every later tools item.
const INCREMENTAL_TOOLS_NOTICE: &str = "This is an incremental tools update. Previously declared tools remain available unless explicitly marked unavailable. A tool declared again here is available again, and its latest definition replaces the earlier one.";

/// How a provider varies the shared Responses request.
///
/// The original has a separate `buildParams` for Azure, and the difference is behavioural, not only
/// member order: Azure sends `max_output_tokens` and `temperature` without the compat gate the plain
/// adapter applies, ignores `cacheRetention` for the cache key, and has no `prompt_cache_retention`
/// or `prompt_cache_options` fields. Carrying those three facts here lets one builder serve both
/// without copying 150 lines, which is where the two copies would drift.
#[derive(Clone, Debug)]
pub struct WireProfile {
    /// The `model` member's value, when it is not the model id. Azure sends the deployment name.
    pub model_field: Option<String>,
    /// Azure's parameter rules: ungated sampling fields, no cache-retention fields.
    pub azure_params: bool,
    /// A complete request URL, when the provider does not simply append `/responses`.
    pub url: Option<String>,
    /// Send the credential as `api-key: <key>` instead of `authorization: Bearer <key>`.
    pub api_key_header: bool,
    /// The `supportsStrictMode` default when the model names none: Azure uses `true`, plain `false`.
    pub strict_mode_default: Option<bool>,
    /// Whether the session-affinity headers are sent. Azure's client sets none.
    pub session_affinity_headers: bool,
}

impl Default for WireProfile {
    /// The plain adapter's wire: no overrides, and the session-affinity headers are sent.
    ///
    /// `session_affinity_headers` is `true` here rather than derived, because a derived `false`
    /// silently changes the plain adapter's headers - the plain oracle caught exactly that.
    fn default() -> Self {
        Self {
            model_field: None,
            azure_params: false,
            url: None,
            api_key_header: false,
            strict_mode_default: None,
            session_affinity_headers: true,
        }
    }
}

/// The compat rules and wire profile a request path reads together.
///
/// Bundled rather than passed separately because they travel through every builder and together
/// push two of them past the argument limit.
pub struct WireContext<'a> {
    /// The model's compat rules, already adjusted by the wire profile.
    pub compat: &'a Compat,
    /// How this provider varies the wire.
    pub wire: &'a WireProfile,
}

/// Everything one request needs besides the model, the context and the options.
#[derive(Clone)]
pub struct OpenAIResponsesRequest {
    /// The client to send through.
    pub http: std::sync::Arc<dyn HttpClient>,
    /// The clock for the message timestamp and the diagnostic stamps.
    pub clock: Clock,
    /// The caller's hooks.
    pub hooks: RequestHooks,
    /// The runtime description: the `User-Agent` and the SDK's platform headers both read it.
    pub runtime: Option<Runtime>,
    /// How this provider varies the shared request.
    pub wire: WireProfile,
}

impl std::fmt::Debug for OpenAIResponsesRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenAIResponsesRequest")
            .field("clock", &self.clock)
            .field("hooks", &self.hooks)
            .field("runtime", &self.runtime)
            .finish()
    }
}

/// `sessionAffinityFormat`: which headers carry the session id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionAffinityFormat {
    /// `session-id` and `x-client-request-id`.
    OpenAi,
    /// Only `x-client-request-id`.
    OpenAiNoSession,
    /// `x-session-id`.
    OpenRouter,
}

/// `promptCacheKeyMode`: `"auto"` sends `prompt_cache_key`, `"disabled"` never does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptCacheKeyMode {
    /// Send the key when there is one.
    Auto,
    /// Never send it.
    Disabled,
}

/// `getCompat`'s resolved form: `Required<OpenAIResponsesCompat>`.
#[derive(Clone, Debug)]
pub struct Compat {
    /// Whether a reasoning model's instruction messages use the `developer` role.
    pub supports_developer_role: bool,
    /// Whether later system messages are sent in place instead of folded into the leading prompt.
    pub supports_mid_convo_system_messages: bool,
    /// Which headers carry the session id.
    pub session_affinity_format: SessionAffinityFormat,
    /// Whether `prompt_cache_key` is sent.
    pub prompt_cache_key_mode: PromptCacheKeyMode,
    /// Whether the long cache-retention tier is understood.
    pub supports_long_cache_retention: bool,
    /// Whether `strict` is accepted on a function tool.
    pub supports_strict_mode: bool,
    /// Whether a grammar tool becomes a `custom` tool.
    pub supports_open_ai_grammar_tools: bool,
    /// Whether `additional_tools` items are understood.
    pub supports_additional_tools: bool,
    /// Whether synthetic tool search items are understood.
    pub supports_tool_search: bool,
    /// Whether `prompt_cache_options` is understood.
    pub supports_explicit_prompt_cache_mode: bool,
    /// Whether `max_output_tokens` is understood.
    pub supports_max_output_tokens: bool,
    /// Whether `configuration_update` items are understood.
    pub supports_mid_convo_effort: bool,
}

/// `detectSessionAffinityFormat`: OpenRouter by provider or host, OpenAI otherwise.
fn detect_session_affinity_format(model: &Model) -> SessionAffinityFormat {
    if model.provider.as_str() == "openrouter" || model.base_url.contains("openrouter.ai") {
        SessionAffinityFormat::OpenRouter
    } else {
        SessionAffinityFormat::OpenAi
    }
}

fn compat_bool(compat: &JsonObject, key: &str) -> Option<bool> {
    compat.get(key).and_then(JsonValue::as_bool)
}

/// `getCompat`: the model's overrides, with this API's defaults.
#[must_use]
pub fn get_compat(model: &Model) -> Compat {
    let detected = detect_session_affinity_format(model);
    let Some(compat) = model.compat.as_ref() else {
        return Compat {
            supports_developer_role: true,
            supports_mid_convo_system_messages: false,
            session_affinity_format: detected,
            prompt_cache_key_mode: PromptCacheKeyMode::Auto,
            supports_long_cache_retention: true,
            supports_strict_mode: false,
            supports_open_ai_grammar_tools: false,
            supports_additional_tools: false,
            supports_tool_search: false,
            supports_explicit_prompt_cache_mode: false,
            supports_max_output_tokens: true,
            supports_mid_convo_effort: false,
        };
    };
    let or = |key: &str, fallback: bool| compat_bool(compat, key).unwrap_or(fallback);
    Compat {
        supports_developer_role: or("supportsDeveloperRole", true),
        supports_mid_convo_system_messages: or("supportsMidConvoSystemMessages", false),
        session_affinity_format: match compat
            .get("sessionAffinityFormat")
            .and_then(JsonValue::as_str)
        {
            Some("openrouter") => SessionAffinityFormat::OpenRouter,
            Some("openai-nosession") => SessionAffinityFormat::OpenAiNoSession,
            Some("openai") => SessionAffinityFormat::OpenAi,
            _ => detected,
        },
        prompt_cache_key_mode: match compat.get("promptCacheKeyMode").and_then(JsonValue::as_str) {
            Some("disabled") => PromptCacheKeyMode::Disabled,
            _ => PromptCacheKeyMode::Auto,
        },
        supports_long_cache_retention: or("supportsLongCacheRetention", true),
        supports_strict_mode: or("supportsStrictMode", false),
        supports_open_ai_grammar_tools: or("supportsOpenAIGrammarTools", false),
        supports_additional_tools: or("supportsAdditionalTools", false),
        supports_tool_search: or("supportsToolSearch", false),
        supports_explicit_prompt_cache_mode: or("supportsExplicitPromptCacheMode", false),
        supports_max_output_tokens: or("supportsMaxOutputTokens", true),
        supports_mid_convo_effort: or("supportsMidConvoEffort", false),
    }
}

/// `isChatGPTSignIn`: a credential that is not an OpenAI API key, sent straight to OpenAI.
fn is_chatgpt_sign_in(model: &Model, api_key: Option<&str>) -> bool {
    model.provider.as_str() == "openai"
        && model.base_url == "https://api.openai.com/v1"
        && api_key.is_some_and(|key| !key.starts_with("sk-"))
}

/// `resolveCacheRetention`: the caller's value, else the legacy `DPI_CACHE_RETENTION` opt-in.
fn resolve_cache_retention(
    cache_retention: Option<CacheRetention>,
    env: Option<&dpi_ai_core::ProviderEnv>,
) -> CacheRetention {
    if let Some(cache_retention) = cache_retention {
        return cache_retention;
    }
    if crate::dpi_messages::provider_env_value("DPI_CACHE_RETENTION", env).as_deref()
        == Some("long")
    {
        CacheRetention::Long
    } else {
        CacheRetention::Short
    }
}

/// `getPromptCacheRetention`: the legacy `24h` field, when the explicit mode is unavailable.
fn prompt_cache_retention(
    compat: &Compat,
    cache_retention: CacheRetention,
) -> Option<&'static str> {
    (cache_retention == CacheRetention::Long
        && compat.supports_long_cache_retention
        && !compat.supports_explicit_prompt_cache_mode)
        .then_some("24h")
}

/// `getPromptCacheOptions`: the explicit `mode`/`ttl` object, when the API understands it.
fn prompt_cache_options(compat: &Compat, cache_retention: CacheRetention) -> Option<JsonValue> {
    if !compat.supports_explicit_prompt_cache_mode {
        return None;
    }
    let mut options = JsonObject::new();
    if cache_retention == CacheRetention::None {
        options.insert("mode", JsonValue::from("explicit"));
        return Some(JsonValue::Object(options));
    }
    if cache_retention == CacheRetention::Long && compat.supports_long_cache_retention {
        options.insert("ttl", JsonValue::from("30m"));
        return Some(JsonValue::Object(options));
    }
    None
}

/// `getConfigurationUpdateEffort`: the effort sent in `configuration_update` items, when they are
/// used at all.
fn configuration_update_effort(
    model: &Model,
    options: Option<&OpenAIResponsesOptions>,
    compat: &Compat,
) -> Option<String> {
    if !compat.supports_mid_convo_effort
        || options
            .and_then(|options| options.reasoning_effort)
            .is_none()
        || is_chatgpt_sign_in(
            model,
            options.and_then(|options| options.api_key.as_deref()),
        )
    {
        return None;
    }
    let level = options.and_then(|options| options.reasoning_effort)?;
    Some(model_level_value(model, level).unwrap_or_else(|| effort_name(level).to_string()))
}

/// The wire name of a requested effort.
fn effort_name(effort: ResponsesReasoningEffort) -> &'static str {
    match effort {
        ResponsesReasoningEffort::Minimal => "minimal",
        ResponsesReasoningEffort::Low => "low",
        ResponsesReasoningEffort::Medium => "medium",
        ResponsesReasoningEffort::High => "high",
        ResponsesReasoningEffort::Xhigh => "xhigh",
        ResponsesReasoningEffort::Max => "max",
    }
}

/// `model.thinkingLevelMap?.[level]`, ignoring a `null` entry (which `??` also ignores).
fn model_level_value(model: &Model, level: ResponsesReasoningEffort) -> Option<String> {
    level_slot(model, effort_name(level))
}

/// The mapped value of a thinking level, with `Some(None)` (an explicit `null`) reported as `None`.
fn level_slot(model: &Model, name: &str) -> Option<String> {
    let map = model.thinking_level_map.as_ref()?;
    let slot = match name {
        "off" => &map.off,
        "minimal" => &map.minimal,
        "low" => &map.low,
        "medium" => &map.medium,
        "high" => &map.high,
        "xhigh" => &map.xhigh,
        _ => &map.max,
    };
    slot.as_ref().and_then(|value| value.clone())
}

/// Whether `model.thinkingLevelMap?.off` is an explicit `null`, which suppresses the `none` effort.
fn off_level_is_null(model: &Model) -> bool {
    model
        .thinking_level_map
        .as_ref()
        .and_then(|map| map.off.as_ref())
        .is_some_and(Option::is_none)
}

/// `encodeTextSignatureV1`: the JSON text a text block's `textSignature` carries.
fn encode_text_signature_v1(id: Option<&str>, phase: Option<&str>) -> String {
    let mut payload = JsonObject::new();
    payload.insert("v", JsonValue::from(1i64));
    if let Some(id) = id {
        payload.insert("id", JsonValue::from(id));
    }
    if let Some(phase) = phase.filter(|phase| !phase.is_empty()) {
        payload.insert("phase", JsonValue::from(phase));
    }
    JsonValue::Object(payload).to_json_text()
}

/// A parsed `textSignature`: the provider id and, when present, the reply phase.
struct ParsedTextSignature {
    id: String,
    phase: Option<String>,
}

/// `parseTextSignature`: the v1 JSON form, or a legacy plain id.
fn parse_text_signature(signature: Option<&str>) -> Option<ParsedTextSignature> {
    let signature = signature.filter(|signature| !signature.is_empty())?;
    if signature.starts_with('{')
        && let Ok(parsed) = JsonValue::parse(signature)
    {
        let is_v1 = parsed
            .get("v")
            .and_then(JsonValue::as_number)
            .is_some_and(|version| version.get() == 1.0);
        if is_v1 && let Some(id) = parsed.get("id").and_then(JsonValue::as_str) {
            let phase = parsed
                .get("phase")
                .and_then(JsonValue::as_str)
                .filter(|phase| *phase == "commentary" || *phase == "final_answer")
                .map(str::to_string);
            return Some(ParsedTextSignature {
                id: id.to_string(),
                phase,
            });
        }
    }
    Some(ParsedTextSignature {
        id: signature.to_string(),
        phase: None,
    })
}

/// `normalizeIdPart`: keep `[a-zA-Z0-9_-]`, cap at 64 units, drop trailing underscores.
fn normalize_id_part(part: &str) -> String {
    let sanitized: String = part
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let normalized = if js::utf16_len(&sanitized) > 64 {
        js::slice_utf16(&sanitized, 0, 64).0
    } else {
        sanitized
    };
    normalized.trim_end_matches('_').to_string()
}

/// `buildForeignResponsesItemId`: a stable `fc_` id for an item that came from another provider.
fn build_foreign_responses_item_id(item_id: &str) -> String {
    let normalized = format!("fc_{}", short_hash(item_id));
    if js::utf16_len(&normalized) > 64 {
        js::slice_utf16(&normalized, 0, 64).0
    } else {
        normalized
    }
}

/// The first two `|`-separated segments of a call id, which is how the original destructures it.
fn split_call_id(id: &str) -> (&str, Option<&str>) {
    let mut parts = id.split('|');
    let call_id = parts.next().unwrap_or(id);
    (call_id, parts.next())
}

/// `normalizeToolCallId`: the id form this API replays.
fn normalize_tool_call_id(id: &str, model: &Model, source: &AssistantMessage) -> String {
    if !OPENAI_TOOL_CALL_PROVIDERS.contains(&model.provider.as_str()) {
        return normalize_id_part(id);
    }
    let (call_id, item_id) = match split_call_id(id) {
        (call_id, Some(item_id)) => (call_id, item_id),
        _ => return normalize_id_part(id),
    };
    let normalized_call_id = normalize_id_part(call_id);
    let is_foreign = source.provider != model.provider || source.api != model.api;
    let mut normalized_item_id = if is_foreign {
        build_foreign_responses_item_id(item_id)
    } else {
        normalize_id_part(item_id)
    };
    if !normalized_item_id.starts_with("fc_") {
        normalized_item_id = normalize_id_part(&format!("fc_{normalized_item_id}"));
    }
    format!("{normalized_call_id}|{normalized_item_id}")
}

/// `convertToolResultOutput`: a tool result is text, or text plus images.
fn convert_tool_result_output(model: &Model, content: &[UserContentBlock]) -> JsonValue {
    let text_result = content
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Text(text) => Some(text.text.clone()),
            UserContentBlock::Image(_) => None,
        })
        .collect::<Vec<String>>()
        .join("\n");
    let images: Vec<&dpi_ai_core::ImageContent> = content
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Image(image) => Some(image),
            UserContentBlock::Text(_) => None,
        })
        .collect();
    let has_text = !js::trim(&text_result).is_empty();

    if images.is_empty() || !model.input.contains(&ModelInputModality::Image) {
        let text = if has_text {
            text_result
        } else if images.is_empty() {
            "(no tool output)".to_string()
        } else {
            "(see attached image)".to_string()
        };
        return JsonValue::from(sanitize_surrogates(&text));
    }

    let mut output = Vec::new();
    if has_text {
        output.push(input_text(&sanitize_surrogates(&text_result)));
    }
    for image in images {
        output.push(input_image(&image.mime_type, &image.data));
    }
    JsonValue::Array(output)
}

/// One `input_text` content item.
fn input_text(text: &str) -> JsonValue {
    let mut item = JsonObject::new();
    item.insert("type", JsonValue::from("input_text"));
    item.insert("text", JsonValue::from(text));
    JsonValue::Object(item)
}

/// One `input_image` content item, as a data URL with automatic detail.
fn input_image(mime_type: &str, data: &str) -> JsonValue {
    let mut item = JsonObject::new();
    item.insert("type", JsonValue::from("input_image"));
    item.insert("detail", JsonValue::from("auto"));
    item.insert(
        "image_url",
        JsonValue::from(format!("data:{mime_type};base64,{data}")),
    );
    JsonValue::Object(item)
}

/// `renderIncrementalToolsNotice`: the guidance before every later tools item.
fn render_incremental_tools_notice(unavailable: &[String]) -> String {
    if unavailable.is_empty() {
        INCREMENTAL_TOOLS_NOTICE.to_string()
    } else {
        format!(
            "{INCREMENTAL_TOOLS_NOTICE}\nStill unavailable: {}.",
            unavailable.join(", ")
        )
    }
}

/// `renderToolRemovalNotice`: the text that announces tools an `additional_tools` model cannot drop.
fn render_tool_removal_notice(names: &[String]) -> String {
    let listed = names
        .iter()
        .map(|name| format!("- {name}"))
        .collect::<Vec<String>>()
        .join("\n");
    format!("The following tools are no longer available. Do not call them:\n{listed}")
}

/// `getResponsesToolSupport`: how this transport can express a tool change after the first request.
fn tool_support(compat: &Compat) -> dpi_ai_core::TranscriptToolSupport {
    if compat.supports_mid_convo_system_messages && compat.supports_additional_tools {
        return dpi_ai_core::TranscriptToolSupport::Changes;
    }
    if compat.supports_tool_search {
        dpi_ai_core::TranscriptToolSupport::Additions
    } else {
        dpi_ai_core::TranscriptToolSupport::None
    }
}

/// `ConvertResponsesToolsOptions`: how a tool declaration is rendered.
///
/// Public because the Codex adapter renders the same declarations with its own `strict` default.
#[derive(Clone, Copy, Debug, Default)]
pub struct ToolOptions {
    /// `strict` for a tool whose own config says nothing: `None` is the original's `undefined`, and
    /// `Some(None)` is an explicit `null`, which the Codex adapter passes so the wire carries
    /// `"strict":null` until a tool's own constrained-sampling config decides.
    pub strict: Option<Option<bool>>,
    /// Whether the API accepts `strict`.
    pub supports_strict_mode: bool,
    /// Whether a grammar tool becomes a `custom` tool.
    pub supports_open_ai_grammar_tools: bool,
    /// Whether the declaration is part of a `tool_search_output` item.
    pub tool_search_result: bool,
}

/// `convertResponsesTools`: the top-level `tools` declarations and in-place tools items.
///
/// Public for the Codex adapter, which converts the declarations `prepareResponsesPrompt` returns.
///
/// # Errors
///
/// The strict-mode error when a tool requires strict mode and its schema cannot be made strict.
pub fn convert_responses_tools(
    tools: &[Tool],
    options: ToolOptions,
) -> Result<Vec<JsonValue>, String> {
    let default_strict = options.strict.unwrap_or(Some(false));
    let mut converted = Vec::with_capacity(tools.len());
    for tool in tools {
        if let Some(grammar) =
            resolve_grammar_constrained_sampling(tool, options.supports_open_ai_grammar_tools)?
        {
            let mut format = JsonObject::new();
            format.insert("type", JsonValue::from("grammar"));
            format.insert("syntax", JsonValue::from(grammar.format.as_str()));
            format.insert("definition", JsonValue::from(grammar.definition));
            let mut declaration = JsonObject::new();
            declaration.insert("type", JsonValue::from("custom"));
            declaration.insert("name", JsonValue::from(tool.name.clone()));
            declaration.insert("description", JsonValue::from(tool.description.clone()));
            declaration.insert("format", JsonValue::Object(format));
            if options.tool_search_result {
                declaration.insert("defer_loading", JsonValue::from(true));
            }
            converted.push(JsonValue::Object(declaration));
            continue;
        }

        // `resolveJsonSchemaStrictSampling(...) ?? defaultStrict`: a tool's own config decides, and
        // `null` is a value that reaches the wire when nothing does.
        let strict = match resolve_json_schema_strict_sampling(tool, options.supports_strict_mode) {
            StrictDecision::Strict => Some(true),
            StrictDecision::NotStrict => default_strict,
            StrictDecision::Impossible => {
                return Err(strict_mode_error(tool, options.supports_strict_mode, None));
            }
        };
        let mut declaration = JsonObject::new();
        declaration.insert("type", JsonValue::from("function"));
        declaration.insert("name", JsonValue::from(tool.name.clone()));
        declaration.insert("description", JsonValue::from(tool.description.clone()));
        declaration.insert(
            "parameters",
            JsonValue::Object(json_schema_tool_parameters(tool, strict == Some(true))),
        );
        if options.tool_search_result {
            declaration.insert("defer_loading", JsonValue::from(true));
        }
        if options.supports_strict_mode {
            declaration.insert(
                "strict",
                match strict {
                    Some(value) => JsonValue::from(value),
                    None => JsonValue::Null,
                },
            );
        }
        converted.push(JsonValue::Object(declaration));
    }
    Ok(converted)
}

/// `ConvertResponsesMessagesOptions`: everything `renderResponsesTranscript` reads.
///
/// Public because the Codex adapter builds its own body from the same item list: it is the second
/// caller of [`prepare_responses_prompt`], with Codex's own tool options.
pub struct PromptOptions<'a> {
    /// The grammar property each grammar tool's input lands in, by tool name.
    pub grammar_tool_input_properties: &'a HashMap<String, String>,
    /// Whether later system messages are sent in place instead of folded into the leading prompt.
    pub supports_mid_convo_system_messages: bool,
    /// Whether `additional_tools` items are understood.
    pub supports_additional_tools: bool,
    /// Whether synthetic tool search items are understood.
    pub supports_tool_search: bool,
    /// How a tool declaration is rendered.
    pub tool_options: ToolOptions,
    /// The effort `configuration_update` items carry, when they are used at all.
    pub configuration_update_effort: Option<&'a str>,
    /// `effortBaseline: "initial"`: the first item pins the request's own effort instead of being
    /// sent, so earlier input keeps the effort its reply was generated with. The plain adapter never
    /// sets it (its header records that as a difference); the Codex adapter always does.
    pub effort_baseline_initial: bool,
}

/// `prepareResponsesPrompt`'s result: the `input` items and the transcript tools for `tools`.
pub struct PreparedPrompt {
    /// The `input` items, in order.
    pub input: Vec<JsonValue>,
    /// The tools the transcript declared, before conversion to wire declarations.
    pub request_tools: Vec<Tool>,
    /// The effort `reasoning.effort` must carry, when the baseline pinned one instead of sending it.
    pub request_effort_baseline: Option<String>,
}

/// `prepareResponsesPrompt`: the item list plus the tool declarations the request carries.
///
/// The plain Responses adapter and the Codex adapter both call it: the two build different request
/// bodies, but the transcript rendering is one implementation, so a replay item cannot drift between
/// them.
pub fn prepare_responses_prompt(
    model: &Model,
    context: &TranscriptContext,
    options: &PromptOptions<'_>,
    clock: Clock,
) -> Result<PreparedPrompt, String> {
    render_responses_transcript(model, context, options, clock)
}

/// `convertResponsesMessages`: only the `input` items, for replay outside a request.
///
/// The Codex adapter's WebSocket continuation sends a later request's input as a delta, and needs the
/// items one assistant message replays as.
pub fn convert_responses_messages(
    model: &Model,
    context: &TranscriptContext,
    options: &PromptOptions<'_>,
    clock: Clock,
) -> Result<Vec<JsonValue>, String> {
    Ok(render_responses_transcript(model, context, options, clock)?.input)
}

/// `renderResponsesTranscript`: transcript messages as Responses input items.
fn render_responses_transcript(
    model: &Model,
    context: &TranscriptContext,
    options: &PromptOptions<'_>,
    clock: Clock,
) -> Result<PreparedPrompt, String> {
    let normalized = dpi_ai_core::transcript::resolve_transcript(
        context,
        Some(options.supports_mid_convo_system_messages),
    );
    let mut normalizer = |id: &str, model: &Model, source: &AssistantMessage| {
        normalize_tool_call_id(id, model, source)
    };
    let transformed = crate::transform_messages::transform_messages(
        &normalized.messages,
        model,
        Some(&mut normalizer),
        clock,
    );
    let support = tool_support(&Compat {
        supports_developer_role: true,
        supports_mid_convo_system_messages: options.supports_mid_convo_system_messages,
        session_affinity_format: SessionAffinityFormat::OpenAi,
        prompt_cache_key_mode: PromptCacheKeyMode::Auto,
        supports_long_cache_retention: true,
        supports_strict_mode: options.tool_options.supports_strict_mode,
        supports_open_ai_grammar_tools: options.tool_options.supports_open_ai_grammar_tools,
        supports_additional_tools: options.supports_additional_tools,
        supports_tool_search: options.supports_tool_search,
        supports_explicit_prompt_cache_mode: false,
        supports_max_output_tokens: true,
        supports_mid_convo_effort: false,
    });
    let transcript_tools =
        dpi_ai_core::transcript_tools::resolve_transcript_tools(&normalized.messages, support);

    let mut messages: Vec<JsonValue> = Vec::new();
    let mut declared_additional_tools = false;
    let mut unavailable_tools: Vec<String> = Vec::new();
    let instruction_role = instruction_role(model);
    let mut updates = ConfigurationUpdates::new(options.effort_baseline_initial);

    let append_system_tool_additions = |messages: &mut Vec<JsonValue>,
                                        message: &dpi_ai_core::SystemMessage,
                                        seed: &str,
                                        declared: &mut bool,
                                        unavailable: &mut Vec<String>|
     -> Result<(), String> {
        let tools = message.tools_added.as_deref().unwrap_or_default();
        for tool in tools {
            unavailable.retain(|name| name != &tool.name);
        }
        if tools.is_empty() {
            return Ok(());
        }
        if support == dpi_ai_core::TranscriptToolSupport::Changes {
            if *declared {
                let mut notice = JsonObject::new();
                notice.insert("role", JsonValue::from(instruction_role));
                notice.insert(
                    "content",
                    JsonValue::from(render_incremental_tools_notice(unavailable)),
                );
                messages.push(JsonValue::Object(notice));
            }
            *declared = true;
            let mut item = JsonObject::new();
            item.insert("type", JsonValue::from("additional_tools"));
            item.insert("role", JsonValue::from("developer"));
            item.insert(
                "tools",
                JsonValue::Array(convert_responses_tools(tools, options.tool_options)?),
            );
            messages.push(JsonValue::Object(item));
            return Ok(());
        }
        if support != dpi_ai_core::TranscriptToolSupport::Additions {
            return Ok(());
        }
        let names: Vec<String> = tools.iter().map(|tool| tool.name.clone()).collect();
        let call_id = format!(
            "dpi_tool_load_{}",
            short_hash(&format!("{seed}:{}", names.join(",")))
        );
        let mut arguments = JsonObject::new();
        arguments.insert("query", JsonValue::from(names.join(" ")));
        arguments.insert("limit", JsonValue::from(JsNumber::from(names.len())));
        let mut call = JsonObject::new();
        call.insert("type", JsonValue::from("tool_search_call"));
        call.insert("call_id", JsonValue::from(call_id.clone()));
        call.insert("execution", JsonValue::from("client"));
        call.insert("status", JsonValue::from("completed"));
        call.insert("arguments", JsonValue::Object(arguments));
        messages.push(JsonValue::Object(call));
        let mut output = JsonObject::new();
        output.insert("type", JsonValue::from("tool_search_output"));
        output.insert("call_id", JsonValue::from(call_id));
        output.insert("execution", JsonValue::from("client"));
        output.insert("status", JsonValue::from("completed"));
        output.insert(
            "tools",
            JsonValue::Array(convert_responses_tools(
                tools,
                ToolOptions {
                    tool_search_result: true,
                    ..options.tool_options
                },
            )?),
        );
        messages.push(JsonValue::Object(output));
        Ok(())
    };

    let mut msg_index = 0usize;
    let mut system_index = 0usize;

    for (source_index, message) in transformed.iter().enumerate() {
        let is_leading_system_message = source_index == 0 && matches!(message, Message::System(_));
        match message {
            Message::System(system) => {
                let anchors_tool_changes = system_index >= transcript_tools.folded_system_messages;
                system_index += 1;
                if anchors_tool_changes {
                    append_system_tool_additions(
                        &mut messages,
                        system,
                        &format!("system:{msg_index}"),
                        &mut declared_additional_tools,
                        &mut unavailable_tools,
                    )?;
                }
                let mut parts = vec![if is_leading_system_message {
                    dpi_ai_core::system_message_text(system)
                } else {
                    dpi_ai_core::render_system_message_update(system)
                }];
                if anchors_tool_changes {
                    let added: Vec<String> = system
                        .tools_added
                        .as_deref()
                        .unwrap_or_default()
                        .iter()
                        .map(|tool| tool.name.clone())
                        .collect();
                    let removed: Vec<String> = system
                        .tools_removed
                        .as_deref()
                        .unwrap_or_default()
                        .iter()
                        .map(|tool| tool.name.clone())
                        .filter(|name| !added.contains(name))
                        .collect();
                    if !removed.is_empty() {
                        parts.push(render_tool_removal_notice(&removed));
                    }
                    // Recorded after this message's additions, whose notice precedes this one.
                    for name in removed {
                        if !unavailable_tools.contains(&name) {
                            unavailable_tools.push(name);
                        }
                    }
                }
                let text = parts
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<String>>()
                    .join("\n\n");
                if !text.is_empty() {
                    let mut item = JsonObject::new();
                    item.insert("role", JsonValue::from(instruction_role));
                    item.insert("content", JsonValue::from(sanitize_surrogates(&text)));
                    messages.push(JsonValue::Object(item));
                }
            }
            Message::User(user) => match &user.content {
                UserContent::Text(text) => {
                    let mut item = JsonObject::new();
                    item.insert("role", JsonValue::from("user"));
                    item.insert(
                        "content",
                        JsonValue::Array(vec![input_text(&sanitize_surrogates(text))]),
                    );
                    messages.push(JsonValue::Object(item));
                }
                UserContent::Blocks(blocks) => {
                    let mut content = Vec::with_capacity(blocks.len());
                    for block in blocks {
                        match block {
                            UserContentBlock::Text(text) => {
                                content.push(input_text(&sanitize_surrogates(&text.text)));
                            }
                            UserContentBlock::Image(image) => {
                                content.push(input_image(&image.mime_type, &image.data));
                            }
                        }
                    }
                    if content.is_empty() {
                        continue;
                    }
                    let mut item = JsonObject::new();
                    item.insert("role", JsonValue::from("user"));
                    item.insert("content", JsonValue::Array(content));
                    messages.push(JsonValue::Object(item));
                }
            },
            Message::Assistant(assistant) => {
                let mut output: Vec<JsonValue> = Vec::new();
                let same_provider_and_api =
                    assistant.provider == model.provider && assistant.api == model.api;
                let same_model = same_provider_and_api && assistant.model == model.id;
                let different_model = same_provider_and_api && assistant.model != model.id;
                let mut text_block_index = 0usize;

                for block in &assistant.content {
                    match block {
                        AssistantContent::Thinking(thinking) => {
                            if let Some(signature) = &thinking.thinking_signature {
                                // Replayed verbatim: the item is whatever the signature holds.
                                let item = JsonValue::parse(signature)
                                    .map_err(|error| error.to_string())?;
                                output.push(item);
                            }
                        }
                        AssistantContent::Text(text) => {
                            let parsed = parse_text_signature(text.text_signature.as_deref());
                            let fallback = if text_block_index == 0 {
                                format!("msg_pi_{msg_index}")
                            } else {
                                format!("msg_pi_{msg_index}_{text_block_index}")
                            };
                            text_block_index += 1;
                            let msg_id = match parsed.as_ref().map(|parsed| parsed.id.as_str()) {
                                Some(id) if !id.is_empty() => {
                                    if js::utf16_len(id) > 64 {
                                        format!("msg_{}", short_hash(id))
                                    } else {
                                        id.to_string()
                                    }
                                }
                                _ => fallback,
                            };
                            let mut content = JsonObject::new();
                            content.insert("type", JsonValue::from("output_text"));
                            content
                                .insert("text", JsonValue::from(sanitize_surrogates(&text.text)));
                            content.insert("annotations", JsonValue::Array(Vec::new()));
                            let mut item = JsonObject::new();
                            item.insert("type", JsonValue::from("message"));
                            item.insert("role", JsonValue::from("assistant"));
                            item.insert(
                                "content",
                                JsonValue::Array(vec![JsonValue::Object(content)]),
                            );
                            item.insert("status", JsonValue::from("completed"));
                            item.insert("id", JsonValue::from(msg_id));
                            if let Some(phase) =
                                parsed.as_ref().and_then(|parsed| parsed.phase.clone())
                            {
                                item.insert("phase", JsonValue::from(phase));
                            }
                            output.push(JsonValue::Object(item));
                        }
                        AssistantContent::ToolCall(call) => {
                            let (call_id, item_id_raw) = split_call_id(&call.id);
                            let custom_input_property =
                                options.grammar_tool_input_properties.get(&call.name);
                            let prefix = if custom_input_property.is_some() {
                                "ctc_"
                            } else {
                                "fc_"
                            };
                            let item_id = item_id_raw
                                .filter(|_| !different_model)
                                .filter(|item_id| item_id.starts_with(prefix));
                            let mut item = JsonObject::new();
                            let item_type = if custom_input_property.is_some() {
                                "custom_tool_call"
                            } else {
                                "function_call"
                            };
                            item.insert("type", JsonValue::from(item_type));
                            if let Some(item_id) = item_id {
                                item.insert("id", JsonValue::from(item_id));
                            }
                            item.insert("call_id", JsonValue::from(call_id));
                            item.insert("name", JsonValue::from(call.name.clone()));
                            item.insert("status", JsonValue::from("completed"));
                            if same_model && let Some(namespace) = &call.namespace {
                                item.insert("namespace", JsonValue::from(namespace.clone()));
                            }
                            if let Some(property) = custom_input_property {
                                item.insert(
                                    "input",
                                    JsonValue::from(sanitize_surrogates(&get_grammar_tool_input(
                                        &call.name,
                                        &call.arguments,
                                        property,
                                    )?)),
                                );
                            } else {
                                item.insert(
                                    "arguments",
                                    JsonValue::from(
                                        JsonValue::Object(call.arguments.clone()).to_json_text(),
                                    ),
                                );
                            }
                            output.push(JsonValue::Object(item));
                        }
                    }
                }
                if output.is_empty() {
                    continue;
                }
                if options.configuration_update_effort.is_some()
                    && same_model
                    && let Some(level) = &assistant.provider_thinking_level
                {
                    updates.push(&mut messages, level);
                }
                messages.extend(output);
            }
            Message::ToolResult(result) => {
                let (call_id, _) = split_call_id(&result.tool_call_id);
                let output = convert_tool_result_output(model, &result.content);
                let mut item = JsonObject::new();
                item.insert(
                    "type",
                    JsonValue::from(
                        if options
                            .grammar_tool_input_properties
                            .contains_key(&result.tool_name)
                        {
                            "custom_tool_call_output"
                        } else {
                            "function_call_output"
                        },
                    ),
                );
                item.insert("call_id", JsonValue::from(call_id));
                item.insert("output", output);
                messages.push(JsonValue::Object(item));
            }
        }
        if !is_leading_system_message {
            msg_index += 1;
        }
    }
    if let Some(effort) = options.configuration_update_effort {
        updates.push(&mut messages, effort);
    }

    Ok(PreparedPrompt {
        input: messages,
        request_tools: transcript_tools.request_tools,
        request_effort_baseline: updates.request_effort_baseline,
    })
}

/// The `configuration_update` items one request carries, and the effort it pins.
///
/// `prepareResponsesPrompt`'s `effortBaseline: "initial"` branch, which is stateful: the first item
/// is not sent but becomes the request's `reasoning.effort`, and a repeat of the last effort is
/// dropped. Sending the item instead would let a request-level effort differ from the one the first
/// reply saw, which is what the Codex backend caches on.
struct ConfigurationUpdates {
    /// Whether the first item pins the request's effort instead of being sent.
    effort_baseline_initial: bool,
    /// The last effort an item carried, so a repeat can be skipped.
    previous: Option<String>,
    /// The effort the request pins, once the baseline recorded one.
    request_effort_baseline: Option<String>,
}

impl ConfigurationUpdates {
    /// The state for one transcript render.
    fn new(effort_baseline_initial: bool) -> Self {
        Self {
            effort_baseline_initial,
            previous: None,
            request_effort_baseline: None,
        }
    }

    /// `pushConfigurationUpdate`: record an effort change, or pin it as the request's own effort.
    fn push(&mut self, messages: &mut Vec<JsonValue>, effort: &str) {
        if self.effort_baseline_initial {
            if self.previous.as_deref() == Some(effort) {
                return;
            }
            self.previous = Some(effort.to_string());
            if self.request_effort_baseline.is_none() {
                self.request_effort_baseline = Some(effort.to_string());
                return;
            }
        }
        let mut reasoning = JsonObject::new();
        reasoning.insert("effort", JsonValue::from(effort));
        let mut item = JsonObject::new();
        item.insert("type", JsonValue::from("configuration_update"));
        item.insert("reasoning", JsonValue::Object(reasoning));
        messages.push(JsonValue::Object(item));
    }
}

/// The role an instruction message carries: `developer` only for a reasoning model that takes it.
fn instruction_role(model: &Model) -> &'static str {
    let supports_developer_role = model
        .compat
        .as_ref()
        .and_then(|compat| compat_bool(compat, "supportsDeveloperRole"))
        .unwrap_or(true);
    if model.reasoning && supports_developer_role {
        "developer"
    } else {
        "system"
    }
}

/// `createClient`'s header record, then the SDK's defaults merged over it.
fn build_headers(
    model: &Model,
    context: &TranscriptContext,
    api_key: &str,
    options: Option<&OpenAIResponsesOptions>,
    wire_context: &WireContext<'_>,
    cache_session_id: Option<&str>,
    runtime: Option<&Runtime>,
) -> Headers {
    let compat = wire_context.compat;
    let wire = wire_context.wire;
    let mut headers = Headers::new();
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
        && wire.session_affinity_headers
    {
        match compat.session_affinity_format {
            SessionAffinityFormat::OpenRouter => headers.set("x-session-id", session_id),
            SessionAffinityFormat::OpenAi => {
                headers.set("session-id", session_id);
                headers.set("x-client-request-id", session_id);
            }
            SessionAffinityFormat::OpenAiNoSession => {
                headers.set("x-client-request-id", session_id);
            }
        }
    }
    let overrides = options.and_then(|options| options.headers.as_ref());
    if let Some(overrides) = overrides {
        for (name, value) in overrides.iter_in_property_order() {
            match value {
                Some(value) => headers.set(name, value),
                None => headers.delete(name),
            }
        }
    }
    openai_sdk::sdk_request_headers(
        &headers,
        api_key,
        overrides,
        options.and_then(|options| options.timeout_ms),
        runtime,
    )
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

/// `buildParams`: the request body, in the parameter object's declaration order.
fn build_params(
    model: &Model,
    context: &TranscriptContext,
    options: Option<&OpenAIResponsesOptions>,
    wire_context: &WireContext<'_>,
    grammar_tool_input_properties: &HashMap<String, String>,
    configuration_update_effort: Option<&str>,
    clock: Clock,
) -> Result<JsonObject, String> {
    let compat = wire_context.compat;
    let wire = wire_context.wire;
    let prepared = prepare_responses_prompt(
        model,
        context,
        &PromptOptions {
            grammar_tool_input_properties,
            supports_mid_convo_system_messages: compat.supports_mid_convo_system_messages,
            supports_additional_tools: compat.supports_additional_tools,
            supports_tool_search: compat.supports_tool_search,
            tool_options: ToolOptions {
                strict: None,
                supports_strict_mode: compat.supports_strict_mode,
                supports_open_ai_grammar_tools: compat.supports_open_ai_grammar_tools,
                tool_search_result: false,
            },
            configuration_update_effort,
            effort_baseline_initial: false,
        },
        clock,
    )?;
    let cache_retention = resolve_cache_retention(
        options.and_then(|options| options.cache_retention),
        options.and_then(|options| options.env.as_ref()),
    );
    // Azure reads `promptCacheKeyMode` only: `cacheRetention` does not suppress the key there.
    let send_prompt_cache_key = (wire.azure_params || cache_retention != CacheRetention::None)
        && compat.prompt_cache_key_mode != PromptCacheKeyMode::Disabled;
    // Sign in with ChatGPT rejects these request fields.
    let omit_unsupported_fields = is_chatgpt_sign_in(
        model,
        options.and_then(|options| options.api_key.as_deref()),
    );

    let mut params = JsonObject::new();
    params.insert(
        "model",
        JsonValue::from(wire.model_field.clone().unwrap_or_else(|| model.id.clone())),
    );
    params.insert("input", JsonValue::Array(prepared.input));
    params.insert("stream", JsonValue::from(true));
    if send_prompt_cache_key
        && let Some(key) =
            clamp_openai_prompt_cache_key(options.and_then(|options| options.session_id.as_deref()))
    {
        params.insert("prompt_cache_key", JsonValue::from(key));
    }
    if !omit_unsupported_fields && !wire.azure_params {
        if let Some(retention) = prompt_cache_retention(compat, cache_retention) {
            params.insert("prompt_cache_retention", JsonValue::from(retention));
        }
        if let Some(settings) = prompt_cache_options(compat, cache_retention) {
            params.insert("prompt_cache_options", settings);
        }
    }
    params.insert("store", JsonValue::from(false));

    if let Some(max_tokens) = options
        .and_then(|options| options.max_tokens)
        .filter(|max_tokens| max_tokens.get() != 0.0)
        && (wire.azure_params || compat.supports_max_output_tokens)
        && !omit_unsupported_fields
    {
        params.insert(
            "max_output_tokens",
            JsonValue::from(JsNumber::new(max_tokens.get().max(MIN_OUTPUT_TOKENS))),
        );
    }
    if let Some(temperature) = options
        .and_then(|options| options.temperature)
        .filter(|_| wire.azure_params || !omit_unsupported_fields)
    {
        params.insert("temperature", JsonValue::from(temperature));
    }
    if let Some(service_tier) = options.and_then(|options| options.service_tier.as_ref()) {
        params.insert(
            "service_tier",
            match service_tier {
                Some(tier) => JsonValue::from(service_tier_name(*tier)),
                None => JsonValue::Null,
            },
        );
    }
    if !prepared.request_tools.is_empty() {
        params.insert(
            "tools",
            JsonValue::Array(convert_responses_tools(
                &prepared.request_tools,
                ToolOptions {
                    strict: None,
                    supports_strict_mode: compat.supports_strict_mode,
                    supports_open_ai_grammar_tools: compat.supports_open_ai_grammar_tools,
                    tool_search_result: false,
                },
            )?),
        );
    }
    if let Some(choice) = options.and_then(|options| options.tool_choice.as_ref()) {
        params.insert("tool_choice", tool_choice_json(choice)?);
    }

    let reasoning_effort = options
        .and_then(|options| options.reasoning_effort)
        .map(|effort| effort_name(effort).to_string())
        .or_else(|| {
            options
                .and_then(|options| options.reasoning_summary.as_ref())
                .and_then(|summary| summary.as_ref())
                .map(|_| "medium".to_string())
        });
    if model.reasoning {
        if let Some(effort) = reasoning_effort.as_deref() {
            let requested = options
                .and_then(|options| options.reasoning_effort)
                .and_then(|level| model_level_value(model, level))
                .unwrap_or_else(|| effort.to_string());
            let effective = if configuration_update_effort.is_some() {
                CONFIGURATION_UPDATE_REQUEST_EFFORT
            } else {
                requested.as_str()
            };
            let mut reasoning = JsonObject::new();
            reasoning.insert("effort", JsonValue::from(effective.to_string()));
            reasoning.insert(
                "summary",
                JsonValue::from(
                    options
                        .and_then(|options| options.reasoning_summary.as_ref())
                        .and_then(|summary| summary.as_ref())
                        .map_or("auto", |summary| reasoning_summary_name(*summary)),
                ),
            );
            params.insert("reasoning", JsonValue::Object(reasoning));
            params.insert(
                "include",
                JsonValue::Array(vec![JsonValue::from("reasoning.encrypted_content")]),
            );
        } else if model.provider.as_str() != "github-copilot" && !off_level_is_null(model) {
            let mut reasoning = JsonObject::new();
            reasoning.insert(
                "effort",
                JsonValue::from(level_slot(model, "off").unwrap_or_else(|| "none".to_string())),
            );
            params.insert("reasoning", JsonValue::Object(reasoning));
        }
        if model.provider.as_str() == "xai" {
            params.insert(
                "include",
                JsonValue::Array(vec![JsonValue::from("reasoning.encrypted_content")]),
            );
        }
    }

    // Last, so model and request sampling parameters override the named fields.
    let sampling = resolve_sampling_params(
        model,
        thinking_level_of(reasoning_effort.as_deref().unwrap_or("off")),
        options.and_then(|options| options.sampling_params.as_ref()),
    );
    if let Some(sampling) = sampling {
        for (key, value) in sampling.iter_in_property_order() {
            params.insert(key, value.clone());
        }
    }
    Ok(params)
}

/// `service_tier`'s wire name.
/// `serviceTier`'s wire name.
///
/// Public for the second caller: the Codex adapter resolves a response's tier against the one its
/// own request asked for, and both halves of that comparison are this spelling.
#[must_use]
pub fn service_tier_name(tier: ServiceTier) -> &'static str {
    match tier {
        ServiceTier::Auto => "auto",
        ServiceTier::Default => "default",
        ServiceTier::Flex => "flex",
        ServiceTier::Scale => "scale",
        ServiceTier::Priority => "priority",
        ServiceTier::Fast => "fast",
        ServiceTier::Ultrafast => "ultrafast",
    }
}

/// `reasoning.summary`'s wire name.
///
/// Public for the Codex adapter, which sends the same member from its own summary union.
#[must_use]
pub fn reasoning_summary_name(summary: ReasoningSummarySetting) -> &'static str {
    match summary {
        ReasoningSummarySetting::Auto => "auto",
        ReasoningSummarySetting::Detailed => "detailed",
        ReasoningSummarySetting::Concise => "concise",
        ReasoningSummarySetting::Off => "off",
        ReasoningSummarySetting::On => "on",
    }
}

/// `tool_choice`, serialised from the typed union and re-read so its member order is the type's.
fn tool_choice_json(choice: &ResponsesToolChoice) -> Result<JsonValue, String> {
    let text = serde_json::to_string(choice).map_err(|error| error.to_string())?;
    JsonValue::parse(&text).map_err(|error| error.to_string())
}

/// A `tool_choice` preset as the union the SDK declares.
fn preset_choice(preset: ResponsesToolChoicePreset) -> ResponsesToolChoice {
    ResponsesToolChoice::Preset(preset)
}

/// The model-level thinking level a wire effort name stands for.
fn thinking_level_of(name: &str) -> ModelThinkingLevel {
    match name {
        "minimal" => ModelThinkingLevel::Minimal,
        "low" => ModelThinkingLevel::Low,
        "medium" => ModelThinkingLevel::Medium,
        "high" => ModelThinkingLevel::High,
        "xhigh" => ModelThinkingLevel::Xhigh,
        "max" => ModelThinkingLevel::Max,
        _ => ModelThinkingLevel::Off,
    }
}

/// The request the adapter builds, before it is sent, plus the grammar tool properties the stream
/// needs.
pub fn build_request(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    clock: Clock,
    runtime: Option<&Runtime>,
    hooks: &RequestHooks,
) -> Result<HttpRequest, String> {
    build_request_with_tools(
        model,
        context,
        options,
        clock,
        runtime,
        hooks,
        &WireProfile::default(),
    )
    .map(|(request, _)| request)
}

/// [`build_request`] under a provider's [`WireProfile`], for an adapter that varies the wire.
pub fn build_request_with_wire(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    clock: Clock,
    runtime: Option<&Runtime>,
    hooks: &RequestHooks,
    wire: &WireProfile,
) -> Result<HttpRequest, String> {
    build_request_with_tools(model, context, options, clock, runtime, hooks, wire)
        .map(|(request, _)| request)
}

/// [`build_request`], also returning the grammar tool input properties the stream state reads.
fn build_request_with_tools(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    clock: Clock,
    runtime: Option<&Runtime>,
    hooks: &RequestHooks,
    wire: &WireProfile,
) -> Result<(HttpRequest, HashMap<String, String>), String> {
    let api_key = openai_sdk::client_api_key(
        model.provider.as_str(),
        options.and_then(|options| options.api_key.as_deref()),
        options.and_then(|options| options.headers.as_ref()),
    )?;
    let mut compat = get_compat(model);
    if let Some(default) = wire.strict_mode_default
        && model
            .compat
            .as_ref()
            .and_then(|value| value.get("supportsStrictMode"))
            .is_none()
    {
        compat.supports_strict_mode = default;
    }
    let normalized = dpi_ai_core::transcript::resolve_transcript(
        &TranscriptContext::normalize(context.clone()),
        Some(compat.supports_mid_convo_system_messages),
    );
    let grammar_tool_input_properties = create_grammar_tool_input_properties(
        &dpi_ai_core::transcript::get_declared_tools(&normalized.messages),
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
    let configuration_update_effort = configuration_update_effort(model, options, &compat);
    let wire_context = WireContext {
        compat: &compat,
        wire,
    };
    let mut params = build_params(
        model,
        &normalized,
        options,
        &wire_context,
        &grammar_tool_input_properties,
        configuration_update_effort.as_deref(),
        clock,
    )?;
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
        &wire_context,
        cache_session_id,
        runtime,
    );
    let url = wire
        .url
        .clone()
        .unwrap_or_else(|| openai_sdk::sdk_url(&model.base_url, "/responses"));
    let mut record = headers.to_record();
    if wire.api_key_header {
        // Azure authenticates with `api-key`, and the SDK's bearer header must not also be sent:
        // measured, the Azure request carries `api-key` and no `authorization`.
        record.remove("authorization");
        record.insert("api-key", api_key.clone());
    }
    let mut request = HttpRequest::post(url, record, JsonValue::Object(params).to_json_text());
    request.cancel = hooks.cancel.clone();
    request.timeout = options
        .and_then(|options| options.timeout_ms)
        .map(|timeout| std::time::Duration::from_secs_f64(timeout.get() / 1000.0));
    Ok((request, grammar_tool_input_properties))
}

/// What went wrong, in the shape the adapter reports it.
///
/// Public because the Codex adapter drives [`StreamState`] itself and reports these failures its own
/// way: it classifies them as transport or protocol failures, which decides whether a WebSocket
/// failure may fall back to SSE.
pub enum StreamFailure {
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
    /// The message a caller reads: `formatProviderError(normalizeProviderError(error), prefix)`.
    #[must_use]
    pub fn message(&self, model: &Model) -> String {
        let prefix = format!(
            "{} API error",
            if model.provider.as_str() == "openai" {
                "OpenAI"
            } else {
                model.provider.as_str()
            }
        );
        match self {
            Self::Status { status, body } => sdk_status_error_message(&prefix, *status, body),
            Self::Message(message) => message.clone(),
        }
    }
}

/// The message the SDK's `APIError` would carry, then normalised and formatted with a prefix.
///
/// The SDK turns a status and its body into `APIError`: `makeStatusError` keeps the parsed body's
/// `error` member, and `makeMessage` prefers that object's `message`. `normalizeProviderError` then
/// re-serialises `error.error` as the body, which is why the composed text is sometimes the body and
/// sometimes the SDK's own message.
fn sdk_status_error_message(prefix: &str, status: u16, body_text: &str) -> String {
    // `safeJSON(errText)`: a body that is not JSON is used as the message instead.
    let err_json = JsonValue::parse(body_text)
        .ok()
        .filter(|value| !value.is_null());
    let error_value = match &err_json {
        Some(JsonValue::Object(object)) => match object.get("error") {
            Some(error) if !error.is_null() => Some(error.clone()),
            _ => Some(JsonValue::Object(object.clone())),
        },
        Some(other) => other.get("error").cloned(),
        None => None,
    };
    let message_arg = if err_json.is_some() {
        None
    } else {
        Some(body_text.to_string())
    };
    let sdk_message = match &error_value {
        Some(error) if !error.is_null() => {
            let member = error.get("message");
            match member {
                Some(JsonValue::String(text)) if !text.is_empty() => Some(text.clone()),
                Some(value) if js_truthy(value) => Some(value.to_json_text()),
                Some(_) | None => Some(error.to_json_text()),
            }
        }
        _ => message_arg,
    };
    let sdk_message = match sdk_message.filter(|message| !message.is_empty()) {
        Some(message) => format!("{status} {message}"),
        None => format!("{status} status code (no body)"),
    };
    // `normalizeProviderError`: only a plain, non-empty object becomes the body.
    let body = match &error_value {
        Some(JsonValue::Object(object)) if !object.is_empty() => {
            Some(crate::error_body::truncate_error_text(
                &JsonValue::Object(object.clone()).to_json_text(),
                MAX_PROVIDER_ERROR_BODY_CHARS,
            ))
        }
        _ => None,
    };
    match body {
        Some(body) if !sdk_message.contains(&body) => format!("{prefix} ({status}): {body}"),
        _ => format!("{prefix} ({status}): {sdk_message}"),
    }
}

/// JavaScript truthiness of a JSON value.
fn js_truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(flag) => *flag,
        JsonValue::Number(number) => number.get() != 0.0 && !number.get().is_nan(),
        JsonValue::String(text) => !text.is_empty(),
        JsonValue::Array(_) | JsonValue::Object(_) => true,
    }
}

/// A wire number, or the fallback.
fn number_at(value: &JsonValue, key: &str) -> Option<f64> {
    value
        .get(key)
        .and_then(JsonValue::as_number)
        .map(JsNumber::get)
}

/// A wire string.
fn string_at<'a>(value: &'a JsonValue, key: &str) -> Option<&'a str> {
    value.get(key).and_then(JsonValue::as_str)
}

/// The `output_index` a stream event carries.
fn output_index(event: &JsonValue) -> Option<i64> {
    event
        .get("output_index")
        .and_then(JsonValue::as_number)
        .map(|index| {
            #[allow(clippy::cast_possible_truncation)]
            let index = index.get() as i64;
            index
        })
}

/// `mapStopReason`: the stop reason a terminal status means.
fn map_stop_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
) -> Result<(StopReason, Option<String>), StreamFailure> {
    let Some(status) = status else {
        return Ok((StopReason::Stop, None));
    };
    match status {
        "completed" => Ok((StopReason::Stop, None)),
        "incomplete" => {
            if incomplete_reason == Some("max_output_tokens") {
                return Ok((StopReason::Length, None));
            }
            Ok((
                StopReason::Error,
                Some(match incomplete_reason {
                    Some(reason) => format!("Response incomplete: {reason}"),
                    None => "Response incomplete without a provider reason".to_string(),
                }),
            ))
        }
        "failed" | "cancelled" => Ok((StopReason::Error, None)),
        "in_progress" | "queued" => Ok((StopReason::Stop, None)),
        other => Err(StreamFailure::Message(format!(
            "Unhandled stop reason: {other}"
        ))),
    }
}

/// `getServiceTierCostMultiplier`: what a tier multiplies the catalog price by.
fn service_tier_cost_multiplier(model_id: &str, service_tier: Option<&str>) -> f64 {
    match service_tier {
        Some("flex") => 0.5,
        Some("priority") | Some("fast") => {
            if model_id == "gpt-5.5" {
                2.5
            } else {
                2.0
            }
        }
        _ => 1.0,
    }
}

/// `applyServiceTierPricing`: scale the four cost parts and recompute the total.
fn apply_service_tier_pricing(usage: &mut Usage, service_tier: Option<&str>, model: &Model) {
    let multiplier = service_tier_cost_multiplier(&model.id, service_tier);
    if multiplier == 1.0 {
        return;
    }
    usage.cost.input = JsNumber::new(usage.cost.input.get() * multiplier);
    usage.cost.output = JsNumber::new(usage.cost.output.get() * multiplier);
    usage.cost.cache_read = JsNumber::new(usage.cost.cache_read.get() * multiplier);
    usage.cost.cache_write = JsNumber::new(usage.cost.cache_write.get() * multiplier);
    usage.cost.total = JsNumber::new(
        usage.cost.input.get()
            + usage.cost.output.get()
            + usage.cost.cache_read.get()
            + usage.cost.cache_write.get(),
    );
}

/// How a tool call's input arrives: as JSON argument text, or as one grammar-constrained string.
enum ToolCallInput {
    /// JSON argument text, with the partial arguments the deltas produce.
    Json(Box<dpi_ai_core::streaming_json::ToolCallArgumentsStream>),
    /// A grammar tool's single string property.
    Custom {
        /// The property the string lands in.
        property: String,
        /// The assembled JSON text and its opening marker.
        buffer: GrammarToolInputJsonBuffer,
        /// JSON text of the item's initial input, sent with the first delta.
        unsent: String,
    },
}

/// One `output_index`'s open block.
struct Slot {
    kind: SlotKind,
    content_index: usize,
}

/// Which block a slot opened.
enum SlotKind {
    /// A reasoning item.
    Thinking,
    /// A message item.
    Text,
    /// A function or custom tool call.
    ToolCall(ToolCallInput),
}

/// The live state of one response: the message being built, its open slots and the tool calls whose
/// `output_item.done` has not arrived.
///
/// Public for two callers: this adapter's own [`stream`], and the Codex adapter, which decodes a
/// WebSocket or an SSE body itself and then hands the events over one at a time. Everything that
/// turns events into [`AssistantMessageEvent`]s lives here so the two adapters cannot disagree about
/// it.
pub struct StreamState {
    model: Model,
    output: AssistantMessage,
    slots: HashMap<Option<i64>, Slot>,
    /// Content indices of tool calls whose `output_item.done` has not arrived, in creation order.
    unfinished_tool_calls: Vec<usize>,
    /// Reasoning blocks by item id, for the terminal-response backfill.
    reasoning_blocks_by_id: HashMap<String, usize>,
    grammar_tool_input_properties: HashMap<String, String>,
    /// Whether a terminal response event was seen.
    saw_terminal_response_event: bool,
    /// Whether the turn already pushed its terminal event.
    finished: bool,
    /// The caller's `service_tier`, used to price a response that names none.
    request_service_tier: Option<ServiceTier>,
}

/// What [`StreamState`] needs from the caller's request, when the caller builds its own body.
///
/// The plain adapter derives all of it from its options; the Codex adapter passes the API name its
/// messages carry, the effort it computed for `configuration_update` items and the tier its request
/// carried.
#[derive(Clone, Debug)]
pub struct StreamSettings {
    /// The API name the message carries, which differs per adapter.
    pub api: Api,
    /// The effort recorded on the message and sent in `configuration_update` items.
    pub configuration_update_effort: Option<String>,
    /// The `service_tier` the request asked for, `null` included.
    pub service_tier: Option<ServiceTier>,
}

impl Default for StreamSettings {
    /// The plain Responses adapter's settings: its own API name and nothing set.
    fn default() -> Self {
        Self {
            api: Api::from(API),
            configuration_update_effort: None,
            service_tier: None,
        }
    }
}

impl StreamState {
    /// The state for one response, with the plain adapter's settings from its options.
    fn from_options(
        model: &Model,
        context: &Context,
        options: Option<&OpenAIResponsesOptions>,
        timestamp: JsNumber,
    ) -> Self {
        let compat = get_compat(model);
        let effort = configuration_update_effort(model, options, &compat);
        let settings = StreamSettings {
            api: Api::from(API),
            configuration_update_effort: effort,
            service_tier: options.and_then(|options| options.service_tier).flatten(),
        };
        Self::new(model, context, settings, timestamp)
    }

    /// The state for one response built from explicit settings.
    #[must_use]
    pub fn new(
        model: &Model,
        context: &Context,
        settings: StreamSettings,
        timestamp: JsNumber,
    ) -> Self {
        let compat = get_compat(model);
        let mut output = AssistantMessage::pending(
            settings.api.clone(),
            ProviderId::from(model.provider.as_str().to_string()),
            model.id.clone(),
            timestamp,
        );
        if let Some(effort) = settings.configuration_update_effort {
            output.provider_thinking_level = Some(effort);
        }
        let normalized = dpi_ai_core::transcript::resolve_transcript(
            &TranscriptContext::normalize(context.clone()),
            Some(compat.supports_mid_convo_system_messages),
        );
        let grammar_tool_input_properties = create_grammar_tool_input_properties(
            &dpi_ai_core::transcript::get_declared_tools(&normalized.messages),
            compat.supports_open_ai_grammar_tools,
        );
        Self {
            model: model.clone(),
            output,
            slots: HashMap::new(),
            unfinished_tool_calls: Vec::new(),
            reasoning_blocks_by_id: HashMap::new(),
            grammar_tool_input_properties,
            saw_terminal_response_event: false,
            finished: false,
            request_service_tier: settings.service_tier,
        }
    }

    /// The message as it stands: what a `start` event's `partial` holds, and what a terminal event
    /// carries.
    #[must_use]
    pub fn output(&self) -> &AssistantMessage {
        &self.output
    }

    /// The message as it is being built, for a caller that records something on it (the Codex
    /// adapter appends its transport diagnostic here).
    pub fn output_mut(&mut self) -> &mut AssistantMessage {
        &mut self.output
    }

    /// The `service_tier` the request carried, which prices a response that names none.
    #[must_use]
    pub fn request_service_tier(&self) -> Option<ServiceTier> {
        self.request_service_tier
    }

    /// The finished message, for a caller that pushes the terminal event itself.
    #[must_use]
    pub fn into_output(self) -> AssistantMessage {
        self.output
    }

    /// One already-decoded event (`processResponsesStream`'s loop body).
    ///
    /// The Codex adapter maps its own event types first, then calls this: an `error` event or a
    /// `response.failed` is Codex's to classify, everything else is the shared machine's.
    pub fn consume_event(
        &mut self,
        event: &JsonValue,
        clock: &Clock,
        sender: &StreamSender,
    ) -> Result<(), StreamFailure> {
        self.event(event, clock, sender)
    }

    /// `processResponsesStream`'s epilogue: the two failures a stream can end with.
    #[must_use]
    pub fn epilogue_failure(&self) -> Option<StreamFailure> {
        stream_epilogue_failure(self)
    }

    /// The content index of a slot of `kind` at `output_index`.
    fn slot_index(
        &self,
        output_index: Option<i64>,
        matches: impl Fn(&SlotKind) -> bool,
    ) -> Option<usize> {
        let slot = self.slots.get(&output_index)?;
        matches(&slot.kind).then_some(slot.content_index)
    }

    /// `createSlot`: push the block a new output item opens, and its `*_start` event.
    fn create_slot(
        &mut self,
        output_index: Option<i64>,
        item: &JsonValue,
        sender: &StreamSender,
    ) -> Option<usize> {
        let item_type = item
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        match item_type {
            "reasoning" => {
                self.output
                    .content
                    .push(AssistantContent::Thinking(thinking_block()));
                let content_index = self.output.content.len() - 1;
                self.slots.insert(
                    output_index,
                    Slot {
                        kind: SlotKind::Thinking,
                        content_index,
                    },
                );
                sender.push(AssistantMessageEvent::ThinkingStart {
                    content_index: JsNumber::from(content_index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                Some(content_index)
            }
            "message" => {
                self.apply_message_phase_stop_reason(item);
                self.output
                    .content
                    .push(AssistantContent::Text(text_block()));
                let content_index = self.output.content.len() - 1;
                self.slots.insert(
                    output_index,
                    Slot {
                        kind: SlotKind::Text,
                        content_index,
                    },
                );
                sender.push(AssistantMessageEvent::TextStart {
                    content_index: JsNumber::from(content_index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                Some(content_index)
            }
            "function_call" => {
                let mut arguments =
                    Box::new(dpi_ai_core::streaming_json::ToolCallArgumentsStream::new());
                let initial = string_at(item, "arguments").unwrap_or_default();
                let partial = if initial.is_empty() {
                    JsonObject::new()
                } else {
                    arguments.append(initial)
                };
                let mut block = tool_call_block(item, partial);
                if let Some(namespace) = string_at(item, "namespace") {
                    block.namespace = Some(namespace.to_string());
                }
                self.output.content.push(AssistantContent::ToolCall(block));
                let content_index = self.output.content.len() - 1;
                self.unfinished_tool_calls.push(content_index);
                self.slots.insert(
                    output_index,
                    Slot {
                        kind: SlotKind::ToolCall(ToolCallInput::Json(arguments)),
                        content_index,
                    },
                );
                sender.push(AssistantMessageEvent::ToolCallStart {
                    content_index: JsNumber::from(content_index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                Some(content_index)
            }
            "custom_tool_call" => {
                let property = self
                    .grammar_tool_input_properties
                    .get(string_at(item, "name").unwrap_or_default())
                    .cloned()
                    .unwrap_or_else(|| "input".to_string());
                let input = string_at(item, "input").unwrap_or_default().to_string();
                let mut arguments = JsonObject::new();
                arguments.insert(property.clone(), JsonValue::from(input.clone()));
                let mut block = tool_call_block(item, arguments);
                if let Some(namespace) = string_at(item, "namespace") {
                    block.namespace = Some(namespace.to_string());
                }
                let mut buffer = GrammarToolInputJsonBuffer::new();
                let unsent = append_grammar_tool_input_json_delta(&mut buffer, &property, &input)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                self.output.content.push(AssistantContent::ToolCall(block));
                let content_index = self.output.content.len() - 1;
                self.unfinished_tool_calls.push(content_index);
                self.slots.insert(
                    output_index,
                    Slot {
                        kind: SlotKind::ToolCall(ToolCallInput::Custom {
                            property,
                            buffer,
                            unsent,
                        }),
                        content_index,
                    },
                );
                sender.push(AssistantMessageEvent::ToolCallStart {
                    content_index: JsNumber::from(content_index),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                Some(content_index)
            }
            _ => None,
        }
    }

    /// `applyMessagePhaseStopReason`: a `final_answer` message item is the answer.
    fn apply_message_phase_stop_reason(&mut self, item: &JsonValue) {
        if item.get("type").and_then(JsonValue::as_str) == Some("message")
            && item.get("phase").and_then(JsonValue::as_str) == Some("final_answer")
        {
            self.output.stop_reason = StopReason::Stop;
        }
    }

    /// `pushToolCallDelta`: a `toolcall_delta`, skipped only when the delta is absent.
    fn push_tool_call_delta(
        &self,
        content_index: usize,
        delta: Option<String>,
        sender: &StreamSender,
    ) {
        let Some(delta) = delta else {
            return;
        };
        sender.push(AssistantMessageEvent::ToolCallDelta {
            content_index: JsNumber::from(content_index),
            delta,
            partial: self.output.clone(),
            extra: Extra::new(),
        });
    }

    /// One parsed stream event.
    fn consume(
        &mut self,
        events: Vec<crate::sse::ServerSentEvent>,
        request: &OpenAIResponsesRequest,
        sender: &StreamSender,
    ) -> Result<(), StreamFailure> {
        for event in events {
            let data = js::trim(&event.data);
            if data.is_empty() {
                continue;
            }
            let parsed = JsonValue::parse(data).map_err(|_| {
                StreamFailure::Message(
                    "Error reading response: malformed server-sent event JSON.".to_string(),
                )
            })?;
            if parsed.is_null() {
                continue;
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
            self.event(&parsed, &request.clock, sender)?;
        }
        Ok(())
    }

    /// One `response.*` event.
    fn event(
        &mut self,
        event: &JsonValue,
        clock: &Clock,
        sender: &StreamSender,
    ) -> Result<(), StreamFailure> {
        let event_type = event
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let index = output_index(event);
        match event_type {
            "response.created" => {
                if let Some(id) = event
                    .get("response")
                    .and_then(|response| string_at(response, "id"))
                {
                    self.output.response_id = Some(id.to_string());
                }
            }
            "response.output_item.added" => {
                if let Some(item) = event.get("item") {
                    self.create_slot(index, item, sender);
                }
            }
            "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_part.done" => {
                let delta = if event_type == "response.reasoning_summary_part.done" {
                    Some("\n\n".to_string())
                } else {
                    string_at(event, "delta").map(str::to_string)
                };
                let Some(delta) = delta else {
                    return Ok(());
                };
                let Some(content_index) =
                    self.slot_index(index, |kind| matches!(kind, SlotKind::Thinking))
                else {
                    return Ok(());
                };
                if let Some(AssistantContent::Thinking(block)) =
                    self.output.content.get_mut(content_index)
                {
                    block.thinking.push_str(&delta);
                }
                sender.push(AssistantMessageEvent::ThinkingDelta {
                    content_index: JsNumber::from(content_index),
                    delta: delta.clone(),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                let Some(delta) = string_at(event, "delta").map(str::to_string) else {
                    return Ok(());
                };
                let Some(content_index) =
                    self.slot_index(index, |kind| matches!(kind, SlotKind::Text))
                else {
                    return Ok(());
                };
                if let Some(AssistantContent::Text(block)) =
                    self.output.content.get_mut(content_index)
                {
                    block.text.push_str(&delta);
                }
                sender.push(AssistantMessageEvent::TextDelta {
                    content_index: JsNumber::from(content_index),
                    delta: delta.clone(),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            "response.function_call_arguments.delta" => {
                let Some(delta) = string_at(event, "delta").map(str::to_string) else {
                    return Ok(());
                };
                let Some(content_index) = self.append_json_arguments(index, &delta) else {
                    return Ok(());
                };
                self.push_tool_call_delta(content_index, Some(delta), sender);
            }
            "response.function_call_arguments.done" => {
                let Some(arguments) = string_at(event, "arguments").map(str::to_string) else {
                    return Ok(());
                };
                let Some((content_index, delta)) = self.replace_json_arguments(index, &arguments)
                else {
                    return Ok(());
                };
                if let Some(delta) = delta.filter(|delta| !delta.is_empty()) {
                    self.push_tool_call_delta(content_index, Some(delta), sender);
                }
            }
            "response.custom_tool_call_input.delta" => {
                let Some(delta) = string_at(event, "delta") else {
                    return Ok(());
                };
                let Some((content_index, json_delta)) = self.append_custom_input(index, delta)
                else {
                    return Ok(());
                };
                self.push_tool_call_delta(content_index, json_delta, sender);
            }
            "response.custom_tool_call_input.done" => {
                let final_input = string_at(event, "input");
                let Some((content_index, json_delta)) = self.close_custom_input(index, final_input)
                else {
                    return Ok(());
                };
                self.push_tool_call_delta(content_index, json_delta, sender);
            }
            "response.output_item.done" => {
                if let Some(item) = event.get("item") {
                    self.finish_item(index, item, sender)?;
                }
            }
            "response.completed" | "response.incomplete" => {
                self.finalize_response(event.get("response"), clock)?;
            }
            "error" => {
                let code = event
                    .get("code")
                    .map(js_value_text)
                    .unwrap_or_else(|| "undefined".to_string());
                let message = event
                    .get("message")
                    .map(js_value_text)
                    .unwrap_or_else(|| "undefined".to_string());
                return Err(StreamFailure::Message(format!(
                    "Error Code {code}: {message}"
                )));
            }
            "response.failed" => {
                self.saw_terminal_response_event = true;
                let response = event.get("response");
                self.output.raw_stop_reason = response
                    .and_then(|response| string_at(response, "status"))
                    .map(str::to_string);
                let error = response.and_then(|response| response.get("error"));
                let details = response.and_then(|response| response.get("incomplete_details"));
                let message = match error.filter(|error| js_truthy(error)) {
                    Some(error) => {
                        let code = string_at(error, "code").filter(|code| !code.is_empty());
                        let detail =
                            string_at(error, "message").filter(|message| !message.is_empty());
                        format!(
                            "{}: {}",
                            code.unwrap_or("unknown"),
                            detail.unwrap_or("no message")
                        )
                    }
                    None => match details.and_then(|details| string_at(details, "reason")) {
                        Some(reason) => format!("incomplete: {reason}"),
                        None => "Unknown error (no error details in response)".to_string(),
                    },
                };
                return Err(StreamFailure::Message(message));
            }
            _ => {}
        }
        Ok(())
    }

    /// Append a `function_call_arguments.delta`, returning the slot's content index.
    fn append_json_arguments(&mut self, index: Option<i64>, delta: &str) -> Option<usize> {
        let slot = self.slots.get_mut(&index)?;
        let SlotKind::ToolCall(ToolCallInput::Json(stream)) = &mut slot.kind else {
            return None;
        };
        let content_index = slot.content_index;
        let arguments = stream.append(delta);
        if let Some(AssistantContent::ToolCall(block)) = self.output.content.get_mut(content_index)
        {
            block.arguments = arguments;
        }
        Some(content_index)
    }

    /// Replace the argument text with the provider's complete text, returning the missing piece.
    fn replace_json_arguments(
        &mut self,
        index: Option<i64>,
        text: &str,
    ) -> Option<(usize, Option<String>)> {
        let slot = self.slots.get_mut(&index)?;
        let SlotKind::ToolCall(ToolCallInput::Json(stream)) = &mut slot.kind else {
            return None;
        };
        let content_index = slot.content_index;
        let outcome = stream.replace(text);
        if let Some(AssistantContent::ToolCall(block)) = self.output.content.get_mut(content_index)
        {
            block.arguments = outcome.arguments;
        }
        Some((content_index, outcome.delta))
    }

    /// `appendCustomInput`, returning the JSON text a delta contributes.
    fn append_custom_input(
        &mut self,
        index: Option<i64>,
        delta: &str,
    ) -> Option<(usize, Option<String>)> {
        let slot = self.slots.get_mut(&index)?;
        let SlotKind::ToolCall(ToolCallInput::Custom {
            property,
            buffer,
            unsent,
        }) = &mut slot.kind
        else {
            return None;
        };
        let content_index = slot.content_index;
        let json_delta = append_grammar_tool_input_json_delta(buffer, property, delta)
            .ok()
            .flatten();
        let json_delta = send_custom_input(
            &mut self.output,
            content_index,
            property,
            buffer,
            unsent,
            json_delta,
        );
        Some((content_index, json_delta))
    }

    /// `closeCustomInput`, returning the JSON text that closes the arguments.
    fn close_custom_input(
        &mut self,
        index: Option<i64>,
        final_input: Option<&str>,
    ) -> Option<(usize, Option<String>)> {
        let slot = self.slots.get_mut(&index)?;
        let SlotKind::ToolCall(ToolCallInput::Custom {
            property,
            buffer,
            unsent,
        }) = &mut slot.kind
        else {
            return None;
        };
        let content_index = slot.content_index;
        let json_delta = close_grammar_tool_input_json(buffer, property, final_input)
            .ok()
            .flatten();
        let json_delta = send_custom_input(
            &mut self.output,
            content_index,
            property,
            buffer,
            unsent,
            json_delta,
        );
        Some((content_index, json_delta))
    }

    /// `response.output_item.done`: finalise the slot the item belongs to.
    fn finish_item(
        &mut self,
        index: Option<i64>,
        item: &JsonValue,
        sender: &StreamSender,
    ) -> Result<(), StreamFailure> {
        self.apply_message_phase_stop_reason(item);
        let item_type = item
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        if !self.slots.contains_key(&index) {
            self.create_slot(index, item, sender);
        }
        let Some(slot) = self.slots.get(&index) else {
            return Ok(());
        };
        let matches = matches!(
            (&slot.kind, item_type),
            (SlotKind::Thinking, "reasoning")
                | (SlotKind::Text, "message")
                | (SlotKind::ToolCall(ToolCallInput::Json(_)), "function_call")
                | (
                    SlotKind::ToolCall(ToolCallInput::Custom { .. }),
                    "custom_tool_call"
                )
        );
        if !matches {
            return Ok(());
        }
        let content_index = slot.content_index;

        match item_type {
            "reasoning" => {
                let summary_text = join_texts(item.get("summary"));
                let content_text = join_texts(item.get("content"));
                let signature = item.to_json_text();
                let mut thinking = String::new();
                if let Some(AssistantContent::Thinking(block)) =
                    self.output.content.get_mut(content_index)
                {
                    if !summary_text.is_empty() {
                        thinking = summary_text;
                    } else if !content_text.is_empty() {
                        thinking = content_text;
                    } else {
                        thinking = block.thinking.clone();
                    }
                    block.thinking = thinking.clone();
                    block.thinking_signature = Some(signature);
                }
                if let Some(id) = string_at(item, "id") {
                    self.reasoning_blocks_by_id
                        .insert(id.to_string(), content_index);
                }
                sender.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: JsNumber::from(content_index),
                    content: thinking,
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                self.slots.remove(&index);
            }
            "message" => {
                let text = item
                    .get("content")
                    .and_then(JsonValue::as_array)
                    .map(|blocks| {
                        let mut text = String::new();
                        for block in blocks {
                            let value = if block.get("type").and_then(JsonValue::as_str)
                                == Some("output_text")
                            {
                                string_at(block, "text")
                            } else {
                                string_at(block, "refusal")
                            };
                            text.push_str(value.unwrap_or_default());
                        }
                        text
                    })
                    .unwrap_or_default();
                let signature = encode_text_signature_v1(
                    string_at(item, "id"),
                    item.get("phase").and_then(JsonValue::as_str),
                );
                if let Some(AssistantContent::Text(block)) =
                    self.output.content.get_mut(content_index)
                {
                    block.text = text.clone();
                    block.text_signature = Some(signature);
                }
                sender.push(AssistantMessageEvent::TextEnd {
                    content_index: JsNumber::from(content_index),
                    content: text,
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
                self.slots.remove(&index);
            }
            "function_call" => {
                let slot = self.slots.get_mut(&index).expect("checked");
                let SlotKind::ToolCall(ToolCallInput::Json(stream)) = &mut slot.kind else {
                    return Ok(());
                };
                if let Some(arguments) = string_at(item, "arguments") {
                    stream.replace(arguments);
                }
                let finished = stream.finish();
                if let Some(AssistantContent::ToolCall(block)) =
                    self.output.content.get_mut(content_index)
                {
                    block.arguments = finished.arguments;
                    block.arguments_error = finished.arguments_error;
                    if let Some(namespace) = string_at(item, "namespace") {
                        block.namespace = Some(namespace.to_string());
                    }
                }
                let tool_call = match self.output.content.get(content_index) {
                    Some(AssistantContent::ToolCall(block)) => block.clone(),
                    _ => return Ok(()),
                };
                self.unfinished_tool_calls
                    .retain(|index| *index != content_index);
                self.slots.remove(&index);
                sender.push(AssistantMessageEvent::ToolCallEnd {
                    content_index: JsNumber::from(content_index),
                    tool_call,
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            "custom_tool_call" => {
                let final_input = string_at(item, "input");
                let Some((_, json_delta)) = self.close_custom_input(index, final_input) else {
                    return Ok(());
                };
                if let Some(json_delta) = json_delta {
                    self.push_tool_call_delta(content_index, Some(json_delta), sender);
                }
                let mut tool_call = match self.output.content.get(content_index) {
                    Some(AssistantContent::ToolCall(block)) => block.clone(),
                    _ => return Ok(()),
                };
                if let Some(AssistantContent::ToolCall(block)) =
                    self.output.content.get_mut(content_index)
                {
                    if let Some(namespace) = string_at(item, "namespace") {
                        block.namespace = Some(namespace.to_string());
                    }
                    tool_call = block.clone();
                }
                self.unfinished_tool_calls
                    .retain(|index| *index != content_index);
                self.slots.remove(&index);
                sender.push(AssistantMessageEvent::ToolCallEnd {
                    content_index: JsNumber::from(content_index),
                    tool_call,
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// `backfillReasoningSignatures`: a terminal response may carry `encrypted_content` the item
    /// omitted.
    fn backfill_reasoning_signatures(&mut self, response: &JsonValue) {
        let Some(items) = response.get("output").and_then(JsonValue::as_array) else {
            return;
        };
        for item in items {
            if item.get("type").and_then(JsonValue::as_str) != Some("reasoning") {
                continue;
            }
            let Some(encrypted) =
                string_at(item, "encrypted_content").filter(|value| !value.is_empty())
            else {
                continue;
            };
            let Some(id) = string_at(item, "id") else {
                continue;
            };
            let Some(content_index) = self.reasoning_blocks_by_id.get(id).copied() else {
                continue;
            };
            let Some(AssistantContent::Thinking(block)) = self.output.content.get(content_index)
            else {
                continue;
            };
            let Some(signature) = block.thinking_signature.as_deref() else {
                continue;
            };
            let Ok(stored) = JsonValue::parse(signature) else {
                continue;
            };
            if stored
                .get("encrypted_content")
                .and_then(JsonValue::as_str)
                .is_some_and(|value| !value.is_empty())
            {
                continue;
            }
            let mut object = stored.as_object().cloned().unwrap_or_default();
            object.insert("encrypted_content", JsonValue::from(encrypted));
            if let Some(AssistantContent::Thinking(block)) =
                self.output.content.get_mut(content_index)
            {
                block.thinking_signature = Some(JsonValue::Object(object).to_json_text());
            }
        }
    }

    /// `appendReasoningRemovals`: record the reasoning items the API withheld.
    fn append_reasoning_removals(&mut self, response: &JsonValue, clock: &Clock) {
        let Some(transformations) = response
            .get("input_transformations")
            .and_then(JsonValue::as_array)
        else {
            return;
        };
        let mut removals = Vec::new();
        for transformation in transformations {
            let is_removal = transformation.get("type").and_then(JsonValue::as_str)
                == Some("reasoning")
                && transformation.get("action").and_then(JsonValue::as_str) == Some("removed")
                && transformation.get("reason").and_then(JsonValue::as_str)
                    != Some("turn_boundary");
            if !is_removal {
                continue;
            }
            let mut entry = JsonObject::new();
            for key in ["type", "id", "action", "reason"] {
                if let Some(value) = transformation.get(key) {
                    entry.insert(key, value.clone());
                }
            }
            removals.push(JsonValue::Object(entry));
        }
        if removals.is_empty() {
            return;
        }
        let mut details = JsonObject::new();
        details.insert("transformations", JsonValue::Array(removals));
        let diagnostic = dpi_ai_core::AssistantMessageDiagnostic {
            kind: "openai_input_transformations".to_string(),
            timestamp: clock.now(),
            error: None,
            details: Some(details),
            extra: Extra::new(),
        };
        self.output
            .diagnostics
            .get_or_insert_with(Vec::new)
            .push(diagnostic);
    }

    /// `finalizeResponse`: usage, cost, stop reason and the terminal response's own fields.
    fn finalize_response(
        &mut self,
        response: Option<&JsonValue>,
        clock: &Clock,
    ) -> Result<(), StreamFailure> {
        self.saw_terminal_response_event = true;
        let response = response.cloned().unwrap_or(JsonValue::Null);
        self.backfill_reasoning_signatures(&response);
        self.append_reasoning_removals(&response, clock);
        if let Some(id) = string_at(&response, "id").filter(|id| !id.is_empty()) {
            self.output.response_id = Some(id.to_string());
        }
        if let Some(usage) = response.get("usage").filter(|usage| js_truthy(usage)) {
            let input_details = usage.get("input_tokens_details");
            let cached = input_details
                .and_then(|details| number_at(details, "cached_tokens"))
                .unwrap_or(0.0);
            let cache_write = input_details
                .and_then(|details| number_at(details, "cache_write_tokens"))
                .unwrap_or(0.0);
            let input = number_at(usage, "input_tokens").unwrap_or(0.0);
            let reasoning = usage
                .get("output_tokens_details")
                .and_then(|details| number_at(details, "reasoning_tokens"))
                .unwrap_or(0.0);
            self.output.usage = Usage {
                // OpenAI includes cached and cache-write tokens in `input_tokens`.
                input: JsNumber::new((input - cached - cache_write).max(0.0)),
                output: JsNumber::new(number_at(usage, "output_tokens").unwrap_or(0.0)),
                cache_read: JsNumber::new(cached),
                cache_write: JsNumber::new(cache_write),
                cache_write1h: None,
                reasoning: Some(JsNumber::new(reasoning)),
                total_tokens: JsNumber::new(number_at(usage, "total_tokens").unwrap_or(0.0)),
                cost: UsageCost::default(),
                extra: Extra::new(),
            };
        }
        calculate_cost(&self.model, &mut self.output.usage);
        let service_tier = string_at(&response, "service_tier")
            .map(str::to_string)
            .or_else(|| {
                self.request_service_tier
                    .map(|tier| service_tier_name(tier).to_string())
            });
        apply_service_tier_pricing(&mut self.output.usage, service_tier.as_deref(), &self.model);

        let status = string_at(&response, "status");
        let incomplete_reason = response
            .get("incomplete_details")
            .and_then(|details| string_at(details, "reason"));
        self.output.raw_stop_reason = match incomplete_reason {
            Some(reason) => Some(format!("{}.{reason}", status.unwrap_or("undefined"))),
            None => status.map(str::to_string),
        };
        let (stop_reason, error_message) = map_stop_reason(status, incomplete_reason)?;
        self.output.stop_reason = stop_reason;
        self.output.error_message = error_message;
        if self
            .output
            .content
            .iter()
            .any(|block| matches!(block, AssistantContent::ToolCall(_)))
            && self.output.stop_reason == StopReason::Stop
        {
            self.output.stop_reason = StopReason::ToolUse;
        }
        Ok(())
    }
}

/// A fresh, empty thinking block.
fn thinking_block() -> ThinkingContent {
    ThinkingContent {
        kind: ThinkingKind::Thinking,
        thinking: String::new(),
        thinking_signature: None,
        redacted: None,
        extra: Extra::new(),
    }
}

/// A fresh, empty text block.
fn text_block() -> TextContent {
    TextContent {
        kind: TextKind::Text,
        text: String::new(),
        text_signature: None,
        extra: Extra::new(),
    }
}

/// The tool call block an `output_item.added` opens.
fn tool_call_block(item: &JsonValue, arguments: JsonObject) -> ToolCall {
    ToolCall {
        kind: ToolCallKind::ToolCall,
        id: format!(
            "{}|{}",
            string_at(item, "call_id").unwrap_or_default(),
            string_at(item, "id").unwrap_or_default()
        ),
        name: string_at(item, "name").unwrap_or_default().to_string(),
        arguments,
        thought_signature: None,
        namespace: None,
        arguments_error: None,
        extra: Extra::new(),
    }
}

/// `sendCustomInput`: the block's arguments and the JSON text to emit for it.
fn send_custom_input(
    output: &mut AssistantMessage,
    content_index: usize,
    property: &str,
    buffer: &GrammarToolInputJsonBuffer,
    unsent: &mut String,
    json_delta: Option<String>,
) -> Option<String> {
    if let Some(AssistantContent::ToolCall(block)) = output.content.get_mut(content_index) {
        let mut arguments = JsonObject::new();
        arguments.insert(property, JsonValue::from(buffer.input.clone()));
        block.arguments = arguments;
    }
    if unsent.is_empty() {
        return json_delta;
    }
    let sent = format!("{unsent}{}", json_delta.unwrap_or_default());
    unsent.clear();
    Some(sent)
}

/// `summary?.map(s => s.text).join("\n\n") || ""`.
fn join_texts(value: Option<&JsonValue>) -> String {
    let Some(items) = value.and_then(JsonValue::as_array) else {
        return String::new();
    };
    items
        .iter()
        .map(|item| string_at(item, "text").unwrap_or_default())
        .collect::<Vec<&str>>()
        .join("\n\n")
}

/// `${value}` for an error event's `code`/`message`.
fn js_value_text(value: &JsonValue) -> String {
    match value {
        JsonValue::String(text) => text.clone(),
        JsonValue::Number(number) => JsonValue::Number(*number).to_json_text(),
        JsonValue::Bool(flag) => flag.to_string(),
        JsonValue::Null => "null".to_string(),
        JsonValue::Array(_) | JsonValue::Object(_) => "[object Object]".to_string(),
    }
}

/// `stream`: one request, and the event stream its response produces.
pub fn stream(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    request: &OpenAIResponsesRequest,
) -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    let producer = sender.clone();
    let task_model = model.clone();
    let task_context = context.clone();
    let task_options = options.cloned();
    let task_request = request.clone();
    let body = async move {
        let mut state = StreamState::from_options(
            &task_model,
            &task_context,
            task_options.as_ref(),
            task_request.clock.now(),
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
            && !state.finished
        {
            producer.push(failure_event(
                &failure,
                &task_model,
                &task_request,
                state.output,
            ));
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

/// `streamSimple`: the neutral options mapped onto the Responses fields.
#[must_use]
pub fn simple_options(
    model: &Model,
    options: &dpi_ai_core::SimpleStreamOptions,
    api_key: Option<String>,
    estimated_input_tokens: f64,
) -> OpenAIResponsesOptions {
    let base =
        crate::models::build_base_options(model, estimated_input_tokens, Some(options), api_key);
    let clamped = options
        .reasoning
        .map(|level| clamp_thinking_level(model, crate::models::as_model_thinking_level(level)));
    let reasoning_effort = clamped
        .filter(|level| *level != ModelThinkingLevel::Off)
        .map(|level| match level {
            ModelThinkingLevel::Off | ModelThinkingLevel::Minimal => {
                ResponsesReasoningEffort::Minimal
            }
            ModelThinkingLevel::Low => ResponsesReasoningEffort::Low,
            ModelThinkingLevel::Medium => ResponsesReasoningEffort::Medium,
            ModelThinkingLevel::High => ResponsesReasoningEffort::High,
            ModelThinkingLevel::Xhigh => ResponsesReasoningEffort::Xhigh,
            ModelThinkingLevel::Max => ResponsesReasoningEffort::Max,
        });
    OpenAIResponsesOptions {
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
        reasoning_effort,
        reasoning_summary: None,
        service_tier: None,
        tool_choice: options.tool_choice.map(|choice| match choice {
            dpi_ai_core::ToolChoice::None => preset_choice(ResponsesToolChoicePreset::None),
            dpi_ai_core::ToolChoice::Auto => preset_choice(ResponsesToolChoicePreset::Auto),
        }),
        extra: Extra::new(),
    }
}

async fn execute(
    model: &Model,
    context: &Context,
    options: Option<&OpenAIResponsesOptions>,
    request: &OpenAIResponsesRequest,
    sender: &StreamSender,
    state: &mut StreamState,
) -> Result<(), StreamFailure> {
    // The caller's wire profile, not the plain default: Azure's bridge computes its own (the
    // deployment as the `model` member, the api-version query, the `api-key` header), and building
    // with the default silently sent a plain OpenAI request to the Azure endpoint.
    let http_request = build_request_with_wire(
        model,
        context,
        options,
        request.clock.clone(),
        request.runtime.as_ref(),
        &request.hooks,
        &request.wire,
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
                // The SDK's own `onResponse` never fires for a rejected status, so the adapter
                // passes the failed response to the caller here.
                observe(&ProviderResponse {
                    status: JsNumber::from(i64::from(status)),
                    headers: error.headers().map(Headers::to_record).unwrap_or_default(),
                    extra: Extra::new(),
                });
            }
            return Err(match error {
                HttpError::Status { status, body, .. } => StreamFailure::Status { status, body },
                HttpError::Aborted => StreamFailure::Message("Request was aborted.".to_string()),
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
    loop {
        let chunk = match body.recv().await {
            None => break,
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => return Err(StreamFailure::Message(error.message())),
        };
        state.consume(decoder.push(&chunk), request, sender)?;
    }
    state.consume(decoder.end(), request, sender)?;
    if let Some(failure) = stream_epilogue_failure(state) {
        return Err(failure);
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
            "OpenAI Responses stream ended without a stop reason".to_string(),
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
        reason: DoneReason::from_stop_reason(state.output.stop_reason).expect("a done reason"),
        message: state.output.clone(),
        extra: Extra::new(),
    });
    state.finished = true;
    Ok(())
}

/// The end of `processResponsesStream`: the terminal checks the adapter makes after the loop.
///
/// Kept as its own function because the two failures it raises are the stream's own, not the
/// provider's.
fn stream_epilogue_failure(state: &StreamState) -> Option<StreamFailure> {
    if !state.saw_terminal_response_event {
        return Some(StreamFailure::Message(
            "OpenAI Responses stream ended before a terminal response event".to_string(),
        ));
    }
    if state.output.stop_reason == StopReason::ToolUse {
        for content_index in &state.unfinished_tool_calls {
            if let Some(AssistantContent::ToolCall(block)) =
                state.output.content.get(*content_index)
            {
                return Some(StreamFailure::Message(format!(
                    "OpenAI Responses stream completed with an unfinished tool call: {} ({})",
                    block.name, block.id
                )));
            }
        }
    }
    None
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

/// The `error` event: the turn's own message, with the stop reason and message a failure sets.
fn failure_event(
    failure: &StreamFailure,
    model: &Model,
    request: &OpenAIResponsesRequest,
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
    let formatted = failure.message(model);
    // Sign in with ChatGPT shares the subscription's usage limit with other apps. On ChatGPT
    // Business plans the workspace admin also sets a per-user limit.
    message.error_message = Some(
        if formatted.contains("subscription_sharing_usage_limit_exceeded") {
            format!("{formatted}\nCheck your ChatGPT usage: {CHATGPT_USAGE_URL}")
        } else if formatted
            .contains("subscription_sharing_workplace_individual_usage_limit_exceeded")
        {
            format!("{formatted}\n{CHATGPT_WORKSPACE_LIMIT_HINT}")
        } else {
            formatted
        },
    );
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

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> Model {
        let text = r#"{"id":"gpt-5","name":"GPT-5","api":"openai-responses","provider":"openai","baseUrl":"https://api.openai.com/v1","input":["text","image"],"cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},"reasoning":false,"contextWindow":400000,"maxTokens":128000}"#;
        serde_json::from_str(text).expect("model")
    }

    #[test]
    fn a_tool_call_id_keeps_its_call_part_and_gains_an_item_part() {
        let model = model();
        let mut source = AssistantMessage::pending(
            Api::from(API),
            ProviderId::from("openai".to_string()),
            "gpt-5",
            JsNumber::new(0.0),
        );
        source.api = Api::from(API);
        assert_eq!(
            normalize_tool_call_id("call_1|rs_9", &model, &source),
            "call_1|fc_rs_9"
        );
        assert_eq!(
            normalize_tool_call_id("plain/id", &model, &source),
            "plain_id"
        );
        // A foreign provider's item id is hashed so it stays stable and valid.
        let mut foreign = source.clone();
        foreign.provider = ProviderId::from("anthropic".to_string());
        let normalized = normalize_tool_call_id("call_1|item/9", &model, &foreign);
        assert!(normalized.starts_with("call_1|fc_"), "{normalized}");
    }

    #[test]
    fn a_text_signature_round_trips_and_falls_back_to_a_plain_id() {
        assert_eq!(
            encode_text_signature_v1(Some("msg_1"), None),
            r#"{"v":1,"id":"msg_1"}"#
        );
        assert_eq!(
            encode_text_signature_v1(Some("msg_1"), Some("final_answer")),
            r#"{"v":1,"id":"msg_1","phase":"final_answer"}"#
        );
        let parsed = parse_text_signature(Some(r#"{"v":1,"id":"msg_1","phase":"commentary"}"#))
            .expect("parsed");
        assert_eq!(parsed.id, "msg_1");
        assert_eq!(parsed.phase.as_deref(), Some("commentary"));
        let legacy = parse_text_signature(Some("msg_legacy")).expect("parsed");
        assert_eq!(legacy.id, "msg_legacy");
        assert!(legacy.phase.is_none());
        assert!(parse_text_signature(None).is_none());
    }

    #[test]
    fn a_status_error_composes_the_body_it_carries() {
        // A JSON error object whose `message` the SDK prefers: the body wins in the display.
        assert_eq!(
            sdk_status_error_message(
                "OpenAI API error",
                429,
                r#"{"error":{"message":"rate limited","type":"x"}}"#
            ),
            r#"OpenAI API error (429): {"message":"rate limited","type":"x"}"#
        );
        // A plain-text body: the SDK's message already carries it.
        assert_eq!(
            sdk_status_error_message("OpenAI API error", 500, "upstream exploded"),
            "OpenAI API error (500): 500 upstream exploded"
        );
        // No body at all.
        assert_eq!(
            sdk_status_error_message("OpenAI API error", 503, ""),
            "OpenAI API error (503): 503 status code (no body)"
        );
    }

    #[test]
    fn a_reasoning_item_signature_is_the_item_text() {
        let item =
            JsonValue::parse(r#"{"type":"reasoning","id":"rs_1","summary":[]}"#).expect("item");
        assert_eq!(
            item.to_json_text(),
            r#"{"type":"reasoning","id":"rs_1","summary":[]}"#
        );
    }

    #[test]
    fn the_service_tier_multiplier_matches_the_catalog() {
        assert_eq!(service_tier_cost_multiplier("gpt-5", Some("flex")), 0.5);
        assert_eq!(service_tier_cost_multiplier("gpt-5", Some("priority")), 2.0);
        assert_eq!(service_tier_cost_multiplier("gpt-5.5", Some("fast")), 2.5);
        assert_eq!(service_tier_cost_multiplier("gpt-5", None), 1.0);
    }
}
