// The per-provider stream option types declared on the `src/api/*` modules.
//
// Each one is `StreamOptions` plus its own members. The shared members are repeated rather than
// nested behind `#[serde(flatten)]` for the reason given in [`crate::options`]: `flatten` reorders
// members and permits only one catch-all per struct tree, so a nested layout cannot reproduce a
// recorded object byte for byte. Declaration order here matches the original's:
// `StreamOptions`-inherited members first, then the API's own, then the catch-all.
//
// Presentational choices, each forced by a JavaScript type with no direct Rust counterpart:
//
//   * `toolChoice` is a different union per API (Anthropic, Bedrock and Google each accept their own
//     set), so each API has its own enum in this module.
//   * The OpenAI SDK's own unions (`ResponseCreateParamsStreaming["tool_choice"]`,
//     `["service_tier"]`, `ChatCompletionToolChoiceOption`) are declared in `node_modules/openai`.
//     They are re-expressed here field by field so a caller does not depend on the SDK, and the
//     variants carry `Extra` so an SDK addition this crate has not modelled still round-trips.
//   * `AnthropicOptions.client` is a live SDK client object. It is a hook, not data, so it is not a
//     member here; see [`crate::RequestHooks`].

use serde::{Deserialize, Serialize};

use crate::extra::Extra;
use crate::js_number::JsNumber;
use crate::json::{JsonObject, OrderedMap};
use crate::model::ThinkingLevel;
use crate::options::{StreamOptions, ThinkingBudgets};

/// A `toolChoice` that forces a named tool: `{ type: "tool", name }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedToolChoice {
    /// Always `"tool"`.
    #[serde(rename = "type")]
    pub kind: NamedToolChoiceKind,
    /// The tool's name.
    pub name: String,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"tool"` tag of [`NamedToolChoice`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NamedToolChoiceKind {
    /// `"tool"`.
    #[serde(rename = "tool")]
    Tool,
}

/// `AnthropicEffort`: the effort levels Anthropic accepts for adaptive thinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicEffort {
    /// Minimal thinking.
    Low,
    /// Moderate thinking.
    Medium,
    /// Deep, always-on thinking.
    High,
    /// Highest reasoning level on the models that offer it.
    Xhigh,
    /// Unconstrained thinking, on the one model that offers it.
    Max,
}

/// `AnthropicThinkingDisplay`: how thinking content comes back.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicThinkingDisplay {
    /// Summarised thinking text.
    Summarized,
    /// An empty thinking field; the signature still travels back.
    Omitted,
}

/// `AnthropicOptions.toolChoice`: `"auto" | "any" | "none" | { type: "tool", name }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AnthropicToolChoice {
    /// One of the three preset choices.
    Preset(AnthropicToolChoicePreset),
    /// A specific tool.
    Tool(NamedToolChoice),
}

/// The preset `toolChoice` values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AnthropicToolChoicePreset {
    /// The model decides.
    Auto,
    /// The model must call some tool.
    Any,
    /// No tools.
    None,
}

/// `AnthropicOptions`: `StreamOptions` plus Anthropic's thinking and tool controls.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AnthropicOptions {
    /// The API key, when the caller supplies one explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters merged into the request body after the named fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state for this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata; Anthropic reads `user_id` and ignores the rest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Enable extended thinking. Absent leaves thinking off unless `streamSimple` maps a level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_enabled: Option<bool>,
    /// Token budget for budget-based thinking. Ignored by adaptive-thinking models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_tokens: Option<JsNumber>,
    /// Effort level for adaptive-thinking models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<AnthropicEffort>,
    /// `"summarized"` (default here) or `"omitted"` thinking content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_display: Option<AnthropicThinkingDisplay>,
    /// Whether to request the interleaved-thinking beta header. Default: `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interleaved_thinking: Option<bool>,
    /// Tool choice. Absent uses Anthropic's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<AnthropicToolChoice>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

