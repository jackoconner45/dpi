// The message transformations every provider shares before it builds a request.
//
// `api/transform-messages.ts` runs on the transcript of most adapters, and it exists because a
// transcript can hold things a given API rejects:
//
//   * **Images for a model without vision.** They become a placeholder note, so the model knows
//     something was there rather than seeing a silently empty message.
//   * **Thinking blocks from another model.** Their signatures are only valid for the model that
//     produced them, and replaying readable reasoning as plain text makes a new model treat it as part
//     of the reply, so a thinking block from a different model, with no signature and no redaction, is
//     dropped.
//   * **Tool-call ids another provider will not accept.** OpenAI's Responses API mints ids with `|`
//     and hundreds of characters; Anthropic accepts `[a-zA-Z0-9_-]{1,64}`.
//   * **A tool call with no result.** Some APIs reject a turn that ends on an unanswered call, so a
//     synthetic error result is inserted.
//
// ## The example that makes the second pass necessary
//
// A transcript can end with `assistant(toolCall c1)` and no `toolResult` for `c1` - because the user
// cancelled, or because the process died between the call and the result. Anthropic's API rejects the
// request outright. So the second pass walks the messages with a small state machine: it tracks the
// pending calls of the most recent assistant message and inserts `{"text":"No result provided"}` for
// any that a later message did not answer. A system message that lands between a call and its results
// is *held back* and emitted after them, so it cannot cause a duplicate result for a call answered
// later.
//
// ## Why the id map is threaded through
//
// Renaming a call's id has to rename the matching tool result's `toolCallId`, which may be several
// messages later. The map is built in the first pass and consulted in the same pass for results that
// follow, which is the original's order of operations.

use dpi_ai_core::content::{AssistantContent, ToolCall, UserContentBlock};
use dpi_ai_core::message::{Message, ToolResultMessage, ToolResultRole, UserContent};
use dpi_ai_core::model::{Model, ModelInputModality};
use dpi_ai_core::tool::Tool;
use dpi_ai_core::{Extra, TextContent};

/// `(toolCallId, caption, images)` split out of an error tool result.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitErrorToolResult {
    /// The result content with each run of images replaced by a note.
    pub content: Vec<TextContent>,
    /// Text naming the tool call, to send before the images.
    pub caption: String,
    /// The images, to send after all tool results of the turn.
    pub images: Vec<dpi_ai_core::ImageContent>,
}

const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";
const ERROR_TOOL_IMAGE_PLACEHOLDER: &str = "(image attached after the tool results)";

/// `splitErrorToolResultImages`: pull the images out of an error result, or `None` when it needs no split.
///
/// Anthropic (and Claude on Bedrock) rejects images in an error tool result. The caller sends the
/// returned content as the tool result and the caption plus images after the turn's tool results.
#[must_use]
pub fn split_error_tool_result_images(message: &ToolResultMessage) -> Option<SplitErrorToolResult> {
    if !message.is_error {
        return None;
    }
    let images: Vec<dpi_ai_core::ImageContent> = message
        .content
        .iter()
        .filter_map(|block| match block {
            UserContentBlock::Image(image) => Some(image.clone()),
            UserContentBlock::Text(_) => None,
        })
        .collect();
    if images.is_empty() {
        return None;
    }
    Some(SplitErrorToolResult {
        content: replace_images_with_placeholder(&message.content, ERROR_TOOL_IMAGE_PLACEHOLDER),
        caption: format!(
            "Images from the error result of tool call {} ({}):",
            message.tool_call_id, message.tool_name
        ),
        images,
    })
}

/// `replaceImagesWithPlaceholder`: collapse each run of images into one note.
fn replace_images_with_placeholder(
    content: &[UserContentBlock],
    placeholder: &str,
) -> Vec<TextContent> {
    let mut result = Vec::new();
    let mut previous_was_placeholder = false;
    for block in content {
        match block {
            UserContentBlock::Image(_) => {
                if !previous_was_placeholder {
                    result.push(TextContent::new(placeholder));
                }
                previous_was_placeholder = true;
            }
            UserContentBlock::Text(text) => {
                result.push(text.clone());
                previous_was_placeholder = text.text == placeholder;
            }
        }
    }
    result
}

/// Whether the model accepts images.
#[must_use]
pub fn model_accepts_images(model: &Model) -> bool {
    model.input.contains(&ModelInputModality::Image)
}

