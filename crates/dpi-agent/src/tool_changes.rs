// Declaring the executable tool set to the model before a request.
//
// `declareToolChanges`. Two things can differ before a request: the tools the *runtime* can execute
// (`context.tools`) and the tools the *transcript* has declared (`toolsAdded`/`toolsRemoved` on its
// system messages). The difference becomes one new system message, so a replay of the transcript
// yields exactly the executable set.
//
// The rules, which are the original's and are load-bearing:
//
//   * A pending system message (the last one among the messages being appended) is treated as
//     *intent*: its tool fields are ignored and replaced with the delta between the committed
//     transcript and the executable set. A caller that wrote `toolsAdded: [second]` into a prompt
//     does not get to declare a tool the runtime cannot run.
//   * When the delta is empty and the pending message declares nothing, the caller's message object
//     is passed through untouched - which matters because a caller's message may carry `sections`
//     and an identity the loop must not copy.
//   * Otherwise the new message is inserted before the first non-system pending message, so the
//     transcript keeps its leading system messages together.

use dpi_ai_core::message::{SystemContent, SystemRole};
use dpi_ai_core::{
    Extra, JsNumber, SystemMessage, Tool, ToolStateChanges, get_current_tools,
    get_tool_state_changes,
};

use crate::message::AgentMessage;

/// The pending messages with the tool loadout declared, `declareToolChanges`.
///
/// `committed` is the transcript already in the context; `pending` are the messages about to be
/// appended (a prompt, steering messages, or a next-turn update).
#[must_use]
pub fn declare_tool_changes(
    committed: &[AgentMessage],
    pending: Vec<AgentMessage>,
    tools: &[Tool],
    timestamp: JsNumber,
) -> Vec<AgentMessage> {
    let system_index = pending
        .iter()
        .rposition(|message| message.role() == "system");
    let Some(system_index) = system_index else {
        // No pending system message: the delta is measured against the committed transcript alone.
        let changes = changes_for(committed, &[], tools);
        if changes.is_empty() {
            return pending;
        }
        let update = with_tool_changes(new_system_message(timestamp), &changes);
        let insert_index = pending
            .iter()
            .position(|message| message.role() != "system")
            .unwrap_or(pending.len());
        return insert_before(pending, insert_index, update);
    };

    // The pending system message is intent, not a declaration: baseline it with no tool fields.
    let baseline: Vec<AgentMessage> = pending
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if index == system_index {
                clear_tool_changes(message.clone())
            } else {
                message.clone()
            }
        })
        .collect();
    let changes = changes_for(committed, &baseline, tools);
    let pending_system = &pending[system_index];

    // The caller's object is kept when it already declares no changes.
    if changes.is_empty() && !declares_tools(pending_system) {
        return pending;
    }
    baseline
        .into_iter()
        .enumerate()
        .map(|(index, message)| {
            if index == system_index {
                updated_pending(message, &changes)
            } else {
                message
            }
        })
        .collect()
}

/// The delta between what the transcript declares and the executable set.
fn changes_for(
    committed: &[AgentMessage],
    baseline: &[AgentMessage],
    tools: &[Tool],
) -> ToolStateChanges {
    // Replay needs the LLM messages: a tool change is a system message, and a custom entry is not
    // one, so the conversion only has to keep those.
    let mut messages: Vec<dpi_ai_core::Message> = committed
        .iter()
        .filter_map(|message| message.as_message().cloned())
        .collect();
    messages.extend(
        baseline
            .iter()
            .filter_map(|message| message.as_message().cloned()),
    );
    get_tool_state_changes(&get_current_tools(&messages), tools)
}

/// Whether a system message declares any tool change.
fn declares_tools(message: &AgentMessage) -> bool {
    match message.as_system() {
        Some(system) => {
            system.tools_added.iter().flatten().next().is_some()
                || system.tools_removed.iter().flatten().next().is_some()
        }
        None => false,
    }
}

/// The empty system message the delta is written into, `{ role: "system", content: "", timestamp }`.
fn new_system_message(timestamp: JsNumber) -> SystemMessage {
    SystemMessage {
        role: SystemRole::System,
        content: SystemContent::Text(String::new()),
        sections: None,
        tools_added: None,
        tools_removed: None,
        timestamp,
        extra: Extra::new(),
    }
}

/// A copy of `message` with its tool fields replaced by `changes`; empty lists omit the field.
fn with_tool_changes(system: SystemMessage, changes: &ToolStateChanges) -> SystemMessage {
    SystemMessage {
        tools_added: (!changes.tools_added.is_empty()).then(|| changes.tools_added.clone()),
        tools_removed: (!changes.tools_removed.is_empty()).then(|| changes.tools_removed.clone()),
        ..system
    }
}

/// A copy of a pending system message with its tool fields replaced by `changes`.
fn updated_pending(message: AgentMessage, changes: &ToolStateChanges) -> AgentMessage {
    match message {
        AgentMessage::Llm(dpi_ai_core::Message::System(system)) => {
            with_tool_changes(system, changes).into()
        }
        other => other,
    }
}