impl AnthropicOptions {
    /// The shared members of this option set, for code that handles any API uniformly.
    #[must_use]
    pub fn stream_options(&self) -> StreamOptions {
        StreamOptions {
            api_key: self.api_key.clone(),
            env: self.env.clone(),
            headers: self.headers.clone(),
            identity: self.identity.clone(),
            timeout_ms: self.timeout_ms,
            max_retries: self.max_retries,
            max_retry_delay_ms: self.max_retry_delay_ms,
            temperature: self.temperature,
            sampling_params: self.sampling_params.clone(),
            max_tokens: self.max_tokens,
            transport: self.transport,
            cache_retention: self.cache_retention,
            session_id: self.session_id.clone(),
            disable_continuation: self.disable_continuation,
            websocket_connect_timeout_ms: self.websocket_connect_timeout_ms,
            metadata: self.metadata.clone(),
            extra: Extra::new(),
        }
    }
}

/// `BedrockThinkingDisplay`: how Claude's thinking content comes back on Bedrock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BedrockThinkingDisplay {
    /// Summarised thinking text.
    Summarized,
    /// Redacted content, with the signature kept for continuity.
    Omitted,
}

/// `BedrockOptions`: `StreamOptions` plus Bedrock's region, profile and thinking controls.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BedrockOptions {
    /// The API key, when the caller supplies one explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// The AWS region.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// The named AWS profile to sign with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Tool choice: `"auto" | "any" | "none" | { type: "tool", name }`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<AnthropicToolChoice>,
    /// The reasoning level, mapped to a Bedrock thinking budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ThinkingLevel>,
    /// Custom token budgets per thinking level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budgets: Option<ThinkingBudgets>,
    /// Whether to request interleaved thinking. Claude 4.x only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interleaved_thinking: Option<bool>,
    /// `"summarized"` or `"omitted"` thinking content. Claude on Bedrock only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_display: Option<BedrockThinkingDisplay>,
    /// Key-value tags attached to the inference request for cost allocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_metadata: Option<OrderedMap<String>>,
    /// A Bedrock API-key bearer token, bypassing SigV4 signing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bearer_token: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `GoogleApiThinkingLevel`: the level names the Gemini API accepts. Uppercase, unusually.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GoogleApiThinkingLevel {
    /// `"THINKING_LEVEL_UNSPECIFIED"`.
    #[serde(rename = "THINKING_LEVEL_UNSPECIFIED")]
    Unspecified,
    /// `"MINIMAL"`.
    #[serde(rename = "MINIMAL")]
    Minimal,
    /// `"LOW"`.
    #[serde(rename = "LOW")]
    Low,
    /// `"MEDIUM"`.
    #[serde(rename = "MEDIUM")]
    Medium,
    /// `"HIGH"`.
    #[serde(rename = "HIGH")]
    High,
    /// `"XHIGH"`.
    #[serde(rename = "XHIGH")]
    Xhigh,
}

/// `GoogleOptions.thinking`: the Gemini thinking config.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleThinking {
    /// Whether thinking is on.
    pub enabled: bool,
    /// Token budget: `-1` for dynamic, `0` to disable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<JsNumber>,
    /// A named level, for models that take one instead of a budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<GoogleApiThinkingLevel>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `GoogleOptions.toolChoice`: `"auto" | "none" | "any"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoogleToolChoice {
    /// The model decides.
    Auto,
    /// No tools.
    None,
    /// The model must call some tool.
    Any,
}

/// `GoogleOptions`: `StreamOptions` plus the Gemini thinking config.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleOptions {
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Tool choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<GoogleToolChoice>,
    /// The thinking config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<GoogleThinking>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `GoogleVertexOptions`: `GoogleOptions` plus the GCP project and location.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleVertexOptions {
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Tool choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<GoogleToolChoice>,
    /// The thinking config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<GoogleThinking>,
    /// The GCP project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The GCP location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `MistralReasoningEffort`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MistralReasoningEffort {
    /// Reasoning off.
    None,
    /// Low effort.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// Maximum effort.
    Max,
}

/// `MistralOptions.toolChoice`: a preset, or a named function.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MistralToolChoice {
    /// One of the four presets.
    Preset(MistralToolChoicePreset),
    /// A specific function.
    Function {
        /// Always `"function"`.
        #[serde(rename = "type")]
        kind: FunctionToolChoiceKind,
        /// The function to force.
        function: NamedFunction,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
}

/// The preset `toolChoice` values Mistral accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MistralToolChoicePreset {
    /// The model decides.
    Auto,
    /// No tools.
    None,
    /// The model must call some tool.
    Any,
    /// The model must call a tool.
    Required,
}

