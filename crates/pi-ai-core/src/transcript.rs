// Replaying a transcript: the prompt and tool set a request is made with.
//
// `utils/transcript.ts` walks a message list and derives two things from it: which tools are
// available, and what the system prompt currently says. Both are derived rather than stored because
// a transcript is append-only: a later system message adds prompt text, patches named sections or
// changes the tool set, and the state at the end is the fold of those deltas. A consumer that read
// only the leading system message would send the wrong prompt after any compaction or mid-session
// tool change.
//
// The original types the input as `readonly { role: string }[]` so an agent transcript carrying
// custom roles can be passed unfiltered, and the helpers ignore everything that is not `"system"`.
// Rust has no structural role type to accept, so these take `&[Message]`; the agent crate converts
// its own messages to `Message` before calling, which is the same filtering at a different place.
//
// The fold rules, in the original's words:
//
//   * A tool is added by `toolsAdded` and removed by `toolsRemoved`; a later addition under the
//     same name replaces the definition and keeps its position, as `Map.set` does.
//   * Prompt `content` accumulates in order, blank parts skipped, joined with a blank line.
//   * `sections` are patched by name; a `null` value removes the section.
//   * The replayed message's `timestamp` is the first system message's.

use crate::Extra;
use crate::js_number::JsNumber;
use crate::json::OrderedMap;
use crate::message::{Message, SystemContent, SystemMessage, SystemRole};
use crate::text::system_content_text;
use crate::tool::{Tool, ToolReference};

/// The leading system message for a prompt and tool set, `createInitialSystemMessage`.
///
/// `None` when both are empty, so an empty transcript stays empty rather than gaining an empty
/// system message. `tools` is taken as an ordered slice; an empty one counts as absent.
#[must_use]
pub fn create_initial_system_message(
    system_prompt: Option<&str>,
    tools: Option<&[Tool]>,
) -> Option<SystemMessage> {
    let has_system_prompt = system_prompt.is_some_and(|prompt| !prompt.is_empty());
    let tools = tools.filter(|tools| !tools.is_empty());
    if !has_system_prompt && tools.is_none() {
        return None;
    }
    Some(SystemMessage {
        role: SystemRole::System,
        content: SystemContent::Text(system_prompt.unwrap_or_default().to_string()),
        sections: None,
        // Only present when there are tools: `{...(hasTools ? { toolsAdded: tools } : {})}`.
        tools_added: tools.map(<[Tool]>::to_vec),
        tools_removed: None,
        timestamp: JsNumber::new(0.0),
        extra: Extra::new(),
    })
}

/// Folds `Context.system_prompt` and `Context.tools` into a leading system message,
/// `normalizeContext`.
///
/// This is the only entry point that produces a [`TranscriptContext`], which every
/// provider-facing function expects. It differs from the original in one way only: the original
/// keeps the caller's `messages` array identity when no leading message is needed, and Rust returns
/// an owned vector either way.
///
/// [`TranscriptContext`]: crate::context::TranscriptContext
#[must_use]
pub fn normalize_context(context: crate::context::Context) -> crate::context::TranscriptContext {
    let initial =
        create_initial_system_message(context.system_prompt.as_deref(), context.tools.as_deref());
    let mut messages = Vec::with_capacity(context.messages.len() + usize::from(initial.is_some()));
    if let Some(initial) = initial {
        messages.push(Message::System(initial));
    }
    messages.extend(context.messages);
    crate::context::TranscriptContext {
        messages,
        extra: Extra::new(),
    }
}

/// The leading system message, if the transcript starts with one, `getInitialSystemMessage`.
#[must_use]
pub fn get_initial_system_message(messages: &[Message]) -> Option<&SystemMessage> {
    match messages.first() {
        Some(Message::System(message)) => Some(message),
        _ => None,
    }
}

/// Drops the leading system message, for APIs that carry the prompt outside the message list,
/// `withoutInitialSystemMessage`.
#[must_use]
pub fn without_initial_system_message(messages: &[Message]) -> Vec<Message> {
    match messages.first() {
        Some(Message::System(_)) => messages[1..].to_vec(),
        _ => messages.to_vec(),
    }
}

