// The ConverseStream command: the body `api/bedrock-converse-stream.ts` assembles, in the member
// order the AWS SDK's serialiser writes it in.
//
// Two layers are observable here and they are not the same order:
//
//   * The command input object the adapter builds (`modelId`, `messages`, `system`,
//     `inferenceConfig`, `toolConfig`, `additionalModelRequestFields`, `requestMetadata`).
//   * The JSON body the SDK's serialiser writes from it, which is the *schema's* member order and
//     omits `modelId` (it is a URI label). A nested object is reordered the same way, which is why a
//     tool specification is written `name`, `inputSchema`, `description`, `strict` and an image
//     `format` before `source` even though both are easier to read the other way round.
//
// A recorded request compares body *text*, so this module writes the body itself through the schema
// order rather than building a `JsonObject` and hoping its order survives. That includes a payload the
// caller replaced through `onPayload`: the original hands the replacement to the same serialiser, so a
// member the schema does not model is dropped there and is dropped here.
//
// `document` members are the exception, exactly as in Smithy: `toolSpec.inputSchema.json`,
// `toolUse.input` and `additionalModelRequestFields` are free-form JSON and are written in the order
// the caller's value has.

use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::model::{CacheRetention, Model, ThinkingLevel, ThinkingLevelMap};
use dpi_ai_core::provider_options::{AnthropicToolChoice, AnthropicToolChoicePreset};
use dpi_ai_core::tool::Tool;
use dpi_ai_core::{BedrockOptions, BedrockThinkingDisplay, ProviderEnv, TranscriptContext};

use crate::bedrock::messages::convert_messages;
use crate::bedrock_capabilities;
use crate::clock::Clock;
use crate::constrained_sampling::{
    StrictDecision, json_schema_tool_parameters, prefers_json_schema_strict_sampling,
    resolve_json_schema_strict_sampling, strict_mode_error,
};
use crate::dpi_messages::provider_env_value;

/// The wire name of this API, as `Model.api` carries it.
pub const API: &str = "bedrock-converse-stream";

/// `THINKING_BINDING_CONTROLS_BETA`.
const THINKING_BINDING_CONTROLS_BETA: &str = "thinking-binding-controls-2026-08-01";

/// `INTERLEAVED_THINKING_BETA`.
const INTERLEAVED_THINKING_BETA: &str = "interleaved-thinking-2025-05-14";

/// `CacheTTL.ONE_HOUR`: the long cache tier's marker.
const CACHE_TTL_ONE_HOUR: &str = "1h";

/// `CachePointType.DEFAULT`.
const CACHE_POINT_TYPE: &str = "default";

/// The default thinking budget per level, in tokens.
fn default_thinking_budget(level: ThinkingLevel) -> f64 {
    match level {
        ThinkingLevel::Minimal => 1024.0,
        ThinkingLevel::Low => 2048.0,
        ThinkingLevel::Medium => 8192.0,
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => 16384.0,
    }
}

/// `OPENAI_GPT_EFFORT`: a nested `reasoning.effort`, which rejects `minimal`.
fn openai_gpt_effort(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

/// `OPENAI_GPT_OSS_EFFORT`: a flat `reasoning_effort`, which accepts only low, medium and high.
fn openai_gpt_oss_effort(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => "high",
    }
}

/// `isAnthropicClaudeModel`: the id or the display name names Claude.
///
/// The name is checked because an application inference profile's ARN carries no model name.
#[must_use]
pub fn is_anthropic_claude_model(model: &Model) -> bool {
    let id = model.id.to_lowercase();
    let name = model.name.to_lowercase();
    id.contains("anthropic.claude")
        || id.contains("anthropic/claude")
        || name.contains("anthropic.claude")
        || name.contains("anthropic/claude")
        || name.contains("claude")
}

