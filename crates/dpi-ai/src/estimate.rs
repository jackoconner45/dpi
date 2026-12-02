// `utils/estimate.ts`: how many context tokens a transcript plausibly costs.
//
// This is the estimate `clampMaxTokensToContext` uses to leave room for an answer, so an error here
// truncates replies. Every rule below is measured from the original rather than derived:
//
//     estimateTextTokens("")            -> 0
//     estimateTextTokens("a")           -> 1
//     estimateTextTokens("abc")         -> 1
//     estimateTextTokens("abcd")        -> 2      <- `ceil(len / 3.5)`, not integer division
//     estimateTextTokens(70 chars)      -> 20
//     one image block                   -> 1372     <- 4800 chars / 3.5, image data ignored
//     image + "abcd"                    -> 1373
//     calculateContextTokens(total=99, in=1, out=2) -> 99   <- `totalTokens` wins when non-zero
//     calculateContextTokens(in=10,out=20,read=30,write=40) -> 100
//     system, text only                 -> 2
//     system + one added tool           -> 4      <- the tool's JSON is charged to the system text
//     assistant tool call {name:"grep"} -> 4      <- name length + JSON(arguments) length
//     assistant text / thinking         -> 2
//
// Usage selection, also measured:
//
//     one assistant with usage 110      -> {tokens:110, usageTokens:110, trailing:0, index:0}
//     + a 350-char user message         -> {tokens:210, trailing:100}
//     stopReason aborted or error       -> {tokens:0, index:None}   <- never provides usage
//     a usage block superseded by a newer prefix message -> skipped, so the older block is used
//
// The last row is the subtle one: `latestPrefixTimestamp` is a running maximum over every message
// *before* the current one, so an assistant response that predates a later message cannot describe
// the current prefix. It is skipped rather than merely not preferred, which is why the walk keeps
// looking and lands on an earlier block.
//
// `safeJsonStringify` returns `"[unserializable]"` for a value with a cycle. A `JsonValue` here
// cannot cycle, so the fallback is unreachable; it is not modelled rather than faked.

use dpi_ai_core::Usage;
use dpi_ai_core::content::AssistantContent;
use dpi_ai_core::message::{Message, UserContent};
use dpi_ai_core::text::system_message_text;

/// `CHARS_PER_TOKEN`. A literal 3.5, so every estimate is ceiled from a fractional division.
pub const CHARS_PER_TOKEN: f64 = 3.5;

/// `ESTIMATED_IMAGE_CHARS`: an image is charged a flat size, whatever its data.
pub const ESTIMATED_IMAGE_CHARS: usize = 4800;

/// `ContextUsageEstimate`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextUsageEstimate {
    /// Estimated total context tokens.
    pub tokens: f64,
    /// Tokens reported by the most recent applicable assistant usage block.
    pub usage_tokens: f64,
    /// Estimated tokens after that block.
    pub trailing_tokens: f64,
    /// Index of the message that provided usage, or `None`.
    pub last_usage_index: Option<usize>,
}

/// `calculateContextTokens`: `totalTokens` when non-zero, else the four components summed.
#[must_use]
pub fn calculate_context_tokens(usage: &Usage) -> f64 {
    let total = usage.total_tokens.get();
    if total != 0.0 {
        return total;
    }
    usage.input.get() + usage.output.get() + usage.cache_read.get() + usage.cache_write.get()
}

/// `estimateTextTokens`: `ceil(len / 3.5)`.
#[must_use]
pub fn estimate_text_tokens(text: &str) -> f64 {
    // `str::len` is bytes; the original counts UTF-16 code units. They agree for ASCII and differ for
    // anything outside it, so the count is taken in code units to match.
    let length = text.encode_utf16().count();
    (length as f64 / CHARS_PER_TOKEN).ceil()
}

/// The character cost of `string | (TextContent | ImageContent)[]`.
#[must_use]
pub fn estimate_content_chars(content: &UserContent) -> usize {
    match content {
        UserContent::Text(text) => text.encode_utf16().count(),
        UserContent::Blocks(blocks) => estimate_block_chars(blocks),
    }
}

/// The character cost of a block list, shared by user content and tool results.
fn estimate_block_chars(blocks: &[dpi_ai_core::content::UserContentBlock]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            dpi_ai_core::content::UserContentBlock::Text(text) => text.text.encode_utf16().count(),
            dpi_ai_core::content::UserContentBlock::Image(_) => ESTIMATED_IMAGE_CHARS,
        })
        .sum()
}

/// `estimateTextAndImageContentTokens`.
#[must_use]
pub fn estimate_content_tokens(content: &UserContent) -> f64 {
    (estimate_content_chars(content) as f64 / CHARS_PER_TOKEN).ceil()
}

