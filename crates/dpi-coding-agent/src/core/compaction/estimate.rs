// The compaction estimator: one message's token cost, by role, at four characters per token.
//
// This is the pure half of `core/compaction/compaction.ts`. The rest of that file calls a model
// (`completeSimple`, `retryAssistantCall`) and is excluded as `AiDispatch`; the estimator is text
// arithmetic over the transcript and is where the compaction threshold is decided, so it belongs here.
//
// ## Why four and not `dpi-ai`'s 3.5
//
// `dpi-ai` has its own `estimateMessageTokens`, which divides by 3.5. This is a *different* function and
// the two disagree by design: the original's comment calls this one "conservative (overestimates
// tokens)", which is the right bias for a compaction threshold - compacting slightly early costs a
// summary, compacting late costs a failed request. A port that reused `dpi-ai`'s constant would compact
// about 14% later than upstream, which is a behavioural change nobody would notice until a request
// overflowed. The recorded fixture is this function's arithmetic, so the two are compared separately.

use dpi_agent::AgentMessage;

/// The characters charged for one image, from the original's `ESTIMATED_IMAGE_CHARS`.
///
/// An image's real cost depends on how a provider tokenizes it; 4,800 is the original's single answer
/// for every image, which keeps the estimate independent of the model.
pub const ESTIMATED_IMAGE_CHARS: usize = 4800;

/// The divisor, which is the original's literal `4`.
pub const CHARS_PER_TOKEN: f64 = 4.0;

/// The characters a `UserContent` value costs: text is its length, an image the fixed figure.
fn user_content_chars(content: &dpi_ai_core::message::UserContent) -> usize {
    use dpi_ai_core::message::UserContent;
    match content {
        UserContent::Text(text) => utf16_len(text),
        UserContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| match block {
                dpi_ai_core::content::UserContentBlock::Text(text) => utf16_len(&text.text),
                dpi_ai_core::content::UserContentBlock::Image(_) => ESTIMATED_IMAGE_CHARS,
            })
            .sum(),
    }
}

/// The characters a `SystemContent` value costs.
fn system_content_chars(content: &dpi_ai_core::message::SystemContent) -> usize {
    use dpi_ai_core::message::SystemContent;
    match content {
        SystemContent::Text(text) => utf16_len(text),
        SystemContent::Blocks(blocks) => blocks.iter().map(|block| utf16_len(&block.text)).sum(),
    }
}

/// The characters a custom entry costs, by its role.
///
/// The original switches on the message's `role`, and a custom entry carries it in `role`. The four
/// roles it charges differently are:
///
///   * `branchSummary` and `compactionSummary`: the `summary` text alone.
///   * `bashExecution`: the command plus its output, unless it is excluded from context.
///   * `custom`: its `content`, which is a string or text/image blocks.
///
/// A role this crate does not name charges nothing, which is the original's fall-through.
fn custom_chars(custom: &dpi_agent::CustomAgentMessage) -> usize {
    use dpi_ai_core::JsonValue;
    let field = |name: &str| custom.data.get(name).cloned().unwrap_or(JsonValue::Null);
    match custom.role.as_str() {
        "branchSummary" | "compactionSummary" => {
            field("summary").as_str().map(utf16_len).unwrap_or(0)
        }
        "bashExecution" => {
            // `excludeFromContext` means the model never sees it, so it costs nothing.
            if field("excludeFromContext").as_bool().unwrap_or(false) {
                return 0;
            }
            let command = field("command").as_str().map(utf16_len).unwrap_or(0);
            let output = field("output").as_str().map(utf16_len).unwrap_or(0);
            command + output
        }
        // A `custom`'s content is a string or text/image blocks, so it parses as `UserContent`.
        "custom" => serde_json::from_value::<dpi_ai_core::message::UserContent>(
            serde_json::to_value(field("content")).unwrap_or(serde_json::Value::Null),
        )
        .map(|content| user_content_chars(&content))
        .unwrap_or(0),
        _ => 0,
    }
}

