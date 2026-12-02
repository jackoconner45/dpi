// The tool registry: which built-in tools exist, and the subsets a session may run.
//
// `core/tools/index.ts`. Three things, and the split between them matters:
//
//   * **The name set.** `allToolNames` is the eight names the crate knows, in the original's order. A
//     name outside it is a caller error (`Unknown tool name: <name>`), not a missing tool, which is why
//     [`ToolName::parse`] answers `None` and [`create_tool_definition`] turns that into the original's
//     message.
//   * **The subsets.** `createCodingTools` is read/bash/edit/write and `createReadOnlyTools` is
//     read/grep/find/ls. The read-only subset deliberately includes `read`: it is the one write-free
//     way to see a file's content, and leaving it out would make the subset unable to answer the
//     question a read-only agent is asked most often. `powershell` appears in `createAllTools` and
//     nowhere else, which is the original's rule: it is a tool a user enables.
//   * **The options.** Each tool takes its own options type; [`ToolsOptions`] carries them so one value
//     describes a whole tool set, as the original's `ToolsOptions` does.
//
// Everything returns the same two shapes the rest of the crate uses: an `ExecutableTool` for the
// definition form and an `Arc<dyn AgentTool>` for the executable form, matching
// `wrapToolDefinition`.

use std::sync::Arc;

use dpi_agent::AgentTool;

use crate::core::tools::bash::{BashToolOptions, create_bash_tool_definition};
use crate::core::tools::edit::{EditToolOptions, create_edit_tool_definition};
use crate::core::tools::find::{FindToolOptions, create_find_tool_definition};
use crate::core::tools::grep::{GrepToolOptions, create_grep_tool_definition};
use crate::core::tools::ls::{LsToolOptions, create_ls_tool_definition};
use crate::core::tools::powershell::{PowerShellToolOptions, create_power_shell_tool_definition};
use crate::core::tools::read::{ReadToolOptions, create_read_tool_definition};
use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolContextFactory};
use crate::core::tools::write::{WriteToolOptions, create_write_tool_definition};

/// One of the built-in tools, as the original's `ToolName` union names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ToolName {
    /// `read`.
    Read,
    /// `bash`.
    Bash,
    /// `powershell`.
    Powershell,
    /// `edit`.
    Edit,
    /// `write`.
    Write,
    /// `grep`.
    Grep,
    /// `find`.
    Find,
    /// `ls`.
    Ls,
}

/// Every built-in tool, in the original's order, `allToolNames`.
pub const ALL_TOOL_NAMES: [ToolName; 8] = [
    ToolName::Read,
    ToolName::Bash,
    ToolName::Powershell,
    ToolName::Edit,
    ToolName::Write,
    ToolName::Grep,
    ToolName::Find,
    ToolName::Ls,
];

impl ToolName {
    /// The wire spelling, which is what the model calls.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ToolName::Read => "read",
            ToolName::Bash => "bash",
            ToolName::Powershell => "powershell",
            ToolName::Edit => "edit",
            ToolName::Write => "write",
            ToolName::Grep => "grep",
            ToolName::Find => "find",
            ToolName::Ls => "ls",
        }
    }

    /// Reads a spelling, answering `None` for a name this build does not know.
    ///
    /// The name arrives from a configuration file or a model's request, both trust boundaries, so an
    /// unknown one is refused rather than mapped to a default.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        ALL_TOOL_NAMES
            .iter()
            .copied()
            .find(|name| name.as_str() == value)
    }
}