/// The system messages of a transcript, in order.
fn system_messages(messages: &[Message]) -> impl Iterator<Item = &SystemMessage> {
    messages.iter().filter_map(|message| match message {
        Message::System(system) => Some(system),
        _ => None,
    })
}

/// The tools available after applying every transcript delta in order, `getCurrentTools`.
///
/// A later `toolsAdded` entry replaces an earlier one with the same name and keeps its position, as
/// a `Map` does on `set`; a `toolsRemoved` entry deletes by name.
#[must_use]
pub fn get_current_tools(messages: &[Message]) -> Vec<Tool> {
    // A `Vec` with position-preserving replacement rather than a `HashMap`: the result's order is
    // the declaration order, which is what the request field carries.
    let mut tools: Vec<Tool> = Vec::new();
    for message in system_messages(messages) {
        for removal in message.tools_removed.iter().flatten() {
            tools.retain(|tool| tool.name != removal.name);
        }
        for tool in message.tools_added.iter().flatten() {
            match tools.iter_mut().find(|existing| existing.name == tool.name) {
                Some(existing) => *existing = tool.clone(),
                None => tools.push(tool.clone()),
            }
        }
    }
    tools
}

/// Every system message replayed into one, holding the current prompt and tools,
/// `getCurrentSystemMessage`.
///
/// Later `content` is appended to the base prompt, `sections` are patched by name, and tools are
/// resolved with [`get_current_tools`]. `None` when there is no system message and no tool.
#[must_use]
pub fn get_current_system_message(messages: &[Message]) -> Option<SystemMessage> {
    let mut content: Vec<String> = Vec::new();
    let mut sections: OrderedMap<Option<String>> = OrderedMap::new();
    let mut timestamp: Option<JsNumber> = None;
    for message in system_messages(messages) {
        // `??=`: the first system message's timestamp wins, including a `0`.
        if timestamp.is_none() {
            timestamp = Some(message.timestamp);
        }
        let text = system_content_text(&message.content);
        if !text.is_empty() {
            content.push(text);
        }
        for (name, value) in message.sections.iter().flat_map(OrderedMap::iter) {
            match value {
                None => {
                    sections.remove(name);
                }
                Some(value) => sections.insert(name, Some(value.clone())),
            }
        }
    }
    let tools = get_current_tools(messages);
    if timestamp.is_none() && tools.is_empty() {
        return None;
    }
    Some(SystemMessage {
        role: SystemRole::System,
        content: SystemContent::Text(content.join("\n\n")),
        // An empty record is omitted, as `sections.size > 0` decides.
        sections: (!sections.is_empty()).then_some(sections),
        tools_added: (!tools.is_empty()).then_some(tools),
        tools_removed: None,
        // `timestamp ?? 0`: the first system message's, or `0` for a transcript whose only state is
        // a tool declaration in a later message.
        timestamp: timestamp.unwrap_or_else(|| JsNumber::new(0.0)),
        extra: Extra::new(),
    })
}

/// The current system prompt text after replaying every system message, `getCurrentSystemPrompt`.
#[must_use]
pub fn get_current_system_prompt(messages: &[Message]) -> String {
    get_current_system_message(messages)
        .map(|message| crate::text::system_message_text(&message))
        .unwrap_or_default()
}

/// Rebuilds the transcript for APIs without mid-conversation system messages,
/// `collapseSystemMessages`.
///
/// The replayed system message leads and every later system message is dropped.
#[must_use]
pub fn collapse_system_messages(
    context: &crate::context::TranscriptContext,
) -> crate::context::TranscriptContext {
    let head = get_current_system_message(&context.messages);
    let mut messages = Vec::with_capacity(context.messages.len());
    if let Some(head) = head {
        messages.push(Message::System(head));
    }
    messages.extend(
        context
            .messages
            .iter()
            .filter(|message| !matches!(message, Message::System(_)))
            .cloned(),
    );
    crate::context::TranscriptContext {
        messages,
        extra: Extra::new(),
    }
}