/// `{ function: { name } }`: how both Mistral and the OpenAI chat API name a forced function.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedFunction {
    /// The function's name.
    pub name: String,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// The literal `"function"` tag of a forced function choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FunctionToolChoiceKind {
    /// `"function"`.
    #[serde(rename = "function")]
    Function,
}

/// `MistralOptions`: `StreamOptions` plus Mistral's prompt mode and reasoning effort.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MistralOptions {
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Tool choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<MistralToolChoice>,
    /// `"reasoning"` selects Mistral's reasoning prompt mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_mode: Option<MistralPromptMode>,
    /// The reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<MistralReasoningEffort>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `MistralOptions.promptMode`: currently only `"reasoning"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MistralPromptMode {
    /// Reasoning mode.
    Reasoning,
}

// `ReasoningSummary`: the OpenAI summary settings, `null` meaning "omitted".
///
/// `"auto" | "detailed" | "concise" | null` for OpenAI Responses; the Codex API also accepts
/// `"off"` and `"on"`, which is why [`ReasoningSummarySetting`] carries all six.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningSummarySetting {
    /// Let the provider choose.
    Auto,
    /// A detailed summary.
    Detailed,
    /// A concise summary.
    Concise,
    /// No summary (Codex).
    Off,
    /// A summary (Codex).
    On,
}

// `reasoningSummary` is `Setting | null` and *optional*: three states. The struct member is an
// `Option<Option<ReasoningSummarySetting>>` written with `identity::double_option`, because a plain
// `Option` collapses a present `null` into absence before the inner type is ever tried.

/// `ServiceTier`, from the OpenAI SDK: `'auto' | 'default' | 'flex' | 'scale' | 'priority' |
/// 'fast' | 'ultrafast' | null`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    /// Let the provider decide.
    Auto,
    /// The default tier.
    Default,
    /// The flex tier.
    Flex,
    /// The scale tier.
    Scale,
    /// The priority tier.
    Priority,
    /// The fast tier.
    Fast,
    /// The ultrafast tier.
    Ultrafast,
}

// `service_tier` is `ServiceTier | null` and optional: three states, handled like `reasoningSummary`.

/// `ResponsesReasoningEffort`: `"minimal" | "low" | "medium" | "high" | "xhigh" | "max"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponsesReasoningEffort {
    /// Minimal.
    Minimal,
    /// Low.
    Low,
    /// Medium.
    Medium,
    /// High.
    High,
    /// Extra-high.
    Xhigh,
    /// Maximum.
    Max,
}

/// `OpenAIResponsesOptions.toolChoice`: the OpenAI SDK's `tool_choice` union for the Responses API.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponsesToolChoice {
    /// `"none" | "auto" | "required"`.
    Preset(ResponsesToolChoicePreset),
    /// A named function.
    Function {
        /// Always `"function"`.
        #[serde(rename = "type")]
        kind: FunctionToolChoiceKind,
        /// The function's name.
        name: String,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A named custom tool.
    Custom {
        /// Always `"custom"`.
        #[serde(rename = "type")]
        kind: CustomToolChoiceKind,
        /// The tool's name.
        name: String,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A tool on a remote MCP server.
    Mcp {
        /// Always `"mcp"`.
        #[serde(rename = "type")]
        kind: McpToolChoiceKind,
        /// The MCP server label.
        #[serde(rename = "server_label")]
        server_label: String,
        /// The tool to call on that server. `string | null`, and optional: three states.
        #[serde(
            default,
            with = "crate::identity::double_option",
            skip_serializing_if = "Option::is_none"
        )]
        name: Option<Option<String>>,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A hosted tool by type.
    Hosted(ResponsesHostedTool),
    /// A constrained set of tools.
    Allowed(Box<ResponsesAllowedTools>),
    /// The OpenAPI-style tag-only cases.
    Tagged(ResponsesToolChoiceTag),
}

/// The preset `toolChoice` values of the OpenAI Responses API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResponsesToolChoicePreset {
    /// No tools.
    None,
    /// The model decides.
    Auto,
    /// The model must call some tool.
    Required,
}

/// The literal `"custom"` tag of a custom tool choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CustomToolChoiceKind {
    /// `"custom"`.
    #[serde(rename = "custom")]
    Custom,
}

/// The literal `"mcp"` tag of an MCP tool choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpToolChoiceKind {
    /// `"mcp"`.
    #[serde(rename = "mcp")]
    Mcp,
}