/// `supportsPromptCaching`: whether cache points are accepted, from the id or name and the override.
///
/// Nova caches automatically and needs no points; `AWS_BEDROCK_FORCE_CACHE=1` is the escape hatch for
/// an application inference profile whose ARN says nothing.
#[must_use]
pub fn supports_prompt_caching(model: &Model, env: Option<&ProviderEnv>) -> bool {
    let candidates = bedrock_capabilities::model_match_candidates(&model.id, Some(&model.name));
    let contains = |needle: &str| {
        candidates
            .iter()
            .any(|candidate| candidate.contains(needle))
    };
    if !contains("claude") {
        return provider_env_value("AWS_BEDROCK_FORCE_CACHE", env).as_deref() == Some("1");
    }
    contains("fable-5")
        || contains("opus-5")
        || contains("sonnet-5")
        || contains("haiku-5")
        || contains("-4-")
        || contains("claude-3-7-sonnet")
        || contains("claude-3-5-haiku")
}

/// `resolveCacheRetention`: the caller's value, else the legacy `DPI_CACHE_RETENTION` opt-in, else
/// `short`.
#[must_use]
pub fn resolve_cache_retention(
    cache_retention: Option<CacheRetention>,
    env: Option<&ProviderEnv>,
) -> CacheRetention {
    if let Some(retention) = cache_retention {
        return retention;
    }
    if provider_env_value("DPI_CACHE_RETENTION", env).as_deref() == Some("long") {
        CacheRetention::Long
    } else {
        CacheRetention::Short
    }
}

/// A cache point for a retention tier: `{"cachePoint": {"type": "default", ["ttl": "1h"]}}`.
#[must_use]
pub fn cache_point(retention: CacheRetention) -> JsonValue {
    let mut point = JsonObject::new();
    point.insert("type", JsonValue::from(CACHE_POINT_TYPE));
    if retention == CacheRetention::Long {
        point.insert("ttl", JsonValue::from(CACHE_TTL_ONE_HOUR));
    }
    object([("cachePoint", JsonValue::Object(point))])
}

/// `buildSystemPrompt`: the prompt as a system block, with its cache point.
fn build_system_prompt(
    prompt: Option<&str>,
    model: &Model,
    cache_retention: CacheRetention,
    env: Option<&ProviderEnv>,
) -> Option<JsonValue> {
    let prompt = prompt.filter(|prompt| !prompt.is_empty())?;
    let mut blocks = vec![object([("text", JsonValue::from(prompt.to_string()))])];
    if cache_retention != CacheRetention::None && supports_prompt_caching(model, env) {
        blocks.push(cache_point(cache_retention));
    }
    Some(JsonValue::Array(blocks))
}

/// `convertToolConfig`'s result: the configuration, and whether a preferred-strict tool went strict.
pub struct ToolConversion {
    /// The `toolConfig` member, absent when there are no tools or the caller disabled them.
    pub tool_config: Option<JsonValue>,
    /// Whether any tool asked for strict mode only when possible and got it, which is what makes the
    /// adapter worth retrying after a strict-limit rejection.
    pub has_preferred_strict_tools: bool,
}