/// `downgradeUnsupportedImages`: placeholders in place of images for a model without vision.
#[must_use]
pub fn downgrade_unsupported_images(messages: &[Message], model: &Model) -> Vec<Message> {
    if model_accepts_images(model) {
        return messages.to_vec();
    }
    messages
        .iter()
        .map(|message| match message {
            Message::User(user) => {
                let UserContent::Blocks(blocks) = &user.content else {
                    return message.clone();
                };
                let mut copy = user.clone();
                copy.content = UserContent::Blocks(
                    replace_images_with_placeholder(blocks, NON_VISION_USER_IMAGE_PLACEHOLDER)
                        .into_iter()
                        .map(UserContentBlock::Text)
                        .collect(),
                );
                Message::User(copy)
            }
            Message::ToolResult(result) => {
                let mut copy = result.clone();
                copy.content = replace_images_with_placeholder(
                    &result.content,
                    NON_VISION_TOOL_IMAGE_PLACEHOLDER,
                )
                .into_iter()
                .map(UserContentBlock::Text)
                .collect();
                Message::ToolResult(copy)
            }
            other => other.clone(),
        })
        .collect()
}

/// How a provider rewrites a tool-call id another model produced.
///
/// Returns the id to send. The original passes a closure with the same three arguments; naming the
/// type keeps the signature readable at the call site. `&mut` because a rewriter that guarantees
/// uniqueness has to remember what it already issued.
pub type ToolCallIdNormalizer<'a> =
    &'a mut dyn FnMut(&str, &Model, &dpi_ai_core::AssistantMessage) -> String;

/// `transformMessages`: normalise a transcript for one model.
///
/// `normalize_tool_call_id` is the adapter's id rewriter, called with the id, the model and the
/// assistant message the call came from. `None` leaves ids alone, which is what a provider with no id
/// restrictions does.
#[must_use]
pub fn transform_messages(
    messages: &[Message],
    model: &Model,
    mut normalize_tool_call_id: Option<ToolCallIdNormalizer<'_>>,
    clock: crate::clock::Clock,
) -> Vec<Message> {
    // Original ids to the ids actually sent, so a result that follows can be renamed too.
    let mut tool_call_id_map: Vec<(String, String)> = Vec::new();
    let image_aware = downgrade_unsupported_images(messages, model);

    // A `for` loop rather than `map`: the id rewriter is `&mut`, so the body cannot be a `Fn` closure.
    let mut transformed: Vec<Message> = Vec::with_capacity(image_aware.len());
    for message in &image_aware {
        transformed.push(match message {
            Message::System(_) | Message::User(_) => message.clone(),
            Message::ToolResult(result) => {
                let renamed = tool_call_id_map
                    .iter()
                    .find(|(original, _)| *original == result.tool_call_id)
                    .map(|(_, renamed)| renamed.clone());
                match renamed {
                    Some(renamed) if renamed != result.tool_call_id => {
                        let mut copy = result.clone();
                        copy.tool_call_id = renamed;
                        Message::ToolResult(copy)
                    }
                    _ => message.clone(),
                }
            }
            Message::Assistant(assistant) => {
                let is_same_model = assistant.provider == model.provider
                    && assistant.api == model.api
                    && assistant.model == model.id;
                let mut content: Vec<AssistantContent> = Vec::new();
                for block in &assistant.content {
                    match block {
                        AssistantContent::Thinking(thinking) => {
                            // Thinking from another model is dropped, always: a signature is only valid
                            // for the model that produced it, and readable reasoning replayed to a new
                            // model becomes part of its visible reply.
                            if !is_same_model {
                                continue;
                            }
                            // Within the same model, a signed or redacted block is replay data and
                            // survives even with empty text; a blank unsigned one is noise.
                            let replayable = thinking.redacted == Some(true)
                                || thinking.thinking_signature.is_some();
                            if replayable || !crate::js::trim(&thinking.thinking).is_empty() {
                                content.push(block.clone());
                            }
                        }
                        AssistantContent::Text(text) => {
                            if is_same_model {
                                content.push(block.clone());
                            } else {
                                // A text block keeps its text but loses the old model's signature.
                                content.push(AssistantContent::Text(TextContent::new(
                                    text.text.clone(),
                                )));
                            }
                        }
                        AssistantContent::ToolCall(call) => {
                            let mut normalized = call.clone();
                            if !is_same_model && call.thought_signature.is_some() {
                                normalized.thought_signature = None;
                            }
                            if !is_same_model
                                && let Some(rewrite) = normalize_tool_call_id.as_deref_mut()
                            {
                                let renamed = rewrite(&call.id, model, assistant);
                                if renamed != call.id {
                                    tool_call_id_map.push((call.id.clone(), renamed.clone()));
                                    normalized.id = renamed;
                                }
                            }
                            content.push(AssistantContent::ToolCall(normalized));
                        }
                    }
                }
                let mut copy = assistant.clone();
                copy.content = content;
                Message::Assistant(copy)
            }
        });
    }

    drop_orphaned_tool_calls(transformed, clock)
}