/// A hosted tool selected by `type` alone: `file_search`, `web_search_preview`, `computer`, ….
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponsesHostedTool {
    /// The hosted tool's type.
    #[serde(rename = "type")]
    pub kind: HostedToolKind,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ToolChoiceTypes.type`: the hosted tools the SDK lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostedToolKind {
    /// `file_search`.
    FileSearch,
    /// `web_search_preview`.
    WebSearchPreview,
    /// `computer`.
    Computer,
    /// `computer_use_preview`.
    ComputerUsePreview,
    /// `computer_use`.
    ComputerUse,
    /// `web_search_preview_2025_03_11`.
    ///
    /// Spelled out because the digit groups are not one word: `rename_all = "snake_case"` would
    /// produce `web_search_preview20250311`.
    #[serde(rename = "web_search_preview_2025_03_11")]
    WebSearchPreview20250311,
    /// `image_generation`.
    ImageGeneration,
    /// `code_interpreter`.
    CodeInterpreter,
    /// `mcp`.
    Mcp,
}

/// The tag-only `tool_choice` cases: built-in or programmatic tools forced by name alone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ResponsesToolChoiceTag {
    /// `apply_patch`.
    #[serde(rename = "apply_patch")]
    ApplyPatch {
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// `shell`.
    #[serde(rename = "shell")]
    Shell {
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// `programmatic_tool_calling`.
    #[serde(rename = "programmatic_tool_calling")]
    ProgrammaticToolCalling {
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
}

/// `ToolChoiceAllowed`: `{ mode, tools, type: "allowed_tools" }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponsesAllowedTools {
    /// Always `"allowed_tools"`.
    #[serde(rename = "type")]
    pub kind: AllowedToolsKind,
    /// Whether the model picks from the set or must call one of them.
    pub mode: AllowedToolsMode,
    /// The tool definitions it may choose from, verbatim.
    pub tools: Vec<JsonObject>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ToolChoiceAllowed.mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AllowedToolsMode {
    /// The model may pick from the set.
    Auto,
    /// The model must call one of them.
    Required,
}

/// The literal `"allowed_tools"` tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AllowedToolsKind {
    /// `"allowed_tools"`.
    #[serde(rename = "allowed_tools")]
    AllowedTools,
}

/// `OpenAIResponsesOptions`: `StreamOptions` plus the Responses API's reasoning and tier controls.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenAIResponsesOptions {
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// The reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ResponsesReasoningEffort>,
    /// The reasoning summary setting, `null` included.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_summary: Option<Option<ReasoningSummarySetting>>,
    /// The service tier, `null` included.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub service_tier: Option<Option<ServiceTier>>,
    /// Tool choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ResponsesToolChoice>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `AzureEndpointOptions`: `StreamOptions` plus the Azure resource coordinates.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AzureEndpointOptions {
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// The Azure API version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_api_version: Option<String>,
    /// The Azure resource name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_resource_name: Option<String>,
    /// The Azure base URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_base_url: Option<String>,
    /// The Azure deployment name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_deployment_name: Option<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `AzureOpenAIResponsesOptions`: the Azure coordinates plus the Responses reasoning controls.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AzureOpenAIResponsesOptions {
    /// The shared member set, nested as in the original's `extends AzureEndpointOptions`.
    ///
    /// These four members are written out below rather than flattened, so this struct keeps one
    /// catch-all and declaration order. `azure_api_version`, `azure_resource_name`,
    /// `azure_base_url` and `azure_deployment_name` live in [`AzureEndpointOptions`] and are
    /// repeated here for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_api_version: Option<String>,
    /// The Azure resource name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_resource_name: Option<String>,
    /// The Azure base URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_base_url: Option<String>,
    /// The Azure deployment name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_deployment_name: Option<String>,
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// The reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ResponsesReasoningEffort>,
    /// Tool choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ResponsesToolChoice>,
    /// The reasoning summary setting, `null` included.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_summary: Option<Option<ReasoningSummarySetting>>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OpenAICodexResponsesOptions`: the Codex protocol's reasoning and verbosity controls.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenAICodexResponsesOptions {
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// The reasoning effort; the Codex API also accepts `"none"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<CodexReasoningEffort>,
    /// The reasoning summary setting, including `"off"`, `"on"` and `null`.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_summary: Option<Option<ReasoningSummarySetting>>,
    /// The service tier, `null` included.
    #[serde(
        default,
        with = "crate::identity::double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub service_tier: Option<Option<ServiceTier>>,
    /// The text verbosity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_verbosity: Option<TextVerbosity>,
    /// Tool choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<CodexToolChoice>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OpenAICodexResponsesOptions.reasoningEffort`: `ResponsesReasoningEffort | "none"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexReasoningEffort {
    /// Reasoning off.
    None,
    /// Minimal.
    Minimal,
    /// Low.
    Low,
    /// Medium.
    Medium,
    /// High.
    High,
    /// Extra-high.
    Xhigh,
    /// Maximum.
    Max,
}

