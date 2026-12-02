// The transcript as Converse messages: `convertMessages` and its helpers, from
// `api/bedrock-converse-stream.ts`.
//
// Converse has no notion of a system prompt inside the message list, no images inside an error tool
// result for Claude, and no empty text it will accept, so the conversion is where four rules live:
//
//   * **Text is never blank.** A blank text block is dropped; a message left with nothing becomes the
//     placeholder `<empty>`, because Bedrock rejects an empty `content`.
//   * **All tool results of a turn are one user message.** Consecutive `toolResult` messages collapse
//     into a single user message, in order, with `status` `error` or `success`.
//   * **Claude's error tool results carry no images.** They are moved after the turn's tool results,
//     preceded by a caption naming the call.
//   * **Reasoning replays as `reasoningContent`.** A signed block becomes `reasoningText` with its
//     signature; an opaque one becomes `redactedContent` with its base64 payload decoded back to
//     bytes; a block with no signature falls back to plain text, because Bedrock rejects a replayed
//     reasoning block without one.
//
// The block order in each object is the SDK's schema order, not the order the original's object
// literals were written in: the serializer writes `format` before `source`, and a recorded body shows
// it, so the bodies are built in that order here rather than reordered later.

use dpi_ai_core::ProviderEnv;
use dpi_ai_core::content::{AssistantContent, UserContentBlock};
use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::message::{Message, UserContent};
use dpi_ai_core::model::{CacheRetention, Model};

use crate::bedrock::base64;
use crate::bedrock::request::{cache_point, is_anthropic_claude_model, supports_prompt_caching};
use crate::clock::Clock;
use crate::js;
use crate::transform_messages::{split_error_tool_result_images, transform_messages};

/// `EMPTY_TEXT_PLACEHOLDER`: what a message left with no text says.
pub const EMPTY_TEXT_PLACEHOLDER: &str = "<empty>";

/// `normalizeToolCallId`: Bedrock tool ids are `[a-zA-Z0-9_-]`, at most 64 characters.
#[must_use]
pub fn normalize_tool_call_id(id: &str) -> String {
    let sanitized: String = id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.len() > 64 {
        sanitized[..64].to_string()
    } else {
        sanitized
    }
}