/// `convertToolConfig`: the tools, their strict schemas, and the tool choice.
pub fn convert_tool_config(
    tools: Option<&[Tool]>,
    tool_choice: Option<&AnthropicToolChoice>,
    supports_strict_mode: bool,
    disable_preferred_strict_tools: bool,
) -> Result<ToolConversion, String> {
    let is_none = matches!(
        tool_choice,
        Some(AnthropicToolChoice::Preset(AnthropicToolChoicePreset::None))
    );
    let tools = tools.filter(|tools| !tools.is_empty()).filter(|_| !is_none);
    let Some(tools) = tools else {
        return Ok(ToolConversion {
            tool_config: None,
            has_preferred_strict_tools: false,
        });
    };

    let mut has_preferred_strict_tools = false;
    let mut declarations = Vec::with_capacity(tools.len());
    for tool in tools {
        let preferred = prefers_json_schema_strict_sampling(tool);
        let decision = if disable_preferred_strict_tools && preferred {
            StrictDecision::NotStrict
        } else {
            resolve_json_schema_strict_sampling(tool, supports_strict_mode)
        };
        let strict = match decision {
            StrictDecision::Impossible => {
                return Err(strict_mode_error(tool, supports_strict_mode, None));
            }
            StrictDecision::Strict => true,
            StrictDecision::NotStrict => false,
        };
        if strict && preferred {
            has_preferred_strict_tools = true;
        }
        let mut specification = JsonObject::new();
        specification.insert("name", JsonValue::from(tool.name.clone()));
        specification.insert(
            "inputSchema",
            object([(
                "json",
                JsonValue::Object(json_schema_tool_parameters(tool, strict)),
            )]),
        );
        if !tool.description.is_empty() {
            specification.insert("description", JsonValue::from(tool.description.clone()));
        }
        if strict {
            specification.insert("strict", JsonValue::Bool(true));
        }
        declarations.push(object([("toolSpec", JsonValue::Object(specification))]));
    }

    let tool_choice = match tool_choice {
        Some(AnthropicToolChoice::Preset(AnthropicToolChoicePreset::Auto)) => {
            Some(object([("auto", JsonValue::Object(JsonObject::new()))]))
        }
        Some(AnthropicToolChoice::Preset(AnthropicToolChoicePreset::Any)) => {
            Some(object([("any", JsonValue::Object(JsonObject::new()))]))
        }
        Some(AnthropicToolChoice::Tool(named)) => Some(object([(
            "tool",
            object([("name", JsonValue::from(named.name.clone()))]),
        )])),
        _ => None,
    };

    let mut configuration = JsonObject::new();
    configuration.insert("tools", JsonValue::Array(declarations));
    if let Some(tool_choice) = tool_choice {
        configuration.insert("toolChoice", tool_choice);
    }
    Ok(ToolConversion {
        tool_config: Some(JsonValue::Object(configuration)),
        has_preferred_strict_tools,
    })
}

/// `isGovCloudBedrockTarget`: a `us-gov-` region, id prefix, or ARN partition.
fn is_gov_cloud(model: &Model, options: Option<&BedrockOptions>) -> bool {
    let env = options.and_then(|options| options.env.as_ref());
    let region = options
        .and_then(|options| options.region.clone())
        .filter(|region| !region.is_empty())
        .or_else(|| provider_env_value("AWS_REGION", env))
        .or_else(|| provider_env_value("AWS_DEFAULT_REGION", env));
    if region
        .as_deref()
        .is_some_and(|region| region.to_lowercase().starts_with("us-gov-"))
    {
        return true;
    }
    let id = model.id.to_lowercase();
    id.starts_with("us-gov.") || id.starts_with("arn:aws-us-gov:")
}

/// `mapThinkingLevelToEffort`: the model's own mapping, else the level collapsed onto the set.
fn map_thinking_level_to_effort(model: &Model, level: ThinkingLevel) -> &'static str {
    if level == ThinkingLevel::Xhigh
        && bedrock_capabilities::supports_native_xhigh_effort(&model.id, Some(&model.name))
    {
        return "xhigh";
    }
    if let Some(mapped) = thinking_level_map_value(model.thinking_level_map.as_ref(), level) {
        return match mapped {
            "low" => "low",
            "medium" => "medium",
            "high" => "high",
            "xhigh" => "xhigh",
            "max" => "max",
            _ => "high",
        };
    }
    match level {
        ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        _ => "high",
    }
}

/// One level's configured provider value, when the model maps it to a string.
fn thinking_level_map_value(map: Option<&ThinkingLevelMap>, level: ThinkingLevel) -> Option<&str> {
    let map = map?;
    match level {
        ThinkingLevel::Minimal => map.minimal.as_ref(),
        ThinkingLevel::Low => map.low.as_ref(),
        ThinkingLevel::Medium => map.medium.as_ref(),
        ThinkingLevel::High => map.high.as_ref(),
        ThinkingLevel::Xhigh => map.xhigh.as_ref(),
        ThinkingLevel::Max => map.max.as_ref(),
    }
    .and_then(Option::as_deref)
}

