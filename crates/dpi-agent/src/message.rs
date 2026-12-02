// The agent's transcript entry, which is *not* the LLM's message type.
//
// `AgentMessage = Message | CustomAgentMessages[keyof CustomAgentMessages]`. The original keeps the
// two apart for a reason: an app may put its own entries in the transcript (a notification, an
// artifact, a status line) and filter or rewrite them in `convertToLlm` before a request is made.
// The loop only ever reads `role` off an agent message; only the LLM boundary turns one into a
// [`Message`].
//
// TypeScript does the extension with declaration merging, so `AgentMessage` is a union the app can
// grow without touching this package. Rust has no such mechanism, and a trait object would make the
// transcript unclonable and unorderable for no gain. So the union is closed: an LLM message, or a
// custom entry carried as its `role` plus an arbitrary JSON payload. That is exactly what
// `convertToLlm` receives for a custom entry in the original - an object whose only known member is
// `role` - so a caller's conversion sees the same data. The difference is that a custom entry can
// no longer *masquerade* as a `Message` through a cast: [`default_convert_to_llm`] drops it unless
// the caller converts it explicitly, which is the one behavioural deviation and is noted there.

use serde::{Deserialize, Serialize};

use dpi_ai_core::message::Message;
use dpi_ai_core::{JsNumber, JsonValue};

/// One entry of an agent transcript.
///
/// The `Llm` variant carries a whole `Message`, which is much larger than a custom entry's role and
/// payload. Boxing it would allocate on the path every real message takes (the loop clones messages
/// into events and the transcript) to save space in the rare custom case, so the size is the design.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub enum AgentMessage {
    /// A message the LLM understands, passed through to the request unchanged.
    Llm(Message),
    /// An app-defined entry: a `role` the loop can read, and whatever else the app needs.
    Custom(CustomAgentMessage),
}

impl AgentMessage {
    /// An assistant response.
    #[must_use]
    pub fn assistant(message: dpi_ai_core::AssistantMessage) -> Self {
        Self::Llm(Message::Assistant(message))
    }

    /// A tool result.
    #[must_use]
    pub fn tool_result(message: dpi_ai_core::ToolResultMessage) -> Self {
        Self::Llm(Message::ToolResult(message))
    }

    /// A system message.
    #[must_use]
    pub fn system(message: dpi_ai_core::SystemMessage) -> Self {
        Self::Llm(Message::System(message))
    }

    /// A user message with plain text, the shape `prompt("...")` builds.
    #[must_use]
    pub fn user_text(text: impl Into<String>, timestamp: JsNumber) -> Self {
        Message::User(dpi_ai_core::UserMessage {
            role: dpi_ai_core::message::UserRole::User,
            // `prompt(string)` sends `[{ type: "text", text }]`, not a bare string.
            content: dpi_ai_core::message::UserContent::Blocks(vec![
                dpi_ai_core::TextContent::new(text).into(),
            ]),
            timestamp,
            extra: dpi_ai_core::Extra::new(),
        })
        .into()
    }

    /// A user message from text and images, the shape `prompt(text, images)` builds.
    #[must_use]
    pub fn user_with_images(
        text: impl Into<String>,
        images: &[dpi_ai_core::ImageContent],
        timestamp: JsNumber,
    ) -> Self {
        let mut blocks: Vec<dpi_ai_core::content::UserContentBlock> =
            vec![dpi_ai_core::TextContent::new(text).into()];
        blocks.extend(images.iter().cloned().map(Into::into));
        Message::User(dpi_ai_core::UserMessage {
            role: dpi_ai_core::message::UserRole::User,
            content: dpi_ai_core::message::UserContent::Blocks(blocks),
            timestamp,
            extra: dpi_ai_core::Extra::new(),
        })
        .into()
    }

    /// The `role` string the loop reads off an entry.
    #[must_use]
    pub fn role(&self) -> &str {
        match self {
            Self::Llm(message) => message.role(),
            Self::Custom(message) => &message.role,
        }
    }

    /// The message, when this entry is one the LLM understands.
    #[must_use]
    pub fn as_message(&self) -> Option<&Message> {
        match self {
            Self::Llm(message) => Some(message),
            Self::Custom(_) => None,
        }
    }

    /// The message, when this entry is one the LLM understands.
    #[must_use]
    pub fn into_message(self) -> Option<Message> {
        match self {
            Self::Llm(message) => Some(message),
            Self::Custom(_) => None,
        }
    }