/// The second pass: insert a synthetic result for every call a later message did not answer.
fn drop_orphaned_tool_calls(transformed: Vec<Message>, clock: crate::clock::Clock) -> Vec<Message> {
    let clock = &clock;
    let mut result: Vec<Message> = Vec::new();
    let mut pending: Vec<ToolCall> = Vec::new();
    let mut answered: Vec<String> = Vec::new();
    // A system message between a call and its results is held back until the results are out, so it
    // cannot cause a duplicate result for a call answered later.
    let mut held_system: Vec<Message> = Vec::new();

    fn close(
        result: &mut Vec<Message>,
        pending: &mut Vec<ToolCall>,
        answered: &mut Vec<String>,
        held_system: &mut Vec<Message>,
        clock: &crate::clock::Clock,
    ) {
        if !pending.is_empty() {
            for call in pending.iter() {
                if !answered.contains(&call.id) {
                    result.push(Message::ToolResult(ToolResultMessage {
                        role: ToolResultRole::ToolResult,
                        tool_call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        content: vec![UserContentBlock::Text(TextContent::new(
                            "No result provided",
                        ))],
                        details: None,
                        usage: None,
                        nested_calls: None,
                        is_error: true,
                        timestamp: clock.now(),
                        duration_ms: None,
                        extra: Extra::new(),
                    }));
                }
            }
            pending.clear();
            answered.clear();
        }
        result.append(held_system);
    }

    for message in transformed {
        match &message {
            Message::Assistant(assistant) => {
                close(
                    &mut result,
                    &mut pending,
                    &mut answered,
                    &mut held_system,
                    clock,
                );
                // An errored or cancelled turn is not replayed: it may hold partial content, and the
                // model should retry from the last valid state.
                if matches!(
                    assistant.stop_reason,
                    dpi_ai_core::StopReason::Error | dpi_ai_core::StopReason::Aborted
                ) {
                    continue;
                }
                let calls: Vec<ToolCall> = assistant
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        AssistantContent::ToolCall(call) => Some(call.clone()),
                        _ => None,
                    })
                    .collect();
                if !calls.is_empty() {
                    pending = calls;
                    answered.clear();
                }
                result.push(message);
            }
            Message::ToolResult(tool_result) => {
                answered.push(tool_result.tool_call_id.clone());
                result.push(message);
            }
            Message::System(_) => {
                if pending.is_empty() {
                    result.push(message);
                } else {
                    held_system.push(message);
                }
            }
            Message::User(_) => {
                close(
                    &mut result,
                    &mut pending,
                    &mut answered,
                    &mut held_system,
                    clock,
                );
                result.push(message);
            }
        }
    }
    close(
        &mut result,
        &mut pending,
        &mut answered,
        &mut held_system,
        clock,
    );
    result
}

/// The current tool set implied by a transcript, `getCurrentTools`.
#[must_use]
pub fn current_tools(messages: &[Message]) -> Vec<Tool> {
    dpi_ai_core::transcript::get_current_tools(messages)
}