/// The `off` level's configured provider value.
fn thinking_level_map_off(map: Option<&ThinkingLevelMap>) -> Option<&str> {
    map?.off.as_ref().and_then(Option::as_deref)
}

/// `buildAdditionalModelRequestFields`: the reasoning members, per model family.
///
/// Four shapes, and they are not interchangeable: adaptive Claude takes `thinking` + `output_config`,
/// older Claude a fixed `budget_tokens`, OpenAI models a nested `reasoning.effort`, gpt-oss and the
/// remaining families (Kimi, GLM) a flat `reasoning_effort` from the model's own level map.
pub fn additional_model_request_fields(
    model: &Model,
    options: Option<&BedrockOptions>,
) -> Option<JsonValue> {
    if !model.reasoning {
        return None;
    }
    let candidates = bedrock_capabilities::model_match_candidates(&model.id, Some(&model.name));
    let any_contains = |needle: &str| {
        candidates
            .iter()
            .any(|candidate| candidate.contains(needle))
    };
    let is_gpt = any_contains("gpt-");
    let claude = is_anthropic_claude_model(model);
    let reasoning = options.and_then(|options| options.reasoning);

    if !claude && !is_gpt {
        // The flat families: Converse forwards `reasoning_effort` without validating it, so only a
        // value the model's own level map lists is sent. `off` is sent too - without a value, models
        // such as Kimi K3.1 reason at their maximum.
        let effort = match reasoning {
            Some(level) => thinking_level_map_value(model.thinking_level_map.as_ref(), level),
            None => thinking_level_map_off(model.thinking_level_map.as_ref()),
        };
        return effort
            .map(|effort| object([("reasoning_effort", JsonValue::from(effort.to_string()))]));
    }

    let level = reasoning?;

    if claude {
        let gov_cloud = is_gov_cloud(model, options);
        // GovCloud's Converse schema rejects `display` until it catches up.
        let display = if gov_cloud {
            None
        } else {
            Some(
                options
                    .and_then(|options| options.thinking_display)
                    .unwrap_or(BedrockThinkingDisplay::Summarized),
            )
        };
        let use_block_binding = !gov_cloud
            && bedrock_capabilities::supports_thinking_block_binding(&model.id, Some(&model.name));
        let adaptive =
            bedrock_capabilities::supports_adaptive_thinking(&model.id, Some(&model.name));

        let mut result = JsonObject::new();
        if adaptive {
            let mut thinking = JsonObject::new();
            thinking.insert("type", JsonValue::from("adaptive"));
            if let Some(display) = display {
                thinking.insert("display", JsonValue::from(thinking_display_name(display)));
            }
            if use_block_binding {
                thinking.insert(
                    "block_binding",
                    object([("prefix_mismatch_behavior", JsonValue::from("drop_block"))]),
                );
            }
            result.insert("thinking", JsonValue::Object(thinking));
            result.insert(
                "output_config",
                object([(
                    "effort",
                    JsonValue::from(map_thinking_level_to_effort(model, level)),
                )]),
            );
            if use_block_binding {
                result.insert(
                    "anthropic_beta",
                    JsonValue::Array(vec![JsonValue::from(THINKING_BINDING_CONTROLS_BETA)]),
                );
            }
        } else {
            // Budget-based Claude accepts custom budgets for the levels up to `high`; the extended
            // levels share `high`'s budget.
            let budget_level = match level {
                ThinkingLevel::Xhigh | ThinkingLevel::Max => ThinkingLevel::High,
                other => other,
            };
            let budget = options
                .and_then(|options| options.thinking_budgets.as_ref())
                .and_then(|budgets| match budget_level {
                    ThinkingLevel::Minimal => budgets.minimal,
                    ThinkingLevel::Low => budgets.low,
                    ThinkingLevel::Medium => budgets.medium,
                    ThinkingLevel::High | ThinkingLevel::Xhigh | ThinkingLevel::Max => budgets.high,
                })
                .map_or_else(|| default_thinking_budget(level), |budget| budget.get());
            let mut thinking = JsonObject::new();
            thinking.insert("type", JsonValue::from("enabled"));
            thinking.insert("budget_tokens", JsonValue::from(budget));
            if let Some(display) = display {
                thinking.insert("display", JsonValue::from(thinking_display_name(display)));
            }
            result.insert("thinking", JsonValue::Object(thinking));
        }
        if !adaptive
            && options
                .and_then(|options| options.interleaved_thinking)
                .unwrap_or(true)
        {
            result.insert(
                "anthropic_beta",
                JsonValue::Array(vec![JsonValue::from(INTERLEAVED_THINKING_BETA)]),
            );
        }
        return Some(JsonValue::Object(result));
    }

    if any_contains("gpt-oss") {
        return Some(object([(
            "reasoning_effort",
            JsonValue::from(openai_gpt_oss_effort(level)),
        )]));
    }

    let mapped = thinking_level_map_value(model.thinking_level_map.as_ref(), level)
        .map(str::to_string)
        .unwrap_or_else(|| openai_gpt_effort(level).to_string());
    Some(object([(
        "reasoning",
        object([("effort", JsonValue::from(mapped))]),
    )]))
}