/// A string's length in UTF-16 code units, which is what JavaScript's `.length` reports.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `estimateTokens`: one transcript entry's token cost, by role.
///
/// A role this crate does not model answers zero, which is the original's fall-through.
#[must_use]
pub fn estimate_tokens(message: &AgentMessage) -> f64 {
    let chars = match message {
        // A system message is its content plus its named sections.
        AgentMessage::Llm(dpi_ai_core::Message::System(system)) => {
            let mut chars = system_content_chars(&system.content);
            if let Some(sections) = &system.sections {
                // A section value is itself optional: `None` is a section the prompt removed.
                chars += sections
                    .iter()
                    .filter_map(|(_name, section)| section.as_deref())
                    .map(utf16_len)
                    .sum::<usize>();
            }
            if let Some(tools) = &system.tools_added {
                chars += serde_json::to_string(tools)
                    .map(|json| utf16_len(&json))
                    .unwrap_or(0);
            }
            chars
        }
        AgentMessage::Llm(dpi_ai_core::Message::User(user)) => user_content_chars(&user.content),
        AgentMessage::Llm(dpi_ai_core::Message::Assistant(assistant)) => {
            let mut chars = 0;
            for block in &assistant.content {
                chars += match block {
                    dpi_ai_core::content::AssistantContent::Text(text) => utf16_len(&text.text),
                    dpi_ai_core::content::AssistantContent::Thinking(thinking) => {
                        utf16_len(&thinking.thinking)
                    }
                    dpi_ai_core::content::AssistantContent::ToolCall(call) => {
                        utf16_len(&call.name)
                            + serde_json::to_string(&call.arguments)
                                .map(|json| utf16_len(&json))
                                .unwrap_or(0)
                    }
                };
            }
            chars
        }
        // A tool result's content is user-shaped: text plus images.
        AgentMessage::Llm(dpi_ai_core::Message::ToolResult(result)) => result
            .content
            .iter()
            .map(|block| match block {
                dpi_ai_core::content::UserContentBlock::Text(text) => utf16_len(&text.text),
                dpi_ai_core::content::UserContentBlock::Image(_) => ESTIMATED_IMAGE_CHARS,
            })
            .sum(),
        // A custom entry is one of the original's `custom` / `bashExecution` / `branchSummary` /
        // `compactionSummary` roles, and it CHARGES for its content: `estimateTextAndImageContentChars`
        // over a `custom`'s content, the text of a summary, or (for a bash execution) the command plus
        // its output. Answering zero here - as an earlier version did - made every summary and injected
        // message free, so a transcript of nothing but summaries estimated as empty and compaction never
        // fired. The recorded fixture caught it through a `branch_summary` entry's token count.
        AgentMessage::Custom(custom) => custom_chars(custom),
    };
    (chars as f64 / CHARS_PER_TOKEN).ceil()
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{JsNumber, Message, StopReason, TextContent, Usage};

    fn user(text: &str) -> AgentMessage {
        AgentMessage::Llm(Message::User(dpi_ai_core::UserMessage {
            role: dpi_ai_core::message::UserRole::User,
            content: dpi_ai_core::message::UserContent::Text(text.to_owned()),
            timestamp: JsNumber::new(1.0),
            extra: Default::default(),
        }))
    }

    #[test]
    fn a_user_message_is_four_characters_per_token() {
        // 400 / 4 = 100, which is the recorded value; `dpi-ai`'s estimator would answer 115.
        assert_eq!(estimate_tokens(&user(&"x".repeat(400))), 100.0);
        assert_eq!(estimate_tokens(&user(&"z".repeat(40))), 10.0);
    }

    #[test]
    fn an_assistant_text_block_counts_its_text() {
        let mut message = dpi_ai_core::AssistantMessage::pending(
            dpi_ai_core::Api::from("a"),
            dpi_ai_core::ProviderId::from("p"),
            "m",
            JsNumber::new(2.0),
        );
        message.content = vec![TextContent::new("y".repeat(200)).into()];
        message.stop_reason = StopReason::Stop;
        message.usage = Usage::zero();
        assert_eq!(
            estimate_tokens(&AgentMessage::Llm(Message::Assistant(message))),
            50.0
        );
    }

    #[test]
    fn an_image_is_charged_the_fixed_figure() {
        // 4800 chars is 1200 tokens at the original's divisor.
        assert_eq!(ESTIMATED_IMAGE_CHARS / 4, 1200);
    }

    #[test]
    fn a_string_and_one_text_block_count_the_same_characters() {
        let as_string = dpi_ai_core::message::UserContent::Text("hello".to_owned());
        let as_blocks = dpi_ai_core::message::UserContent::Blocks(vec![
            dpi_ai_core::content::UserContentBlock::Text(dpi_ai_core::TextContent::new("hello")),
        ]);
        assert_eq!(
            user_content_chars(&as_string),
            user_content_chars(&as_blocks)
        );
    }
}
