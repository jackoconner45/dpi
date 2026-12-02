// `core/extensions/wrapper.ts`: turning an extension-registered tool into one the runtime executes.
//
// The original is 29 lines and does one thing: `wrapRegisteredTool` binds a tool definition to the runner's
// `createToolContext`, so an extension tool's `execute` receives the same context an event handler does.
// Tool-call and tool-result interception is *not* here - the original's own note says so - because that is
// `AgentSession`'s work through the agent's hooks.
//
// ## Why it is two lines here
//
// The context factory is the whole of the difference. `core::tools::tool_definition_wrapper` already owns
// "declaration plus body becomes an `AgentTool`", so this module is the pairing: a [`RegisteredTool`] and the
// factory the session supplies. It is separate rather than folded into the wrapper because the pairing is
// what a caller of the runner reads, and the original keeps the two apart for the same reason.

use std::sync::Arc;

use dpi_agent::AgentTool;

use crate::core::extensions::types::RegisteredTool;
use crate::core::tools::tool_definition_wrapper::{ToolContextFactory, wrap_tool_definition};

/// Wraps one registered extension tool into an `AgentTool`, `wrapRegisteredTool`.
///
/// The definition's own execution runs with the context the factory builds for its call, so an extension
/// tool sees `ctx.executeTool()`, `ctx.model` and `ctx.signal` exactly as an event handler does. A factory
/// that supplies no context is the original's `wrapToolDefinition` without one, which is what a tool run in
/// a plain `Agent` gets.
#[must_use]
pub fn wrap_registered_tool(
    registered_tool: RegisteredTool,
    factory: ToolContextFactory,
) -> Arc<dyn AgentTool> {
    wrap_tool_definition(registered_tool.definition.with_context_factory(factory))
}

/// Wraps every registered extension tool, `wrapRegisteredTools`.
///
/// The result keeps the input order, which is the load order of the extensions that registered them, and
/// that order is what the tool list and the prompt show.
#[must_use]
pub fn wrap_registered_tools(
    registered_tools: impl IntoIterator<Item = RegisteredTool>,
    factory: ToolContextFactory,
) -> Vec<Arc<dyn AgentTool>> {
    registered_tools
        .into_iter()
        .map(|tool| wrap_registered_tool(tool, Arc::clone(&factory)))
        .collect()
}
