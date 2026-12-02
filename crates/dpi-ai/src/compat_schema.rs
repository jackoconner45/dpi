// Compatibility schemas: `providers/compat-schema.ts`.
//
// One JSON Schema document per chat/classifier API plus the provider-level superset, describing
// the `compat` overrides a catalog entry or `models.json` may set. Property names, value shapes and
// descriptions match the original; every member is optional, which `union(..., null)` encodes so
// absence and explicit `null` both validate.

use serde_json::Value;

use crate::model_schema::model_cost_schema;
use crate::schema_builders::{
    array_schema, bool_schema, null_schema, num_schema, open_object, str_schema, string_literal,
    string_record, union_schema,
};

fn opt_bool(description: &str, default: Option<bool>) -> Value {
    union_schema(
        vec![bool_schema(Some(description), default), null_schema()],
        None,
        None,
    )
}

fn opt_string_literal(value: &str, description: &str) -> Value {
    union_schema(
        vec![string_literal(value, Some(description)), null_schema()],
        None,
        None,
    )
}

fn opt_union_literals(values: &[&str], description: &str) -> Value {
    let mut variants: Vec<Value> = values
        .iter()
        .map(|value| string_literal(value, None))
        .collect();
    variants.push(null_schema());
    union_schema(variants, Some(description), None)
}

fn opt_number(description: &str) -> Value {
    union_schema(
        vec![
            num_schema(false, None, None, false, Some(description), None),
            null_schema(),
        ],
        None,
        None,
    )
}

/// `SessionAffinityFormatSchema`.
#[must_use]
pub fn session_affinity_format_schema() -> Value {
    union_schema(
        vec![
            string_literal("openai", None),
            string_literal("openai-nosession", None),
            string_literal("openrouter", None),
        ],
        Some("Session-affinity header format used to route related requests consistently."),
        None,
    )
}

/// `ThinkingTokenBudgetFieldSchema`.
#[must_use]
pub fn thinking_token_budget_field_schema() -> Value {
    union_schema(
        vec![
            string_literal("thinking_token_budget", None),
            string_literal("thinking_budget", None),
            string_literal("thinking_budget_tokens", None),
        ],
        Some(
            "Top-level request field name used to cap reasoning tokens. \"thinking_token_budget\" is used by vLLM, \"thinking_budget\" by Qwen, DashScope, or SGLang, and \"thinking_budget_tokens\" by llama.cpp.",
        ),
        None,
    )
}

/// `ChatTemplateKwargValueSchema`.
#[must_use]
pub fn chat_template_kwarg_value_schema() -> Value {
    let var_value = union_schema(
        vec![
            string_literal("thinking.enabled", None),
            string_literal("thinking.effort", None),
            string_literal("thinking.budget", None),
        ],
        None,
        None,
    );
    let var_object = open_object(
        vec![
            ("$var", var_value),
            (
                "omitWhenOff",
                union_schema(vec![bool_schema(None, None), null_schema()], None, None),
            ),
        ],
        None,
        true,
    );
    union_schema(
        vec![
            str_schema(None, None, None),
            num_schema(false, None, None, false, None, None),
            bool_schema(None, None),
            null_schema(),
            var_object,
        ],
        None,
        None,
    )
}

fn percentile_cutoffs(metric: &str) -> Value {
    let field = |p: &'static str| {
        (
            p,
            union_schema(
                vec![
                    num_schema(
                        false,
                        None,
                        None,
                        false,
                        Some(&format!("{metric} at the {p} percentile.")),
                        None,
                    ),
                    null_schema(),
                ],
                None,
                None,
            ),
        )
    };
    // `open_object` takes `Vec<(&str, Value)>`; build with owned keys via a helper below.
    open_object_str(
        vec![field("p50"), field("p75"), field("p90"), field("p99")],
        None,
        true,
    )
}

fn open_object_str(
    properties: Vec<(&str, Value)>,
    description: Option<&str>,
    additional: bool,
) -> Value {
    open_object(properties, description, additional)
}

