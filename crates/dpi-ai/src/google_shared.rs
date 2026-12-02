// The Google adapter family's shared half: `api/google-shared.ts`.
//
// `google-generative-ai.ts` and `google-vertex.ts` are the same adapter twice. Everything except the
// endpoint, the credentials and one error prefix lives here: the transcript conversion to Gemini's
// `Content[]`, the tool-declaration rewrite, the thinking-config decision, the stop-reason table, and
// the response read loop that turns `candidates[].content.parts[]` deltas into text, thinking and
// tool-call blocks.
//
// ## The request body is assembled member by member
//
// `@google/genai` does not send the caller's object. `generateContentParametersToMldev` copies it
// through a per-type converter (`contentToMldev`, `partToMldev`, `toolToMldev`,
// `generateContentConfigToMldev`), and each converter writes its members in a fixed order that is
// *not* the order of the caller's object and *not* alphabetical. Two examples a naive port gets wrong:
//
//   * a `Content` is written `{parts, role}` — parts first — although `convertMessages` builds
//     `{role, parts}`;
//   * a `Part` is written `{text, thought, thoughtSignature}` for a thinking delta but
//     `{functionCall, thoughtSignature}` for a call, while inside `functionCall` Gemini writes
//     `{args, id, name}` and Vertex writes the caller's `{name, args, id}` through untouched.
//
// So the body is built as ordered JSON, not by serialising a struct: `serde_json`'s map sorts, and
// the recorded body is the contract this port is measured against.
//
// ## Which converter runs
//
// Gemini (`google-generative-ai`) uses the `*ToMldev` family, Vertex the `*ToVertex` family. They
// differ in more than order: Vertex's `partToVertex` *rejects* `toolCall`/`toolResponse` parts, and
// `functionResponseToVertex` writes `{id, name, parts, response}` against Gemini's
// `{name, response, parts, id}`. [`Wire`] is that choice; it is threaded through the converters that
// differ and nowhere else, because everything else is byte-identical.
//
// ## Why the body carries `generationConfig` even when it is empty
//
// `buildParams` always builds a `config` object, and `generateContentParametersToMldev` writes
// `generationConfig` whenever `config` is not null. `{}` is what reaches the wire for a request with
// no generation settings, and that empty object is observable in a recorded body.
//
// ## Why the response is framed here and not by [`crate::sse`]
//
// The SDK does not use an SSE decoder. `ApiClient.processStreamResponse` splits the body on `\n\n`,
// `\r\r` or `\r\n\r\n` (whichever comes first), takes the piece's `trim()`ed text, requires it to
// start with `data:`, and `JSON.parse`s the rest. Two consequences a standard SSE decoder gets wrong
// for this API: a trailing segment without a delimiter is *an error* (`Incomplete JSON segment at the
// end`), and an empty `data:` line is a JSON parse failure rather than a skipped event. Both are
// reproduced, because both are recorded failures.

use dpi_ai_core::content::{
    AssistantContent, ImageContent, TextContent, ThinkingContent, ToolCall, UserContentBlock,
};
use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::message::{Message, UserContent};
use dpi_ai_core::model::{Model, ModelInputModality, ModelThinkingLevel};
use dpi_ai_core::tool::Tool;
use dpi_ai_core::{
    AssistantMessage, AssistantMessageEvent, Context as CoreContext, Extra, JsNumber, ProviderId,
    StopReason, StreamSender, TranscriptContext, Usage,
};

use crate::clock::Clock;
use crate::constrained_sampling::{
    StrictDecision, json_schema_tool_parameters, make_strict_json_schema,
    resolve_json_schema_strict_sampling,
};
use crate::js;
use crate::models::{calculate_cost, clamp_thinking_level};
use crate::transform_messages::transform_messages;

/// Which API's converters run: Gemini's Developer API or Vertex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wire {
    /// `google-generative-ai`: the `*ToMldev` converters.
    Mldev,
    /// `google-vertex`: the `*ToVertex` converters.
    Vertex,
}

/// `ResolvedGoogleThinkingLevel`: a dpi level that survives `resolveGoogleThinkingLevel`.
///
/// Distinct from [`dpi_ai_core::GoogleApiThinkingLevel`], which is the uppercase *wire* name a caller
/// may pass in: this is the lowercase dpi level the adapter computes from the model's map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedThinkingLevel {
    /// `minimal`.
    Minimal,
    /// `low`.
    Low,
    /// `medium`.
    Medium,
    /// `high`.
    High,
    /// `xhigh`.
    Xhigh,
}

impl ResolvedThinkingLevel {
    /// The wire name, `toGoogleThinkingLevel`.
    #[must_use]
    pub fn name(self) -> dpi_ai_core::GoogleApiThinkingLevel {
        match self {
            Self::Minimal => dpi_ai_core::GoogleApiThinkingLevel::Minimal,
            Self::Low => dpi_ai_core::GoogleApiThinkingLevel::Low,
            Self::Medium => dpi_ai_core::GoogleApiThinkingLevel::Medium,
            Self::High => dpi_ai_core::GoogleApiThinkingLevel::High,
            Self::Xhigh => dpi_ai_core::GoogleApiThinkingLevel::Xhigh,
        }
    }
}

/// `getGeminiMajorVersion`: the number in `gemini-<n>`, anywhere in the id.
///
/// Unanchored on purpose: some hosts prefix the id (`randomprefix-gemini-4-argon`). `gemini-live-<n>`
/// counts too, because the pattern allows the `-live` segment.
#[must_use]
pub fn gemini_major_version(model_id: &str) -> Option<u32> {
    let lowered = model_id.to_lowercase();
    for (offset, _) in lowered.match_indices("gemini") {
        let mut rest = &lowered[offset + "gemini".len()..];
        if let Some(after) = rest.strip_prefix("-live") {
            rest = after;
        }
        let Some(digits) = rest.strip_prefix('-') else {
            continue;
        };
        let end = digits
            .find(|character: char| !character.is_ascii_digit())
            .unwrap_or(digits.len());
        if end > 0
            && let Ok(version) = digits[..end].parse()
        {
            return Some(version);
        }
    }
    None
}

/// `usesGoogleThinkingLevel`: whether the model takes a discrete `thinkingLevel` instead of a budget.
#[must_use]
pub fn uses_google_thinking_level(model: &Model) -> bool {
    let id = model.id.to_lowercase();
    gemini_three_pro_or_flash(&id)
        || gemini_major_version(&id).is_some_and(|major| major >= 4)
        || id == "gemini-flash-latest"
        || id == "gemini-flash-lite-latest"
        || gemma_four(&id)
}

/// `/gemini-3(?:\.\d+)?-(?:pro|flash)/`: Gemini 3 Pro/Flash with or without a minor version.
fn gemini_three_pro_or_flash(id: &str) -> bool {
    for (offset, _) in id.match_indices("gemini-3") {
        let rest = &id[offset + "gemini-3".len()..];
        let rest = match rest.strip_prefix('.') {
            Some(after_dot) => {
                let digits = after_dot
                    .find(|character: char| !character.is_ascii_digit())
                    .unwrap_or(after_dot.len());
                &after_dot[digits..]
            }
            None => rest,
        };
        if rest.starts_with("-pro") || rest.starts_with("-flash") {
            return true;
        }
    }
    false
}

/// `/gemma-?4/`: both hosted Gemma 4 spellings, `gemma-4-*` and `gemma4-*`.
fn gemma_four(id: &str) -> bool {
    for (offset, _) in id.match_indices("gemma") {
        let rest = &id[offset + "gemma".len()..];
        let rest = rest.strip_prefix('-').unwrap_or(rest);
        if rest.starts_with('4') {
            return true;
        }
    }
    false
}

/// `resolveGoogleThinkingLevel`: a dpi level, through the model's map, to a Google level.
///
/// `Err` is the message the original throws for a mapping that names an unusable level.
pub fn resolve_google_thinking_level(
    model: &Model,
    level: ModelThinkingLevel,
) -> Result<ResolvedThinkingLevel, String> {
    let mapped = model
        .thinking_level_map
        .as_ref()
        .and_then(|map| match level {
            ModelThinkingLevel::Off => map.off.clone(),
            ModelThinkingLevel::Minimal => map.minimal.clone(),
            ModelThinkingLevel::Low => map.low.clone(),
            ModelThinkingLevel::Medium => map.medium.clone(),
            ModelThinkingLevel::High => map.high.clone(),
            ModelThinkingLevel::Xhigh => map.xhigh.clone(),
            ModelThinkingLevel::Max => map.max.clone(),
        })
        .flatten();
    let resolved = mapped
        .as_deref()
        .map(str::to_lowercase)
        .unwrap_or_else(|| crate::models::thinking_level_name(level).to_string());
    match resolved.as_str() {
        "minimal" => Ok(ResolvedThinkingLevel::Minimal),
        "low" => Ok(ResolvedThinkingLevel::Low),
        "medium" => Ok(ResolvedThinkingLevel::Medium),
        "high" => Ok(ResolvedThinkingLevel::High),
        "xhigh" => Ok(ResolvedThinkingLevel::Xhigh),
        _ => Err(format!(
            "Unsupported Google thinking level mapping for {}/{}: {} -> {}",
            model.provider.as_str(),
            model.id,
            crate::models::thinking_level_name(level),
            if mapped.is_some() {
                resolved.as_str()
            } else {
                "undefined"
            }
        )),
    }
}

