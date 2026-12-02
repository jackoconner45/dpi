// The built-in tools: one module per tool, plus their renderers.
//
// `core/tools/index.ts` is the registry (`createTool`, `createAllTools`, and the read-only and
// coding subsets); each tool module owns its schema, its execute body and its tool definition.

pub mod render_utils;
pub mod renderers;

// The edit, bash, read and write tools, and the wrapper that turns a definition into a tool.
pub mod bash;
pub mod edit;
pub mod edit_diff;
pub mod read;
pub mod session_tool_context;
pub mod tool_definition_wrapper;
pub mod write;

// The search and listing tools, their renderer registry, and the tool registry itself.
pub mod find;
pub mod grep;
pub mod index;
pub mod ls;
pub mod powershell;