/// `OpenRouterRoutingSchema`.
#[must_use]
pub fn openrouter_routing_schema() -> Value {
    open_object(
        vec![
            (
                "allow_fallbacks",
                union_schema(
                    vec![
                        bool_schema(
                            Some("Whether to allow backup providers to serve requests."),
                            Some(true),
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "require_parameters",
                union_schema(
                    vec![
                        bool_schema(
                            Some(
                                "Whether to filter providers to only those that support all parameters in the request.",
                            ),
                            Some(false),
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "data_collection",
                union_schema(
                    vec![
                        string_literal("deny", None),
                        string_literal("allow", None),
                        null_schema(),
                    ],
                    Some(
                        "Data collection setting. \"allow\": allow providers that may store or train on data. \"deny\": only use providers that do not collect user data.",
                    ),
                    Some(serde_json::Value::String("allow".to_string())),
                ),
            ),
            (
                "zdr",
                union_schema(
                    vec![
                        bool_schema(
                            Some(
                                "Whether to restrict routing to only ZDR (Zero Data Retention) endpoints.",
                            ),
                            None,
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "enforce_distillable_text",
                union_schema(
                    vec![
                        bool_schema(
                            Some(
                                "Whether to restrict routing to only models that allow text distillation.",
                            ),
                            None,
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "order",
                union_schema(
                    vec![
                        array_schema(
                            str_schema(None, None, None),
                            Some(
                                "An ordered list of provider names or slugs to try in sequence, falling back to the next if unavailable.",
                            ),
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "only",
                union_schema(
                    vec![
                        array_schema(
                            str_schema(None, None, None),
                            Some(
                                "List of provider names or slugs to exclusively allow for this request.",
                            ),
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "ignore",
                union_schema(
                    vec![
                        array_schema(
                            str_schema(None, None, None),
                            Some("List of provider names or slugs to skip for this request."),
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "quantizations",
                union_schema(
                    vec![
                        array_schema(
                            str_schema(None, None, None),
                            Some(
                                "A list of quantization levels to filter providers by, for example [\"fp16\", \"bf16\", \"fp8\", \"fp6\", \"int8\", \"int4\", \"fp4\", \"fp32\"].",
                            ),
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "sort",
                union_schema(
                    vec![
                        str_schema(None, None, None),
                        open_object(
                            vec![
                                (
                                    "by",
                                    union_schema(
                                        vec![
                                            str_schema(
                                                None,
                                                Some(
                                                    "The sorting metric, such as \"price\", \"throughput\", or \"latency\".",
                                                ),
                                                None,
                                            ),
                                            null_schema(),
                                        ],
                                        None,
                                        None,
                                    ),
                                ),
                                (
                                    "partition",
                                    union_schema(
                                        vec![str_schema(None, None, None), null_schema()],
                                        Some("Partitioning strategy: \"model\" or \"none\"."),
                                        Some(serde_json::Value::String("model".to_string())),
                                    ),
                                ),
                            ],
                            None,
                            true,
                        ),
                        null_schema(),
                    ],
                    Some(
                        "Sorting strategy. Can be a string such as \"price\", \"throughput\", or \"latency\", or an object.",
                    ),
                    None,
                ),
            ),
            (
                "max_price",
                union_schema(
                    vec![
                        open_object(
                            vec![
                                (
                                    "prompt",
                                    union_schema(
                                        vec![
                                            num_schema(
                                                false,
                                                None,
                                                None,
                                                false,
                                                Some("Price per million prompt tokens."),
                                                None,
                                            ),
                                            str_schema(None, None, None),
                                            null_schema(),
                                        ],
                                        None,
                                        None,
                                    ),
                                ),
                                (
                                    "completion",
                                    union_schema(
                                        vec![
                                            num_schema(
                                                false,
                                                None,
                                                None,
                                                false,
                                                Some("Price per million completion tokens."),
                                                None,
                                            ),
                                            str_schema(None, None, None),
                                            null_schema(),
                                        ],
                                        None,
                                        None,
                                    ),
                                ),
                                (
                                    "image",
                                    union_schema(
                                        vec![
                                            num_schema(
                                                false,
                                                None,
                                                None,
                                                false,
                                                Some("Price per image."),
                                                None,
                                            ),
                                            str_schema(None, None, None),
                                            null_schema(),
                                        ],
                                        None,
                                        None,
                                    ),
                                ),
                                (
                                    "audio",
                                    union_schema(
                                        vec![
                                            num_schema(
                                                false,
                                                None,
                                                None,
                                                false,
                                                Some("Price per audio unit."),
                                                None,
                                            ),
                                            str_schema(None, None, None),
                                            null_schema(),
                                        ],
                                        None,
                                        None,
                                    ),
                                ),
                                (
                                    "request",
                                    union_schema(
                                        vec![
                                            num_schema(
                                                false,
                                                None,
                                                None,
                                                false,
                                                Some("Price per request."),
                                                None,
                                            ),
                                            str_schema(None, None, None),
                                            null_schema(),
                                        ],
                                        None,
                                        None,
                                    ),
                                ),
                            ],
                            Some("Maximum price per million tokens in USD."),
                            true,
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "preferred_min_throughput",
                union_schema(
                    vec![
                        num_schema(false, None, None, false, None, None),
                        percentile_cutoffs("Minimum tokens per second"),
                        null_schema(),
                    ],
                    Some(
                        "Preferred minimum throughput in tokens per second. A number applies to p50.",
                    ),
                    None,
                ),
            ),
            (
                "preferred_max_latency",
                union_schema(
                    vec![
                        num_schema(false, None, None, false, None, None),
                        percentile_cutoffs("Maximum latency in seconds"),
                        null_schema(),
                    ],
                    Some("Preferred maximum latency in seconds. A number applies to p50."),
                    None,
                ),
            ),
        ],
        Some(
            "OpenRouter provider routing preferences. Controls which upstream providers OpenRouter routes requests to. Sent as the provider field in the OpenRouter API request body. See https://openrouter.ai/docs/guides/routing/provider-selection.",
        ),
        true,
    )
}

/// `VercelGatewayRoutingSchema`.
#[must_use]
pub fn vercel_gateway_routing_schema() -> Value {
    open_object(
        vec![
            (
                "only",
                union_schema(
                    vec![
                        array_schema(
                            str_schema(None, None, None),
                            Some(
                                "List of provider slugs to exclusively use for this request, for example [\"bedrock\", \"anthropic\"].",
                            ),
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
            (
                "order",
                union_schema(
                    vec![
                        array_schema(
                            str_schema(None, None, None),
                            Some(
                                "List of provider slugs to try in order, for example [\"anthropic\", \"openai\"].",
                            ),
                        ),
                        null_schema(),
                    ],
                    None,
                    None,
                ),
            ),
        ],
        Some(
            "Vercel AI Gateway routing preferences. Controls which upstream providers the gateway routes requests to. See https://vercel.com/docs/ai-gateway/models-and-providers/provider-options.",
        ),
        true,
    )
}

/// `AnthropicAllowedFallbackModelSchema`.
#[must_use]
pub fn anthropic_allowed_fallback_model_schema() -> Value {
    open_object(
        vec![
            ("provider", str_schema(Some(1), None, None)),
            ("model", str_schema(Some(1), None, None)),
            ("cost", model_cost_schema()),
        ],
        Some("An Anthropic server-side refusal fallback model with local pricing metadata."),
        true,
    )
}

fn opt_prompt_cache_key_mode(description: &str) -> Value {
    union_schema(
        vec![
            string_literal("auto", None),
            string_literal("enabled", None),
            string_literal("disabled", None),
            null_schema(),
        ],
        Some(description),
        None,
    )
}

fn opt_session_affinity_format(description: &str) -> Value {
    union_schema(
        vec![
            string_literal("openai", None),
            string_literal("openai-nosession", None),
            string_literal("openrouter", None),
            null_schema(),
        ],
        Some(description),
        None,
    )
}
fn openai_completions_compat_properties() -> Vec<(&'static str, Value)> {
    vec![
        (
            "supportsStore",
            opt_bool(
                "Whether the provider supports the store field. Default: auto-detected from URL.",
                None,
            ),
        ),
        (
            "supportsDeveloperRole",
            opt_bool(
                "Whether to send system messages of reasoning models (the system prompt and mid-conversation system messages) with the developer role instead of system. Default: true only for api.openai.com.",
                None,
            ),
        ),
        (
            "supportsReasoningEffort",
            opt_bool(
                "Whether the provider supports reasoning_effort. Default: auto-detected from URL.",
                None,
            ),
        ),
        (
            "supportsUsageInStreaming",
            opt_bool(
                "Whether the provider supports stream_options.include_usage for token usage in streaming responses.",
                Some(true),
            ),
        ),
        (
            "supportsFinishReason",
            opt_bool(
                "Whether streamed responses include finish_reason. When false, dpi infers stop or toolUse when the stream ends.",
                Some(true),
            ),
        ),
        (
            "maxTokensField",
            opt_union_literals(
                &["max_completion_tokens", "max_tokens"],
                "Which field to use for max tokens. Default: auto-detected from URL.",
            ),
        ),
        (
            "requiresToolResultName",
            opt_bool(
                "Whether tool results require the name field. Default: auto-detected from URL.",
                None,
            ),
        ),
        (
            "requiresAssistantAfterToolResult",
            opt_bool(
                "Whether a user message after tool results requires an assistant message in between. Default: auto-detected from URL.",
                None,
            ),
        ),
        (
            "requiresNonNullAssistantContent",
            opt_bool(
                "Whether replayed assistant messages with no text (e.g. tool-call-only messages) must send \"\" instead of null content. Default: false.",
                None,
            ),
        ),
        (
            "requiresToolsWithToolHistory",
            opt_bool(
                "Whether requests without tools must send \"tools\": [] when the conversation contains tool calls or tool results. Needed by some proxies in front of Anthropic, such as older LiteLLM versions. Default: false, the field is omitted.",
                None,
            ),
        ),
        (
            "requiresThinkingAsText",
            opt_bool(
                "Whether thinking blocks must be converted to text blocks with <thinking> delimiters. Default: auto-detected from URL.",
                None,
            ),
        ),
        (
            "requiresReasoningContentOnAssistantMessages",
            opt_bool(
                "Whether all replayed assistant messages must include an empty reasoning_content field when reasoning is enabled. Default: auto-detected from URL.",
                None,
            ),
        ),
        (
            "thinkingFormat",
            opt_union_literals(
                &[
                    "openai",
                    "openrouter",
                    "deepseek",
                    "together",
                    "baseten",
                    "zai",
                    "qwen",
                    "chat-template",
                    "qwen-chat-template",
                    "string-thinking",
                ],
                "Format for reasoning or thinking parameters. When omitted, dpi auto-detects the format from the provider URL. \"openai\" uses reasoning_effort, \"openrouter\" uses reasoning.effort, \"deepseek\" uses thinking.type plus reasoning_effort when supported, \"together\" uses reasoning.enabled plus reasoning_effort when supported, \"baseten\" uses configurable chat_template_args plus reasoning_effort when supported, \"zai\" uses thinking.type, \"qwen\" uses top-level enable_thinking, \"qwen-chat-template\" uses chat_template_kwargs.enable_thinking and preserve_thinking, \"chat-template\" uses configurable chat_template_kwargs, and \"string-thinking\" uses top-level thinking.",
            ),
        ),
        ("chatTemplateKwargs", {
            let record = string_record(
                chat_template_kwarg_value_schema(),
                Some(
                    "Kwargs sent as chat_template_kwargs when thinkingFormat is \"chat-template\". Use $var with \"thinking.enabled\", \"thinking.effort\", or \"thinking.budget\" for dpi-controlled values.",
                ),
            );
            union_schema(vec![record, null_schema()], None, None)
        }),
        ("chatTemplateArgs", {
            let record = string_record(
                chat_template_kwarg_value_schema(),
                Some(
                    "Arguments sent as chat_template_args when thinkingFormat is \"baseten\". Use $var with \"thinking.enabled\", \"thinking.effort\", or \"thinking.budget\" for dpi-controlled values.",
                ),
            );
            union_schema(vec![record, null_schema()], None, None)
        }),
        (
            "openRouterRouting",
            union_schema(vec![openrouter_routing_schema(), null_schema()], None, None),
        ),
        (
            "vercelGatewayRouting",
            union_schema(
                vec![vercel_gateway_routing_schema(), null_schema()],
                None,
                None,
            ),
        ),
        (
            "zaiToolStream",
            opt_bool(
                "Whether z.ai supports top-level tool_stream for streaming tool call deltas.",
                Some(false),
            ),
        ),
        (
            "thinkingTokenBudgetField",
            union_schema(
                vec![
                    string_literal("thinking_token_budget", None),
                    string_literal("thinking_budget", None),
                    string_literal("thinking_budget_tokens", None),
                    null_schema(),
                ],
                Some(
                    "Top-level request field used to cap reasoning tokens from thinkingBudgets. Reasoning and the answer share max_tokens on these endpoints. \"thinking_token_budget\" is vLLM, \"thinking_budget\" is Qwen, DashScope, or SGLang, and \"thinking_budget_tokens\" is llama.cpp. Off by default and not set on the generated catalog.",
                ),
                None,
            ),
        ),
        (
            "supportsThinkingTokenBudget",
            opt_bool(
                "Alias for thinkingTokenBudgetField: \"thinking_token_budget\" (vLLM). Prefer thinkingTokenBudgetField.",
                Some(false),
            ),
        ),
        (
            "supportsOpenAIGrammarTools",
            opt_bool(
                "Whether the provider supports OpenAI custom tools with Lark or regex grammar formats. When false, grammar-constrained tools fall back to normal function tools. The generated catalog enables this for capable models.",
                Some(false),
            ),
        ),
        (
            "supportsMidConvoSystemMessages",
            opt_bool(
                "Whether the exact model accepts system or developer messages after the conversation has started. When false, later system messages are folded into the leading system message. The generated catalog enables this for verified models.",
                Some(false),
            ),
        ),
        (
            "supportsMidConvoToolAdditions",
            opt_bool(
                "Whether system messages can introduce additional tools mid-conversation. Requires supportsMidConvoSystemMessages. The generated catalog enables this for capable models.",
                Some(false),
            ),
        ),
        (
            "supportsStrictMode",
            opt_bool(
                "Whether the provider supports the strict field in tool definitions. Generated capable models enable it explicitly.",
                Some(false),
            ),
        ),
        (
            "cacheControlFormat",
            opt_string_literal(
                "anthropic",
                "Cache control convention for prompt caching. Anthropic applies cache_control markers to the system prompt, last tool definition, and last user, assistant, or tool-result text content.",
            ),
        ),
        (
            "sendSessionAffinityHeaders",
            opt_bool(
                "Whether to send session-affinity data from options.sessionId. Default: true for OpenRouter endpoints, false otherwise.",
                None,
            ),
        ),
        (
            "sessionAffinityFormat",
            opt_session_affinity_format(
                "Session-affinity header format. openai sends session_id, x-client-request-id, and x-session-affinity; openai-nosession sends x-client-request-id and x-session-affinity; openrouter sends x-session-id. Does not affect prompt_cache_key. Default: auto-detected.",
            ),
        ),
        (
            "promptCacheKeyMode",
            opt_prompt_cache_key_mode(
                "Controls the prompt_cache_key request field. auto sends it to api.openai.com, or with long cache retention when supportsLongCacheRetention is true; enabled sends it whenever caching is active, for compatible proxies; disabled never sends it. Default: auto.",
            ),
        ),
        (
            "supportsLongCacheRetention",
            opt_bool(
                "Whether the provider supports long prompt cache retention (prompt_cache_retention: \"24h\" or Anthropic-style cache_control.ttl: \"1h\", depending on format). Default: auto-detected from provider and URL.",
                None,
            ),
        ),
        (
            "vllmPriority",
            opt_number(
                "vLLM scheduler priority sent as the top-level priority request field. Lower values are handled earlier and the server default is 0. Only meaningful with --scheduling-policy priority. Off by default and not set on the generated catalog.",
            ),
        ),
    ]
}

/// `OpenAICompletionsCompatSchema`.
#[must_use]
pub fn openai_completions_compat_schema() -> Value {
    open_object(
        openai_completions_compat_properties(),
        Some(
            "Compatibility settings for OpenAI-compatible completions APIs. Use this to override URL-based auto-detection for custom providers.",
        ),
        true,
    )
}

fn openai_responses_compat_properties() -> Vec<(&'static str, Value)> {
    vec![
        (
            "supportsDeveloperRole",
            opt_bool(
                "Whether the provider supports the developer role instead of system.",
                Some(true),
            ),
        ),
        (
            "supportsMidConvoSystemMessages",
            opt_bool(
                "Whether the exact model accepts developer or system messages after the conversation has started. When false, later system messages are folded into the leading system message. The generated catalog enables this for verified models.",
                Some(false),
            ),
        ),
        (
            "sessionAffinityFormat",
            opt_session_affinity_format(
                "Session-affinity header format. openai sends session-id and x-client-request-id; openai-nosession sends x-client-request-id; openrouter sends x-session-id. Does not affect prompt_cache_key. Default: auto-detected.",
            ),
        ),
        (
            "promptCacheKeyMode",
            opt_prompt_cache_key_mode(
                "Controls the prompt_cache_key request field. auto and enabled send it whenever caching is active; disabled never sends it, for compatible proxies that reject it. Default: auto.",
            ),
        ),
        (
            "supportsLongCacheRetention",
            opt_bool(
                "Whether the provider supports long prompt cache retention. This uses prompt_cache_options.ttl: \"30m\" on GPT-5.6+ and prompt_cache_retention: \"24h\" on earlier models.",
                Some(true),
            ),
        ),
        (
            "supportsStrictMode",
            opt_bool(
                "Whether the provider supports strict JSON-schema function tools. Defaults are API-specific; generated OpenAI models enable it explicitly.",
                None,
            ),
        ),
        (
            "supportsOpenAIGrammarTools",
            opt_bool(
                "Whether to emit OpenAI custom tools with Lark or regex grammar formats. When false, grammar-constrained tools fall back to normal function tools. The generated catalog enables this for capable models.",
                Some(false),
            ),
        ),
        (
            "supportsAdditionalTools",
            opt_bool(
                "Whether the model supports message-anchored additional_tools input items.",
                Some(false),
            ),
        ),
        (
            "supportsToolSearch",
            opt_bool(
                "Whether the model supports client-executed tool search for transcript-anchored additions.",
                Some(false),
            ),
        ),
        (
            "supportsExplicitPromptCacheMode",
            opt_bool(
                "Whether the model accepts prompt_cache_options. Older OpenAI models reject the parameter.",
                Some(false),
            ),
        ),
        (
            "supportsMidConvoEffort",
            opt_bool(
                "Whether thinking level changes are sent as configuration_update input items instead of changing reasoning.effort, so a change keeps the prompt cache. Used by the openai-responses and openai-codex-responses APIs, and ignored with Sign in with ChatGPT on the openai provider.",
                Some(false),
            ),
        ),
        (
            "supportsMaxOutputTokens",
            opt_bool(
                "Whether the provider accepts max_output_tokens. Some Codex-protocol gateways reject it.",
                Some(true),
            ),
        ),
    ]
}

/// `OpenAIResponsesCompatSchema`, shared by the three Responses-family apis.
#[must_use]
pub fn openai_responses_compat_schema() -> Value {
    open_object(
        openai_responses_compat_properties(),
        Some("Compatibility settings for OpenAI Responses APIs."),
        true,
    )
}

fn anthropic_messages_compat_properties() -> Vec<(&'static str, Value)> {
    vec![
        (
            "supportsEagerToolInputStreaming",
            opt_bool(
                "Whether the provider accepts per-tool eager_input_streaming. When false, the Anthropic provider omits tools[].eager_input_streaming and sends the legacy fine-grained-tool-streaming-2025-05-14 beta header for tool-enabled requests.",
                Some(true),
            ),
        ),
        (
            "supportsLongCacheRetention",
            opt_bool(
                "Whether the provider supports Anthropic long cache retention through cache_control.ttl.",
                Some(true),
            ),
        ),
        (
            "sendSessionAffinityHeaders",
            opt_bool(
                "Whether to send x-session-affinity from options.sessionId when caching is enabled. Required for providers like Fireworks that use session affinity for prompt cache routing; requests to the same replica maximize cache hits. Default: true for OpenRouter endpoints, false otherwise.",
                None,
            ),
        ),
        ("sessionAffinityFormat", {
            let literal = string_literal(
                "openrouter",
                Some(
                    "Session-affinity format. openrouter sends x-session-id; when unset, sends x-session-affinity.",
                ),
            );
            union_schema(vec![literal, null_schema()], None, None)
        }),
        (
            "supportsCacheControlOnTools",
            opt_bool(
                "Whether the provider supports Anthropic-style cache_control markers on tool definitions. When false, cache_control is omitted from tool parameters. Some Anthropic-compatible providers, such as Fireworks, do not support this field on tools and may reject or ignore it.",
                Some(true),
            ),
        ),
        (
            "supportsTemperature",
            opt_bool(
                "Whether the model accepts the Anthropic temperature request field. Claude Opus 4.7+ rejects non-default values.",
                Some(true),
            ),
        ),
        (
            "forceAdaptiveThinking",
            opt_bool(
                "Whether to force adaptive thinking (thinking.type: adaptive plus output_config.effort) regardless of model ID. Built-in models that require adaptive thinking set this in generated metadata. Custom Anthropic-compatible providers can set this to true for any model whose upstream requires the adaptive format. Set false to opt out on overridden built-in models.",
                Some(false),
            ),
        ),
        (
            "allowEmptySignature",
            opt_bool(
                "Whether to replay empty thinking signatures instead of converting thinking to text.",
                Some(false),
            ),
        ),
        (
            "supportsStrictTools",
            opt_bool(
                "Whether the provider supports Anthropic strict tool schemas. Generated Anthropic models enable it explicitly.",
                Some(false),
            ),
        ),
        (
            "supportsMidConvoEffort",
            opt_bool(
                "Whether the exact model transport supports effort-only system messages and thinking binding controls.",
                Some(false),
            ),
        ),
        (
            "supportsMidConvoSystemMessages",
            opt_bool(
                "Whether the exact model accepts system-role messages inside the conversation. When false, later system messages are folded into the top-level system prompt.",
                Some(false),
            ),
        ),
        (
            "supportsMidConvoToolChanges",
            opt_bool(
                "Whether the exact model accepts mid-conversation tool_addition and tool_removal blocks. Requires supportsMidConvoSystemMessages.",
                Some(false),
            ),
        ),
        (
            "supportsMessageThreads",
            opt_bool(
                "Whether the endpoint supports Anthropic message threads, which let a request with a session id send only the new messages and continue from the previous reply. Default: true for a baseUrl on api.anthropic.com, false otherwise. Set true for gateways that forward the thread request field.",
                None,
            ),
        ),
        ("allowedFallbackModels", {
            let list = array_schema(
                anthropic_allowed_fallback_model_schema(),
                Some(
                    "Models Anthropic accepts for server-side refusal fallback, with local pricing metadata for returned fallback responses. When absent or empty, callers must omit fallbacks; Anthropic rejects the field for models with no permitted fallback targets.",
                ),
            );
            union_schema(vec![list, null_schema()], None, None)
        }),
    ]
}

/// `AnthropicMessagesCompatSchema`.
#[must_use]
pub fn anthropic_messages_compat_schema() -> Value {
    open_object(
        anthropic_messages_compat_properties(),
        Some("Compatibility settings for Anthropic Messages-compatible APIs."),
        true,
    )
}

fn bedrock_compat_properties() -> Vec<(&'static str, Value)> {
    vec![
        (
            "supportsStrictMode",
            opt_bool(
                "Whether the model supports Bedrock strict tool schemas.",
                Some(false),
            ),
        ),
        (
            "supportsReasoningReplay",
            opt_bool(
                "Whether the model accepts reasoning blocks from earlier assistant messages. When false, earlier reasoning is not sent back. The generated catalog disables this for Kimi K3 models, which fail on Converse when it is sent.",
                Some(true),
            ),
        ),
    ]
}

/// `BedrockCompatSchema`.
#[must_use]
pub fn bedrock_compat_schema() -> Value {
    open_object(
        bedrock_compat_properties(),
        Some("Compatibility settings for Amazon Bedrock models."),
        true,
    )
}

fn mistral_conversations_compat_properties() -> Vec<(&'static str, Value)> {
    vec![
        (
            "supportsMidConvoSystemMessages",
            opt_bool(
                "Whether the exact model accepts system messages after the conversation has started. When false, later system messages are folded into the leading system message.",
                Some(false),
            ),
        ),
        (
            "supportsStrictMode",
            opt_bool(
                "Whether the model supports strict (schema-constrained) function tools.",
                Some(false),
            ),
        ),
    ]
}

/// `MistralConversationsCompatSchema`.
#[must_use]
pub fn mistral_conversations_compat_schema() -> Value {
    open_object(
        mistral_conversations_compat_properties(),
        Some("Compatibility settings for the Mistral chat API."),
        true,
    )
}

fn google_compat_properties() -> Vec<(&'static str, Value)> {
    vec![(
        "supportsStrictMode",
        opt_bool(
            "Whether the model enforces strict tools through Gemini's VALIDATED function-calling mode. Default: true for model IDs containing gemini-3 or a later version, such as gemini-3-pro or vendor-gemini-4-argon, false otherwise. Set true for Gemini 3+ models served under IDs without the version.",
            None,
        ),
    )]
}

/// `GoogleCompatSchema`, shared by the two Google apis.
#[must_use]
pub fn google_compat_schema() -> Value {
    open_object(
        google_compat_properties(),
        Some("Compatibility settings for the Google Generative AI and Vertex APIs."),
        true,
    )
}

fn system_one_compat_properties() -> Vec<(&'static str, Value)> {
    vec![
        (
            "imageInput",
            union_schema(
                vec![
                    string_literal("assets", None),
                    string_literal("images", None),
                    string_literal("state-image-urls", None),
                    null_schema(),
                ],
                Some(
                    "How the service takes classifier images. \"assets\" sends TypeSafe's assets map (PNG and JPEG) and references the images from the state, as TypeSafe and Jev on Workers AI expect. \"images\" sends Clef's images list of data URLs (PNG, JPEG, and WebP, at most four), as Clef on Workers AI expects. \"state-image-urls\" places image_url parts before the state, as OpenRouter expects; OpenRouter drops assets without an error. Auto-detected from the provider, baseUrl, and model ID. Classifier models read it from the provider-level compat; models and modelOverrides entries apply to chat models only.",
                ),
                None,
            ),
        ),
        (
            "sendImageOptInHeader",
            opt_bool(
                "Whether requests with images send the TypeSafe-Danger-Zone-Images: true header, which TypeSafe's own API requires for its experimental image input. Defaults to true for the typesafe-system-one API unless the model is detected as OpenRouter.",
                None,
            ),
        ),
    ]
}

/// `SystemOneCompatSchema`, shared by the two System One apis.
#[must_use]
pub fn system_one_compat_schema() -> Value {
    open_object(
        system_one_compat_properties(),
        Some("Compatibility settings for System One classifier APIs."),
        true,
    )
}

fn provider_compat_property_overrides() -> Vec<(&'static str, Value)> {
    vec![
        (
            "supportsDeveloperRole",
            opt_bool(
                "Whether the provider supports the developer role instead of system. Defaults are API-specific.",
                None,
            ),
        ),
        (
            "supportsMidConvoSystemMessages",
            opt_bool(
                "Whether the exact model accepts system or developer messages after the conversation has started. When false, later system messages are folded into the leading system message.",
                Some(false),
            ),
        ),
        (
            "sessionAffinityFormat",
            opt_session_affinity_format(
                "Session-affinity header format. Defaults are API-specific or auto-detected.",
            ),
        ),
        (
            "promptCacheKeyMode",
            opt_prompt_cache_key_mode(
                "Controls the prompt_cache_key request field for openai-completions and openai-responses: auto keeps each API's default, enabled sends it whenever caching is active, disabled never sends it. Default: auto.",
            ),
        ),
        (
            "supportsMidConvoEffort",
            opt_bool(
                "Whether thinking level changes are sent inside the conversation instead of changing the request's effort, so a change keeps the prompt cache. Used by the anthropic-messages, openai-responses, and openai-codex-responses APIs.",
                Some(false),
            ),
        ),
        (
            "supportsLongCacheRetention",
            opt_bool(
                "Whether the provider supports long prompt cache retention. Defaults are API-specific or auto-detected.",
                None,
            ),
        ),
        (
            "supportsStrictMode",
            opt_bool(
                "Whether the provider supports strict tool schemas. Defaults are API-specific.",
                None,
            ),
        ),
        (
            "supportsOpenAIGrammarTools",
            opt_bool(
                "Whether the provider supports OpenAI custom tools with Lark or regex grammar formats. When false, grammar-constrained tools fall back to normal function tools.",
                Some(false),
            ),
        ),
        (
            "sendSessionAffinityHeaders",
            opt_bool(
                "Whether to send session-affinity data from options.sessionId. Defaults are API-specific.",
                None,
            ),
        ),
    ]
}

/// `ProviderCompatSchema`: the API-agnostic superset for provider-level `models.json` compat.
///
/// Duplicate properties across the per-API groups must carry an override: `mergeCompatProperties`
/// throws `Duplicate compatibility schema property requires an override: <name>` otherwise, and an
/// override that resolves no duplicate throws
/// `Compatibility schema override does not resolve a duplicate property: <name>`. Both refusals are
/// reproduced by [`provider_compat_schema`]'s `debug_assert` + runtime check.
#[must_use]
pub fn provider_compat_schema() -> Value {
    let groups = [
        openai_completions_compat_properties(),
        openai_responses_compat_properties(),
        anthropic_messages_compat_properties(),
        bedrock_compat_properties(),
        mistral_conversations_compat_properties(),
        google_compat_properties(),
        system_one_compat_properties(),
    ];
    let overrides = provider_compat_property_overrides();
    let mut merged: Vec<(String, Value)> = Vec::new();
    let mut duplicates: Vec<String> = Vec::new();
    for group in &groups {
        for (name, schema) in group {
            if merged.iter().any(|(existing, _)| existing == name) {
                duplicates.push((*name).to_string());
                assert!(
                    overrides.iter().any(|(overridden, _)| overridden == name),
                    "Duplicate compatibility schema property requires an override: {name}"
                );
            }
            if let Some(slot) = merged.iter_mut().find(|(existing, _)| existing == name) {
                slot.1 = schema.clone();
            } else {
                merged.push(((*name).to_string(), schema.clone()));
            }
        }
    }
    for (name, _) in &overrides {
        assert!(
            duplicates.iter().any(|duplicate| duplicate == name),
            "Compatibility schema override does not resolve a duplicate property: {name}"
        );
    }
    for (name, schema) in overrides {
        if let Some(slot) = merged.iter_mut().find(|(existing, _)| existing == name) {
            slot.1 = schema;
        } else {
            merged.push((name.to_string(), schema));
        }
    }
    let properties: Vec<(&str, Value)> = merged
        .iter()
        .map(|(name, schema)| (name.as_str(), schema.clone()))
        .collect();
    open_object(
        properties,
        Some("Provider and model compatibility overrides."),
        true,
    )
}

/// `CompatSchemasByApi`: the schema for each API whose models accept compat.
#[must_use]
pub fn compat_schema_for_api(api: &str) -> Option<Value> {
    match api {
        "openai-completions" => Some(openai_completions_compat_schema()),
        "openai-responses" | "azure-openai-responses" | "openai-codex-responses" => {
            Some(openai_responses_compat_schema())
        }
        "anthropic-messages" => Some(anthropic_messages_compat_schema()),
        "bedrock-converse-stream" => Some(bedrock_compat_schema()),
        "mistral-conversations" => Some(mistral_conversations_compat_schema()),
        "google-generative-ai" | "google-vertex" => Some(google_compat_schema()),
        "typesafe-system-one" | "cloudflare-workers-ai-system-one" => {
            Some(system_one_compat_schema())
        }
        _ => None,
    }
}

/// The duplicate property names the provider superset resolves through overrides.
#[must_use]
pub fn duplicate_compat_property_names() -> Vec<String> {
    let groups = [
        openai_completions_compat_properties(),
        openai_responses_compat_properties(),
        anthropic_messages_compat_properties(),
        bedrock_compat_properties(),
        mistral_conversations_compat_properties(),
        google_compat_properties(),
        system_one_compat_properties(),
    ];
    let mut seen: Vec<String> = Vec::new();
    let mut duplicates: Vec<String> = Vec::new();
    for group in &groups {
        for (name, _) in group {
            if seen.iter().any(|existing| existing == name) {
                if !duplicates.iter().any(|existing| existing == name) {
                    duplicates.push((*name).to_string());
                }
            } else {
                seen.push((*name).to_string());
            }
        }
    }
    duplicates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_named_api_has_a_schema_and_unknown_has_none() {
        for api in [
            "openai-completions",
            "openai-responses",
            "azure-openai-responses",
            "openai-codex-responses",
            "anthropic-messages",
            "bedrock-converse-stream",
            "mistral-conversations",
            "google-generative-ai",
            "google-vertex",
            "typesafe-system-one",
            "cloudflare-workers-ai-system-one",
        ] {
            assert!(compat_schema_for_api(api).is_some(), "schema for {api}");
        }
        assert!(compat_schema_for_api("faux").is_none());
    }

    #[test]
    fn the_provider_superset_resolves_every_duplicate() {
        // `ProviderCompatSchema` asserts both directions; building it exercises them.
        let schema = provider_compat_schema();
        for duplicate in duplicate_compat_property_names() {
            assert!(
                schema["properties"][duplicate.as_str()].is_object(),
                "override present for {duplicate}"
            );
        }
        // Spot-check a carried description.
        assert!(
            schema["properties"]["supportsDeveloperRole"]
                .to_string()
                .contains("Defaults are API-specific")
        );
    }

    #[test]
    fn routing_and_kwarg_schemas_have_the_original_shapes() {
        assert!(openrouter_routing_schema()["properties"]["order"].is_object());
        assert!(vercel_gateway_routing_schema()["properties"]["only"].is_object());
        assert!(chat_template_kwarg_value_schema()["anyOf"].is_array());
        assert_eq!(
            thinking_token_budget_field_schema()["anyOf"][0]["const"],
            Value::String("thinking_token_budget".to_string())
        );
    }
}