/// `getGoogleBudget`: the token budget for a level, custom budgets first.
///
/// The per-model tables are the original's, keyed by a substring of the model id; `-1` means
/// "dynamic", which is what a model with no table sends.
#[must_use]
pub fn get_google_budget(
    model: &Model,
    resolved: ResolvedThinkingLevel,
    custom: Option<&dpi_ai_core::ThinkingBudgets>,
) -> f64 {
    // Budgets stop at `high`, so `xhigh` uses the high budget.
    let level = match resolved {
        ResolvedThinkingLevel::Xhigh => ResolvedThinkingLevel::High,
        other => other,
    };
    let custom_value = custom.and_then(|budgets| match level {
        ResolvedThinkingLevel::Minimal => budgets.minimal,
        ResolvedThinkingLevel::Low => budgets.low,
        ResolvedThinkingLevel::Medium => budgets.medium,
        ResolvedThinkingLevel::High | ResolvedThinkingLevel::Xhigh => budgets.high,
    });
    if let Some(value) = custom_value {
        return value.get();
    }
    let table: Option<[f64; 4]> = if model.id.contains("2.5-pro") {
        Some([128.0, 2048.0, 8192.0, 32768.0])
    } else if model.id.contains("2.5-flash-lite") {
        Some([512.0, 2048.0, 8192.0, 24576.0])
    } else if model.id.contains("2.5-flash") {
        Some([128.0, 2048.0, 8192.0, 24576.0])
    } else {
        None
    };
    match table {
        Some([minimal, low, medium, high]) => match level {
            ResolvedThinkingLevel::Minimal => minimal,
            ResolvedThinkingLevel::Low => low,
            ResolvedThinkingLevel::Medium => medium,
            ResolvedThinkingLevel::High | ResolvedThinkingLevel::Xhigh => high,
        },
        None => -1.0,
    }
}

/// `getDisabledGoogleThinkingConfig`: what a reasoning model sends when thinking is off.
///
/// A level-based model cannot be told `0`, so the disabled form is its weakest *available* level; when
/// that is still `off` there is no level to name and a budget of `0` is sent instead.
#[must_use]
pub fn disabled_thinking_config(model: &Model) -> JsonObject {
    if uses_google_thinking_level(model) {
        let fallback = clamp_thinking_level(model, ModelThinkingLevel::Off);
        if fallback != ModelThinkingLevel::Off
            && let Ok(level) = resolve_google_thinking_level(model, fallback)
        {
            return object([(
                "thinkingLevel",
                JsonValue::from(google_level_name(level.name())),
            )]);
        }
    }
    object([("thinkingBudget", JsonValue::from(0i64))])
}

/// The uppercase wire text of a level, `toGoogleSdkThinkingLevel`'s output.
#[must_use]
pub fn google_level_name(level: dpi_ai_core::GoogleApiThinkingLevel) -> &'static str {
    match level {
        dpi_ai_core::GoogleApiThinkingLevel::Unspecified => "THINKING_LEVEL_UNSPECIFIED",
        dpi_ai_core::GoogleApiThinkingLevel::Minimal => "MINIMAL",
        dpi_ai_core::GoogleApiThinkingLevel::Low => "LOW",
        dpi_ai_core::GoogleApiThinkingLevel::Medium => "MEDIUM",
        dpi_ai_core::GoogleApiThinkingLevel::High => "HIGH",
        dpi_ai_core::GoogleApiThinkingLevel::Xhigh => "XHIGH",
    }
}

/// `isThinkingPart`: `thought: true` marks thinking text. A `thoughtSignature` does not.
#[must_use]
pub fn is_thinking_part(part: &JsonObject) -> bool {
    part.get("thought").and_then(JsonValue::as_bool) == Some(true)
}

/// `retainThoughtSignature`: a non-empty incoming signature replaces the stored one.
///
/// Some backends send the signature only on a block's first delta, so a later delta without one must
/// not erase it. Signatures are never moved between blocks.
#[must_use]
pub fn retain_thought_signature(existing: Option<&str>, incoming: Option<&str>) -> Option<String> {
    match incoming {
        Some(signature) if !signature.is_empty() => Some(signature.to_string()),
        _ => existing.map(str::to_string),
    }
}

/// `requiresToolCallId`: models that need explicit ids on calls and responses.
#[must_use]
pub fn requires_tool_call_id(model_id: &str) -> bool {
    model_id.starts_with("claude-")
        || model_id.starts_with("gpt-oss-")
        || gemini_major_version(model_id).is_some_and(|major| major >= 3)
}

/// `supportsMultimodalFunctionResponse`: Gemini 3+ nests images in the response; everything else
/// (Claude behind Cloud Code Assist, and Gemini below 3) needs a separate user turn.
#[must_use]
fn supports_multimodal_function_response(model_id: &str) -> bool {
    gemini_major_version(model_id).is_none_or(|major| major >= 3)
}

/// `supportsGoogleStrictToolSampling`: `compat.supportsStrictMode` overrides the id detection.
#[must_use]
pub fn supports_strict_tool_sampling(model: &Model) -> bool {
    if let Some(value) = model
        .compat
        .as_ref()
        .and_then(|compat| compat.get("supportsStrictMode"))
        .and_then(JsonValue::as_bool)
    {
        return value;
    }
    gemini_major_version(&model.id).is_some_and(|major| major >= 3)
}

/// `isValidThoughtSignature`: base64 only, as Google's `TYPE_BYTES` requires.
fn is_valid_thought_signature(signature: &str) -> bool {
    if signature.is_empty() || signature.len() % 4 != 0 {
        return false;
    }
    let body = signature.trim_end_matches('=');
    if signature.len() - body.len() > 2 {
        return false;
    }
    !body.is_empty()
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/')
}

/// `resolveThoughtSignature`: a signature survives only from the same model and only if it is base64.
fn resolve_thought_signature(
    is_same_provider_and_model: bool,
    signature: Option<&str>,
) -> Option<String> {
    let signature = signature?;
    if is_same_provider_and_model && is_valid_thought_signature(signature) {
        Some(signature.to_string())
    } else {
        None
    }
}

/// `mapToolChoice`: the string form to Google's `FunctionCallingConfigMode`.
#[must_use]
pub fn map_tool_choice(choice: &str) -> &'static str {
    match choice {
        "none" => "NONE",
        "any" => "ANY",
        _ => "AUTO",
    }
}

/// `resolveGoogleFunctionCallingMode`: the mode to send, or `None` for no `toolConfig` at all.
///
/// `none` and `any` always win. Otherwise a strict tool selects `VALIDATED`, which is what makes
/// Gemini 3 enforce required parameters; without one, an explicit choice maps and an absent one sends
/// nothing.
#[must_use]
pub fn resolve_function_calling_mode(
    tools: &[Tool],
    tool_choice: Option<&str>,
    supports_strict_mode: bool,
) -> Option<&'static str> {
    if matches!(tool_choice, Some("none" | "any")) {
        return tool_choice.map(map_tool_choice);
    }
    let strict = tools.iter().any(|tool| {
        resolve_json_schema_strict_sampling(tool, supports_strict_mode) == StrictDecision::Strict
    });
    if strict {
        return Some("VALIDATED");
    }
    tool_choice.map(map_tool_choice)
}

/// `formatGooglePromptBlockError`: the message a blocked prompt produces.
#[must_use]
pub fn format_prompt_block_error(provider_name: &str, feedback: &JsonObject) -> String {
    let reason = feedback
        .get("blockReason")
        .and_then(JsonValue::as_str)
        .unwrap_or("unknown reason");
    let mut details = vec![format!("{provider_name} prompt blocked: {reason}")];
    if let Some(message) = feedback
        .get("blockReasonMessage")
        .and_then(JsonValue::as_str)
    {
        details.push(message.to_string());
    }
    let ratings: Vec<String> = feedback
        .get("safetyRatings")
        .and_then(JsonValue::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|rating| {
            let category = rating.get("category").and_then(JsonValue::as_str)?;
            Some(
                match rating.get("probability").and_then(JsonValue::as_str) {
                    Some(probability) => format!("{category} ({probability})"),
                    None => category.to_string(),
                },
            )
        })
        .collect();
    if !ratings.is_empty() {
        let plural = if ratings.len() == 1 { "" } else { "s" };
        details.push(format!("Safety rating{plural}: {}", ratings.join(", ")));
    }
    details.join(". ")
}