/// Every built-in tool's options, `ToolsOptions`.
///
/// Not `Clone`: a tool takes ownership of its own options, and three of them hold trait objects that
/// describe a live backend rather than data. A caller that wants two tool sets from one description
/// builds two.
#[derive(Default)]
pub struct ToolsOptions {
    /// `read`'s options.
    pub read: Option<ReadToolOptions>,
    /// `bash`'s options.
    pub bash: Option<BashToolOptions>,
    /// `powershell`'s options.
    pub powershell: Option<PowerShellToolOptions>,
    /// `write`'s options.
    pub write: Option<WriteToolOptions>,
    /// `edit`'s options.
    pub edit: Option<EditToolOptions>,
    /// `grep`'s options.
    pub grep: Option<GrepToolOptions>,
    /// `find`'s options.
    pub find: Option<FindToolOptions>,
    /// `ls`'s options.
    pub ls: Option<LsToolOptions>,
}

impl ToolsOptions {
    /// The defaults every member takes, which is the original's `{}`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// `createToolDefinition`: one tool's definition form.
///
/// The options are taken by value because a tool takes ownership of its own options type; a caller that
/// wants the whole set at once uses [`create_all_tool_definitions`], which hands each member to its own
/// tool.
#[must_use]
pub fn create_tool_definition(
    tool_name: ToolName,
    cwd: &str,
    options: ToolsOptions,
) -> ExecutableTool {
    let tools = split_options(options);
    match tool_name {
        ToolName::Read => read_definition(cwd, tools.read),
        ToolName::Bash => bash_definition(cwd, tools.bash),
        ToolName::Powershell => powershell_definition(cwd, tools.powershell),
        ToolName::Edit => edit_definition(cwd, tools.edit),
        ToolName::Write => write_definition(cwd, tools.write),
        ToolName::Grep => grep_definition(cwd, tools.grep),
        ToolName::Find => find_definition(cwd, tools.find),
        ToolName::Ls => ls_definition(cwd, tools.ls),
    }
}

/// The definition form of one tool, by name, with the original's error for an unknown one.
///
/// # Errors
///
/// `Unknown tool name: <name>`, which is the message the original's `default:` branch throws.
pub fn create_tool_definition_by_name(
    tool_name: &str,
    cwd: &str,
    options: ToolsOptions,
) -> Result<ExecutableTool, String> {
    match ToolName::parse(tool_name) {
        Some(name) => Ok(create_tool_definition(name, cwd, options)),
        None => Err(format!("Unknown tool name: {tool_name}")),
    }
}

/// `createTool`: one tool's executable form.
#[must_use]
pub fn create_tool(tool_name: ToolName, cwd: &str, options: ToolsOptions) -> Arc<dyn AgentTool> {
    create_tool_definition(tool_name, cwd, options).into_agent_tool()
}

/// The executable form of one tool, by name, with the original's error for an unknown one.
///
/// # Errors
///
/// `Unknown tool name: <name>`.
pub fn create_tool_by_name(
    tool_name: &str,
    cwd: &str,
    options: ToolsOptions,
) -> Result<Arc<dyn AgentTool>, String> {
    create_tool_definition_by_name(tool_name, cwd, options).map(ExecutableTool::into_agent_tool)
}

/// `createCodingToolDefinitions`: read, bash, edit, write.
#[must_use]
pub fn create_coding_tool_definitions(cwd: &str, options: ToolsOptions) -> Vec<ExecutableTool> {
    let tools = split_options(options);
    vec![
        read_definition(cwd, tools.read),
        bash_definition(cwd, tools.bash),
        edit_definition(cwd, tools.edit),
        write_definition(cwd, tools.write),
    ]
}

/// `createCodingToolDefinitions` with a session's tool context attached to every member.
///
/// The original's session wraps each built-in definition with `wrapRegisteredTools(..., runner)`
/// (`agent-session.ts:_refreshToolRegistry`), so a live `read` call sees `ctx.model` and resizes an
/// image with the selected model's own profile. [`ExecutableTool::with_context_factory`] is that
/// wrap, and this is the same list with it applied - which is why the function exists rather than the
/// caller mapping over the result: one place states that every built-in gets the context, so a tool
/// added here cannot be the one that does not.
///
/// `None` is a tool outside a session - a test, or an `Agent` driven directly - and answers exactly
/// what [`create_coding_tool_definitions`] answers.
#[must_use]
pub fn create_coding_tool_definitions_with_context(
    cwd: &str,
    options: ToolsOptions,
    factory: Option<&ToolContextFactory>,
) -> Vec<ExecutableTool> {
    attach_tool_context(create_coding_tool_definitions(cwd, options), factory)
}

/// `createReadOnlyToolDefinitions` with a session's tool context attached to every member.
#[must_use]
pub fn create_read_only_tool_definitions_with_context(
    cwd: &str,
    options: ToolsOptions,
    factory: Option<&ToolContextFactory>,
) -> Vec<ExecutableTool> {
    attach_tool_context(create_read_only_tool_definitions(cwd, options), factory)
}

/// `createAllToolDefinitions` with a session's tool context attached to every member.
#[must_use]
pub fn create_all_tool_definitions_with_context(
    cwd: &str,
    options: ToolsOptions,
    factory: Option<&ToolContextFactory>,
) -> Vec<(ToolName, ExecutableTool)> {
    create_all_tool_definitions(cwd, options)
        .into_iter()
        .map(|(name, definition)| (name, with_tool_context(definition, factory)))
        .collect()
}

/// `createReadOnlyToolDefinitions`: read, grep, find, ls.
#[must_use]
pub fn create_read_only_tool_definitions(cwd: &str, options: ToolsOptions) -> Vec<ExecutableTool> {
    let tools = split_options(options);
    vec![
        read_definition(cwd, tools.read),
        grep_definition(cwd, tools.grep),
        find_definition(cwd, tools.find),
        ls_definition(cwd, tools.ls),
    ]
}

/// `createAllToolDefinitions`: every tool, keyed by name.
#[must_use]
pub fn create_all_tool_definitions(
    cwd: &str,
    options: ToolsOptions,
) -> Vec<(ToolName, ExecutableTool)> {
    let tools = split_options(options);
    vec![
        (ToolName::Read, read_definition(cwd, tools.read)),
        (ToolName::Bash, bash_definition(cwd, tools.bash)),
        (
            ToolName::Powershell,
            powershell_definition(cwd, tools.powershell),
        ),
        (ToolName::Edit, edit_definition(cwd, tools.edit)),
        (ToolName::Write, write_definition(cwd, tools.write)),
        (ToolName::Grep, grep_definition(cwd, tools.grep)),
        (ToolName::Find, find_definition(cwd, tools.find)),
        (ToolName::Ls, ls_definition(cwd, tools.ls)),
    ]
}

/// `createCodingTools`: the coding subset's executable form.
#[must_use]
pub fn create_coding_tools(cwd: &str, options: ToolsOptions) -> Vec<Arc<dyn AgentTool>> {
    create_coding_tool_definitions(cwd, options)
        .into_iter()
        .map(ExecutableTool::into_agent_tool)
        .collect()
}

/// `createReadOnlyTools`: the read-only subset's executable form.
#[must_use]
pub fn create_read_only_tools(cwd: &str, options: ToolsOptions) -> Vec<Arc<dyn AgentTool>> {
    create_read_only_tool_definitions(cwd, options)
        .into_iter()
        .map(ExecutableTool::into_agent_tool)
        .collect()
}

/// `createAllTools`: every tool's executable form, keyed by name.
#[must_use]
pub fn create_all_tools(cwd: &str, options: ToolsOptions) -> Vec<(ToolName, Arc<dyn AgentTool>)> {
    create_all_tool_definitions(cwd, options)
        .into_iter()
        .map(|(name, definition)| (name, definition.into_agent_tool()))
        .collect()
}

/// Attaches a factory to every definition in `definitions`.
fn attach_tool_context(
    definitions: Vec<ExecutableTool>,
    factory: Option<&ToolContextFactory>,
) -> Vec<ExecutableTool> {
    definitions
        .into_iter()
        .map(|definition| with_tool_context(definition, factory))
        .collect()
}

/// One definition, carrying `factory` when there is one.
fn with_tool_context(
    definition: ExecutableTool,
    factory: Option<&ToolContextFactory>,
) -> ExecutableTool {
    match factory {
        Some(factory) => definition.with_context_factory(Arc::clone(factory)),
        None => definition,
    }
}

/// The options of one tool set, one member per tool.
///
/// A struct rather than eight locals because every factory below takes exactly one, and the destructure
/// is what makes "each option is handed to its own tool once" a compile-time fact rather than a
/// convention.
struct SplitOptions {
    read: ReadToolOptions,
    bash: BashToolOptions,
    powershell: PowerShellToolOptions,
    write: WriteToolOptions,
    edit: EditToolOptions,
    grep: GrepToolOptions,
    find: FindToolOptions,
    ls: LsToolOptions,
}

/// Splits a caller's options, substituting each tool's default for an absent one.
fn split_options(options: ToolsOptions) -> SplitOptions {
    SplitOptions {
        read: options.read.unwrap_or_default(),
        bash: options.bash.unwrap_or_default(),
        powershell: options.powershell.unwrap_or_default(),
        write: options.write.unwrap_or_default(),
        edit: options.edit.unwrap_or_default(),
        grep: options.grep.unwrap_or_default(),
        find: options.find.unwrap_or_default(),
        ls: options.ls.unwrap_or_default(),
    }
}

/// One tool's definition, one factory per tool.
///
/// The eight line up with the original's eight `case` arms, which is why they are named rather than
/// written inline at each call site.
fn read_definition(cwd: &str, options: ReadToolOptions) -> ExecutableTool {
    create_read_tool_definition(cwd, options)
}

fn bash_definition(cwd: &str, options: BashToolOptions) -> ExecutableTool {
    create_bash_tool_definition(cwd, options)
}

fn powershell_definition(cwd: &str, options: PowerShellToolOptions) -> ExecutableTool {
    create_power_shell_tool_definition(cwd, options)
}

fn edit_definition(cwd: &str, options: EditToolOptions) -> ExecutableTool {
    create_edit_tool_definition(cwd, options)
}

fn write_definition(cwd: &str, options: WriteToolOptions) -> ExecutableTool {
    create_write_tool_definition(cwd, options)
}

fn grep_definition(cwd: &str, options: GrepToolOptions) -> ExecutableTool {
    create_grep_tool_definition(cwd, options)
}

fn find_definition(cwd: &str, options: FindToolOptions) -> ExecutableTool {
    create_find_tool_definition(cwd, options)
}

fn ls_definition(cwd: &str, options: LsToolOptions) -> ExecutableTool {
    create_ls_tool_definition(cwd, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names of a tool list, in order.
    fn names(tools: &[Arc<dyn AgentTool>]) -> Vec<&str> {
        tools.iter().map(|tool| tool.name()).collect()
    }

    #[test]
    fn the_name_set_is_the_originals_eight_in_order() {
        let names: Vec<&str> = ALL_TOOL_NAMES.iter().map(|name| name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "read",
                "bash",
                "powershell",
                "edit",
                "write",
                "grep",
                "find",
                "ls"
            ]
        );
    }

    #[test]
    fn a_name_round_trips_and_an_unknown_one_is_refused() {
        for name in ALL_TOOL_NAMES {
            assert_eq!(ToolName::parse(name.as_str()), Some(name));
        }
        assert_eq!(ToolName::parse("Read"), None, "the spelling is exact");
        assert_eq!(ToolName::parse(""), None);
    }

    #[test]
    fn an_unknown_name_reports_the_originals_message() {
        let error = create_tool_definition_by_name("nope", "/work", ToolsOptions::new())
            .expect_err("an unknown name fails");
        assert_eq!(error, "Unknown tool name: nope");
        let error = create_tool_by_name("nope", "/work", ToolsOptions::new())
            .expect_err("an unknown name fails");
        assert_eq!(error, "Unknown tool name: nope");
    }

    #[test]
    fn the_coding_subset_is_read_bash_edit_write() {
        let tools = create_coding_tools("/work", ToolsOptions::new());
        assert_eq!(names(&tools), vec!["read", "bash", "edit", "write"]);
    }

    #[test]
    fn the_read_only_subset_is_read_grep_find_ls() {
        let tools = create_read_only_tools("/work", ToolsOptions::new());
        assert_eq!(names(&tools), vec!["read", "grep", "find", "ls"]);
    }

    #[test]
    fn the_read_only_subset_has_no_tool_that_can_write() {
        // The invariant, not just the order: a read-only agent must not be handed edit, write, bash or
        // PowerShell, whatever the list order.
        let tools = create_read_only_tools("/work", ToolsOptions::new());
        for name in ["edit", "write", "bash", "powershell"] {
            assert!(
                !names(&tools).contains(&name),
                "{name} must not be in the read-only subset"
            );
        }
    }

    #[test]
    fn every_tool_appears_once_in_the_full_set() {
        let tools = create_all_tools("/work", ToolsOptions::new());
        assert_eq!(tools.len(), ALL_TOOL_NAMES.len());
        assert_eq!(
            tools.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
            ALL_TOOL_NAMES.to_vec()
        );
        assert_eq!(
            names(
                &tools
                    .iter()
                    .map(|(_, tool)| Arc::clone(tool))
                    .collect::<Vec<_>>()
            ),
            ALL_TOOL_NAMES
                .iter()
                .map(|name| name.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_definition_form_and_the_tool_form_agree() {
        for name in ALL_TOOL_NAMES {
            let definition = create_tool_definition(name, "/work", ToolsOptions::new());
            let expected_name = definition.definition.name.clone();
            let expected_description = definition.definition.description.clone();
            let tool = definition.into_agent_tool();
            assert_eq!(tool.name(), expected_name);
            assert_eq!(tool.description(), expected_description);
        }
    }

    #[test]
    fn each_tool_declares_an_object_schema() {
        for (name, definition) in create_all_tool_definitions("/work", ToolsOptions::new()) {
            let schema = crate::typebox::to_json_schema(&definition.definition.parameters);
            assert!(
                schema.as_object().is_some(),
                "{} has a non-object schema",
                name.as_str()
            );
            assert_eq!(
                schema.get("type").and_then(dpi_ai_core::JsonValue::as_str),
                Some("object"),
                "{} is not typed as an object",
                name.as_str()
            );
        }
    }

    #[test]
    fn each_tool_declares_its_prompt_snippet() {
        for (name, definition) in create_all_tool_definitions("/work", ToolsOptions::new()) {
            assert!(
                definition.definition.prompt_snippet.is_some(),
                "{} has no prompt snippet",
                name.as_str()
            );
        }
    }

    #[test]
    fn powershell_appears_only_in_the_full_set() {
        let all: Vec<Arc<dyn AgentTool>> = create_all_tools("/work", ToolsOptions::new())
            .into_iter()
            .map(|(_, tool)| tool)
            .collect();
        assert!(names(&all).contains(&"powershell"));
        assert!(!names(&create_coding_tools("/work", ToolsOptions::new())).contains(&"powershell"));
        assert!(
            !names(&create_read_only_tools("/work", ToolsOptions::new())).contains(&"powershell")
        );
    }

    #[test]
    fn a_tool_is_created_by_name_with_the_same_shape() {
        let by_name = create_tool_definition_by_name("ls", "/work", ToolsOptions::new())
            .expect("a known name");
        let by_enum = create_tool_definition(ToolName::Ls, "/work", ToolsOptions::new());
        assert_eq!(by_name.definition.name, by_enum.definition.name);
        assert_eq!(
            by_name.definition.description,
            by_enum.definition.description
        );
    }
}