/// The text of a system message, `getSystemMessageText`.
#[must_use]
pub fn system_message_text(message: &dpi_ai_core::SystemMessage) -> String {
    dpi_ai_core::text::system_message_text(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FixedClock;
    use dpi_ai_core::content::ThinkingContent;
    use dpi_ai_core::message::SystemContent;
    use dpi_ai_core::message::{ToolResultRole, UserRole};
    use dpi_ai_core::{AssistantMessage, JsNumber, StopReason, Usage, UserMessage};

    fn model() -> Model {
        serde_json::from_str(
            r#"{"id":"m","name":"M","api":"mistral-conversations","provider":"mistral",
                "baseUrl":"https://api.mistral.ai","input":["text"],
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},
                "reasoning":false,"contextWindow":1000,"maxTokens":100}"#,
        )
        .expect("model")
    }

    fn clock() -> crate::clock::Clock {
        FixedClock::new(1_700_000_000_000.0).clock()
    }

    fn user(text: &str) -> Message {
        Message::User(UserMessage {
            role: UserRole::User,
            content: UserContent::Text(text.to_string()),
            timestamp: JsNumber::from(0i64),
            extra: Extra::new(),
        })
    }

    fn assistant(content: Vec<AssistantContent>, model: &Model) -> Message {
        let mut message = AssistantMessage::pending(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            JsNumber::from(0i64),
        );
        message.content = content;
        message.stop_reason = StopReason::Stop;
        message.usage = Usage::zero();
        Message::Assistant(message)
    }

    fn call(id: &str, name: &str) -> AssistantContent {
        AssistantContent::ToolCall(ToolCall::new(id, name, dpi_ai_core::JsonObject::new()))
    }

    #[test]
    fn an_unanswered_tool_call_gets_a_synthetic_error_result() {
        let model = model();
        let messages = vec![user("go"), assistant(vec![call("c1", "read")], &model)];
        let transformed = transform_messages(&messages, &model, None, clock());
        assert_eq!(transformed.len(), 3);
        let Message::ToolResult(result) = &transformed[2] else {
            panic!("expected a synthetic result");
        };
        assert_eq!(result.tool_call_id, "c1");
        assert_eq!(result.tool_name, "read");
        assert!(result.is_error);
        assert_eq!(
            serde_json::to_string(&result.content).unwrap(),
            r#"[{"type":"text","text":"No result provided"}]"#
        );
    }

    #[test]
    fn a_system_message_between_a_call_and_its_result_moves_after_it() {
        let model = model();
        let result = ToolResultMessage {
            role: ToolResultRole::ToolResult,
            tool_call_id: "c1".to_string(),
            tool_name: "read".to_string(),
            content: vec![UserContentBlock::Text(TextContent::new("contents"))],
            details: None,
            usage: None,
            nested_calls: None,
            is_error: false,
            timestamp: JsNumber::from(0i64),
            duration_ms: None,
            extra: Extra::new(),
        };
        let messages = vec![
            user("go"),
            assistant(vec![call("c1", "read")], &model),
            Message::System(dpi_ai_core::SystemMessage {
                role: dpi_ai_core::message::SystemRole::System,
                content: SystemContent::Text("note".to_string()),
                sections: None,
                tools_added: None,
                tools_removed: None,
                timestamp: JsNumber::from(0i64),
                extra: Extra::new(),
            }),
            Message::ToolResult(result),
        ];
        let transformed = transform_messages(&messages, &model, None, clock());
        let roles: Vec<&str> = transformed.iter().map(Message::role).collect();
        assert_eq!(roles, vec!["user", "assistant", "toolResult", "system"]);
        // No synthetic result: the call was answered, just after the system message.
        assert_eq!(
            transformed
                .iter()
                .filter(|message| matches!(message, Message::ToolResult(_)))
                .count(),
            1
        );
    }

    #[test]
    fn an_errored_turn_is_dropped_with_its_content() {
        let model = model();
        let mut message = assistant(vec![call("c1", "read")], &model);
        let Message::Assistant(inner) = &mut message else {
            unreachable!()
        };
        inner.stop_reason = StopReason::Error;
        let transformed = transform_messages(&[user("go"), message], &model, None, clock());
        assert_eq!(transformed.len(), 1);
    }

    #[test]
    fn thinking_from_another_model_is_dropped_even_when_signed() {
        let model = model();
        let mut other = assistant(
            vec![
                AssistantContent::Thinking(ThinkingContent::new("plain reasoning")),
                AssistantContent::Text(TextContent::new("answer")),
            ],
            &model,
        );
        let Message::Assistant(inner) = &mut other else {
            unreachable!()
        };
        inner.model = "someone-else".to_string();
        inner
            .content
            .push(AssistantContent::Thinking(ThinkingContent {
                thinking_signature: Some("sig".to_string()),
                ..ThinkingContent::new("signed")
            }));
        let transformed = transform_messages(&[other], &model, None, clock());
        let Message::Assistant(inner) = &transformed[0] else {
            panic!("expected an assistant message");
        };
        // A signature is only valid for the model that produced it, so no thinking block survives a
        // model change; the text block does, without the old model's signature.
        let kinds: Vec<&str> = inner
            .content
            .iter()
            .map(|block| match block {
                AssistantContent::Text(_) => "text",
                AssistantContent::Thinking(_) => "thinking",
                AssistantContent::ToolCall(_) => "toolCall",
            })
            .collect();
        assert_eq!(kinds, vec!["text"]);
    }

    #[test]
    fn thinking_from_the_same_model_is_kept_unless_empty_and_unsigned() {
        let model = model();
        let message = assistant(
            vec![
                AssistantContent::Thinking(ThinkingContent::new("reasoning")),
                AssistantContent::Thinking(ThinkingContent::new("   ")),
                AssistantContent::Thinking(ThinkingContent {
                    redacted: Some(true),
                    thinking_signature: Some("opaque".to_string()),
                    ..ThinkingContent::new("")
                }),
            ],
            &model,
        );
        let transformed = transform_messages(&[message], &model, None, clock());
        let Message::Assistant(inner) = &transformed[0] else {
            panic!("expected an assistant message");
        };
        // The blank one is dropped; the redacted one survives because it is replay data.
        assert_eq!(inner.content.len(), 2);
    }

    #[test]
    fn a_renamed_call_renames_its_result() {
        let model = model();
        let result = ToolResultMessage {
            role: ToolResultRole::ToolResult,
            tool_call_id: "c1".to_string(),
            tool_name: "read".to_string(),
            content: vec![],
            details: None,
            usage: None,
            nested_calls: None,
            is_error: false,
            timestamp: JsNumber::from(0i64),
            duration_ms: None,
            extra: Extra::new(),
        };
        let mut assistant_message = assistant(vec![call("c1", "read")], &model);
        let Message::Assistant(inner) = &mut assistant_message else {
            unreachable!()
        };
        // A different model, so the id rewriter runs.
        inner.model = "other".to_string();
        let mut rewrite = |id: &str, _model: &Model, _source: &AssistantMessage| format!("x{id}");
        let messages = vec![assistant_message, Message::ToolResult(result)];
        let transformed = transform_messages(&messages, &model, Some(&mut rewrite), clock());
        let Message::Assistant(inner) = &transformed[0] else {
            panic!("expected an assistant message");
        };
        let AssistantContent::ToolCall(renamed) = &inner.content[0] else {
            panic!("expected a tool call");
        };
        assert_eq!(renamed.id, "xc1");
        let Message::ToolResult(result) = &transformed[1] else {
            panic!("expected a tool result");
        };
        assert_eq!(result.tool_call_id, "xc1");
    }

    #[test]
    fn images_become_a_placeholder_for_a_model_without_vision() {
        let model = model();
        let messages = vec![Message::User(UserMessage {
            role: UserRole::User,
            content: UserContent::Blocks(vec![
                UserContentBlock::Text(TextContent::new("look")),
                UserContentBlock::Image(dpi_ai_core::ImageContent::new("QUJD", "image/png")),
                UserContentBlock::Image(dpi_ai_core::ImageContent::new("REVG", "image/png")),
            ]),
            timestamp: JsNumber::from(0i64),
            extra: Extra::new(),
        })];
        let transformed = transform_messages(&messages, &model, None, clock());
        let Message::User(user) = &transformed[0] else {
            panic!("expected a user message");
        };
        assert_eq!(
            serde_json::to_string(&user.content).unwrap(),
            r#"[{"type":"text","text":"look"},{"type":"text","text":"(image omitted: model does not support images)"}]"#
        );
    }

    #[test]
    fn an_error_result_with_images_splits_them_out() {
        let result = ToolResultMessage {
            role: ToolResultRole::ToolResult,
            tool_call_id: "c9".to_string(),
            tool_name: "shot".to_string(),
            content: vec![
                UserContentBlock::Text(TextContent::new("failed")),
                UserContentBlock::Image(dpi_ai_core::ImageContent::new("QUJD", "image/png")),
            ],
            details: None,
            usage: None,
            nested_calls: None,
            is_error: true,
            timestamp: JsNumber::from(0i64),
            duration_ms: None,
            extra: Extra::new(),
        };
        let split = split_error_tool_result_images(&result).expect("a split");
        assert_eq!(
            split.caption,
            "Images from the error result of tool call c9 (shot):"
        );
        assert_eq!(split.images.len(), 1);
        assert_eq!(split.content.len(), 2);
        assert_eq!(
            split.content[1].text,
            "(image attached after the tool results)"
        );
    }
}