/// `BedrockThinkingDisplay`'s wire name.
fn thinking_display_name(display: BedrockThinkingDisplay) -> &'static str {
    match display {
        BedrockThinkingDisplay::Summarized => "summarized",
        BedrockThinkingDisplay::Omitted => "omitted",
    }
}

/// The operation path, whose `modelId` label is percent-encoded by the serialiser.
///
/// `extendedEncodeURIComponent` escapes everything but the unreserved set, so an ARN's `:` and `/`
/// both become escapes and the endpoint's path prefix is untouched.
#[must_use]
pub fn operation_path(model_id: &str) -> String {
    format!("/model/{}/converse-stream", encode_path_label(model_id))
}

/// `extendedEncodeURIComponent`.
fn encode_path_label(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// The inputs the command builder reads besides the model and the options.
pub struct CommandInput<'a> {
    /// The transcript, with mid-conversation system messages already folded in.
    pub context: &'a TranscriptContext,
    /// The cache retention resolved for this request.
    pub cache_retention: CacheRetention,
    /// The `maxTokens` the inference configuration carries, when any.
    pub max_tokens: Option<f64>,
    /// Whether preferred-strict tools are sent non-strict because a session was rejected.
    pub disable_preferred_strict_tools: bool,
}

/// `buildCommandInput`: the object handed to `ConverseStreamCommand`, `modelId` first.
///
/// `onPayload` may replace it, which is why the body is serialised from the object rather than from
/// the inputs that built it.
pub fn build_command_input(
    model: &Model,
    input: &CommandInput<'_>,
    options: Option<&BedrockOptions>,
    clock: Clock,
) -> Result<JsonObject, String> {
    let env = options.and_then(|options| options.env.as_ref());
    let mut command = JsonObject::new();
    command.insert("modelId", JsonValue::from(model.id.clone()));

    let messages = convert_messages(
        &input.context.messages,
        model,
        input.cache_retention,
        env,
        clock,
    )?;
    command.insert("messages", JsonValue::Array(messages));

    let initial_system =
        dpi_ai_core::transcript::get_initial_system_message(&input.context.messages)
            .map(dpi_ai_core::text::system_message_text);
    if let Some(system) =
        build_system_prompt(initial_system.as_deref(), model, input.cache_retention, env)
    {
        command.insert("system", system);
    }

    let mut inference = JsonObject::new();
    if let Some(max_tokens) = input.max_tokens {
        inference.insert("maxTokens", JsonValue::from(max_tokens));
    }
    if let Some(temperature) = options.and_then(|options| options.temperature) {
        inference.insert("temperature", JsonValue::from(temperature.get()));
    }
    command.insert("inferenceConfig", JsonValue::Object(inference));

    let supports_strict_mode = model
        .compat
        .as_ref()
        .and_then(|compat| compat.get("supportsStrictMode"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let tools = dpi_ai_core::transcript::get_current_tools(&input.context.messages);
    let conversion = convert_tool_config(
        Some(&tools),
        options.and_then(|options| options.tool_choice.as_ref()),
        supports_strict_mode,
        input.disable_preferred_strict_tools,
    )?;
    if let Some(tool_config) = conversion.tool_config {
        command.insert("toolConfig", tool_config);
    }

    if let Some(fields) = additional_model_request_fields(model, options) {
        command.insert("additionalModelRequestFields", fields);
    }

    if let Some(metadata) = options.and_then(|options| options.request_metadata.as_ref()) {
        let mut record = JsonObject::new();
        for (key, value) in metadata.iter() {
            record.insert(key.to_string(), JsonValue::from(value.clone()));
        }
        command.insert("requestMetadata", JsonValue::Object(record));
    }

    Ok(command)
}

/// The members of one modelled shape, in the order the SDK's serialiser writes them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `ConverseStreamRequest`, whose `modelId` is a URI label and therefore not a body member.
    Request,
    /// `Message`.
    Message,
    /// `ContentBlock`, a union: one member per block.
    ContentBlock,
    /// `SystemContentBlock`.
    SystemContentBlock,
    /// `CachePointBlock`.
    CachePoint,
    /// `ToolConfiguration`.
    ToolConfiguration,
    /// `Tool`.
    Tool,
    /// `ToolSpecification`.
    ToolSpecification,
    /// `ToolInputSchema`.
    ToolInputSchema,
    /// `ToolChoice`.
    ToolChoice,
    /// `InferenceConfiguration`.
    InferenceConfiguration,
    /// `ImageBlock`.
    ImageBlock,
    /// `ImageSource`.
    ImageSource,
    /// `ToolUseBlock`.
    ToolUse,
    /// `ToolResultBlock`.
    ToolResult,
    /// `ToolResultContentBlock`.
    ToolResultContent,
    /// `ReasoningContentBlock`.
    ReasoningContent,
    /// `ReasoningTextBlock`.
    ReasoningText,
    /// A free-form document, written as the caller wrote it.
    Document,
}

/// The member names of one shape, in serialisation order.
fn shape_members(shape: Shape) -> &'static [&'static str] {
    match shape {
        Shape::Request => &[
            "messages",
            "system",
            "inferenceConfig",
            "toolConfig",
            "guardrailConfig",
            "additionalModelRequestFields",
            "promptVariables",
            "additionalModelResponseFieldPaths",
            "requestMetadata",
            "performanceConfig",
            "serviceTier",
            "outputConfig",
        ],
        Shape::Message => &["role", "content"],
        Shape::ContentBlock => &[
            "text",
            "image",
            "document",
            "video",
            "audio",
            "toolUse",
            "toolResult",
            "guardContent",
            "cachePoint",
            "reasoningContent",
            "citationsContent",
            "searchResult",
            "toolAddition",
            "toolRemoval",
        ],
        Shape::SystemContentBlock => &["text", "guardContent", "cachePoint"],
        Shape::CachePoint => &["type", "ttl"],
        Shape::ToolConfiguration => &["tools", "toolChoice"],
        Shape::Tool => &["toolSpec", "systemTool", "cachePoint"],
        Shape::ToolSpecification => &["name", "inputSchema", "description", "strict"],
        Shape::ToolInputSchema => &["json"],
        Shape::ToolChoice => &["auto", "any", "tool"],
        Shape::InferenceConfiguration => &["maxTokens", "temperature", "topP", "stopSequences"],
        Shape::ImageBlock => &["format", "source", "error"],
        Shape::ImageSource => &["bytes", "s3Location"],
        Shape::ToolUse => &["toolUseId", "name", "input", "type"],
        Shape::ToolResult => &["toolUseId", "content", "status", "type"],
        Shape::ToolResultContent => &["json", "text", "image", "document", "video", "searchResult"],
        Shape::ReasoningContent => &["reasoningText", "redactedContent"],
        Shape::ReasoningText => &["text", "signature"],
        Shape::Document => &[],
    }
}