/// `mapStopReason`: a Gemini `finishReason` to dpi's stop reason.
///
/// An unrecognised reason throws in the original with `Unhandled stop reason: <reason>`; it is `Err`
/// here so the caller fails the turn with that exact message.
pub fn map_stop_reason(reason: &str) -> Result<StopReason, String> {
    match reason {
        "STOP" => Ok(StopReason::Stop),
        "MAX_TOKENS" | "CONTINUATION" => Ok(StopReason::Length),
        other if ERROR_FINISH_REASONS.contains(&other) => Ok(StopReason::Error),
        other => Err(format!("Unhandled stop reason: {other}")),
    }
}

/// The `finishReason`s the original maps to an error, verbatim.
const ERROR_FINISH_REASONS: [&str; 20] = [
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "SAFETY",
    "IMAGE_SAFETY",
    "IMAGE_PROHIBITED_CONTENT",
    "IMAGE_RECITATION",
    "IMAGE_OTHER",
    "RECITATION",
    "FINISH_REASON_UNSPECIFIED",
    "OTHER",
    "LANGUAGE",
    "MALFORMED_FUNCTION_CALL",
    "UNEXPECTED_TOOL_CALL",
    "TOO_MANY_TOOL_CALLS",
    "NO_IMAGE",
    "MISSING_THOUGHT_SIGNATURE",
    "MALFORMED_RESPONSE",
    "ESCALATION",
    "MODEL_ARMOR",
];

/// `sanitizeSurrogates`: drop unpaired UTF-16 surrogates, which the API rejects.
///
/// A Rust `String` cannot hold one, so this is a pass-through: an unpaired surrogate can only reach
/// here as a `\ud800` escape in wire JSON, which [`dpi_ai_core::json::JsonValue`] already replaced with
/// U+FFFD. Kept so the call sites read like the original and a future change has one place to land.
#[must_use]
pub fn sanitize_surrogates(text: &str) -> String {
    text.to_string()
}

/// A JSON object from pairs, in the written order.
fn object<const N: usize>(pairs: [(&str, JsonValue); N]) -> JsonObject {
    let mut object = JsonObject::new();
    for (key, value) in pairs {
        object.insert(key, value);
    }
    object
}

/// A JSON value holding an object from pairs, in the written order.
fn value<const N: usize>(pairs: [(&str, JsonValue); N]) -> JsonValue {
    JsonValue::Object(object(pairs))
}

// ## The request body
//
// Everything below is the converter chain `@google/genai` runs, in the order it runs it. Each member
// order is the one the generated `*To*` function writes; a change to one changes a recorded body,
// which is why each carries the shape it produces.

/// `convertMessages`: the transcript as Gemini `Content[]`.
///
/// The leading system message is removed (it becomes `systemInstruction`), and the caller collapses
/// later system messages into it first, because Gemini has no mid-conversation system turn.
#[must_use]
pub fn convert_messages(
    model: &Model,
    messages: &[Message],
    wire: Wire,
    clock: Clock,
) -> Vec<JsonValue> {
    // `withoutInitialSystemMessage`: the first message decides, and it is dropped when it is a system
    // message.
    let rest: &[Message] = match messages.first() {
        Some(Message::System(_)) => &messages[1..],
        _ => messages,
    };
    let mut rewriter = |id: &str, _model: &Model, _source: &AssistantMessage| {
        if requires_tool_call_id(&model.id) {
            normalize_tool_call_id(id)
        } else {
            id.to_string()
        }
    };
    let transformed = transform_messages(rest, model, Some(&mut rewriter), clock);

    let mut contents: Vec<JsonValue> = Vec::new();
    for message in &transformed {
        match message {
            Message::User(user) => {
                let parts = match &user.content {
                    UserContent::Text(text) => {
                        vec![value([(
                            "text",
                            JsonValue::from(sanitize_surrogates(text)),
                        )])]
                    }
                    UserContent::Blocks(blocks) => blocks
                        .iter()
                        .map(|block| match block {
                            UserContentBlock::Text(text) => {
                                value([("text", JsonValue::from(sanitize_surrogates(&text.text)))])
                            }
                            UserContentBlock::Image(image) => inline_data(image),
                        })
                        .collect(),
                };
                if parts.is_empty() {
                    continue;
                }
                contents.push(content("user", parts));
            }
            Message::Assistant(assistant) => {
                let is_same = assistant.provider == model.provider && assistant.model == model.id;
                let mut parts: Vec<JsonValue> = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            let signature =
                                resolve_thought_signature(is_same, text.text_signature.as_deref());
                            // An empty block is dropped unless it carries a signature: Gemini attaches
                            // one to a part with no visible text and requires it echoed back.
                            if js::trim(&text.text).is_empty() && signature.is_none() {
                                continue;
                            }
                            parts.push(text_part(&text.text, signature));
                        }
                        AssistantContent::Thinking(thinking) => {
                            if is_same {
                                let signature = resolve_thought_signature(
                                    is_same,
                                    thinking.thinking_signature.as_deref(),
                                );
                                if js::trim(&thinking.thinking).is_empty() && signature.is_none() {
                                    continue;
                                }
                                parts.push(thought_part(&thinking.thinking, signature));
                            } else {
                                // Cross-model: the signature is unusable; an empty block stays dropped.
                                if js::trim(&thinking.thinking).is_empty() {
                                    continue;
                                }
                                parts.push(value([(
                                    "text",
                                    JsonValue::from(sanitize_surrogates(&thinking.thinking)),
                                )]));
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            let signature = resolve_thought_signature(
                                is_same,
                                call.thought_signature.as_deref(),
                            );
                            let mut part = JsonObject::new();
                            part.insert("functionCall", function_call(wire, model, call));
                            if let Some(signature) = signature {
                                part.insert("thoughtSignature", JsonValue::from(signature));
                            }
                            parts.push(JsonValue::Object(part));
                        }
                    }
                }
                if parts.is_empty() {
                    continue;
                }
                contents.push(content("model", parts));
            }
            Message::ToolResult(result) => {
                let texts: Vec<&str> = result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        UserContentBlock::Text(text) => Some(text.text.as_str()),
                        UserContentBlock::Image(_) => None,
                    })
                    .collect();
                let text_result = texts.join("\n");
                let images: Vec<&ImageContent> = if model.input.contains(&ModelInputModality::Image)
                {
                    result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            UserContentBlock::Image(image) => Some(image),
                            UserContentBlock::Text(_) => None,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let has_text = !js::trim(&text_result).is_empty();
                let has_images = !images.is_empty();
                let multimodal = supports_multimodal_function_response(&model.id);
                // `output` for success, `error` for a failure, as the SDK documents the key.
                let response_value = if has_text {
                    sanitize_surrogates(&text_result)
                } else if has_images {
                    "(see attached image)".to_string()
                } else {
                    String::new()
                };
                let image_parts: Vec<JsonValue> =
                    images.iter().map(|image| inline_data(image)).collect();
                let part = value([(
                    "functionResponse",
                    function_response(
                        wire,
                        model,
                        result,
                        response_value,
                        has_images && multimodal,
                        image_parts.clone(),
                    ),
                )]);
                // Cloud Code Assist requires every function response in one user turn, so a turn that
                // already carries one is extended rather than duplicated.
                let merged = match contents.last_mut() {
                    Some(JsonValue::Object(last))
                        if last.get("role").and_then(JsonValue::as_str) == Some("user")
                            && has_function_response(last) =>
                    {
                        if let Some(JsonValue::Array(parts)) = last.get_mut("parts") {
                            parts.push(part.clone());
                        }
                        true
                    }
                    _ => false,
                };
                if !merged {
                    contents.push(content("user", vec![part]));
                }
                // Below Gemini 3 the images go in a separate user turn, framed by a caption.
                if has_images && !multimodal {
                    let mut parts = vec![value([("text", JsonValue::from("Tool result image:"))])];
                    parts.extend(image_parts);
                    contents.push(content("user", parts));
                }
            }
            Message::System(_) => {}
        }
    }
    contents
}

