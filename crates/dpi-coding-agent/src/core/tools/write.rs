// The write tool: create or overwrite one file, and its parent directories.
//
// `core/tools/write.ts` (96 lines). The smallest of the tools, and its whole body is an ordering: take
// the per-file mutation lock, check the signal, make the directories, check the signal, write, check
// the signal. The checks are not decoration - a caller that cancels a write must not have its file
// appear half written - and they are checks of the flag after each await rather than an abort listener,
// because a listener would release the mutation lock while the filesystem operation is still running.
//
// ## Why the reply names the path the caller typed
//
// `Successfully wrote to ${path}` echoes the argument, not the resolved absolute path. That is the
// original's text, and it is what the model reads back, so it is what this port says.

use std::path::Path;
use std::sync::Arc;

use dpi_agent::{AgentToolResult, ToolFailure};
use dpi_ai_core::{
    ConstrainedSampling, ConstrainedSamplingConfig, Extra, JsonValue, SchemaStrictness,
};

use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};
use crate::extensions::tool_definition::ToolDefinition;
use crate::file_mutation_queue::with_file_mutation_queue;
use crate::path_utils::resolve_to_cwd;
use crate::typebox::{Schema, required};

/// The text the system prompt's Available-tools section shows for this tool.
pub const WRITE_TOOL_SNIPPET: &str = "Create or overwrite files";

/// The Guidelines bullet the tool contributes while it is active.
pub const WRITE_TOOL_GUIDELINES: [&str; 1] = ["Use write only for new files or complete rewrites."];

/// The tool's description, as the model reads it.
pub const WRITE_TOOL_DESCRIPTION: &str = "Write content to a file. Creates the file if it doesn't exist, overwrites if it does. Automatically creates parent directories.";

/// The tool's parameter schema.
#[must_use]
pub fn write_schema() -> Schema {
    Schema::object(vec![
        required(
            "path",
            Schema::string().described("Path to the file to write (relative or absolute)"),
        ),
        required(
            "content",
            Schema::string().described("Content to write to the file"),
        ),
    ])
}

/// The file operations the original lets a caller replace, `WriteOperations`.
pub trait WriteOperations: Send + Sync {
    /// Writes `content` to the file, replacing anything there.
    fn write_file(&self, absolute_path: &Path, content: &str) -> std::io::Result<()>;
    /// Creates a directory and its parents.
    fn mkdir(&self, dir: &Path) -> std::io::Result<()>;
}

/// The local filesystem, `defaultWriteOperations`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalWriteOperations;

impl WriteOperations for LocalWriteOperations {
    fn write_file(&self, absolute_path: &Path, content: &str) -> std::io::Result<()> {
        std::fs::write(absolute_path, content)
    }

    fn mkdir(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)
    }
}

/// Options a caller may pass, `WriteToolOptions`.
#[derive(Default)]
pub struct WriteToolOptions {
    /// Custom operations. Default: the local filesystem.
    pub operations: Option<Arc<dyn WriteOperations>>,
}

impl std::fmt::Debug for WriteToolOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WriteToolOptions")
            .field("operations", &self.operations.is_some())
            .finish()
    }
}

/// Runs the tool's body.
pub async fn execute_write(
    cwd: &str,
    operations: &dyn WriteOperations,
    invocation: ToolInvocation,
) -> Result<AgentToolResult, ToolFailure> {
    let path = invocation
        .arguments
        .get("path")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned();
    let content = invocation
        .arguments
        .get("content")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned();
    let effective_cwd = invocation
        .context
        .as_ref()
        .map_or_else(|| cwd.to_owned(), |context| context.cwd().to_owned());
    let absolute_path = resolve_to_cwd(&path, &effective_cwd);
    // `path.dirname`: the parent of the resolved path. A path with no parent (`/`) has none to make,
    // and `create_dir_all("/")` succeeds, so the empty path is the equivalent.
    let dir = Path::new(&absolute_path)
        .parent()
        .map(|parent| parent.to_path_buf())
        .unwrap_or_default();
    let signal = invocation.signal.clone();

    let written = with_file_mutation_queue(Path::new(&absolute_path), || async {
        // Checking the flag after each await rather than rejecting from a listener is deliberate: a
        // rejection would release the queue while the write is still running.
        let throw_if_aborted = || {
            if signal.is_cancelled() {
                Err(ToolFailure::new("Operation aborted"))
            } else {
                Ok(())
            }
        };

        throw_if_aborted()?;
        operations
            .mkdir(&dir)
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        throw_if_aborted()?;
        operations
            .write_file(Path::new(&absolute_path), &content)
            .map_err(|error| ToolFailure::new(error.to_string()))?;
        throw_if_aborted()?;
        Ok(())
    })
    .await
    .map_err(|error| ToolFailure::new(error.to_string()))?;

    written?;
    Ok(AgentToolResult::text(format!(
        "Successfully wrote to {path}"
    )))
}

/// The write tool as an extension declares it, `createWriteToolDefinition`.
#[must_use]
pub fn create_write_tool_definition(cwd: &str, options: WriteToolOptions) -> ExecutableTool {
    let operations = options
        .operations
        .unwrap_or_else(|| Arc::new(LocalWriteOperations));
    let definition = {
        let mut definition = ToolDefinition::new("write", WRITE_TOOL_DESCRIPTION, write_schema());
        definition.prompt_snippet = Some(WRITE_TOOL_SNIPPET.to_owned());
        definition.prompt_guidelines = WRITE_TOOL_GUIDELINES
            .iter()
            .map(|line| (*line).to_owned())
            .collect();
        definition.constrained_sampling = Some(ConstrainedSampling::Config(
            ConstrainedSamplingConfig::JsonSchema {
                strict: SchemaStrictness::Prefer,
                extra: Extra::new(),
            },
        ));
        definition
    };
    let cwd = cwd.to_owned();
    let execute: ToolExecuteFn = Arc::new(move |invocation| {
        let operations = Arc::clone(&operations);
        let cwd = cwd.clone();
        Box::pin(async move { execute_write(&cwd, operations.as_ref(), invocation).await })
    });
    ExecutableTool::new(definition, execute)
}

/// The tool the runtime executes, `createWriteTool`.
#[must_use]
pub fn create_write_tool(cwd: &str, options: WriteToolOptions) -> Arc<dyn dpi_agent::AgentTool> {
    create_write_tool_definition(cwd, options).into_agent_tool()
}

/// The details a write reports: the original declares `details: undefined`, which is an absent value
/// rather than a JSON `null`, so a caller reading the result's details sees none.
#[must_use]
pub fn write_details() -> Option<JsonValue> {
    None
}