/// `convertMessages`: the transcript as Converse `messages`, with the trailing cache point.
///
/// The leading system message is not part of `messages`; the caller sends it as `system`.
pub fn convert_messages(
    messages: &[Message],
    model: &Model,
    cache_retention: CacheRetention,
    env: Option<&ProviderEnv>,
    clock: Clock,
) -> Result<Vec<JsonValue>, String> {
    let mut normalize = |id: &str, _model: &Model, _assistant: &dpi_ai_core::AssistantMessage| {
        normalize_tool_call_id(id)
    };
    let transformed = transform_messages(
        &dpi_ai_core::transcript::without_initial_system_message(messages),
        model,
        Some(&mut normalize),
        clock,
    );

    let mut result: Vec<JsonValue> = Vec::new();
    let mut index = 0;
    while index < transformed.len() {
        match &transformed[index] {
            Message::User(user) => {
                let content = match &user.content {
                    UserContent::Text(text) => vec![required_text_block(text)],
                    UserContent::Blocks(blocks) => {
                        let mut content = Vec::new();
                        for block in blocks {
                            match block {
                                UserContentBlock::Text(text) => {
                                    if let Some(block) = non_blank_text_block(&text.text) {
                                        content.push(block);
                                    }
                                }
                                UserContentBlock::Image(image) => {
                                    content.push(image_block(&image.mime_type, &image.data)?);
                                }
                            }
                        }
                        if content.is_empty() {
                            content.push(json_text(EMPTY_TEXT_PLACEHOLDER));
                        }
                        content
                    }
                };
                result.push(converse_message("user", content));
            }
            Message::Assistant(assistant) => {
                // Bedrock rejects an empty `content`, which a cancelled turn can leave behind.
                if assistant.content.is_empty() {
                    index += 1;
                    continue;
                }
                let mut content = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Text(text) => {
                            if let Some(block) = non_blank_text_block(&text.text) {
                                content.push(block);
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            content.push(object([("toolUse", {
                                let mut tool_use = JsonObject::new();
                                tool_use.insert("toolUseId", JsonValue::from(call.id.clone()));
                                tool_use.insert("name", JsonValue::from(call.name.clone()));
                                tool_use.insert(
                                    "input",
                                    JsonValue::Object(sanitize_document_object(&call.arguments)),
                                );
                                JsonValue::Object(tool_use)
                            })]));
                        }
                        AssistantContent::Thinking(thinking) => {
                            if !reasoning_replay_supported(model) {
                                continue;
                            }
                            if thinking.redacted == Some(true) {
                                if let Some(bytes) = thinking
                                    .thinking_signature
                                    .as_deref()
                                    .and_then(base64::decode)
                                {
                                    if !bytes.is_empty() {
                                        content.push(object([(
                                            "reasoningContent",
                                            object([(
                                                "redactedContent",
                                                JsonValue::from(base64::encode(&bytes)),
                                            )]),
                                        )]));
                                    }
                                }
                                continue;
                            }
                            let text = &thinking.thinking;
                            if js::trim(text).is_empty() {
                                continue;
                            }
                            if is_anthropic_claude_model(model) {
                                // A reasoning block whose signature never arrived (a partial message,
                                // or one persisted by an external writer) is rejected as a reasoning
                                // block, so it is replayed as plain text instead.
                                let signature =
                                    thinking.thinking_signature.as_deref().unwrap_or("");
                                if js::trim(signature).is_empty() {
                                    content.push(json_text(text));
                                } else {
                                    content.push(object([(
                                        "reasoningContent",
                                        object([(
                                            "reasoningText",
                                            object([
                                                ("text", JsonValue::from(text.clone())),
                                                (
                                                    "signature",
                                                    JsonValue::from(signature.to_string()),
                                                ),
                                            ]),
                                        )]),
                                    )]));
                                }
                            } else {
                                content.push(object([(
                                    "reasoningContent",
                                    object([(
                                        "reasoningText",
                                        object([("text", JsonValue::from(text.clone()))]),
                                    )]),
                                )]));
                            }
                        }
                    }
                }
                if content.is_empty() {
                    index += 1;
                    continue;
                }
                result.push(converse_message("assistant", content));
            }
            Message::ToolResult(_) => {
                // Bedrock requires every tool result of a turn in one user message.
                let mut tool_results: Vec<JsonValue> = Vec::new();
                let mut error_images: Vec<JsonValue> = Vec::new();
                let claude = is_anthropic_claude_model(model);
                while index < transformed.len() {
                    let Message::ToolResult(result_message) = &transformed[index] else {
                        break;
                    };
                    let split = if claude {
                        split_error_tool_result_images(result_message)
                    } else {
                        None
                    };
                    let content = match &split {
                        Some(split) => split
                            .content
                            .iter()
                            .map(|text| json_text(&text.text))
                            .collect::<Vec<_>>(),
                        None => convert_tool_result_content(&result_message.content)?,
                    };
                    tool_results.push(object([(
                        "toolResult",
                        object([
                            (
                                "toolUseId",
                                JsonValue::from(result_message.tool_call_id.clone()),
                            ),
                            ("content", JsonValue::Array(content)),
                            (
                                "status",
                                JsonValue::from(if result_message.is_error {
                                    "error"
                                } else {
                                    "success"
                                }),
                            ),
                        ]),
                    )]));
                    if let Some(split) = split {
                        error_images.push(json_text(&split.caption));
                        for image in &split.images {
                            error_images.push(image_block(&image.mime_type, &image.data)?);
                        }
                    }
                    index += 1;
                }
                tool_results.extend(error_images);
                result.push(converse_message("user", tool_results));
                continue;
            }
            Message::System(_) => {}
        }
        index += 1;
    }

    // The last user message carries the cache point, so the whole conversation before it is reusable.
    if cache_retention != CacheRetention::None && supports_prompt_caching(model, env) {
        if let Some(JsonValue::Object(last)) = result.last_mut() {
            if last.get("role").and_then(JsonValue::as_str) == Some("user") {
                if let Some(JsonValue::Array(content)) = last.get_mut("content") {
                    content.push(cache_point(cache_retention));
                }
            }
        }
    }

    Ok(result)
}

/// `convertToolResultContent`: text blocks, images and the placeholder.
fn convert_tool_result_content(content: &[UserContentBlock]) -> Result<Vec<JsonValue>, String> {
    let mut result = Vec::new();
    for block in content {
        match block {
            UserContentBlock::Image(image) => {
                result.push(object([(
                    "image",
                    image_block_value(&image.mime_type, &image.data)?,
                )]));
            }
            UserContentBlock::Text(text) => {
                if let Some(block) = non_blank_text_block(&text.text) {
                    result.push(block);
                }
            }
        }
    }
    if result.is_empty() {
        result.push(json_text(EMPTY_TEXT_PLACEHOLDER));
    }
    Ok(result)
}

/// `createImageBlock`: `{"format": …, "source": {"bytes": <base64>}}`, in schema order.
pub fn image_block_value(mime_type: &str, data: &str) -> Result<JsonValue, String> {
    let format = match mime_type {
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        other => return Err(format!("Unknown image type: {other}")),
    };
    Ok(object([
        ("format", JsonValue::from(format)),
        (
            "source",
            object([("bytes", JsonValue::from(data.to_string()))]),
        ),
    ]))
}

