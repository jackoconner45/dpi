// Copilot's dynamic request headers: `api/github-copilot-headers.ts`.
//
// Copilot reads two facts off a request that no other provider asks for: whether the turn was
// initiated by the user or by the agent, and whether any message carries an image. Both are derived
// from the transcript, so the three adapters Copilot serves (chat completions, Responses, Anthropic
// messages) merge the same record into their headers at their own merge point.
//
// `X-Initiator` is `user` whenever the last message is the user's - and for an empty transcript,
// where the original's `last && …` is falsy - otherwise `agent`, which covers a follow-up after an
// assistant reply or a tool result.
//
// The two helpers are separate rather than folded into the record builder because the original
// exports them separately: the Anthropic adapter and the OpenAI adapters compute the image flag
// themselves and pass it in, so a model that reports images elsewhere keeps working.

use dpi_ai_core::Message;
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::json::OrderedMap;
use dpi_ai_core::message::UserContent;

/// `X-Initiator`: who started the turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopilotInitiator {
    /// The last message is the user's, or there is none.
    User,
    /// Anything else: a follow-up after an assistant reply or a tool result.
    Agent,
}

impl CopilotInitiator {
    /// The wire value: `user` or `agent`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }
}

/// `inferCopilotInitiator`: `agent` unless the last message is the user's.
#[must_use]
pub fn infer_copilot_initiator(messages: &[Message]) -> CopilotInitiator {
    match messages.last() {
        Some(Message::User(_)) | None => CopilotInitiator::User,
        Some(_) => CopilotInitiator::Agent,
    }
}

/// `hasCopilotVisionInput`: whether any user or tool-result message carries an image.
///
/// Only the two roles that can hold content blocks are read. An assistant or system message cannot
/// carry an image, so a transcript that puts one there does not turn the header on.
#[must_use]
pub fn has_copilot_vision_input(messages: &[Message]) -> bool {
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

/// `buildCopilotDynamicHeaders`: the record Copilot expects, in the original's key order.
///
/// `has_images` is passed in rather than recomputed so a caller that already knows (or overrides)
/// the answer sends what it decided; [`has_copilot_vision_input`] is what the adapters pass.
#[must_use]
pub fn build_copilot_dynamic_headers(messages: &[Message], has_images: bool) -> OrderedMap<String> {
    let mut headers = OrderedMap::new();
    headers.insert(
        "X-Initiator",
        infer_copilot_initiator(messages).as_str().to_string(),
    );
    headers.insert("Openai-Intent", "conversation-edits".to_string());
    if has_images {
        headers.insert("Copilot-Vision-Request", "true".to_string());
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMAGE: &str = r#"{"type":"image","data":"QUJD","mimeType":"image/png"}"#;

    fn message(json: &str) -> Message {
        serde_json::from_str(json).expect("message parses")
    }

    fn user(text: &str) -> Message {
        message(&format!(
            r#"{{"role":"user","content":"{text}","timestamp":1}}"#
        ))
    }

    fn user_with_image() -> Message {
        message(&format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"look"}},{IMAGE}],
                "timestamp":1}}"#
        ))
    }

    fn assistant() -> Message {
        message(
            r#"{"role":"assistant","content":[],"api":"anthropic-messages",
                "provider":"github-copilot","model":"m","usage":{"input":0,
                "output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}},
                "stopReason":"stop","timestamp":2}"#,
        )
    }

    fn tool_result_with_image() -> Message {
        message(&format!(
            // `isError` is a required member of the original's `ToolResultMessage`, so the fixture
            // states it rather than relying on a default.
            r#"{{"role":"toolResult","toolCallId":"c","toolName":"t","isError":false,
                "content":[{IMAGE}],"timestamp":3}}"#
        ))
    }

    #[test]
    fn an_empty_transcript_is_user_initiated() {
        assert_eq!(infer_copilot_initiator(&[]), CopilotInitiator::User);
    }

    #[test]
    fn a_trailing_user_message_is_user_initiated_and_anything_else_is_agent() {
        assert_eq!(
            infer_copilot_initiator(&[user("hi")]),
            CopilotInitiator::User
        );
        assert_eq!(
            infer_copilot_initiator(&[user("hi"), assistant()]),
            CopilotInitiator::Agent
        );
        assert_eq!(
            infer_copilot_initiator(&[user("hi"), tool_result_with_image()]),
            CopilotInitiator::Agent
        );
    }

    #[test]
    fn an_image_in_a_user_message_or_a_tool_result_is_vision_input() {
        assert!(!has_copilot_vision_input(&[user("hi")]));
        assert!(has_copilot_vision_input(&[user_with_image()]));
        assert!(has_copilot_vision_input(&[tool_result_with_image()]));
        assert!(!has_copilot_vision_input(&[assistant()]));
    }

    #[test]
    fn the_record_names_the_initiator_and_intent_and_adds_vision_only_when_asked() {
        let plain = build_copilot_dynamic_headers(&[user("hi")], false);
        assert_eq!(
            plain.iter().collect::<Vec<(&str, &String)>>(),
            vec![
                ("X-Initiator", &"user".to_string()),
                ("Openai-Intent", &"conversation-edits".to_string()),
            ]
        );
        let vision = build_copilot_dynamic_headers(&[user_with_image()], true);
        assert_eq!(vision.keys().last(), Some("Copilot-Vision-Request"));
        assert_eq!(
            vision.get("Copilot-Vision-Request").map(String::as_str),
            Some("true")
        );
    }
}
