// Request context: what a provider is asked to respond to.
//
// `Context` is the public input: `systemPrompt` and `tools` are shorthand for a leading system
// message. `TranscriptContext` is the normalised form the provider code receives, where the prompt
// and tool declarations already live in the transcript.
//
// The original brands `TranscriptContext` with a `unique symbol` so a raw `Context` cannot reach
// provider code by accident. Rust has no brand, so the two are separate types and only
// [`TranscriptContext::normalize`] produces the second from the first; a caller that wants a
// transcript has to go through it.

use serde::{Deserialize, Serialize};

use crate::extra::Extra;
use crate::message::{Message, SystemContent, SystemMessage, SystemRole};
use crate::tool::Tool;

/// `Context`: the request input accepted by `stream()` and `streamSimple()`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Context {
    /// A system prompt, folded into a leading system message by [`TranscriptContext::normalize`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// The transcript.
    pub messages: Vec<Message>,
    /// Tool declarations, folded into the leading system message by `normalize`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// A normalised request context: the prompt and tools live in the transcript's system messages.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptContext {
    /// The transcript, whose leading system message carries the prompt and tools.
    pub messages: Vec<Message>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

impl TranscriptContext {
    /// A transcript with no messages.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Builds the normalised context from a [`Context`], the port of `normalizeContext`.
    ///
    /// A non-empty `system_prompt` and a non-empty `tools` become one leading system message with
    /// `timestamp: 0`; when both are empty the transcript is the messages as given, so an empty
    /// request stays empty rather than gaining an empty system message.
    #[must_use]
    pub fn normalize(context: Context) -> Self {
        let has_system_prompt = context
            .system_prompt
            .as_ref()
            .is_some_and(|prompt| !prompt.is_empty());
        let tools = context.tools.unwrap_or_default();
        let has_tools = !tools.is_empty();

        let mut messages = Vec::new();
        if has_system_prompt || has_tools {
            messages.push(Message::System(SystemMessage {
                role: SystemRole::System,
                content: SystemContent::Text(context.system_prompt.unwrap_or_default()),
                sections: None,
                tools_added: has_tools.then_some(tools),
                tools_removed: None,
                timestamp: crate::js_number::JsNumber::new(0.0),
                extra: Extra::new(),
            }));
        }
        messages.extend(context.messages);
        Self {
            messages,
            extra: Extra::new(),
        }
    }

    /// The leading system message, if the transcript starts with one (`getInitialSystemMessage`).
    #[must_use]
    pub fn initial_system_message(&self) -> Option<&SystemMessage> {
        match self.messages.first() {
            Some(Message::System(message)) => Some(message),
            _ => None,
        }
    }

    /// The tools available after replaying every system message's additions and removals
    /// (`getCurrentTools`).
    ///
    /// A later `toolsAdded` entry replaces an earlier one with the same name and keeps its position,
    /// as a `Map` does on `set`.
    #[must_use]
    pub fn current_tools(&self) -> Vec<Tool> {
        let mut tools: Vec<Tool> = Vec::new();
        for message in &self.messages {
            let Message::System(system) = message else {
                continue;
            };
            for removal in system.tools_removed.iter().flatten() {
                tools.retain(|tool| tool.name != removal.name);
            }
            for tool in system.tools_added.iter().flatten() {
                match tools.iter_mut().find(|existing| existing.name == tool.name) {
                    Some(existing) => *existing = tool.clone(),
                    None => tools.push(tool.clone()),
                }
            }
        }
        tools
    }

    /// The system messages, in order.
    pub fn system_messages(&self) -> impl Iterator<Item = &SystemMessage> {
        self.messages.iter().filter_map(|message| match message {
            Message::System(system) => Some(system),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_context_normalises_to_an_empty_transcript() {
        let transcript = TranscriptContext::normalize(Context::default());
        assert!(transcript.messages.is_empty());
    }

    #[test]
    fn a_prompt_becomes_a_leading_system_message() {
        let transcript = TranscriptContext::normalize(Context {
            system_prompt: Some("be brief".to_string()),
            ..Context::default()
        });
        assert_eq!(
            serde_json::to_string(&transcript.messages[0]).unwrap(),
            r#"{"role":"system","content":"be brief","timestamp":0}"#
        );
    }

    #[test]
    fn tools_are_replayed_and_removed_by_name() {
        let mut properties = crate::json::JsonObject::new();
        properties.insert("type", "object");
        let tool = |name: &str| Tool::new(name, "d", properties.clone());

        let first = SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text(String::new()),
            sections: None,
            tools_added: Some(vec![tool("a"), tool("b")]),
            tools_removed: None,
            timestamp: crate::js_number::JsNumber::new(1.0),
            extra: Extra::new(),
        };
        let second = SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text(String::new()),
            sections: None,
            tools_added: Some(vec![tool("c")]),
            tools_removed: Some(vec![crate::tool::ToolReference {
                name: "a".to_string(),
                extra: Extra::new(),
            }]),
            timestamp: crate::js_number::JsNumber::new(2.0),
            extra: Extra::new(),
        };
        let transcript = TranscriptContext {
            messages: vec![Message::System(first), Message::System(second)],
            extra: Extra::new(),
        };
        let tools = transcript.current_tools();
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, vec!["b", "c"]);
    }
}