/// The shape of one member's value.
fn member_shape(shape: Shape, member: &str) -> Shape {
    match (shape, member) {
        (Shape::Request, "messages") | (Shape::Request, "system") => Shape::Message,
        (Shape::Message, "content") => Shape::ContentBlock,
        (Shape::ContentBlock | Shape::SystemContentBlock, "cachePoint") => Shape::CachePoint,
        (Shape::ContentBlock | Shape::ToolResultContent, "image") => Shape::ImageBlock,
        (Shape::ContentBlock, "toolUse") => Shape::ToolUse,
        (Shape::ContentBlock, "toolResult") => Shape::ToolResult,
        (Shape::ContentBlock, "reasoningContent") => Shape::ReasoningContent,
        (Shape::ImageBlock, "source") => Shape::ImageSource,
        (Shape::ToolUse, "input") => Shape::Document,
        (Shape::ToolResult, "content") => Shape::ToolResultContent,
        (Shape::ReasoningContent, "reasoningText") => Shape::ReasoningText,
        (Shape::ReasoningContent, "redactedContent") => Shape::Document,
        (Shape::Request, "inferenceConfig") => Shape::InferenceConfiguration,
        (Shape::Request, "toolConfig") => Shape::ToolConfiguration,
        (Shape::Request, "additionalModelRequestFields") | (Shape::Request, "requestMetadata") => {
            Shape::Document
        }
        (Shape::ToolConfiguration, "tools") => Shape::Tool,
        (Shape::ToolConfiguration, "toolChoice") => Shape::ToolChoice,
        (Shape::Tool, "toolSpec") => Shape::ToolSpecification,
        (Shape::ToolSpecification, "inputSchema") => Shape::ToolInputSchema,
        (Shape::ToolInputSchema, "json") => Shape::Document,
        (Shape::ToolChoice, "tool") => Shape::Document,
        _ => Shape::Document,
    }
}