/// `estimateMessageTokens`: one message's cost, by role.
#[must_use]
pub fn estimate_message_tokens(message: &Message) -> f64 {
    match message {
        Message::System(system) => {
            // The system text plus its tool changes, each charged as JSON.
            estimate_text_tokens(&system_message_text(system))
                + tools_tokens(system.tools_added.as_deref())
                + tools_tokens_references(system.tools_removed.as_deref())
        }
        Message::User(user) => estimate_content_tokens(&user.content),
        Message::ToolResult(result) => {
            (estimate_block_chars(&result.content) as f64 / CHARS_PER_TOKEN).ceil()
        }
        Message::Assistant(assistant) => {
            let mut chars = 0usize;
            for block in &assistant.content {
                chars += match block {
                    AssistantContent::Text(text) => text.text.encode_utf16().count(),
                    AssistantContent::Thinking(thinking) => {
                        thinking.thinking.encode_utf16().count()
                    }
                    // Anything else is a tool call: its name plus its arguments as JSON.
                    AssistantContent::ToolCall(call) => {
                        call.name.encode_utf16().count() + json_length(&call.arguments)
                    }
                };
            }
            (chars as f64 / CHARS_PER_TOKEN).ceil()
        }
    }
}

/// `estimateContextTokens`: the last applicable usage plus whatever follows it, or a full estimate.
#[must_use]
pub fn estimate_context_tokens(messages: &[Message]) -> ContextUsageEstimate {
    if let Some((usage, index)) = last_assistant_usage(messages) {
        let usage_tokens = calculate_context_tokens(usage);
        let trailing_tokens: f64 = messages[index + 1..]
            .iter()
            .map(estimate_message_tokens)
            .sum();
        return ContextUsageEstimate {
            tokens: usage_tokens + trailing_tokens,
            usage_tokens,
            trailing_tokens,
            last_usage_index: Some(index),
        };
    }

    let tokens: f64 = messages.iter().map(estimate_message_tokens).sum();
    ContextUsageEstimate {
        tokens,
        usage_tokens: 0.0,
        trailing_tokens: tokens,
        last_usage_index: None,
    }
}

/// `getLastAssistantUsageInfo`: the newest applicable usage block, if any.
///
/// Walks forward keeping a running maximum of every timestamp seen so far, including the current
/// message's. An assistant response whose timestamp predates that maximum cannot describe the current
/// prefix, so it is skipped - which is what lets an *earlier* block still win.
fn last_assistant_usage(messages: &[Message]) -> Option<(&Usage, usize)> {
    let mut latest_prefix_timestamp = f64::NEG_INFINITY;
    let mut found: Option<(&Usage, usize)> = None;

    for (index, message) in messages.iter().enumerate() {
        if let Message::Assistant(assistant) = message {
            let applies = assistant.timestamp.get() >= latest_prefix_timestamp;
            let terminal = assistant.stop_reason;
            let usable = !matches!(
                terminal,
                dpi_ai_core::StopReason::Aborted | dpi_ai_core::StopReason::Error
            );
            if applies && usable && calculate_context_tokens(&assistant.usage) > 0.0 {
                found = Some((&assistant.usage, index));
            }
        }
        latest_prefix_timestamp = latest_prefix_timestamp.max(message.timestamp().get());
    }

    found
}

/// `estimateToolsTokens` for added tool definitions.
fn tools_tokens(tools: Option<&[dpi_ai_core::Tool]>) -> f64 {
    match tools {
        Some(tools) if !tools.is_empty() => match serde_json::to_string(tools) {
            Ok(text) => estimate_text_tokens(&text),
            // The original's `safeJsonStringify` fallback; a `Tool` cannot cycle.
            Err(_) => estimate_text_tokens("[unserializable]"),
        },
        _ => 0.0,
    }
}

/// `estimateToolsTokens` for removed tool references.
fn tools_tokens_references(tools: Option<&[dpi_ai_core::ToolReference]>) -> f64 {
    match tools {
        Some(tools) if !tools.is_empty() => match serde_json::to_string(tools) {
            Ok(text) => estimate_text_tokens(&text),
            Err(_) => estimate_text_tokens("[unserializable]"),
        },
        _ => 0.0,
    }
}