/// `normalizeToolCallId` for a model that requires ids: non-word characters become `_`, capped at 64.
fn normalize_tool_call_id(id: &str) -> String {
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

/// Whether a `Content` already carries a `functionResponse`.
fn has_function_response(content: &JsonObject) -> bool {
    content
        .get("parts")
        .and_then(JsonValue::as_array)
        .is_some_and(|parts| {
            parts
                .iter()
                .any(|part| part.get("functionResponse").is_some())
        })
}

/// A `Content` as both converters write it: `{parts, role}`.
fn content(role: &str, parts: Vec<JsonValue>) -> JsonValue {
    value([
        ("parts", JsonValue::Array(parts)),
        ("role", JsonValue::from(role)),
    ])
}

/// A `Part` holding text, `partToMldev`'s `{text, thoughtSignature}`.
fn text_part(text: &str, signature: Option<String>) -> JsonValue {
    let mut part = JsonObject::new();
    part.insert("text", JsonValue::from(sanitize_surrogates(text)));
    if let Some(signature) = signature {
        part.insert("thoughtSignature", JsonValue::from(signature));
    }
    JsonValue::Object(part)
}

/// A thinking `Part`: `{text, thought, thoughtSignature}` in that order, in both dialects.
fn thought_part(text: &str, signature: Option<String>) -> JsonValue {
    let mut part = JsonObject::new();
    part.insert("text", JsonValue::from(sanitize_surrogates(text)));
    part.insert("thought", JsonValue::Bool(true));
    if let Some(signature) = signature {
        part.insert("thoughtSignature", JsonValue::from(signature));
    }
    JsonValue::Object(part)
}

/// A `functionCall`: Gemini rewrites it to `{args, id, name}`; Vertex passes the caller's object
/// through, which `convertMessages` built as `{name, args, id}`.
fn function_call(wire: Wire, model: &Model, call: &ToolCall) -> JsonValue {
    let include_id = requires_tool_call_id(&model.id);
    match wire {
        Wire::Mldev => {
            let mut function_call = JsonObject::new();
            function_call.insert("args", JsonValue::Object(call.arguments.clone()));
            if include_id {
                function_call.insert("id", JsonValue::from(call.id.clone()));
            }
            function_call.insert("name", JsonValue::from(call.name.clone()));
            JsonValue::Object(function_call)
        }
        Wire::Vertex => {
            let mut function_call = JsonObject::new();
            function_call.insert("name", JsonValue::from(call.name.clone()));
            function_call.insert("args", JsonValue::Object(call.arguments.clone()));
            if include_id {
                function_call.insert("id", JsonValue::from(call.id.clone()));
            }
            JsonValue::Object(function_call)
        }
    }
}

/// A `functionResponse`: Gemini writes `{name, response, parts, id}`, Vertex `{id, name, parts,
/// response}`. Both omit a member they were not given.
fn function_response(
    wire: Wire,
    model: &Model,
    result: &dpi_ai_core::message::ToolResultMessage,
    response_value: String,
    include_parts: bool,
    image_parts: Vec<JsonValue>,
) -> JsonValue {
    let mut payload = JsonObject::new();
    payload.insert(
        if result.is_error { "error" } else { "output" },
        JsonValue::from(response_value),
    );
    let include_id = requires_tool_call_id(&model.id);
    let mut response = JsonObject::new();
    match wire {
        Wire::Mldev => {
            response.insert("name", JsonValue::from(result.tool_name.clone()));
            response.insert("response", JsonValue::Object(payload));
            if include_parts {
                response.insert("parts", JsonValue::Array(image_parts));
            }
            if include_id {
                response.insert("id", JsonValue::from(result.tool_call_id.clone()));
            }
        }
        Wire::Vertex => {
            if include_id {
                response.insert("id", JsonValue::from(result.tool_call_id.clone()));
            }
            response.insert("name", JsonValue::from(result.tool_name.clone()));
            if include_parts {
                response.insert("parts", JsonValue::Array(image_parts));
            }
            response.insert("response", JsonValue::Object(payload));
        }
    }
    JsonValue::Object(response)
}

/// An `inlineData` `Part`: `{inlineData: {mimeType, data}}`.
fn inline_data(image: &ImageContent) -> JsonValue {
    value([(
        "inlineData",
        JsonValue::Object(object([
            ("mimeType", JsonValue::from(image.mime_type.clone())),
            ("data", JsonValue::from(image.data.clone())),
        ])),
    )])
}

/// The generation settings both adapters read from their own option struct.
///
/// `GoogleOptions` and `GoogleVertexOptions` are separate types with the same five request-relevant
/// members, so the body builder takes them through this instead of knowing either.
pub struct RequestParts<'a> {
    /// `options.temperature`.
    pub temperature: Option<JsNumber>,
    /// `options.maxTokens`.
    pub max_tokens: Option<JsNumber>,
    /// `options.toolChoice`.
    pub tool_choice: Option<&'a str>,
    /// `options.thinking`.
    pub thinking: Option<&'a dpi_ai_core::provider_options::GoogleThinking>,
}

/// `buildParams`: the request body, in the order the SDK's converters write it.
///
/// The transcript is collapsed first - Gemini and Vertex have no mid-conversation system turn - and the
/// leading system message becomes `systemInstruction`. `wire` selects the converter family, which
/// changes the member order of `functionCall`/`functionResponse` and nothing else.
pub fn build_body(
    model: &Model,
    context: &CoreContext,
    parts: &RequestParts<'_>,
    wire: Wire,
    clock: Clock,
) -> Result<JsonObject, String> {
    let normalized = dpi_ai_core::transcript::resolve_transcript(
        &TranscriptContext::normalize(context.clone()),
        Some(false),
    );
    let initial_system = match normalized.messages.first() {
        Some(Message::System(system)) => {
            Some(crate::transform_messages::system_message_text(system))
        }
        _ => None,
    };
    let tools = crate::transform_messages::current_tools(&normalized.messages);

    let mut body = JsonObject::new();
    body.insert(
        "contents",
        JsonValue::Array(convert_messages(model, &normalized.messages, wire, clock)),
    );
    if let Some(system) = initial_system.as_deref().and_then(system_instruction) {
        body.insert("systemInstruction", system);
    }

    let supports_strict = supports_strict_tool_sampling(model);
    if !tools.is_empty()
        && let Some(declarations) = convert_tools(&tools, false, supports_strict)?
    {
        body.insert("tools", JsonValue::Array(declarations));
    }
    let mode = if tools.is_empty() {
        None
    } else {
        resolve_function_calling_mode(&tools, parts.tool_choice, supports_strict)
    };
    if let Some(mode) = mode {
        body.insert("toolConfig", tool_config(mode));
    }

    let mut generation = JsonObject::new();
    if let Some(temperature) = parts.temperature {
        generation.insert("temperature", JsonValue::from(temperature));
    }
    if let Some(max_tokens) = parts.max_tokens {
        generation.insert("maxOutputTokens", JsonValue::from(max_tokens));
    }
    if let Some(config) = thinking_config(model, parts.thinking) {
        generation.insert("thinkingConfig", JsonValue::Object(config));
    }
    // Always present: the SDK writes `generationConfig` whenever the caller passed a `config`, and
    // `buildParams` always builds one.
    body.insert("generationConfig", JsonValue::Object(generation));
    Ok(body)
}

/// The `thinkingConfig`, or `None` when the request names none at all.
///
/// Three shapes: enabled with a level, enabled with a budget, and the disabled form for a reasoning
/// model the caller turned off. A reasoning model the caller said nothing about sends nothing, so
/// `thinking: None` is distinguishable from `thinking: Some(enabled: false)`.
fn thinking_config(
    model: &Model,
    thinking: Option<&dpi_ai_core::provider_options::GoogleThinking>,
) -> Option<JsonObject> {
    let thinking = thinking?;
    if !model.reasoning {
        return None;
    }
    if !thinking.enabled {
        return Some(disabled_thinking_config(model));
    }
    let mut config = JsonObject::new();
    config.insert("includeThoughts", JsonValue::Bool(true));
    if let Some(level) = thinking.level {
        config.insert(
            "thinkingLevel",
            JsonValue::from(match level {
                dpi_ai_core::GoogleApiThinkingLevel::Unspecified => "THINKING_LEVEL_UNSPECIFIED",
                dpi_ai_core::GoogleApiThinkingLevel::Minimal => "MINIMAL",
                dpi_ai_core::GoogleApiThinkingLevel::Low => "LOW",
                dpi_ai_core::GoogleApiThinkingLevel::Medium => "MEDIUM",
                dpi_ai_core::GoogleApiThinkingLevel::High => "HIGH",
                dpi_ai_core::GoogleApiThinkingLevel::Xhigh => "XHIGH",
            }),
        );
    } else if let Some(budget) = thinking.budget_tokens {
        config.insert("thinkingBudget", JsonValue::from(budget));
    }
    Some(config)
}

/// `convertTools`: the declarations block, or `None` when there are no tools.
///
/// `use_parameters` selects the legacy `parameters` field (OpenAPI 3.03) instead of
/// `parametersJsonSchema`; Gemini ignores `const` in the JSON-Schema form, so string and number
/// `const` values are rewritten to single-value `enum`s there.
pub fn convert_tools(
    tools: &[Tool],
    use_parameters: bool,
    supports_strict_mode: bool,
) -> Result<Option<Vec<JsonValue>>, String> {
    if tools.is_empty() {
        return Ok(None);
    }
    let mut declarations = Vec::with_capacity(tools.len());
    for tool in tools {
        let decision = resolve_json_schema_strict_sampling(tool, supports_strict_mode);
        if decision == StrictDecision::Impossible {
            return Err(crate::constrained_sampling::strict_mode_error(
                tool,
                supports_strict_mode,
                make_strict_json_schema(&tool.parameters).err().as_ref(),
            ));
        }
        let strict = decision == StrictDecision::Strict;
        let parameters = json_schema_tool_parameters(tool, strict);
        let mut declaration = JsonObject::new();
        declaration.insert("name", JsonValue::from(tool.name.clone()));
        declaration.insert("description", JsonValue::from(tool.description.clone()));
        if use_parameters {
            declaration.insert(
                "parameters",
                sanitize_for_open_api(&JsonValue::Object(parameters)),
            );
        } else {
            declaration.insert(
                "parametersJsonSchema",
                rewrite_const_as_enum(&JsonValue::Object(parameters), false),
            );
        }
        declarations.push(JsonValue::Object(declaration));
    }
    Ok(Some(vec![value([(
        "functionDeclarations",
        JsonValue::Array(declarations),
    )])]))
}