/// The shape of a list member's items.
fn item_shape(shape: Shape, member: &str) -> Shape {
    match (shape, member) {
        (Shape::Request, "messages") => Shape::Message,
        (Shape::Request, "system") => Shape::SystemContentBlock,
        (Shape::Message, "content") => Shape::ContentBlock,
        (Shape::ToolConfiguration, "tools") => Shape::Tool,
        (Shape::ToolResult, "content") => Shape::ToolResultContent,
        (Shape::InferenceConfiguration, "stopSequences") => Shape::Document,
        _ => Shape::Document,
    }
}

/// `serializeConverseStreamRequest`: the body text the SDK sends for a command input.
///
/// `modelId` is not written: it is the operation's URI label, so it is in the path and not the body.
#[must_use]
pub fn serialize_body(input: &JsonObject) -> String {
    let mut text = String::new();
    write_object(&mut text, input, Shape::Request);
    text
}

/// Writes one object in the shape's member order, dropping members the shape does not model.
fn write_object(out: &mut String, value: &JsonObject, shape: Shape) {
    out.push('{');
    let mut first = true;
    for member in shape_members(shape) {
        let Some(inner) = value.get(member) else {
            continue;
        };
        if !first {
            out.push(',');
        }
        first = false;
        write_string(out, member);
        out.push(':');
        match inner {
            JsonValue::Array(items) => write_list(out, items, item_shape(shape, member)),
            other => write_value(out, other, member_shape(shape, member)),
        }
    }
    out.push('}');
}

/// Writes one value in the shape it has as a member of `shape`.
fn write_value(out: &mut String, value: &JsonValue, shape: Shape) {
    match (value, shape) {
        (JsonValue::Object(members), Shape::Document) => {
            // A document keeps the caller's order, which is what Smithy's document serialiser does.
            out.push('{');
            let mut first = true;
            for (key, inner) in members.iter() {
                if !first {
                    out.push(',');
                }
                first = false;
                write_string(out, key);
                out.push(':');
                write_value(out, inner, Shape::Document);
            }
            out.push('}');
        }
        (JsonValue::Object(members), shape) => write_object(out, members, shape),
        // Only a document can reach an array here: a modelled list member goes through
        // `write_list`, which looks its item shape up by the member's name.
        (JsonValue::Array(items), shape) => write_list(out, items, shape),
        (scalar, _) => out.push_str(&scalar.to_json_text()),
    }
}