/// The image block inside a content block, `{"image": {"format": …, "source": …}}`.
fn image_block(mime_type: &str, data: &str) -> Result<JsonValue, String> {
    Ok(object([("image", image_block_value(mime_type, data)?)]))
}

/// `createNonBlankTextBlock`: the sanitized text, or nothing when it is blank.
fn non_blank_text_block(text: &str) -> Option<JsonValue> {
    let sanitized = sanitize_surrogates(text);
    if js::trim(&sanitized).is_empty() {
        None
    } else {
        Some(json_text(&sanitized))
    }
}

/// `createRequiredTextBlock`: the text, or the placeholder when it is blank.
fn required_text_block(text: &str) -> JsonValue {
    non_blank_text_block(text).unwrap_or_else(|| json_text(EMPTY_TEXT_PLACEHOLDER))
}

/// `sanitizeSurrogates`: drop unpaired UTF-16 surrogates, which providers reject.
///
/// A Rust `String` cannot hold one, so the only way in would be a `\ud800` escape in wire JSON, which
/// [`JsonValue`] already replaced. The function is a pass-through that documents why.
fn sanitize_surrogates(text: &str) -> String {
    text.to_string()
}

/// `sanitizeBedrockDocument`: the arguments as a document with every empty member name dropped.
///
/// A streamed tool call can carry `"": ""`, which Bedrock's document type rejects; the nested form is
/// walked because the empty name can be at any depth.
fn sanitize_document_object(arguments: &JsonObject) -> JsonObject {
    let mut sanitized = JsonObject::new();
    for (key, value) in arguments.iter() {
        if key.is_empty() {
            continue;
        }
        sanitized.insert(key.to_string(), sanitize_document(value));
    }
    sanitized
}

/// The value half of [`sanitize_document_object`].
fn sanitize_document(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(sanitize_document).collect()),
        JsonValue::Object(members) => JsonValue::Object(sanitize_document_object(members)),
        other => other.clone(),
    }
}

/// `model.compat.supportsReasoningReplay !== false`: whether earlier reasoning is replayed at all.
///
/// Kimi K3 on Bedrock sets it to `false`; every other model replays.
fn reasoning_replay_supported(model: &Model) -> bool {
    model
        .compat
        .as_ref()
        .and_then(|compat| compat.get("supportsReasoningReplay"))
        .and_then(JsonValue::as_bool)
        != Some(false)
}

/// A Converse message: `role` then `content`, in the SDK's member order.
fn converse_message(role: &str, content: Vec<JsonValue>) -> JsonValue {
    object([
        ("role", JsonValue::from(role)),
        ("content", JsonValue::Array(content)),
    ])
}

/// A text content block.
#[must_use]
pub fn json_text(text: &str) -> JsonValue {
    object([("text", JsonValue::from(text.to_string()))])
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

    #[test]
    fn a_blank_text_block_is_dropped_and_a_blank_message_becomes_the_placeholder() {
        assert_eq!(non_blank_text_block("   "), None);
        assert_eq!(required_text_block("   "), json_text("<empty>"));
        assert_eq!(required_text_block("  hi "), json_text("  hi "));
    }

    #[test]
    fn an_empty_document_name_is_removed_at_every_depth() {
        let document = JsonValue::parse(r#"{"path":"/a","edits":[{"old":"x","":"","":""}],"":1}"#)
            .expect("json");
        let JsonValue::Object(document) = document else {
            panic!("an object");
        };
        assert_eq!(
            JsonValue::Object(sanitize_document_object(&document)).to_json_text(),
            r#"{"path":"/a","edits":[{"old":"x"}]}"#
        );
    }

    #[test]
    fn each_supported_image_media_type_maps_to_its_format() {
        for (mime, format) in [
            ("image/jpeg", "jpeg"),
            ("image/jpg", "jpeg"),
            ("image/png", "png"),
            ("image/gif", "gif"),
            ("image/webp", "webp"),
        ] {
            assert_eq!(
                image_block_value(mime, "QUJD")
                    .expect("an image")
                    .to_json_text(),
                format!(r#"{{"format":"{format}","source":{{"bytes":"QUJD"}}}}"#)
            );
        }
    }

    #[test]
    fn an_unknown_media_type_carries_the_original_message() {
        assert_eq!(
            image_block_value("image/tiff", "QUJD"),
            Err("Unknown image type: image/tiff".to_string())
        );
    }

    #[test]
    fn tool_call_ids_are_restricted_and_truncated() {
        assert_eq!(normalize_tool_call_id("call|1:2"), "call_1_2");
        assert_eq!(normalize_tool_call_id(&"a".repeat(70)).len(), 64);
        assert_eq!(normalize_tool_call_id("plain-id_1"), "plain-id_1");
    }
}