/// The JSON-Schema meta declarations a Gemini OpenAPI schema cannot carry.
const JSON_SCHEMA_META_DECLARATIONS: [&str; 8] = [
    "$schema",
    "$id",
    "$anchor",
    "$dynamicAnchor",
    "$vocabulary",
    "$comment",
    "$defs",
    "definitions",
];

/// Keywords whose value maps names to subschemas, so their keys are not schema keywords.
const JSON_SCHEMA_NAME_MAPS: [&str; 6] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];

/// Keywords whose value is a subschema, or an array of them, rather than literal data.
const JSON_SCHEMA_SUBSCHEMAS: [&str; 15] = [
    "additionalProperties",
    "unevaluatedProperties",
    "propertyNames",
    "items",
    "prefixItems",
    "additionalItems",
    "unevaluatedItems",
    "contains",
    "allOf",
    "anyOf",
    "oneOf",
    "not",
    "if",
    "then",
    "else",
];

/// `sanitizeForOpenApi`: drop the meta declarations, recursively.
fn sanitize_for_open_api(schema: &JsonValue) -> JsonValue {
    match schema {
        JsonValue::Object(members) => {
            let mut result = JsonObject::new();
            for (key, value) in members.iter() {
                if JSON_SCHEMA_META_DECLARATIONS.contains(&key) {
                    continue;
                }
                result.insert(key, sanitize_for_open_api(value));
            }
            JsonValue::Object(result)
        }
        JsonValue::Array(items) => {
            JsonValue::Array(items.iter().map(sanitize_for_open_api).collect())
        }
        other => other.clone(),
    }
}

/// `rewriteConstAsEnum`: a string or number `const` becomes a single-value `enum`.
///
/// Gemini ignores `const` in `parametersJsonSchema` but honours `enum`. The name-map flag is what
/// keeps a *property name* called `const` from being treated as the keyword.
fn rewrite_const_as_enum(schema: &JsonValue, is_name_map: bool) -> JsonValue {
    match schema {
        JsonValue::Array(items) => JsonValue::Array(
            items
                .iter()
                .map(|item| rewrite_const_as_enum(item, false))
                .collect(),
        ),
        JsonValue::Object(members) => {
            let mut result = JsonObject::new();
            for (key, value) in members.iter() {
                let rewritten = if is_name_map || JSON_SCHEMA_SUBSCHEMAS.contains(&key) {
                    rewrite_const_as_enum(value, false)
                } else if JSON_SCHEMA_NAME_MAPS.contains(&key) {
                    rewrite_const_as_enum(value, true)
                } else {
                    value.clone()
                };
                result.insert(key, rewritten);
            }
            if !is_name_map && result.get("enum").is_none() {
                let constant = result.get("const").cloned();
                if matches!(constant, Some(JsonValue::String(_) | JsonValue::Number(_))) {
                    result.remove("const");
                    result.insert("enum", JsonValue::Array(vec![constant.expect("checked")]));
                }
            }
            JsonValue::Object(result)
        }
        other => other.clone(),
    }
}

/// `buildSystemInstruction`: the leading prompt as a `Content`.
///
/// `tContent(string)` wraps the text in one part and the converter then writes `{parts, role: "user"}`.
#[must_use]
pub fn system_instruction(text: &str) -> Option<JsonValue> {
    if text.is_empty() {
        return None;
    }
    Some(content(
        "user",
        vec![value([(
            "text",
            JsonValue::from(sanitize_surrogates(text)),
        )])],
    ))
}

/// `toolConfig`: `{functionCallingConfig: {mode}}`.
#[must_use]
pub fn tool_config(mode: &str) -> JsonValue {
    value([(
        "functionCallingConfig",
        JsonValue::Object(object([("mode", JsonValue::from(mode))])),
    )])
}

// ## Reading the response

/// The live state of one response.
pub struct GoogleStreamState {
    /// The model, for pricing the usage record.
    model: Model,
    /// The clock, for the ids minted for calls the provider sent without one.
    clock: Clock,
    /// The response being built.
    pub output: AssistantMessage,
    /// The open text or thinking block, by content index.
    current: Option<usize>,
    /// Chunks received, for the "no finish reason" message.
    pub received_chunks: usize,
    /// The first prompt-block message, which wins over a missing finish reason.
    pub prompt_block_error: Option<String>,
    /// The provider name the block message is prefixed with: `Google`, `Google Vertex`.
    provider_name: &'static str,
}

impl GoogleStreamState {
    /// A state for a response that has not started.
    #[must_use]
    pub fn new(
        model: &Model,
        timestamp: JsNumber,
        clock: Clock,
        api: &str,
        provider_name: &'static str,
    ) -> Self {
        Self {
            model: model.clone(),
            clock,
            output: AssistantMessage::pending(
                dpi_ai_core::Api::from(api),
                ProviderId::from(model.provider.as_str().to_string()),
                model.id.clone(),
                timestamp,
            ),
            current: None,
            received_chunks: 0,
            prompt_block_error: None,
            provider_name,
        }
    }

    /// Feeds one parsed chunk.
    pub fn chunk(&mut self, chunk: &JsonObject, sender: &StreamSender) -> Result<(), String> {
        self.received_chunks += 1;
        if let Some(feedback) = chunk.get("promptFeedback").and_then(JsonValue::as_object)
            && feedback.get("blockReason").is_some()
            && self.prompt_block_error.is_none()
        {
            self.prompt_block_error = Some(format_prompt_block_error(self.provider_name, feedback));
        }
        // `responseId ||= chunk.responseId`: the first non-empty id wins.
        if !self
            .output
            .response_id
            .as_ref()
            .is_some_and(|id| !id.is_empty())
            && let Some(id) = chunk.get("responseId").and_then(JsonValue::as_str)
        {
            self.output.response_id = Some(id.to_string());
        }
        let candidate = chunk
            .get("candidates")
            .and_then(JsonValue::as_array)
            .and_then(|candidates| candidates.first())
            .and_then(JsonValue::as_object);
        if let Some(candidate) = candidate
            && let Some(parts) = candidate
                .get("content")
                .and_then(|content| content.get("parts"))
                .and_then(JsonValue::as_array)
        {
            for part in parts {
                let Some(part) = part.as_object() else {
                    continue;
                };
                if part.get("text").is_some() {
                    self.text_part(part, sender);
                }
                if let Some(call) = part.get("functionCall").and_then(JsonValue::as_object) {
                    let signature = part.get("thoughtSignature").and_then(JsonValue::as_str);
                    self.tool_call(call, signature, sender);
                }
            }
        }
        if let Some(reason) = candidate
            .and_then(|candidate| candidate.get("finishReason"))
            .and_then(JsonValue::as_str)
        {
            self.output.raw_stop_reason = Some(reason.to_string());
            self.output.stop_reason = map_stop_reason(reason)?;
            if self.output.stop_reason == StopReason::Stop
                && self
                    .output
                    .content
                    .iter()
                    .any(|block| matches!(block, AssistantContent::ToolCall(_)))
            {
                self.output.stop_reason = StopReason::ToolUse;
            }
        }
        if let Some(usage) = chunk.get("usageMetadata").and_then(JsonValue::as_object) {
            self.apply_usage(usage);
            calculate_cost(&self.model, &mut self.output.usage);
        }
        Ok(())
    }