    /// The assistant message, when this entry is one.
    #[must_use]
    pub fn as_assistant(&self) -> Option<&dpi_ai_core::AssistantMessage> {
        match self.as_message() {
            Some(Message::Assistant(message)) => Some(message),
            _ => None,
        }
    }

    /// The system message, when this entry is one.
    #[must_use]
    pub fn as_system(&self) -> Option<&dpi_ai_core::SystemMessage> {
        match self.as_message() {
            Some(Message::System(message)) => Some(message),
            _ => None,
        }
    }

    /// The tool result message, when this entry is one.
    #[must_use]
    pub fn as_tool_result(&self) -> Option<&dpi_ai_core::ToolResultMessage> {
        match self.as_message() {
            Some(Message::ToolResult(message)) => Some(message),
            _ => None,
        }
    }
}

impl From<Message> for AgentMessage {
    fn from(value: Message) -> Self {
        Self::Llm(value)
    }
}

impl From<dpi_ai_core::AssistantMessage> for AgentMessage {
    fn from(value: dpi_ai_core::AssistantMessage) -> Self {
        Self::Llm(Message::Assistant(value))
    }
}

impl From<dpi_ai_core::ToolResultMessage> for AgentMessage {
    fn from(value: dpi_ai_core::ToolResultMessage) -> Self {
        Self::Llm(Message::ToolResult(value))
    }
}

impl From<dpi_ai_core::UserMessage> for AgentMessage {
    fn from(value: dpi_ai_core::UserMessage) -> Self {
        Self::Llm(Message::User(value))
    }
}

impl From<dpi_ai_core::SystemMessage> for AgentMessage {
    fn from(value: dpi_ai_core::SystemMessage) -> Self {
        Self::Llm(Message::System(value))
    }
}

/// An app-defined transcript entry: a `role`, and the rest of the entry as JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomAgentMessage {
    /// The role, which is the only member the loop reads.
    pub role: String,
    /// The entry's remaining members, preserved verbatim.
    ///
    /// The original's custom messages are arbitrary objects, so this keeps every member rather than
    /// modelling one. `convertToLlm` receives them through [`AgentMessage::as_custom`].
    #[serde(flatten)]
    pub data: JsonValue,
}

impl CustomAgentMessage {
    /// A custom entry with a role and no other members.
    #[must_use]
    pub fn new(role: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            data: JsonValue::Null,
        }
    }

    /// A custom entry with a role and a JSON payload.
    #[must_use]
    pub fn with_data(role: impl Into<String>, data: JsonValue) -> Self {
        Self {
            role: role.into(),
            data,
        }
    }
}

impl AgentMessage {
    /// The custom entry, when this is one.
    #[must_use]
    pub fn as_custom(&self) -> Option<&CustomAgentMessage> {
        match self {
            Self::Custom(message) => Some(message),
            Self::Llm(_) => None,
        }
    }
}

/// The original's default `convertToLlm`: keep the four roles the LLM understands.
///
/// The original's filter tests `message.role` on every entry, so a *custom* entry that declares one
/// of those roles is passed through by a cast - a shape the provider then receives unvalidated. Here
/// a custom entry has no `Message` form to cast to, so it is dropped. A caller that wants such an
/// entry in the request writes its own conversion, which is what the original's documentation asks
/// for anyway ("AgentMessages that cannot be converted ... should be filtered out").
#[must_use]
pub fn default_convert_to_llm(messages: &[AgentMessage]) -> Vec<Message> {
    messages
        .iter()
        .filter(|message| {
            matches!(
                message.role(),
                "system" | "user" | "assistant" | "toolResult"
            )
        })
        .filter_map(|message| message.as_message().cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_text_prompt_carries_a_block_not_a_bare_string() {
        let message = AgentMessage::user_text("hi", JsNumber::new(1.0));
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"role":"user","content":[{"type":"text","text":"hi"}],"timestamp":1}"#
        );
    }

    #[test]
    fn a_custom_entry_keeps_its_members_and_its_role() {
        let message: AgentMessage =
            serde_json::from_str(r#"{"role":"notification","text":"hi","timestamp":4}"#).unwrap();
        assert_eq!(message.role(), "notification");
        assert!(message.as_message().is_none());
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"role":"notification","text":"hi","timestamp":4}"#
        );
    }

    #[test]
    fn the_default_converter_drops_custom_entries() {
        let messages = vec![
            AgentMessage::user_text("hi", JsNumber::new(1.0)),
            AgentMessage::Custom(CustomAgentMessage::new("notification")),
        ];
        let converted = default_convert_to_llm(&messages);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].role(), "user");
    }
}