/// A copy of a system message with its tool fields cleared.
///
/// The original does this through `withToolChanges(pending, NO_CHANGES)`, which drops both members
/// because an empty list omits its field.
fn clear_tool_changes(message: AgentMessage) -> AgentMessage {
    match message {
        AgentMessage::Llm(dpi_ai_core::Message::System(mut system)) => {
            system.tools_added = None;
            system.tools_removed = None;
            system.into()
        }
        other => other,
    }
}

/// Inserts `message` at `index`.
fn insert_before(
    messages: Vec<AgentMessage>,
    index: usize,
    message: SystemMessage,
) -> Vec<AgentMessage> {
    let mut messages = messages;
    messages.insert(index, message.into());
    messages
}

/// The `tool_change_message` helper `dpi-ai-core` exposes, bound to this crate's timestamp type.
///
/// Re-exported so a caller assembling a system message by hand uses the same rules the loop does.
pub use dpi_ai_core::transcript::tool_change_message as system_tool_change_message;

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{JsonObject, JsonValue};

    fn tool(name: &str) -> Tool {
        Tool::new(
            name,
            format!("{name} tool"),
            JsonObject::from_iter([("type", JsonValue::from("object"))]),
        )
    }

    fn user(text: &str) -> AgentMessage {
        AgentMessage::user_text(text, JsNumber::new(1.0))
    }

    fn system_with_tools(
        content: &str,
        added: Vec<Tool>,
        removed: Vec<&str>,
        timestamp: f64,
    ) -> AgentMessage {
        AgentMessage::system(dpi_ai_core::SystemMessage {
            role: SystemRole::System,
            content: SystemContent::Text(content.to_string()),
            sections: None,
            tools_added: (!added.is_empty()).then_some(added),
            tools_removed: (!removed.is_empty()).then(|| {
                removed
                    .into_iter()
                    .map(crate::tool::tool_reference)
                    .collect()
            }),
            timestamp: JsNumber::new(timestamp),
            extra: Extra::new(),
        })
    }

    #[test]
    fn an_unchanged_loadout_adds_nothing() {
        let committed = vec![system_with_tools("p", vec![tool("a")], vec![], 0.0)];
        let pending = vec![user("hi")];
        let declared = declare_tool_changes(
            &committed,
            pending.clone(),
            &[tool("a")],
            JsNumber::new(2.0),
        );
        assert_eq!(declared, pending);
    }

    #[test]
    fn a_new_tool_is_declared_before_the_first_non_system_message() {
        let committed: Vec<AgentMessage> = Vec::new();
        let pending = vec![user("hi")];
        let declared = declare_tool_changes(&committed, pending, &[tool("a")], JsNumber::new(2.0));
        assert_eq!(declared.len(), 2);
        assert_eq!(declared[0].role(), "system");
        assert_eq!(declared[1].role(), "user");
        let system = declared[0].as_system().expect("a system message");
        assert_eq!(system.tools_added.as_ref().map(Vec::len), Some(1));
        assert_eq!(system.timestamp, JsNumber::new(2.0));
    }

    #[test]
    fn a_pending_system_message_is_rewritten_to_the_delta() {
        // The prompt claims to add `second` and remove `first`; the runtime has `first` only, so
        // the executable set wins and the pending message declares nothing.
        let committed = vec![system_with_tools("p", vec![tool("first")], vec![], 0.0)];
        let pending = vec![
            system_with_tools("", vec![tool("second")], vec!["first"], 1.0),
            user("hi"),
        ];
        let declared =
            declare_tool_changes(&committed, pending, &[tool("first")], JsNumber::new(2.0));
        let system = declared[0].as_system().expect("a system message");
        assert!(system.tools_added.is_none());
        assert!(system.tools_removed.is_none());
    }

    #[test]
    fn a_removal_is_declared() {
        let committed = vec![system_with_tools(
            "p",
            vec![tool("a"), tool("b")],
            vec![],
            0.0,
        )];
        let pending = vec![user("hi")];
        let declared = declare_tool_changes(&committed, pending, &[tool("b")], JsNumber::new(2.0));
        assert_eq!(declared.len(), 2);
        let system = declared[0].as_system().expect("a system message");
        assert!(system.tools_added.is_none());
        let removed: Vec<&str> = system
            .tools_removed
            .as_ref()
            .expect("removals")
            .iter()
            .map(|reference| reference.name.as_str())
            .collect();
        assert_eq!(removed, vec!["a"]);
    }

    #[test]
    fn a_changed_definition_is_an_addition_and_a_removal() {
        let committed = vec![system_with_tools("p", vec![tool("a")], vec![], 0.0)];
        let changed = Tool::new(
            "a",
            "a tool, redefined",
            JsonObject::from_iter([("type", JsonValue::from("object"))]),
        );
        let declared =
            declare_tool_changes(&committed, vec![user("hi")], &[changed], JsNumber::new(2.0));
        let system = declared[0].as_system().expect("a system message");
        assert_eq!(system.tools_added.as_ref().map(Vec::len), Some(1));
        assert_eq!(system.tools_removed.as_ref().map(Vec::len), Some(1));
    }
}