/// Keeps later system messages in place when the model accepts them, otherwise collapses them,
/// `resolveTranscript`.
#[must_use]
pub fn resolve_transcript(
    context: &crate::context::TranscriptContext,
    supports_mid_convo_system_messages: Option<bool>,
) -> crate::context::TranscriptContext {
    // `undefined` and `false` both collapse: the check is truthiness, not presence.
    if supports_mid_convo_system_messages == Some(true) {
        context.clone()
    } else {
        collapse_system_messages(context)
    }
}

/// Every definition referenced by transcript tool state, in first-declaration order,
/// `getDeclaredTools`.
///
/// Unlike [`get_current_tools`] this ignores removals: it answers "which tool definitions has this
/// transcript ever named", for a transport that can only reference previously declared tools.
#[must_use]
pub fn get_declared_tools(messages: &[Message]) -> Vec<Tool> {
    let mut definitions: Vec<Tool> = Vec::new();
    for message in system_messages(messages) {
        for tool in message.tools_added.iter().flatten() {
            match definitions.iter_mut().find(|known| known.name == tool.name) {
                Some(known) => *known = tool.clone(),
                None => definitions.push(tool.clone()),
            }
        }
    }
    definitions
}

/// Whether a tool name was declared twice with different definitions, `hasToolRedefinitions`.
///
/// Deprecated in the original ("no built-in transport needs this anymore: Anthropic expresses
/// redefinitions with inline `tool_definition` blocks"), and kept here for the same reason: it is
/// still exported, and `packages/agent`'s surface must remain satisfiable.
#[must_use]
pub fn has_tool_redefinitions(messages: &[Message]) -> bool {
    let mut declared: Vec<Tool> = Vec::new();
    for message in system_messages(messages) {
        for tool in message.tools_added.iter().flatten() {
            match declared.iter().find(|known| known.name == tool.name) {
                Some(previous) if !crate::tool_declaration::declarations_equal(previous, tool) => {
                    return true;
                }
                _ => {}
            }
            match declared.iter_mut().find(|known| known.name == tool.name) {
                Some(known) => *known = tool.clone(),
                None => declared.push(tool.clone()),
            }
        }
    }
    false
}

/// Whether tool history contains a removal or same-name redeclaration that an addition-only
/// transport cannot replay, `hasNonAdditiveToolChanges`.
#[must_use]
pub fn has_non_additive_tool_changes(messages: &[Message]) -> bool {
    last_non_additive_tool_change(messages).is_some()
}

/// Index of the last system message with a removal or same-name redeclaration,
/// `findLastNonAdditiveToolChange`, or `None` when the history is additive.
///
/// The index is over *system* messages, not the transcript: [`resolve_transcript_tools`] counts
/// through it.
///
/// [`resolve_transcript_tools`]: crate::transcript_tools::resolve_transcript_tools
pub(crate) fn last_non_additive_tool_change(messages: &[Message]) -> Option<usize> {
    // A name declared before counts as a redeclaration even after its removal: Kimi K3 ignores a
    // removed tool that a later tool message declares again (verified October 2026 in the original).
    let mut declared: Vec<String> = Vec::new();
    let mut last: Option<usize> = None;
    for (index, message) in system_messages(messages).enumerate() {
        if message.tools_removed.iter().flatten().next().is_some() {
            last = Some(index);
        }
        for tool in message.tools_added.iter().flatten() {
            if declared.contains(&tool.name) {
                last = Some(index);
            } else {
                declared.push(tool.name.clone());
            }
        }
    }
    last
}

