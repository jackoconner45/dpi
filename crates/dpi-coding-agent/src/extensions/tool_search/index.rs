// The `tool_search` tool as an extension, ported from `extensions/tool-search/index.ts`.
//
// The CLI loads it as a built-in extension; SDK users add it to their extension factories. It is
// registered *inactive*: activating it is a decision (`--tools`, the `defaultTools` setting, or
// `setActiveTools()`), because a search tool the model can always call changes how it looks for tools.
//
// ## Shape
//
// The original is `(dpi) => dpi.registerTool({ ...createToolSearchToolDefinition({ tools: dpi }),
// defaultActive: false })`. Extensions in this port are JavaScript (`extensions/js`), so a native
// built-in supplies the same two things as data: the definition, and the fact that registering it does
// not activate it. A host registers it with
// `ExtensionRuntimeState::register_tool`/`crate::core::extensions::loader`, and `default_active` on the
// definition carries the registration's `defaultActive: false`.

use std::sync::Arc;

use crate::core::extensions::types::ExtensionActions;
use crate::core::tools::tool_definition_wrapper::ExecutableTool;
use crate::extensions::tool_search::tool::{
    ExtensionActionsHost, ToolSearchToolOptions, create_tool_search_tool_definition,
};

/// The `tool_search` extension, `createToolSearchExtension`.
///
/// The tool is handed the session's own tool set, which is where it searches and what it activates.
#[must_use]
pub fn create_tool_search_extension(actions: Arc<dyn ExtensionActions>) -> ExecutableTool {
    let mut definition = create_tool_search_tool_definition(ToolSearchToolOptions {
        tools: Some(Arc::new(ExtensionActionsHost::new(actions))),
    });
    // The original's `registerTool({ ...createToolSearchToolDefinition({ tools: dpi }), defaultActive:
    // false })`: the definition itself states no default, and the registration is what makes it inactive.
    definition.definition.default_active = Some(false);
    definition
}