    /// One text or thinking delta, opening a block when the kind changes.
    fn text_part(&mut self, part: &JsonObject, sender: &StreamSender) {
        let text = part
            .get("text")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let is_thinking = is_thinking_part(part);
        let needs_block = match self.current {
            None => true,
            Some(index) => {
                let open = self.output.content.get(index);
                if is_thinking {
                    !matches!(open, Some(AssistantContent::Thinking(_)))
                } else {
                    !matches!(open, Some(AssistantContent::Text(_)))
                }
            }
        };
        if needs_block {
            self.finish_current(sender);
            let index = self.output.content.len();
            if is_thinking {
                self.output
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent::new("")));
                self.current = Some(index);
                sender.push(AssistantMessageEvent::ThinkingStart {
                    content_index: JsNumber::from(index as i64),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            } else {
                self.output
                    .content
                    .push(AssistantContent::Text(TextContent::new("")));
                self.current = Some(index);
                sender.push(AssistantMessageEvent::TextStart {
                    content_index: JsNumber::from(index as i64),
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
        }
        let Some(index) = self.current else {
            return;
        };
        let signature = part.get("thoughtSignature").and_then(JsonValue::as_str);
        let thinking_block = match self.output.content.get_mut(index) {
            Some(AssistantContent::Thinking(block)) => {
                block.thinking.push_str(text);
                block.thinking_signature =
                    retain_thought_signature(block.thinking_signature.as_deref(), signature);
                true
            }
            Some(AssistantContent::Text(block)) => {
                block.text.push_str(text);
                block.text_signature =
                    retain_thought_signature(block.text_signature.as_deref(), signature);
                false
            }
            _ => return,
        };
        let delta = text.to_string();
        let partial = self.output.clone();
        if thinking_block {
            sender.push(AssistantMessageEvent::ThinkingDelta {
                content_index: JsNumber::from(index as i64),
                delta,
                partial,
                extra: Extra::new(),
            });
        } else {
            sender.push(AssistantMessageEvent::TextDelta {
                content_index: JsNumber::from(index as i64),
                delta,
                partial,
                extra: Extra::new(),
            });
        }
    }

    /// One `functionCall` part: a whole call in one event triple, because Gemini sends arguments
    /// parsed rather than streamed.
    fn tool_call(&mut self, call: &JsonObject, signature: Option<&str>, sender: &StreamSender) {
        if self.current.is_some() {
            self.finish_current(sender);
        }
        self.current = None;
        let name = call
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        // A provided id is kept unless this turn already emitted it; the agent loop keys results by
        // id, so a duplicate is replaced with a freshly minted one.
        let provided = call.get("id").and_then(JsonValue::as_str);
        let collides = provided.is_some_and(|id| {
            self.output.content.iter().any(
                |block| matches!(block, AssistantContent::ToolCall(existing) if existing.id == id),
            )
        });
        let id = match provided {
            Some(id) if !id.is_empty() && !collides => id.to_string(),
            _ => self.derive_tool_call_id(name),
        };
        let arguments = call
            .get("args")
            .and_then(JsonValue::as_object)
            .cloned()
            .unwrap_or_default();
        let mut tool_call = ToolCall::new(id, name, arguments);
        if let Some(signature) = signature.filter(|signature| !signature.is_empty()) {
            tool_call.thought_signature = Some(signature.to_string());
        }
        let index = self.output.content.len();
        self.output
            .content
            .push(AssistantContent::ToolCall(tool_call.clone()));
        let partial = self.output.clone();
        sender.push(AssistantMessageEvent::ToolCallStart {
            content_index: JsNumber::from(index as i64),
            partial,
            extra: Extra::new(),
        });
        let partial = self.output.clone();
        sender.push(AssistantMessageEvent::ToolCallDelta {
            content_index: JsNumber::from(index as i64),
            delta: JsonValue::Object(tool_call.arguments.clone()).to_json_text(),
            partial,
            extra: Extra::new(),
        });
        sender.push(AssistantMessageEvent::ToolCallEnd {
            content_index: JsNumber::from(index as i64),
            tool_call,
            partial: self.output.clone(),
            extra: Extra::new(),
        });
    }

    /// `${name}_${Date.now()}_${counter}`: the id the adapter mints when the provider sent none.
    ///
    /// The counter is process-global in the original and never reset, so a recorded id depends on how
    /// many ids the process had already minted. [`crate::google_shared::reset_tool_call_counter`] is
    /// how a test pins it.
    fn derive_tool_call_id(&self, name: &str) -> String {
        let counter = next_tool_call_counter();
        let now = self.clock.now_ms();
        format!("{name}_{}_{counter}", JsNumber::new(now).to_json_text())
    }

    /// Closes the open text or thinking block, if any.
    pub fn finish_current(&mut self, sender: &StreamSender) {
        let Some(index) = self.current.take() else {
            return;
        };
        match self.output.content.get(index).cloned() {
            Some(AssistantContent::Text(block)) => sender.push(AssistantMessageEvent::TextEnd {
                content_index: JsNumber::from(index as i64),
                content: block.text,
                partial: self.output.clone(),
                extra: Extra::new(),
            }),
            Some(AssistantContent::Thinking(block)) => {
                sender.push(AssistantMessageEvent::ThinkingEnd {
                    content_index: JsNumber::from(index as i64),
                    content: block.thinking,
                    partial: self.output.clone(),
                    extra: Extra::new(),
                });
            }
            _ => {}
        }
    }

    /// `usageMetadata`: the prompt count minus its cached part; thoughts count as output.
    fn apply_usage(&mut self, usage: &JsonObject) {
        let prompt = number_of(usage.get("promptTokenCount"));
        let cached = number_of(usage.get("cachedContentTokenCount"));
        let thoughts = number_of(usage.get("thoughtsTokenCount"));
        self.output.usage = Usage {
            input: JsNumber::new(prompt - cached),
            output: JsNumber::new(number_of(usage.get("candidatesTokenCount")) + thoughts),
            cache_read: JsNumber::new(cached),
            cache_write: JsNumber::new(0.0),
            cache_write1h: None,
            reasoning: Some(JsNumber::new(thoughts)),
            total_tokens: JsNumber::new(number_of(usage.get("totalTokenCount"))),
            cost: dpi_ai_core::UsageCost::default(),
            extra: Extra::new(),
        };
    }
}

/// A usage count, `0` when absent.
fn number_of(value: Option<&JsonValue>) -> f64 {
    value
        .and_then(JsonValue::as_number)
        .map_or(0.0, JsNumber::get)
}

/// The process-global tool-call counter, as the original's module-level `toolCallCounter` is.
static TOOL_CALL_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The next id suffix. Both adapters share one counter, as they share one module in the original.
fn next_tool_call_counter() -> u64 {
    TOOL_CALL_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// Resets the counter, so a recorded id is reproducible in a test.
pub fn reset_tool_call_counter() {
    TOOL_CALL_COUNTER.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// Reads the response body into events.
///
/// This is `ApiClient.processStreamResponse` plus the per-chunk parse in
/// `generateContentStreamInternal`: split on the earliest delimiter, require a `data:` prefix, parse
/// the remainder as JSON, and treat a leftover segment at the end as a failure.
pub async fn read_stream(
    mut body: crate::http::BodyStream,
    state: &mut GoogleStreamState,
    sender: &StreamSender,
) -> Result<(), String> {
    let mut framer = ResponseFramer::new();
    loop {
        let chunk = match body.recv().await {
            None => break,
            Some(Ok(chunk)) => chunk,
            Some(Err(error)) => return Err(error.message()),
        };
        // The SDK throws an in-band error it finds in the *raw* chunk text, before framing.
        if let Some(text) = framer.decode(&chunk)? {
            if let Some(error) = stream_error_chunk(&text)? {
                return Err(error);
            }
            for segment in framer.push(&text) {
                if let Some(error) = stream_error_chunk(&segment)? {
                    return Err(error);
                }
                let parsed = JsonValue::parse(&segment)
                    .map_err(|error| js_json_error_message(&segment, &error))?;
                // A non-object body carries no candidates, which the SDK treats as a chunk with
                // nothing in it rather than a failure.
                if let Some(object) = parsed.as_object() {
                    state.chunk(object, sender)?;
                } else {
                    state.received_chunks += 1;
                }
            }
        }
    }
    if framer.has_leftover() {
        return Err("Incomplete JSON segment at the end".to_string());
    }
    Ok(())
}

/// The SDK's delimiter framing: text in, `data:` payloads out.
struct ResponseFramer {
    /// Bytes of an incomplete UTF-8 sequence, carried to the next chunk.
    pending_bytes: Vec<u8>,
    buffer: String,
}

/// The three delimiters `processStreamResponse` splits on, longest first so a `\r\n\r\n` is not
/// mistaken for a `\r\r`.
const DELIMITERS: [&str; 3] = ["\r\n\r\n", "\n\n", "\r\r"];

impl ResponseFramer {
    fn new() -> Self {
        Self {
            pending_bytes: Vec::new(),
            buffer: String::new(),
        }
    }

    /// Decodes a chunk the way `TextDecoder.decode(value, {stream: true})` does.
    ///
    /// An incomplete trailing sequence is carried; genuinely invalid bytes become U+FFFD.
    fn decode(&mut self, bytes: &[u8]) -> Result<Option<String>, String> {
        let mut buffer = std::mem::take(&mut self.pending_bytes);
        buffer.extend_from_slice(bytes);
        if buffer.is_empty() {
            return Ok(None);
        }
        match std::str::from_utf8(&buffer) {
            Ok(text) => Ok(Some(text.to_string())),
            Err(error) => {
                let valid = error.valid_up_to();
                let mut text = String::from_utf8_lossy(&buffer[..valid]).into_owned();
                let rest = &buffer[valid..];
                if rest.len() < 4
                    && std::str::from_utf8(rest).is_err()
                    && rest[0] & 0xc0 != 0x80
                    && rest[0] >= 0xc2
                {
                    self.pending_bytes = rest.to_vec();
                } else {
                    text.push_str(&String::from_utf8_lossy(rest));
                }
                Ok(Some(text))
            }
        }
    }

    /// Appends text and returns every complete `data:` payload it completed.
    fn push(&mut self, text: &str) -> Vec<String> {
        self.buffer.push_str(text);
        let mut payloads = Vec::new();
        loop {
            let next = DELIMITERS
                .iter()
                .filter_map(|delimiter| {
                    self.buffer
                        .find(delimiter)
                        .map(|index| (index, delimiter.len()))
                })
                .min_by_key(|(index, length)| (*index, std::cmp::Reverse(*length)));
            let Some((index, length)) = next else {
                break;
            };
            let segment: String = self.buffer[..index].to_string();
            self.buffer = self.buffer[index + length..].to_string();
            let trimmed = js::trim(&segment);
            if let Some(rest) = trimmed.strip_prefix("data:") {
                payloads.push(js::trim(rest).to_string());
            }
        }
        payloads
    }

    /// Whether anything but whitespace is left, which the SDK rejects as an incomplete segment.
    fn has_leftover(&self) -> bool {
        !js::trim(&self.buffer).is_empty() || !self.pending_bytes.is_empty()
    }
}

/// What went wrong, in the shape the adapter reports it.
pub enum StreamFailure {
    /// A response with a status, its status text and a body.
    Http {
        /// The HTTP status.
        status: u16,
        /// The HTTP status text.
        status_text: String,
        /// The body, as text.
        body: String,
        /// Whether the body is JSON, which decides how the message is built.
        is_json: bool,
    },
    /// Anything else.
    Message(String),
}

impl StreamFailure {
    /// `formatProviderError(normalizeProviderError(error))` for the errors a Google adapter raises.
    ///
    /// A non-2xx response becomes the SDK's `ApiError`, whose message is the JSON of what
    /// `throwErrorIfNotOK` built: the parsed body when the response is JSON, otherwise an
    /// `{error: {message, code, status}}` wrapper around the raw text. Everything else is already a
    /// message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Http {
                status,
                status_text,
                body,
                is_json,
            } => {
                let error_body = if *is_json {
                    match JsonValue::parse(body) {
                        Ok(parsed) => parsed,
                        // The SDK's `response.json()` rejects, and the rejection text is the message.
                        Err(error) => return error.to_string(),
                    }
                } else {
                    error_body_json(*status, status_text, body)
                };
                error_body.to_json_text()
            }
            Self::Message(message) => message.clone(),
        }
    }
}

/// Sends one request and reads its response into events: the body of both adapters' `stream`.
///
/// Everything after `buildParams` is identical between Gemini and Vertex, including the order of the
/// start event, the end-of-block flush and the four failure checks. Only the request differs.
pub async fn execute(
    http: &dyn crate::http::HttpClient,
    hooks: &dpi_ai_core::RequestHooks,
    http_request: crate::http::HttpRequest,
    state: &mut GoogleStreamState,
    sender: &StreamSender,
) -> Result<(), StreamFailure> {
    let response = http
        .send(http_request)
        .await
        .map_err(|error| StreamFailure::Message(error.message()))?;
    if let Some(observe) = &hooks.on_response {
        observe(&dpi_ai_core::ProviderResponse {
            status: JsNumber::from(i64::from(response.status)),
            headers: response.headers.to_record(),
            extra: Extra::new(),
        });
    }
    let status = response.status;
    let status_text = response.status_text.clone();
    let is_json = response
        .headers
        .get("content-type")
        .is_some_and(|value| value.contains("application/json"));
    if !response.is_ok() {
        let body = read_body_text(response.body).await;
        return Err(StreamFailure::Http {
            status,
            status_text,
            body,
            is_json,
        });
    }
    sender.push(AssistantMessageEvent::Start {
        partial: state.output.clone(),
        extra: Extra::new(),
    });
    read_stream(response.body, state, sender)
        .await
        .map_err(StreamFailure::Message)?;
    state.finish_current(sender);
    if let Some(cancel) = &hooks.cancel
        && cancel.is_cancelled()
    {
        return Err(StreamFailure::Message("Request was aborted".to_string()));
    }
    if state.output.stop_reason == StopReason::Pending {
        if let Some(block_error) = &state.prompt_block_error {
            return Err(StreamFailure::Message(block_error.clone()));
        }
        let label = if state.received_chunks == 1 {
            "chunk"
        } else {
            "chunks"
        };
        return Err(StreamFailure::Message(format!(
            "{} stream ended without a finish reason after receiving {} {label}",
            state.provider_name, state.received_chunks
        )));
    }
    if matches!(
        state.output.stop_reason,
        StopReason::Aborted | StopReason::Error
    ) {
        return Err(StreamFailure::Message(
            state.output.raw_stop_reason.as_ref().map_or_else(
                || "An unknown error occurred".to_string(),
                |reason| format!("Provider stopped with: {reason}"),
            ),
        ));
    }
    sender.push(AssistantMessageEvent::Done {
        reason: dpi_ai_core::DoneReason::from_stop_reason(state.output.stop_reason)
            .expect("a done reason"),
        message: state.output.clone(),
        extra: Extra::new(),
    });
    Ok(())
}

/// The whole body as text, for an error message.
async fn read_body_text(mut body: crate::http::BodyStream) -> String {
    let mut text = Vec::new();
    while let Some(chunk) = body.recv().await {
        match chunk {
            Ok(bytes) => text.extend_from_slice(&bytes),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

/// The error body the SDK builds for a non-JSON response: `{error: {message, code, status}}`.
///
/// `throwErrorIfNotOK` parses a `application/json` body directly and wraps anything else in this
/// shape, with the raw text as `message` and the HTTP status and status text beside it.
#[must_use]
pub fn error_body_json(status: u16, status_text: &str, body: &str) -> JsonValue {
    value([(
        "error",
        value([
            ("message", JsonValue::from(body.to_string())),
            ("code", JsonValue::from(i64::from(status))),
            ("status", JsonValue::from(status_text.to_string())),
        ]),
    )])
}

/// `throwIfStreamErrorChunk`: an in-band `{error: {code}}` payload.
///
/// The SDK raises `got status: <status>. <json>` and only for a code in the 4xx/5xx range; an error
/// object without one is ignored, which is why a malformed in-band error does not stop the stream.
pub fn stream_error_chunk(data: &str) -> Result<Option<String>, String> {
    let Ok(parsed) = JsonValue::parse(data) else {
        return Ok(None);
    };
    let Some(error) = parsed.get("error").and_then(JsonValue::as_object) else {
        return Ok(None);
    };
    let Some(code) = error.get("code").and_then(JsonValue::as_number) else {
        return Ok(None);
    };
    let value = code.get();
    if !(400.0..600.0).contains(&value) {
        return Ok(None);
    }
    let status = error
        .get("status")
        .and_then(JsonValue::as_str)
        .unwrap_or("undefined");
    Ok(Some(format!(
        "got status: {status}. {}",
        parsed.to_json_text()
    )))
}

/// The message V8's `JSON.parse` failure carries, for the shapes a body actually produces.
///
/// The text comes from the engine, so this reproduces its format rather than serde's. Only the
/// decisions and phrasings a recorded run produced are covered; anything else falls through to serde's
/// own text, which is a documented difference in wording for an input no fixture contains.
fn js_json_error_message(text: &str, error: &serde_json::Error) -> String {
    let message = error.to_string();
    if message.contains("EOF while parsing a value") || js::trim(text).is_empty() {
        return "Unexpected end of JSON input".to_string();
    }
    let category = if message.contains("key must be a string") {
        "Expected property name or '}' in JSON"
    } else if message.contains("trailing characters") {
        "Unexpected non-whitespace character after JSON"
    } else {
        return message;
    };
    let (line, column) = v8_position(text, error);
    let offset = absolute_offset(text, line, column);
    format!("{category} at position {offset} (line {line} column {column})")
}

/// The V8 line and column serde's error would name.
fn v8_position(text: &str, error: &serde_json::Error) -> (usize, usize) {
    let line = error.line();
    let column = error.column();
    if line <= 1 {
        (1, column.max(1))
    } else if text.lines().count() >= line {
        (line, column.max(1))
    } else {
        (1, column.max(1))
    }
}

/// The absolute character offset of a 1-based line and column.
fn absolute_offset(text: &str, line: usize, column: usize) -> usize {
    let mut offset = 0;
    for (index, segment) in text.split_inclusive('\n').enumerate() {
        if index + 1 == line {
            return offset + column.saturating_sub(1);
        }
        offset += segment.chars().count();
    }
    column.saturating_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(json: &str) -> Model {
        serde_json::from_str(json).expect("model")
    }

    fn gemini(id: &str) -> Model {
        model(&format!(
            r#"{{"id":"{id}","name":"G","api":"google-generative-ai","provider":"google",
                "baseUrl":"https://generativelanguage.googleapis.com","input":["text","image"],
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "reasoning":true,"contextWindow":1000,"maxTokens":100}}"#
        ))
    }

    #[test]
    fn the_gemini_major_version_is_found_anywhere_in_the_id() {
        assert_eq!(gemini_major_version("gemini-2.5-flash"), Some(2));
        assert_eq!(gemini_major_version("gemini-3-pro-preview"), Some(3));
        assert_eq!(gemini_major_version("randomprefix-gemini-4-argon"), Some(4));
        assert_eq!(gemini_major_version("gemini-live-2.5-flash"), Some(2));
        assert_eq!(gemini_major_version("claude-x"), None);
        assert_eq!(gemini_major_version("gemini-pro"), None);
    }

    #[test]
    fn only_gemini_three_and_later_use_a_thinking_level() {
        assert!(uses_google_thinking_level(&gemini("gemini-3-pro-preview")));
        assert!(uses_google_thinking_level(&gemini(
            "gemini-3.1-pro-preview"
        )));
        assert!(uses_google_thinking_level(&gemini(
            "gemini-3-flash-preview"
        )));
        assert!(uses_google_thinking_level(&gemini("gemini-4-argon")));
        assert!(uses_google_thinking_level(&gemini("gemini-flash-latest")));
        assert!(uses_google_thinking_level(&gemini("gemma-4-27b")));
        assert!(uses_google_thinking_level(&gemini("gemma4-27b")));
        assert!(!uses_google_thinking_level(&gemini("gemini-2.5-flash")));
        assert!(!uses_google_thinking_level(&gemini("gemini-2.5-pro")));
    }

    #[test]
    fn the_budget_table_is_chosen_by_the_model_id() {
        let pro = gemini("gemini-2.5-pro");
        assert_eq!(
            get_google_budget(&pro, ResolvedThinkingLevel::Minimal, None),
            128.0
        );
        assert_eq!(
            get_google_budget(&pro, ResolvedThinkingLevel::High, None),
            32768.0
        );
        // `xhigh` has no budget of its own, so it uses `high`.
        assert_eq!(
            get_google_budget(&pro, ResolvedThinkingLevel::Xhigh, None),
            32768.0
        );
        let flash = gemini("gemini-2.5-flash");
        assert_eq!(
            get_google_budget(&flash, ResolvedThinkingLevel::Low, None),
            2048.0
        );
        // A model with no table sends `-1`, the dynamic budget.
        assert_eq!(
            get_google_budget(
                &gemini("gemini-3-pro-preview"),
                ResolvedThinkingLevel::Low,
                None
            ),
            -1.0
        );
    }

    #[test]
    fn a_custom_budget_beats_the_table() {
        let budgets: dpi_ai_core::ThinkingBudgets =
            serde_json::from_str(r#"{"high":32000}"#).expect("budgets");
        assert_eq!(
            get_google_budget(
                &gemini("gemini-2.5-pro"),
                ResolvedThinkingLevel::High,
                Some(&budgets)
            ),
            32000.0
        );
    }

    #[test]
    fn a_disabled_level_model_sends_a_zero_budget() {
        assert_eq!(
            JsonValue::Object(disabled_thinking_config(&gemini("gemini-2.5-flash"))).to_json_text(),
            r#"{"thinkingBudget":0}"#
        );
        assert_eq!(
            JsonValue::Object(disabled_thinking_config(&gemini("gemini-3-pro-preview")))
                .to_json_text(),
            r#"{"thinkingBudget":0}"#
        );
    }

    #[test]
    fn stop_reasons_map_and_an_unknown_one_is_the_originals_message() {
        assert_eq!(map_stop_reason("STOP"), Ok(StopReason::Stop));
        assert_eq!(map_stop_reason("MAX_TOKENS"), Ok(StopReason::Length));
        assert_eq!(map_stop_reason("CONTINUATION"), Ok(StopReason::Length));
        assert_eq!(map_stop_reason("SAFETY"), Ok(StopReason::Error));
        assert_eq!(
            map_stop_reason("WEIRD"),
            Err("Unhandled stop reason: WEIRD".to_string())
        );
    }

    #[test]
    fn a_thought_signature_survives_only_from_the_same_model_and_only_if_base64() {
        assert_eq!(
            resolve_thought_signature(true, Some("c2ln")),
            Some("c2ln".to_string())
        );
        assert_eq!(resolve_thought_signature(false, Some("c2ln")), None);
        assert_eq!(resolve_thought_signature(true, Some("not base64!!")), None);
        assert_eq!(resolve_thought_signature(true, Some("abc")), None);
    }

    #[test]
    fn a_signature_is_retained_when_a_later_delta_has_none() {
        assert_eq!(
            retain_thought_signature(Some("a"), Some("b")),
            Some("b".to_string())
        );
        assert_eq!(
            retain_thought_signature(Some("a"), None),
            Some("a".to_string())
        );
        assert_eq!(
            retain_thought_signature(Some("a"), Some("")),
            Some("a".to_string())
        );
    }

    #[test]
    fn the_function_calling_mode_follows_the_choice_then_strict_tools() {
        assert_eq!(
            resolve_function_calling_mode(&[], Some("none"), false),
            Some("NONE")
        );
        assert_eq!(
            resolve_function_calling_mode(&[], Some("any"), false),
            Some("ANY")
        );
        assert_eq!(
            resolve_function_calling_mode(&[], Some("auto"), false),
            Some("AUTO")
        );
        assert_eq!(resolve_function_calling_mode(&[], None, false), None);
    }

    #[test]
    fn a_const_becomes_a_single_value_enum_but_not_a_property_named_const() {
        let schema: JsonValue = JsonValue::parse(
            r#"{"type":"object","properties":{"const":{"type":"string"},"mode":{"const":"fast"}}}"#,
        )
        .expect("schema");
        assert_eq!(
            rewrite_const_as_enum(&schema, false).to_json_text(),
            r#"{"type":"object","properties":{"const":{"type":"string"},"mode":{"enum":["fast"]}}}"#
        );
    }

    #[test]
    fn a_prompt_block_message_lists_its_ratings() {
        let feedback = JsonValue::parse(
            r#"{"blockReason":"SAFETY","blockReasonMessage":"nope","safetyRatings":[{"category":"HARM_CATEGORY_HATE_SPEECH","probability":"HIGH"},{"category":"HARM_CATEGORY_DANGEROUS_CONTENT"}]}"#,
        )
        .expect("feedback");
        assert_eq!(
            format_prompt_block_error("Google", feedback.as_object().expect("object")),
            "Google prompt blocked: SAFETY. nope. Safety ratings: HARM_CATEGORY_HATE_SPEECH (HIGH), HARM_CATEGORY_DANGEROUS_CONTENT"
        );
    }

    #[test]
    fn an_in_band_error_chunk_only_stops_the_stream_when_its_code_is_an_http_error() {
        assert_eq!(
            stream_error_chunk(r#"{"error":{"code":503,"status":"UNAVAILABLE"}}"#),
            Ok(Some(
                r#"got status: UNAVAILABLE. {"error":{"code":503,"status":"UNAVAILABLE"}}"#
                    .to_string()
            ))
        );
        assert_eq!(stream_error_chunk(r#"{"error":{"code":0}}"#), Ok(None));
        assert_eq!(stream_error_chunk(r#"{"candidates":[]}"#), Ok(None));
    }

    #[test]
    fn the_framer_splits_on_the_earliest_delimiter_and_requires_data() {
        let mut framer = ResponseFramer::new();
        assert!(framer.push("event: ping\n\n").is_empty());
        assert_eq!(
            framer.push("data:{\"a\":1}\r\n\r\n"),
            vec!["{\"a\":1}".to_string()]
        );
        assert!(!framer.has_leftover());
    }

    #[test]
    fn the_framer_reports_a_trailing_segment_as_leftover() {
        let mut framer = ResponseFramer::new();
        assert!(framer.push("data: {\"a\":1}").is_empty());
        assert!(framer.has_leftover());
    }

    #[test]
    fn an_empty_data_line_parses_as_nothing() {
        // The payload is empty, which `JSON.parse("")` rejects; the framer passes it through and the
        // read loop turns the parse failure into `Unexpected end of JSON input`.
        let mut framer = ResponseFramer::new();
        assert_eq!(framer.push("data: \n\n"), vec![String::new()]);
    }

    #[test]
    fn a_json_failure_reports_v8s_position_and_line() {
        let error = JsonValue::parse("{oops}").expect_err("invalid");
        assert_eq!(
            js_json_error_message("{oops}", &error),
            "Expected property name or '}' in JSON at position 1 (line 1 column 2)"
        );
        let multiline = "{\"a\":1}\ndata: {\"b\":2}";
        let error = JsonValue::parse(multiline).expect_err("invalid");
        assert_eq!(
            js_json_error_message(multiline, &error),
            "Unexpected non-whitespace character after JSON at position 8 (line 2 column 1)"
        );
        let error = JsonValue::parse("").expect_err("invalid");
        assert_eq!(
            js_json_error_message("", &error),
            "Unexpected end of JSON input"
        );
    }
}