/// A system message carrying only tool changes, for a caller that has no prompt text to add.
///
/// The agent loop inserts one of these before the next request when the executable tool set differs
/// from what the transcript declares (`declareToolChanges`). It is here rather than in the agent
/// crate because it is the inverse of [`get_current_tools`] and belongs next to the rules it must
/// satisfy: an empty `tools_added`/`tools_removed` is omitted, so replaying it changes nothing.
#[must_use]
pub fn tool_change_message(
    tools_added: &[Tool],
    tools_removed: &[ToolReference],
    timestamp: JsNumber,
) -> SystemMessage {
    SystemMessage {
        role: SystemRole::System,
        content: SystemContent::Text(String::new()),
        sections: None,
        tools_added: (!tools_added.is_empty()).then(|| tools_added.to_vec()),
        tools_removed: (!tools_removed.is_empty()).then(|| tools_removed.to_vec()),
        timestamp,
        extra: Extra::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> crate::JsonObject {
        crate::JsonObject::from_iter([("type", crate::JsonValue::from("object"))])
    }

    fn tool(name: &str) -> Tool {
        Tool::new(name, "d", schema())
    }

    fn system(content: &str, timestamp: f64) -> Message {
        Message::System(SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text(content.to_string()),
            sections: None,
            tools_added: None,
            tools_removed: None,
            timestamp: JsNumber::new(timestamp),
            extra: Extra::new(),
        })
    }

    #[test]
    fn an_empty_request_stays_empty() {
        assert!(create_initial_system_message(None, None).is_none());
        assert!(create_initial_system_message(Some(""), Some(&[])).is_none());
    }

    #[test]
    fn prompt_sections_accumulate_and_removals_win() {
        let mut second = SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text("more".to_string()),
            sections: Some(OrderedMap::from_iter([("tone", None)])),
            tools_added: None,
            tools_removed: None,
            timestamp: JsNumber::new(9.0),
            extra: Extra::new(),
        };
        let first = SystemMessage {
            sections: Some(OrderedMap::from_iter([
                ("rules", Some("be brief".to_string())),
                ("tone", Some("terse".to_string())),
            ])),
            ..second.clone()
        };
        second.timestamp = JsNumber::new(10.0);
        let messages = vec![Message::System(first), Message::System(second)];
        let current = get_current_system_message(&messages).expect("a system message");
        // Every system message's content contributes, in order: the second one is not a replacement.
        assert_eq!(system_content_text(&current.content), "more\n\nmore");
        // `??=`: the first system message's timestamp, even when a later one is larger.
        assert_eq!(current.timestamp, JsNumber::new(9.0));
        let sections = current.sections.expect("sections");
        assert_eq!(sections.get("rules"), Some(&Some("be brief".to_string())));
        assert_eq!(sections.get("tone"), None);
    }

    #[test]
    fn a_later_declaration_replaces_in_place_and_removals_delete() {
        let messages = vec![
            Message::System(tool_change_message(
                &[tool("a"), tool("b")],
                &[],
                JsNumber::new(0.0),
            )),
            Message::System(tool_change_message(
                &[tool("c")],
                &[ToolReference {
                    name: "a".to_string(),
                    extra: Extra::new(),
                }],
                JsNumber::new(1.0),
            )),
        ];
        let names: Vec<String> = get_current_tools(&messages)
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, vec!["b".to_string(), "c".to_string()]);
    }

    #[test]
    fn collapsing_keeps_the_replayed_head_and_drops_the_rest() {
        let mut second = SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text("more".to_string()),
            sections: None,
            tools_added: Some(vec![tool("a")]),
            tools_removed: None,
            timestamp: JsNumber::new(5.0),
            extra: Extra::new(),
        };
        second.tools_added = Some(vec![tool("a")]);
        let context = crate::context::TranscriptContext {
            messages: vec![
                system("base", 4.0),
                system("mid", 4.5),
                Message::System(second),
            ],
            extra: Extra::new(),
        };
        let collapsed = collapse_system_messages(&context);
        assert_eq!(collapsed.messages.len(), 1);
        let Message::System(head) = &collapsed.messages[0] else {
            panic!("expected a system message");
        };
        assert_eq!(system_content_text(&head.content), "base\n\nmid\n\nmore");
        assert_eq!(head.tools_added.as_ref().map(Vec::len), Some(1));
    }

    #[test]
    fn additive_history_is_recognised() {
        let mut additive = vec![system("p", 0.0)];
        additive.push(Message::System(tool_change_message(
            &[tool("a")],
            &[],
            JsNumber::new(1.0),
        )));
        assert!(!has_non_additive_tool_changes(&additive));
        assert!(!has_tool_redefinitions(&additive));

        let mut redefined = additive.clone();
        redefined.push(Message::System(tool_change_message(
            &[Tool::new("a", "other", schema())],
            &[],
            JsNumber::new(2.0),
        )));
        assert!(has_non_additive_tool_changes(&redefined));
        assert!(has_tool_redefinitions(&redefined));
    }
}
