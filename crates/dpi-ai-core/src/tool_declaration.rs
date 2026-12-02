// Tool declarations as the model sees them: the stripped form and the equality built on it.
//
// `toToolDeclaration` and `declarationsEqual` from `utils/transcript.ts`. The original strips
// "executable and display-only fields" before a tool is compared or persisted: the transcript's
// tool state is what the model was told, and a runtime-only member such as `executionMode` is not
// part of that. Comparison is then `JSON.stringify` of both stripped declarations, which is exact
// because both sides are built with the same key order.
//
// Rust does not need the round-trip the original performs (`JSON.parse(JSON.stringify(parameters))`)
// to drop TypeBox's non-enumerable kind marks: the schema is a [`JsonObject`], which holds only what
// a JSON parse produced. The stripping is therefore a choice of fields, not a copy, and
// [`declarations_equal`] compares those fields directly rather than serialising both sides - the
// plan's rule against comparing values by serialising them.

use crate::Extra;
use crate::tool::Tool;

/// Strips executable and display-only fields from a tool, `toToolDeclaration`.
///
/// Kept: `name`, `description`, `parameters`, and `constrainedSampling` when present. Dropped:
/// everything the original's object literal does not name, including members this crate retains in
/// [`Tool::extra`].
#[must_use]
pub fn to_tool_declaration(tool: &Tool) -> Tool {
    Tool {
        name: tool.name.clone(),
        description: tool.description.clone(),
        parameters: tool.parameters.clone(),
        constrained_sampling: tool.constrained_sampling.clone(),
        extra: Extra::new(),
    }
}

/// Whether two tools declare the same interface to the model, `declarationsEqual`.
///
/// Only the members [`to_tool_declaration`] keeps are compared, so two tools differing in
/// `executionMode` are equal.
///
/// The schema is compared by [`JsonValue::equals_in_property_order`], not by `==`: the original
/// compares `JSON.stringify`'s output, which moves integer-like keys to the front, so a schema whose
/// declarations differ only in the declaration order of its integer-like keys is the same
/// declaration to a model. A difference in the order of ordinary keys is a difference, because the
/// text differs.
///
/// [`JsonValue::equals_in_property_order`]: crate::JsonValue::equals_in_property_order
#[must_use]
pub fn declarations_equal(left: &Tool, right: &Tool) -> bool {
    let left = to_tool_declaration(left);
    let right = to_tool_declaration(right);
    left.name == right.name
        && left.description == right.description
        && crate::JsonValue::Object(left.parameters.clone())
            .equals_in_property_order(&crate::JsonValue::Object(right.parameters.clone()))
        && left.constrained_sampling == right.constrained_sampling
}

/// Two complete tool states' differences, `ToolStateChanges`.
///
/// A changed definition appears on both sides: a removal of the old declaration and an addition of
/// the new one, because a transport that declares tools by name cannot express a replacement.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStateChanges {
    /// Complete definitions to declare, stripped with [`to_tool_declaration`].
    #[serde(default)]
    pub tools_added: Vec<Tool>,
    /// Names to remove.
    #[serde(default)]
    pub tools_removed: Vec<crate::tool::ToolReference>,
}

impl ToolStateChanges {
    /// Whether replaying these changes changes nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools_added.is_empty() && self.tools_removed.is_empty()
    }
}

/// Compares two complete tool states, `getToolStateChanges`.
///
/// `tools_added` is in `current`'s order; `tools_removed` is in `previous`'s order. Both are the
/// original's `filter` order, which matters because the agent loop writes them into a transcript that
/// is diffed again later.
///
/// Lookup is by *last* declaration: the original folds each state into a `Map` first, so a list
/// that declares one name twice compares against its final definition. That is the only sane
/// reading, since the last declaration is the one [`get_current_tools`](crate::get_current_tools)
/// would have left in effect.
#[must_use]
pub fn get_tool_state_changes(previous: &[Tool], current: &[Tool]) -> ToolStateChanges {
    let previous_tools: Vec<&Tool> = previous.iter().collect();
    let current_tools: Vec<&Tool> = current.iter().collect();
    ToolStateChanges {
        tools_added: current
            .iter()
            .filter(|tool| match last_named(&previous_tools, &tool.name) {
                Some(previous_tool) => !declarations_equal(previous_tool, tool),
                None => true,
            })
            .map(to_tool_declaration)
            .collect(),
        tools_removed: previous
            .iter()
            .filter(|tool| match last_named(&current_tools, &tool.name) {
                Some(current_tool) => !declarations_equal(tool, current_tool),
                None => true,
            })
            .map(|tool| crate::tool::ToolReference {
                name: tool.name.clone(),
                extra: Extra::new(),
            })
            .collect(),
    }
}

/// The last tool declared under `name`, which is what a `Map` built by `set` holds.
fn last_named<'a>(tools: &[&'a Tool], name: &str) -> Option<&'a Tool> {
    tools.iter().rev().find(|tool| tool.name == name).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsonObject, JsonValue};

    fn tool(name: &str, description: &str) -> Tool {
        Tool::new(
            name,
            description,
            JsonObject::from_iter([("type", JsonValue::from("object"))]),
        )
    }

    #[test]
    fn a_declaration_drops_unknown_members() {
        let mut tool = tool("read", "Read");
        tool.extra.insert("executionMode", "sequential");
        let declaration = to_tool_declaration(&tool);
        assert!(declaration.extra.is_empty());
        assert_eq!(declaration.name, "read");
    }

    #[test]
    fn unknown_members_do_not_make_tools_differ() {
        let mut left = tool("read", "Read");
        left.extra.insert("executionMode", "sequential");
        assert!(declarations_equal(&left, &tool("read", "Read")));
        assert!(!declarations_equal(&left, &tool("read", "Reads")));
    }

    #[test]
    fn a_changed_definition_is_a_removal_and_an_addition() {
        let changes =
            get_tool_state_changes(&[tool("a", "one"), tool("b", "two")], &[tool("a", "ONE")]);
        let added: Vec<&str> = changes
            .tools_added
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        let removed: Vec<&str> = changes
            .tools_removed
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(added, vec!["a"]);
        assert_eq!(removed, vec!["a", "b"]);
    }

    #[test]
    fn an_unchanged_state_produces_no_changes() {
        assert!(get_tool_state_changes(&[tool("a", "x")], &[tool("a", "x")]).is_empty());
    }
}