/// `safeJsonStringify(value).length`, in UTF-16 code units.
fn json_length(value: &dpi_ai_core::JsonObject) -> usize {
    serde_json::to_string(value)
        .map(|text| text.encode_utf16().count())
        .unwrap_or_else(|_| "[unserializable]".encode_utf16().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: f64, output: f64, cache_read: f64, cache_write: f64, total: f64) -> Usage {
        Usage {
            input: dpi_ai_core::JsNumber::new(input),
            output: dpi_ai_core::JsNumber::new(output),
            cache_read: dpi_ai_core::JsNumber::new(cache_read),
            cache_write: dpi_ai_core::JsNumber::new(cache_write),
            cache_write1h: None,
            reasoning: None,
            total_tokens: dpi_ai_core::JsNumber::new(total),
            cost: dpi_ai_core::UsageCost::default(),
            extra: dpi_ai_core::Extra::new(),
        }
    }

    /// Every measured row of `estimateTextTokens`.
    #[test]
    fn text_tokens_are_ceiled_from_3_5_chars() {
        let table: &[(&str, f64)] = &[
            ("", 0.0),
            ("a", 1.0),
            ("abc", 1.0),
            ("abcd", 2.0),
            ("abcdefg", 2.0),
            (&"a".repeat(35), 10.0),
            (&"a".repeat(70), 20.0),
        ];
        for (text, expected) in table {
            assert_eq!(estimate_text_tokens(text), *expected, "len {}", text.len());
        }
    }

    /// Measured: one image is 1372 tokens (4800 chars), and its data contributes nothing.
    #[test]
    fn an_image_is_a_flat_cost() {
        let image: UserContent =
            serde_json::from_str(r#"[{"type":"image","data":"x","mimeType":"image/png"}]"#)
                .expect("content parses");
        assert_eq!(estimate_content_tokens(&image), 1372.0);

        let both: UserContent = serde_json::from_str(
            r#"[{"type":"image","data":"x","mimeType":"image/png"},{"type":"text","text":"abcd"}]"#,
        )
        .expect("content parses");
        assert_eq!(estimate_content_tokens(&both), 1373.0);

        let text: UserContent = serde_json::from_str(r#""abcd""#).expect("content parses");
        assert_eq!(estimate_content_tokens(&text), 2.0);
    }

    /// Measured: `totalTokens` wins when non-zero, else the components are summed.
    #[test]
    fn context_tokens_prefer_the_total() {
        assert_eq!(
            calculate_context_tokens(&usage(1.0, 2.0, 0.0, 0.0, 99.0)),
            99.0,
            "totalTokens wins"
        );
        assert_eq!(
            calculate_context_tokens(&usage(10.0, 20.0, 30.0, 40.0, 0.0)),
            100.0,
            "components are summed when the total is zero"
        );
        assert_eq!(
            calculate_context_tokens(&usage(0.0, 0.0, 0.0, 0.0, 0.0)),
            0.0
        );
    }

    fn assistant(content: &str, timestamp: f64, stop: &str, usage: Usage) -> Message {
        // Built field by field rather than from JSON: `Usage` requires a `cost` record, and a
        // hand-written JSON literal would have to restate it at every call site.
        let parsed_content: Vec<AssistantContent> =
            serde_json::from_str(content).expect("content parses");
        let stop_reason = match stop {
            "aborted" => dpi_ai_core::StopReason::Aborted,
            "error" => dpi_ai_core::StopReason::Error,
            _ => dpi_ai_core::StopReason::Stop,
        };
        Message::Assistant(dpi_ai_core::message::AssistantMessage {
            role: dpi_ai_core::message::AssistantRole::Assistant,
            content: parsed_content,
            api: dpi_ai_core::ids::Api::from("openai-completions"),
            provider: dpi_ai_core::ids::ProviderId::from("p"),
            model: "m".to_string(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            diagnostics: None,
            usage,
            stop_reason,
            deferred: None,
            error_message: None,
            raw_stop_reason: None,
            end_turn: None,
            duration_ms: None,
            timestamp: dpi_ai_core::JsNumber::new(timestamp),
            extra: dpi_ai_core::Extra::new(),
        })
    }

    fn user(text: &str, timestamp: f64) -> Message {
        let json = format!(r#"{{"role":"user","content":"{text}","timestamp":{timestamp}}}"#);
        serde_json::from_str(&json).expect("user message parses")
    }

    #[test]
    fn message_shapes_match_the_measured_costs() {
        let system: Message =
            serde_json::from_str(r#"{"role":"system","content":"abcd","timestamp":1}"#)
                .expect("system parses");
        assert_eq!(estimate_message_tokens(&system), 2.0);

        // Measured both ways: a bare `{name:"x"}` tool (14 chars of JSON) costs 4, and the full
        // shape the Rust `Tool` requires (47 chars) costs 14. The second is the one this crate can
        // actually build, so it is the load-bearing number; the first pins the rule.
        let bare_tool: Message = serde_json::from_str(
            r#"{"role":"system","content":"","timestamp":1,"toolsAdded":[{"name":"x","description":"","parameters":{}}]}"#,
        )
        .expect("system parses");
        assert_eq!(
            estimate_message_tokens(&bare_tool),
            14.0,
            "47 chars of tool JSON are charged to the system message"
        );

        // No tools, and an empty list, both cost nothing on top of the text.
        let no_tools: Message =
            serde_json::from_str(r#"{"role":"system","content":"","timestamp":1}"#)
                .expect("system parses");
        assert_eq!(estimate_message_tokens(&no_tools), 0.0);
        let empty_tools: Message =
            serde_json::from_str(r#"{"role":"system","content":"","timestamp":1,"toolsAdded":[]}"#)
                .expect("system parses");
        assert_eq!(
            estimate_message_tokens(&empty_tools),
            0.0,
            "an empty list costs nothing"
        );

        assert_eq!(estimate_message_tokens(&user("abcd", 1.0)), 2.0);

        let text = assistant(
            r#"[{"type":"text","text":"abcd"}]"#,
            1.0,
            "stop",
            usage(0.0, 0.0, 0.0, 0.0, 0.0),
        );
        assert_eq!(estimate_message_tokens(&text), 2.0);

        let thinking = assistant(
            r#"[{"type":"thinking","thinking":"abcd"}]"#,
            1.0,
            "stop",
            usage(0.0, 0.0, 0.0, 0.0, 0.0),
        );
        assert_eq!(estimate_message_tokens(&thinking), 2.0);

        let call = assistant(
            r#"[{"type":"toolCall","id":"c1","name":"grep","arguments":{"q":1}}]"#,
            1.0,
            "stop",
            usage(0.0, 0.0, 0.0, 0.0, 0.0),
        );
        assert_eq!(
            estimate_message_tokens(&call),
            4.0,
            "name + JSON(arguments)"
        );
    }

    /// Measured: one assistant with 110 usage tokens reports 110 and no trailing cost.
    #[test]
    fn a_single_usage_block_is_the_estimate() {
        let messages = [assistant(
            "[]",
            1.0,
            "stop",
            usage(100.0, 10.0, 0.0, 0.0, 0.0),
        )];
        assert_eq!(
            estimate_context_tokens(&messages),
            ContextUsageEstimate {
                tokens: 110.0,
                usage_tokens: 110.0,
                trailing_tokens: 0.0,
                last_usage_index: Some(0),
            }
        );
    }

    /// Measured: 350 chars of trailing user text add 100 tokens on top of the usage block.
    #[test]
    fn trailing_messages_add_to_the_usage_block() {
        let messages = [
            assistant("[]", 1.0, "stop", usage(100.0, 10.0, 0.0, 0.0, 0.0)),
            user(&"a".repeat(350), 2.0),
        ];
        let estimate = estimate_context_tokens(&messages);
        assert_eq!(estimate.tokens, 210.0);
        assert_eq!(estimate.usage_tokens, 110.0);
        assert_eq!(estimate.trailing_tokens, 100.0);
        assert_eq!(estimate.last_usage_index, Some(0));
    }

    /// Measured: an aborted or errored response never provides usage.
    #[test]
    fn an_incomplete_response_provides_no_usage() {
        for stop in ["aborted", "error"] {
            let messages = [assistant(
                "[]",
                1.0,
                stop,
                usage(100.0, 10.0, 0.0, 0.0, 0.0),
            )];
            let estimate = estimate_context_tokens(&messages);
            assert_eq!(
                estimate.last_usage_index, None,
                "{stop} must not provide usage"
            );
            assert_eq!(
                estimate.tokens, 0.0,
                "{stop} falls back to the full estimate"
            );
        }
    }

    /// Measured: a usage block superseded by a newer prefix message is skipped, so an earlier block
    /// can still win.
    ///
    /// The sequence that distinguishes a **running maximum** from "the last timestamp seen" needs a
    /// timestamp that *decreases* (a message inserted out of order, the compaction-summary case).
    /// Measured on the original, `asst(10), user(1), asst(5)` gives index 0 / 100 tokens: the third
    /// message is compared against the maximum of 10, not against 1, so it is skipped. Under "last
    /// seen" it would be accepted and report index 2 / 50. My first two attempts at this test used
    /// increasing timestamps, where both rules agree and the test proved nothing.
    #[test]
    fn a_superseded_usage_block_is_skipped() {
        let messages = [
            assistant("[]", 10.0, "stop", usage(100.0, 0.0, 0.0, 0.0, 0.0)),
            user("", 1.0),
            assistant("[]", 5.0, "stop", usage(50.0, 0.0, 0.0, 0.0, 0.0)),
        ];
        let estimate = estimate_context_tokens(&messages);
        assert_eq!(
            estimate.last_usage_index,
            Some(0),
            "the out-of-order response is skipped against the running maximum"
        );
        assert_eq!(estimate.usage_tokens, 100.0, "the first block wins");
    }

    /// A zero-usage block is not a candidate at all.
    #[test]
    fn a_zero_usage_block_is_ignored() {
        let messages = [assistant("[]", 1.0, "stop", usage(0.0, 0.0, 0.0, 0.0, 0.0))];
        assert_eq!(estimate_context_tokens(&messages).last_usage_index, None);
    }
}