/// Writes one member that is a list, whose items have their own shape.
fn write_list(out: &mut String, items: &[JsonValue], shape: Shape) {
    out.push('[');
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        write_value(out, item, shape);
    }
    out.push(']');
}

/// Writes a JSON string, escaped the way `JSON.stringify` escapes one.
fn write_string(out: &mut String, text: &str) {
    out.push_str(&JsonValue::from(text.to_string()).to_json_text());
}

/// A JSON object from pairs, which keeps the written order.
fn object<const N: usize>(pairs: [(&str, JsonValue); N]) -> JsonValue {
    let mut members = JsonObject::new();
    for (key, value) in pairs {
        members.insert(key, value);
    }
    JsonValue::Object(members)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(input: &str) -> String {
        let JsonValue::Object(members) = JsonValue::parse(input).expect("json") else {
            panic!("an object");
        };
        serialize_body(&members)
    }

    #[test]
    fn the_body_is_written_in_schema_order_without_the_model_id() {
        assert_eq!(
            body(
                r#"{"toolConfig":{"toolChoice":{"any":{}},"tools":[{"toolSpec":{"strict":true,"description":"d","inputSchema":{"json":{"type":"object"}},"name":"n"}}]},"inferenceConfig":{"temperature":0.5,"maxTokens":7},"system":[{"text":"s"}],"messages":[{"content":[{"text":"hi"}],"role":"user"}],"modelId":"m","requestMetadata":{"team":"a"}}"#
            ),
            concat!(
                r#"{"messages":[{"role":"user","content":[{"text":"hi"}]}],"system":[{"text":"s"}],"#,
                r#""inferenceConfig":{"maxTokens":7,"temperature":0.5},"#,
                r#""toolConfig":{"tools":[{"toolSpec":{"name":"n","inputSchema":{"json":{"type":"object"}},"description":"d","strict":true}}],"toolChoice":{"any":{}}},"#,
                r#""requestMetadata":{"team":"a"}}"#
            )
        );
    }

    #[test]
    fn a_document_member_keeps_the_callers_order() {
        assert_eq!(
            body(
                r#"{"modelId":"m","messages":[{"role":"user","content":[{"toolUse":{"toolUseId":"t","name":"n","input":{"z":1,"a":2}}}]}]}"#
            ),
            r#"{"messages":[{"role":"user","content":[{"toolUse":{"toolUseId":"t","name":"n","input":{"z":1,"a":2}}}]}]}"#
        );
    }

    #[test]
    fn an_image_is_written_format_first() {
        assert_eq!(
            body(
                r#"{"modelId":"m","messages":[{"role":"user","content":[{"image":{"source":{"bytes":"QUJD"},"format":"png"}}]}]}"#
            ),
            r#"{"messages":[{"role":"user","content":[{"image":{"format":"png","source":{"bytes":"QUJD"}}}]}]}"#
        );
    }

    #[test]
    fn a_member_the_schema_does_not_model_is_dropped() {
        assert_eq!(
            body(
                r#"{"modelId":"m","messages":[{"role":"user","content":[{"text":"hi","unknownMember":1}],"unknown":2}],"unknown":3}"#
            ),
            r#"{"messages":[{"role":"user","content":[{"text":"hi"}]}]}"#
        );
    }

    #[test]
    fn the_operation_path_encodes_the_model_id() {
        assert_eq!(
            operation_path("us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "/model/us.anthropic.claude-sonnet-4-5-20250929-v1%3A0/converse-stream"
        );
        assert_eq!(
            operation_path(
                "arn:aws:bedrock:us-west-2:123456789012:application-inference-profile/abc123"
            ),
            "/model/arn%3Aaws%3Abedrock%3Aus-west-2%3A123456789012%3Aapplication-inference-profile%2Fabc123/converse-stream"
        );
    }
}