/// `textVerbosity`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TextVerbosity {
    /// Brief answers.
    Low,
    /// Normal answers.
    Medium,
    /// Detailed answers.
    High,
}

/// `OpenAICodexResponsesOptions.toolChoice`: `"auto" | "none" | "required"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexToolChoice {
    /// The model decides.
    Auto,
    /// No tools.
    None,
    /// The model must call a tool.
    Required,
}

/// `OpenAICompletionsOptions`: the chat-completions API's tool choice and reasoning controls.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenAICompletionsOptions {
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Tool choice: the OpenAI chat API's union.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<CompletionsToolChoice>,
    /// The reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<CompletionsReasoningEffort>,
    /// Token budgets per thinking level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budgets: Option<ThinkingBudgets>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OpenAICompletionsOptions.reasoningEffort`: `"minimal" | "low" | "medium" | "high" | "xhigh" |
/// "max"` (no `"none"` here).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompletionsReasoningEffort {
    /// Minimal.
    Minimal,
    /// Low.
    Low,
    /// Medium.
    Medium,
    /// High.
    High,
    /// Extra-high.
    Xhigh,
    /// Maximum.
    Max,
}

/// `ChatCompletionToolChoiceOption`: `'none' | 'auto' | 'required' | allowed | named | named-custom`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionsToolChoice {
    /// `"none" | "auto" | "required"`.
    Preset(CompletionsToolChoicePreset),
    /// A named function: `{ type: "function", function: { name } }`.
    Function {
        /// Always `"function"`.
        #[serde(rename = "type")]
        kind: FunctionToolChoiceKind,
        /// The function to force.
        function: NamedFunction,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A named custom tool: `{ type: "custom", custom: { name } }`.
    Custom {
        /// Always `"custom"`.
        #[serde(rename = "type")]
        kind: CustomToolChoiceKind,
        /// The tool to force.
        custom: NamedFunction,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
    /// A constrained set of tools: `{ type: "allowed_tools", allowed_tools: { … } }`.
    Allowed {
        /// Always `"allowed_tools"`.
        #[serde(rename = "type")]
        kind: AllowedToolsKind,
        /// The allowed set.
        allowed_tools: CompletionsAllowedTools,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
}

/// The preset `toolChoice` values of the chat-completions API.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompletionsToolChoicePreset {
    /// No tools.
    None,
    /// The model decides.
    Auto,
    /// The model must call some tool.
    Required,
}

/// `ChatCompletionAllowedTools`: `{ mode, tools }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionsAllowedTools {
    /// Whether the model picks from the set or must call one of them.
    pub mode: AllowedToolsMode,
    /// The tool definitions it may choose from, verbatim.
    pub tools: Vec<JsonObject>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `DpiMessagesOptions`: the pi-messages gateway's options.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DpiMessagesOptions {
    /// The API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OrderedMap<String>>,
    /// Custom request headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<OrderedMap<Option<String>>>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<crate::identity::ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<crate::options::Transport>,
    /// Prompt cache retention preference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<crate::model::CacheRetention>,
    /// A session identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Request metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// The reasoning level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ThinkingLevel>,
    /// Tool choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<DpiMessagesToolChoice>,
    /// Ask the backend for debug metadata, such as routing response headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub debug: Option<bool>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `DpiMessagesOptions.toolChoice`: `"auto" | "none" | "required" | { function: { name } }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DpiMessagesToolChoice {
    /// One of the three presets.
    Preset(CompletionsToolChoicePreset),
    /// A named function.
    Function {
        /// The function to force.
        function: NamedFunction,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_options_carry_their_own_members_after_the_shared_ones() {
        let options = AnthropicOptions {
            api_key: Some("k".to_string()),
            temperature: Some(JsNumber::new(1.0)),
            thinking_enabled: Some(true),
            thinking_budget_tokens: Some(JsNumber::new(2048.0)),
            effort: Some(AnthropicEffort::Xhigh),
            tool_choice: Some(AnthropicToolChoice::Tool(NamedToolChoice {
                kind: NamedToolChoiceKind::Tool,
                name: "read".to_string(),
                extra: Extra::new(),
            })),
            ..AnthropicOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"apiKey":"k","temperature":1,"thinkingEnabled":true,"thinkingBudgetTokens":2048,"effort":"xhigh","toolChoice":{"type":"tool","name":"read"}}"#
        );
    }

    #[test]
    fn a_preset_tool_choice_is_a_bare_string() {
        let options = AnthropicOptions {
            tool_choice: Some(AnthropicToolChoice::Preset(AnthropicToolChoicePreset::Any)),
            ..AnthropicOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"toolChoice":"any"}"#
        );
    }

    #[test]
    fn responses_tool_choice_covers_preset_named_and_hosted() {
        let cases = [
            (r#""required""#, r#""required""#),
            (
                r#"{"type":"function","name":"read"}"#,
                r#"{"type":"function","name":"read"}"#,
            ),
            (
                r#"{"type":"web_search_preview"}"#,
                r#"{"type":"web_search_preview"}"#,
            ),
            (
                r#"{"type":"custom","name":"c"}"#,
                r#"{"type":"custom","name":"c"}"#,
            ),
            (
                r#"{"type":"mcp","server_label":"deepwiki"}"#,
                r#"{"type":"mcp","server_label":"deepwiki"}"#,
            ),
            (
                r#"{"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"f"}]}"#,
                r#"{"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"f"}]}"#,
            ),
        ];
        for (input, expected) in cases {
            let choice: ResponsesToolChoice = serde_json::from_str(input).unwrap();
            assert_eq!(
                serde_json::to_string(&choice).unwrap(),
                expected,
                "input {input}"
            );
        }
    }

    #[test]
    fn a_null_reasoning_summary_and_service_tier_are_kept() {
        let options = OpenAIResponsesOptions {
            reasoning_summary: Some(None),
            service_tier: Some(None),
            ..OpenAIResponsesOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"reasoningSummary":null,"serviceTier":null}"#
        );
    }

    #[test]
    fn google_thinking_keeps_a_negative_budget() {
        let options = GoogleOptions {
            thinking: Some(GoogleThinking {
                enabled: true,
                budget_tokens: Some(JsNumber::new(-1.0)),
                level: Some(GoogleApiThinkingLevel::Xhigh),
                extra: Extra::new(),
            }),
            ..GoogleOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"thinking":{"enabled":true,"budgetTokens":-1,"level":"XHIGH"}}"#
        );
    }

    #[test]
    fn mistral_forces_a_function() {
        let choice: MistralToolChoice =
            serde_json::from_str(r#"{"type":"function","function":{"name":"f"}}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&choice).unwrap(),
            r#"{"type":"function","function":{"name":"f"}}"#
        );
    }

    #[test]
    fn completions_allows_a_tool_set() {
        let choice: CompletionsToolChoice = serde_json::from_str(
            r#"{"type":"allowed_tools","allowed_tools":{"mode":"required","tools":[{"type":"function","function":{"name":"f"}}]}}"#,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&choice).unwrap(),
            r#"{"type":"allowed_tools","allowed_tools":{"mode":"required","tools":[{"type":"function","function":{"name":"f"}}]}}"#
        );
    }

    #[test]
    fn azure_coordinates_keep_their_wire_names() {
        let options = AzureOpenAIResponsesOptions {
            azure_api_version: Some("v1".to_string()),
            azure_deployment_name: Some("deploy".to_string()),
            reasoning_effort: Some(ResponsesReasoningEffort::High),
            ..AzureOpenAIResponsesOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"azureApiVersion":"v1","azureDeploymentName":"deploy","reasoningEffort":"high"}"#
        );
    }

    #[test]
    fn unknown_members_of_every_option_set_survive() {
        let anthropic: AnthropicOptions =
            serde_json::from_str(r#"{"futureField":1e-7,"thinkingEnabled":false}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&anthropic).unwrap(),
            r#"{"thinkingEnabled":false,"futureField":1e-7}"#
        );
    }
}
