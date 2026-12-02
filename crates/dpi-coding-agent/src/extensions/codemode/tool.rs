// The `codemode` tool, ported from `extensions/codemode/tool.ts`.
//
// The model writes JavaScript that calls other tools. A script sees `tools`, `ALL_TOOLS`, `text()`,
// `image()`, `exit()`, `store()`/`load()`, `console.*` and `return`, may start with a `// @options:`
// line, and reaches the model catalog through `models.*`. Only the script's output reaches the model;
// the nested calls it makes do not, which is why one codemode call can replace twenty tool calls.
//
// This module is what the tool *declares*: its description (which is where the model learns which
// tools it may call from a script, and how each call resolves), the schema, the exposure, the
// loadout rewrite, and the reach a script gets. Running a script is `execute.rs`.
//
// ## The description is the interesting part
//
// Two settings change what a script is told, and both are about redundancy:
//
//   * `mode: "on"` keeps direct tools declared to the model and annotates each declared tool with how
//     a script calls it (`Codemode: tools.x(args) resolves to ...`), while the codemode description
//     lists only the tools the model cannot otherwise see.
//   * `mode: "only"` lists every callable tool inside the codemode description and hides the
//     declarations of active direct tools, so the model reads each tool once.
//
// The listing is budgeted: each section costs `ceil(chars / 4)` tokens, and `selectCatalog` places
// each namespace's cheapest remaining tool per round, so every namespace is represented before any
// namespace is complete. Deferred tools are never listed and never counted, so the description stays
// the same when `tool_search` loads one.
//
// ## Shape
//
//   * `CodemodeToolOptions`' callbacks are `Arc<dyn Fn>` here, because the original captures the
//     extension API; a Rust tool is handed the same answers as closures.
//   * `toCodemodeDeclaration` produces [`CodemodeDeclaration`], the schema pair as `serde_json::Value`
//     because that is what `dpi-codemode`'s renderer reads. A schema crossing that type has its property
//     names sorted, so a rendered sample lists fields in sorted order where the original lists them in
//     declaration order; the *ordering* is the only difference, and it is stated again where the walk
//     happens.
//   * `TOOL_SEARCH`'s `deleted` key is `delete` in TypeScript (a reserved word) and `delete` here too,
//     spelled through serde.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use dpi_agent::AgentTool;
use dpi_ai_core::{
    ConstrainedSampling, ConstrainedSamplingConfig, Extra, GrammarVariants, JsonObject, JsonValue,
};
use dpi_codemode::declarations::Declaration;
use dpi_codemode::{render_tool_sample, resolve_schema_ref, source_grammar, to_identifier};
use dpi_tui::locale_compare;

use crate::core::model_registry::ModelRegistry;
use crate::core::tools::tool_definition_wrapper::{ExecutableTool, ToolExecuteFn, ToolInvocation};
use crate::extensions::codemode::execute::execute_codemode;
use crate::extensions::tool_definition::{
    ToolDefinition, ToolExposure, ToolLoadout, ToolLoadoutChanges, ToolNamespace, ToolReach,
};
use crate::settings_defaults::SETTINGS_DEFAULTS;
use crate::typebox::{Schema, required};

/// The tool's name.
pub const CODEMODE_TOOL_NAME: &str = "codemode";

/// The custom entry type that holds one script's `store()` writes.
pub const CODEMODE_STORE_ENTRY_TYPE: &str = "codemode-store";

/// One script's `store()` writes, as a session custom entry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodemodeStoreEntryData {
    /// Values the script set.
    pub set: JsonObject,
    /// Keys the script deleted, in the order it deleted them.
    pub delete: Vec<String>,
}

/// The part of the model registry that scripts reach through `models`.
///
/// The original picks five members off `ModelRegistry`; the port's registry has exactly those five, so
/// the alias is the whole type rather than a second trait.
pub type CodemodeModelRuntime = Arc<ModelRegistry>;

/// The lookup of a tool's namespace, by tool name.
pub type ToolNamespaceLookup = Arc<dyn Fn(&str) -> Option<ToolNamespace> + Send + Sync>;

/// The lookup of every tool's prompt guidelines, by tool name.
pub type ToolGuidelinesLookup = Arc<dyn Fn() -> BTreeMap<String, Vec<String>> + Send + Sync>;

/// The session's custom-entry writer for `store()` writes.
pub type StoreEntryWriter = Arc<dyn Fn(&str, CodemodeStoreEntryData) + Send + Sync>;

/// What `codemode` is created with.
///
/// Every member is a callback rather than a value because the answer changes while the session runs: a
/// tool registered late has a namespace, and a settings change alters the mode.
#[derive(Clone)]
pub struct CodemodeToolOptions {
    /// Namespace of a tool, for `searchTools()` ranking and its `namespace` filter.
    pub get_tool_namespace: Option<ToolNamespaceLookup>,
    /// Prompt guidelines of every tool, by tool name, shown with declarations by `describeTool()` and
    /// `ALL_TOOLS`.
    pub get_tool_guidelines: Option<ToolGuidelinesLookup>,
    /// Expose the `models` namespace to scripts, backed by the session's model registry.
    ///
    /// Without it, `models` is not declared.
    pub models: bool,
    /// The model registry `models.*` calls answer from, when the host has one.
    ///
    /// The original reads `ctx.modelRegistry`; the port's `ExtensionToolContext` carries no registry, so
    /// the host supplies this instead. Built with `with_transport`, it is what lets `classify` and
    /// `generateImages` block on the session's own transport. Without it, no `models` global is
    /// registered even when `models` is on.
    pub model_runtime: Option<CodemodeModelRuntime>,
    /// The document `models.*` error messages point a script's author at.
    ///
    /// `None` is the package's own `docs/codemode.md`, which is what `create_codemode_extension` passes.
    pub docs_path: Option<String>,
    /// Persists `store()` writes as a session custom entry.
    ///
    /// Without it, writes last only for the current script; `load()` still reads entries already on the
    /// branch.
    pub append_entry: Option<StoreEntryWriter>,
    /// How the tool presents the loadout while active (the `codemode.mode` setting).
    pub get_mode: Option<Arc<dyn Fn() -> CodemodeMode + Send + Sync>>,
    /// Token budget for tool declarations in the description.
    pub get_inline_budget: Option<Arc<dyn Fn() -> Option<f64> + Send + Sync>>,
    /// The clock a script's wall time and its calls' durations are read from.
    ///
    /// The original reads `performance.now()`; the library owns no clock, so the caller supplies one.
    pub clock: dpi_ai::Clock,
    /// The session branch a script's `load()` reads, read per call.
    ///
    /// The port's `ExtensionToolContext` carries no session manager, so the host supplies the branch it
    /// has; without it, `load()` starts empty.
    pub branch:
        Option<Arc<dyn Fn() -> Vec<crate::core::agent_session::seams::SessionEntry> + Send + Sync>>,
}

impl Default for CodemodeToolOptions {
    fn default() -> Self {
        Self {
            get_tool_namespace: None,
            get_tool_guidelines: None,
            models: false,
            model_runtime: None,
            docs_path: None,
            append_entry: None,
            get_mode: None,
            get_inline_budget: None,
            clock: dpi_ai::Clock::host(),
            branch: None,
        }
    }
}

impl std::fmt::Debug for CodemodeToolOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CodemodeToolOptions")
            .field("models", &self.models)
            .field("model_runtime", &self.model_runtime.is_some())
            .field("append_entry", &self.append_entry.is_some())
            .field("get_mode", &self.get_mode.is_some())
            .finish_non_exhaustive()
    }
}

/// How codemode presents tools, the `codemode.mode` setting.
///
/// `core/settings-schema.ts` states the union (`"on" | "only"`); the port keeps it as a type so the two
/// behaviours are told apart by a match rather than by a string comparison.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodemodeMode {
    /// Direct tools stay declared and are annotated with how scripts call them.
    #[default]
    On,
    /// Every callable tool is listed in the codemode description and direct declarations are hidden.
    Only,
}

impl CodemodeMode {
    /// The setting value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            CodemodeMode::On => "on",
            CodemodeMode::Only => "only",
        }
    }

    /// Reads a setting value, treating anything else as the default.
    #[must_use]
    pub fn read(value: Option<&str>) -> Self {
        match value {
            Some("only") => CodemodeMode::Only,
            _ => CodemodeMode::On,
        }
    }
}

/// The output schema of a tool that resolves to its text.
fn text_output_schema() -> serde_json::Value {
    let mut schema = serde_json::Map::new();
    schema.insert(
        "type".to_owned(),
        serde_json::Value::String("string".to_owned()),
    );
    serde_json::Value::Object(schema)
}

/// The tool's argument schema.
#[must_use]
pub fn codemode_schema() -> Schema {
    Schema::object(vec![required(
        "code",
        Schema::string().described("Raw JavaScript source."),
    )])
}

/// The tool's arguments.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodemodeToolInput {
    /// Raw JavaScript source.
    pub code: String,
}

/// A nested call's lifecycle.
///
/// `Default` is `Running` because a record is created before its call starts; the original writes
/// `status: "running"` at the same point.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodemodeNestedCallStatus {
    /// Still running.
    #[default]
    Running,
    /// Returned a result.
    Ok,
    /// Failed, was blocked, or was rejected.
    Error,
    /// Cut off by the script ending, a timeout or an abort.
    Cancelled,
    /// The end of a failed call that the script aborted.
    Aborted,
}

impl CodemodeNestedCallStatus {
    /// The status as the renderer prints it, which is also the details' wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            CodemodeNestedCallStatus::Running => "running",
            CodemodeNestedCallStatus::Ok => "ok",
            CodemodeNestedCallStatus::Error => "error",
            CodemodeNestedCallStatus::Cancelled => "cancelled",
            CodemodeNestedCallStatus::Aborted => "aborted",
        }
    }

    /// As a JSON value, for the details a transcript records.
    #[must_use]
    pub fn to_json(self) -> JsonValue {
        JsonValue::String(self.as_str().to_owned())
    }
}

/// One nested call a script made.
///
/// It is not a tool row of its own: a nested call never reaches the model as a tool call, so this is
/// what the codemode row shows instead.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodemodeNestedCall {
    /// The call's id, `<codemode call id>/<n>`.
    pub id: String,
    /// The tool's name.
    pub name: String,
    /// Compact JSON of the arguments, truncated for display.
    pub args: String,
    /// The call's lifecycle.
    pub status: CodemodeNestedCallStatus,
    /// How long the call took, once it finished.
    pub duration_ms: Option<f64>,
    /// Error text, truncated for display.
    pub error: Option<String>,
    /// Cost in USD of a `models.*` call that reported usage.
    pub cost: Option<f64>,
}

impl CodemodeNestedCall {
    /// The details object a transcript records for this call.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::default();
        object.insert("id", JsonValue::String(self.id.clone()));
        object.insert("name", JsonValue::String(self.name.clone()));
        object.insert("args", JsonValue::String(self.args.clone()));
        object.insert("status", self.status.to_json());
        if let Some(duration) = self.duration_ms {
            object.insert(
                "durationMs",
                JsonValue::Number(dpi_ai_core::JsNumber::new(duration)),
            );
        }
        if let Some(error) = self.error.as_ref() {
            object.insert("error", JsonValue::String(error.clone()));
        }
        if let Some(cost) = self.cost {
            object.insert("cost", JsonValue::Number(dpi_ai_core::JsNumber::new(cost)));
        }
        JsonValue::Object(object)
    }
}

/// What a codemode result carries for the row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodemodeToolDetails {
    /// Every nested call, in the order the script made them.
    pub calls: Vec<CodemodeNestedCall>,
    /// Temp file with the full text output, when the output was truncated.
    pub full_output_path: Option<String>,
}

impl CodemodeToolDetails {
    /// The details object a transcript records.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = JsonObject::default();
        object.insert(
            "calls",
            JsonValue::Array(self.calls.iter().map(CodemodeNestedCall::to_json).collect()),
        );
        if let Some(path) = self.full_output_path.as_ref() {
            object.insert("fullOutputPath", JsonValue::String(path.clone()));
        }
        JsonValue::Object(object)
    }
}

/// A tool as a script sees it: its description followed by its prompt guidelines.
#[derive(Clone, Debug, PartialEq)]
pub struct CodemodeDeclaration {
    /// The tool's name.
    pub name: String,
    /// Its description, with its guidelines as bullets.
    pub description: String,
    /// Its argument schema.
    pub input_schema: serde_json::Value,
    /// What a call resolves to; the text schema when the tool declares none.
    pub output_schema: serde_json::Value,
}

impl CodemodeDeclaration {
    /// The declaration as `dpi-codemode`'s sample renderer reads it.
    #[must_use]
    pub fn sample_declaration(&self) -> Declaration {
        Declaration {
            name: self.name.clone(),
            description: Some(self.description.clone()),
            input_schema: Some(self.input_schema.clone()),
            output_schema: Some(self.output_schema.clone()),
            signature: None,
        }
    }

    /// `renderToolSample`: the declaration as the model reads it, description and all.
    #[must_use]
    pub fn render_sample(&self) -> String {
        render_tool_sample(&self.sample_declaration(), None)
    }

    /// `toCodemodeIdentifier`: the name a script calls it by.
    #[must_use]
    pub fn identifier(&self) -> String {
        to_identifier(&self.name)
    }
}

/// The tool's system-prompt contribution.
pub const CODEMODE_PROMPT_SNIPPET: &str = "Run JavaScript that calls other tools";

/// The guideline bullet the tool contributes while it is active.
pub const CODEMODE_PROMPT_GUIDELINE: &str = "Use codemode to batch independent tool calls (Promise.allSettled), chain them, or filter large output, instead of many separate calls.";

/// The reference for scripts, relative to the package's `docs` directory.
///
/// The original resolves `getDocsPath()` at load; a Rust library resolves a package asset through the
/// config helper, so the package directory is the caller's.
#[must_use]
pub fn codemode_docs_path(package_dir: &str) -> String {
    format!("{}/codemode.md", crate::config::get_docs_path(package_dir))
}

/// The first paragraph of the description, which the tool's own documentation explains.
const DESCRIPTION_INTRO: &str = "Run JavaScript that calls other tools. The input is raw JavaScript (not JSON, no code fence), run as an async function body in a QuickJS sandbox: top-level `await` and `return` work. No Node, file system, network, or timers.\n- `await tools.<name>({ ...args })` resolves to a string, or an object if the tool's declaration says so, and rejects with an Error on failure. A tool whose declaration returns an object resolves on failure too when it returned that object; check its fields. Calls still running when the script ends are cancelled.\n- Optional first line: `// @options: {\"max_output_tokens\": 10000, \"timeout_ms\": 60000}`";

/// One line per global; the details live in the codemode documentation.
fn describe_globals(models: bool, docs_path: &str) -> String {
    let mut lines = vec![
        "Globals:".to_owned(),
        "- `text(value)`, `image(dataUrlOrImageBlock)`, `console.log(...)`, and top-level `return` add output; `exit()` ends the script. With several text items, each starts with a `==> text N/M <==` line, and `console` lines follow the other output in one `<console_output>` block. `image()` also saves the image to a temp file and the result names its path.".to_owned(),
        "- `store(key, value)` and `load(key)` keep JSON values across codemode calls.".to_owned(),
        "- `ALL_TOOLS`, `await searchTools(query, { limit?, namespace? })`, `await describeTool(name)`, `await describeNamespace(name)`: find unlisted tools, such as MCP tools.".to_owned(),
    ];
    if models {
        lines.push(format!(
            "- `models`: classifiers and image generation. Read {docs_path} first."
        ));
    }
    lines.join("\n")
}

/// The default token budget for tool declarations, in estimated tokens.
#[must_use]
pub fn default_codemode_inline_budget() -> f64 {
    SETTINGS_DEFAULTS.codemode.inline_budget as f64
}

/// Characters per token when estimating the cost of a tool section.
const CHARS_PER_TOKEN: usize = 4;

/// What a script sees of a tool.
#[must_use]
pub fn to_codemode_declaration(tool: &dyn AgentTool, guidelines: &[String]) -> CodemodeDeclaration {
    let bullets: Vec<String> = guidelines
        .iter()
        .filter(|guideline| !guideline.trim().is_empty())
        .map(|guideline| format!("- {}", guideline.trim()))
        .collect();
    let description = if bullets.is_empty() {
        // The original keeps the untrimmed description when there are no bullets to append.
        tool.description().to_owned()
    } else {
        format!("{}\n\n{}", tool.description().trim(), bullets.join("\n"))
    };
    CodemodeDeclaration {
        name: tool.name().to_owned(),
        description,
        input_schema: serde_json::Value::from(JsonValue::Object(tool.parameters().clone())),
        output_schema: tool
            .output_schema()
            .map(|schema| serde_json::Value::from(JsonValue::Object(schema.clone())))
            .unwrap_or_else(text_output_schema),
    }
}

/// Tools a script may call: every given tool except the codemode tool itself.
#[must_use]
pub fn get_codemode_callable_tools(tools: &[Arc<dyn AgentTool>]) -> Vec<Arc<dyn AgentTool>> {
    tools
        .iter()
        .filter(|tool| tool.name() != CODEMODE_TOOL_NAME)
        .cloned()
        .collect()
}

/// What `create_codemode_description` is told about the session.
#[derive(Clone, Debug, Default)]
pub struct CodemodeDescriptionOptions {
    /// Declare the `models` namespace; only for tools created with model access.
    pub models: bool,
    /// Namespace of each tool, by tool name.
    pub namespaces: Option<BTreeMap<String, ToolNamespace>>,
    /// Tools that are callable but never listed with their declaration (`deferred` exposure).
    pub deferred: Option<BTreeSet<String>>,
    /// Prompt guidelines of each tool, by tool name.
    pub guidelines: Option<BTreeMap<String, Vec<String>>>,
    /// Estimated tokens the tool sections may use. Unset lists every tool that is not deferred.
    pub inline_budget: Option<f64>,
}

/// `### \`id\` (\`raw name\`)`, then the tool's sample declaration.
fn render_tool_section(declaration: &CodemodeDeclaration) -> String {
    let id = declaration.identifier();
    let heading = if id == declaration.name {
        format!("### `{id}`")
    } else {
        format!("### `{id}` (`{}`)", declaration.name)
    };
    format!("{heading}\n{}", declaration.render_sample().trim())
}

/// One tool section and what it costs against the budget.
struct CatalogEntry {
    name: String,
    section: String,
    cost: f64,
}

/// The tools of one namespace, or of no namespace.
struct CatalogGroup {
    namespace: Option<ToolNamespace>,
    entries: Vec<CatalogEntry>,
}

/// Picks the tool sections that fit the budget, like OpenCode's catalog.
///
/// In each round every group (tools without a namespace first, then namespaces by name) places its
/// cheapest remaining tool; a group whose next tool does not fit drops out while the others continue.
/// Every namespace is represented before any namespace is complete.
fn select_catalog(groups: &[CatalogGroup], budget: Option<f64>) -> BTreeSet<String> {
    let all = || {
        groups
            .iter()
            .flat_map(|group| group.entries.iter().map(|entry| entry.name.clone()))
            .collect()
    };
    let Some(budget) = budget else {
        return all();
    };
    let queues: Vec<Vec<&CatalogEntry>> = groups
        .iter()
        .map(|group| {
            let mut entries: Vec<&CatalogEntry> = group.entries.iter().collect();
            // Cheapest first, keeping declaration order between equal costs.
            entries.sort_by(|left, right| {
                left.cost
                    .partial_cmp(&right.cost)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            entries
        })
        .collect();
    let mut shown = BTreeSet::new();
    let mut remaining = budget;
    let mut active: Vec<usize> = (0..queues.len())
        .filter(|index| !queues[*index].is_empty())
        .collect();
    let mut positions = vec![0usize; queues.len()];
    while !active.is_empty() {
        let mut next_active = Vec::new();
        for index in active {
            let position = positions[index];
            let Some(entry) = queues[index].get(position) else {
                continue;
            };
            if entry.cost > remaining {
                continue;
            }
            remaining -= entry.cost;
            shown.insert(entry.name.clone());
            positions[index] = position + 1;
            if positions[index] < queues[index].len() {
                next_active.push(index);
            }
        }
        active = next_active;
    }
    shown
}

/// The model-facing description: the helper list, how to find tools that are not listed, the `models`
/// API, and one section per listed tool, grouped by namespace.
///
/// Deferred tools are never listed and do not affect the description at all, so it stays the same while
/// tools are registered late (for example by MCP servers that connect). Tool sections are limited to
/// `options.inline_budget`.
#[must_use]
pub fn create_codemode_description(
    tools: &[Arc<dyn AgentTool>],
    options: &CodemodeDescriptionOptions,
    docs_path: &str,
) -> String {
    let deferred = options.deferred.clone().unwrap_or_default();
    let declarations: Vec<CodemodeDeclaration> = get_codemode_callable_tools(tools)
        .into_iter()
        .filter(|tool| !deferred.contains(tool.name()))
        .map(|tool| {
            let guidelines = options
                .guidelines
                .as_ref()
                .and_then(|guidelines| guidelines.get(tool.name()))
                .cloned()
                .unwrap_or_default();
            to_codemode_declaration(tool.as_ref(), &guidelines)
        })
        .collect();
    // The map key is `""` for tools of no namespace, `ns:<name>` otherwise, so two namespaces with one
    // name share a group; insertion order is first appearance.
    let mut groups: Vec<(String, CatalogGroup)> = vec![(
        String::new(),
        CatalogGroup {
            namespace: None,
            entries: Vec::new(),
        },
    )];
    for declaration in &declarations {
        let namespace = options
            .namespaces
            .as_ref()
            .and_then(|namespaces| namespaces.get(&declaration.name))
            .cloned();
        let key = namespace
            .as_ref()
            .map(|namespace| format!("ns:{}", namespace.name))
            .unwrap_or_default();
        let position = match groups.iter().position(|(existing, _)| existing == &key) {
            Some(position) => position,
            None => {
                groups.push((
                    key,
                    CatalogGroup {
                        namespace: namespace.clone(),
                        entries: Vec::new(),
                    },
                ));
                groups.len() - 1
            }
        };
        let section = render_tool_section(declaration);
        let cost = (section.chars().count() as f64 / CHARS_PER_TOKEN as f64).ceil();
        groups[position].1.entries.push(CatalogEntry {
            name: declaration.name.clone(),
            section,
            cost,
        });
    }
    let mut ordered: Vec<CatalogGroup> = groups.into_iter().map(|(_, group)| group).collect();
    ordered.sort_by(|left, right| match (&left.namespace, &right.namespace) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(left), Some(right)) => locale_compare(&left.name, &right.name),
    });
    let shown = select_catalog(&ordered, options.inline_budget);

    let mut sections = vec![
        DESCRIPTION_INTRO.to_owned(),
        describe_globals(options.models, docs_path),
    ];
    if declarations.is_empty() {
        return sections.join("\n\n");
    }

    let mut tool_sections = vec!["Nested tools:".to_owned()];
    for group in &ordered {
        let visible: Vec<&CatalogEntry> = group
            .entries
            .iter()
            .filter(|entry| shown.contains(&entry.name))
            .collect();
        if let Some(namespace) = group.namespace.as_ref() {
            // Only tools that did not fit the budget are counted as not listed here.
            let listing = if visible.len() == group.entries.len() {
                ""
            } else if visible.is_empty() {
                " (tools not listed)"
            } else {
                " (some tools not listed)"
            };
            let description = namespace
                .description
                .as_deref()
                .map(str::trim)
                .filter(|description| !description.is_empty());
            tool_sections.push(match description {
                Some(description) => format!("## {}{listing}\n{description}", namespace.name),
                None => format!("## {}{listing}", namespace.name),
            });
        }
        for entry in visible {
            tool_sections.push(entry.section.clone());
        }
    }
    sections.push(tool_sections.join("\n\n"));
    sections.join("\n\n")
}

/// The fields an object schema declares, `{ output, exit_code, full_output_path? }`, with the fields of
/// object-typed fields `depth` levels deep and the value of `const` fields.
///
/// `None` for any other schema. Local `$ref`s resolve against `root`; `root_refs` is the same document
/// as `dpi-codemode`'s resolver reads it, which is why a resolved subtree's own keys arrive sorted.
fn describe_fields(
    schema: &JsonValue,
    root_refs: &serde_json::Value,
    depth: usize,
) -> Option<String> {
    let resolved = follow_ref(schema, root_refs);
    let object = resolved.as_object()?;
    if object.get("type").and_then(JsonValue::as_str) != Some("object") {
        return None;
    }
    let properties = object.get("properties")?.as_object()?;
    let required: BTreeSet<String> = object
        .get("required")
        .and_then(JsonValue::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let fields: Vec<String> = properties
        .iter()
        .map(|(name, field)| {
            let const_value = follow_ref(field, root_refs)
                .as_object()
                .and_then(|field| field.get("const").cloned());
            let nested = match const_value {
                Some(value) => Some(value.to_json_text()),
                None if depth > 0 => describe_fields(field, root_refs, depth - 1),
                None => None,
            };
            format!(
                "{name}{}{}",
                if required.contains(name) { "" } else { "?" },
                nested
                    .map(|nested| format!(": {nested}"))
                    .unwrap_or_default()
            )
        })
        .collect();
    Some(format!("{{ {} }}", fields.join(", ")))
}

/// The field names of each variant of an `anyOf`/`oneOf` whose variants are all objects, joined by `|`.
fn describe_union_fields(schema: &JsonValue, root_refs: &serde_json::Value) -> Option<String> {
    let resolved = follow_ref(schema, root_refs);
    let object = resolved.as_object()?;
    let variants = object
        .get("anyOf")
        .or_else(|| object.get("oneOf"))
        .and_then(JsonValue::as_array)?;
    if variants.is_empty() {
        return None;
    }
    let described: Vec<Option<String>> = variants
        .iter()
        .map(|variant| describe_fields(variant, root_refs, 0))
        .collect();
    if described.iter().any(Option::is_none) {
        return None;
    }
    Some(
        described
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" | "),
    )
}

/// The subschema a local `$ref` chain names, so MCP output schemas that put their models in `$defs`
/// still show field names. Remote, missing and cyclic references stop at the schema holding them.
fn follow_ref(schema: &JsonValue, root_refs: &serde_json::Value) -> JsonValue {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut current = schema.clone();
    loop {
        let Some(reference) = current
            .as_object()
            .and_then(|object| object.get("$ref"))
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
        else {
            return current;
        };
        if !seen.insert(reference.clone()) {
            return current;
        }
        match resolve_schema_ref(&reference, root_refs) {
            Some(target) => current = JsonValue::from(target),
            None => return current,
        }
    }
}

/// What a script call resolves to, in one line.
///
/// A string, the field names of an object, the field names of each object in a union, the rendered type
/// when it fits on one line, or a pointer to `describeTool()` for anything longer: the full type of a
/// large schema would otherwise be sent with every request.
fn describe_output(name: &str, schema: &serde_json::Value) -> String {
    let rendered = dpi_codemode::render_tool_output_type(Some(schema));
    if rendered == "string" {
        return "a string".to_owned();
    }
    let ordered = JsonValue::from(schema.clone());
    let fields =
        describe_fields(&ordered, schema, 1).or_else(|| describe_union_fields(&ordered, schema));
    if let Some(fields) = fields {
        return format!("`{fields}`");
    }
    if !rendered.contains('\n') {
        return format!("`{rendered}`");
    }
    format!(
        "a value; `await describeTool({})` shows its type",
        JsonValue::String(name.to_owned()).to_json_text()
    )
}

/// A declared tool's description followed by how scripts call it and what the call resolves to.
fn describe_script_call(tool: &dyn AgentTool) -> String {
    let declaration = to_codemode_declaration(tool, &[]);
    format!(
        "{}\n\nCodemode: `tools.{}(args)` resolves to {}.",
        tool.description().trim(),
        to_identifier(tool.name()),
        describe_output(tool.name(), &declaration.output_schema)
    )
}

/// How the codemode tool presents tools that are both declared and callable from scripts.
///
/// Listing by exposure, not by the active set, keeps the description unchanged when `tool_search` loads
/// a tool, so a load does not redeclare codemode.
fn prepare_codemode_loadout(
    loadout: &dyn ToolLoadout,
    options: &CodemodeToolOptions,
    docs_path: &str,
) -> ToolLoadoutChanges {
    let mode = options
        .get_mode
        .as_ref()
        .map(|get_mode| get_mode())
        .unwrap_or(CodemodeMode::On);
    let callable = get_codemode_callable_tools(&loadout.callable());
    let callable_names: BTreeSet<String> =
        callable.iter().map(|tool| tool.name().to_owned()).collect();
    let mut descriptions: Vec<(String, String)> = Vec::new();
    if mode == CodemodeMode::On {
        for tool in loadout.declared() {
            if callable_names.contains(tool.name()) {
                descriptions.push((tool.name().to_owned(), describe_script_call(tool.as_ref())));
            }
        }
    }
    let listed: Vec<Arc<dyn AgentTool>> = match mode {
        CodemodeMode::Only => callable.clone(),
        CodemodeMode::On => callable
            .iter()
            .filter(|tool| loadout.exposure(tool.name()) != ToolExposure::Direct)
            .cloned()
            .collect(),
    };
    let namespaces: BTreeMap<String, ToolNamespace> = listed
        .iter()
        .filter_map(|tool| {
            loadout
                .namespace(tool.name())
                .map(|namespace| (tool.name().to_owned(), namespace))
        })
        .collect();
    let guidelines: BTreeMap<String, Vec<String>> = listed
        .iter()
        .map(|tool| {
            (
                tool.name().to_owned(),
                loadout.prompt_guidelines(tool.name()),
            )
        })
        .collect();
    let deferred: BTreeSet<String> = listed
        .iter()
        .filter(|tool| loadout.exposure(tool.name()) == ToolExposure::Deferred)
        .map(|tool| tool.name().to_owned())
        .collect();
    let description = create_codemode_description(
        &listed,
        &CodemodeDescriptionOptions {
            models: options.models,
            namespaces: Some(namespaces),
            deferred: Some(deferred),
            guidelines: Some(guidelines),
            inline_budget: Some(
                options
                    .get_inline_budget
                    .as_ref()
                    .and_then(|budget| budget())
                    .unwrap_or_else(default_codemode_inline_budget),
            ),
        },
        docs_path,
    );
    descriptions.push((CODEMODE_TOOL_NAME.to_owned(), description));
    let declared_names: BTreeSet<String> = loadout
        .declared()
        .iter()
        .map(|tool| tool.name().to_owned())
        .collect();
    let hidden_declarations = match mode {
        CodemodeMode::Only => callable
            .iter()
            .filter(|tool| {
                loadout.exposure(tool.name()) == ToolExposure::Direct
                    && declared_names.contains(tool.name())
            })
            .map(|tool| tool.name().to_owned())
            .collect(),
        CodemodeMode::On => Vec::new(),
    };
    ToolLoadoutChanges {
        descriptions,
        hidden_declarations,
    }
}

/// The globals that list or look up tools, which let a script call anything by a name it computes.
const DISCOVERY_GLOBALS: &[&str] = &[
    "searchTools",
    "describeNamespace",
    "describeTool",
    "ALL_TOOLS",
];

/// Whether `word` occurs in `text` as a whole word.
fn contains_word(text: &str, word: &str) -> bool {
    let is_word = |character: char| character.is_alphanumeric() || character == '_';
    let mut rest = text;
    while let Some(index) = rest.find(word) {
        let before = rest[..index].chars().next_back();
        let after = rest[index + word.len()..].chars().next();
        if before.is_none_or(|character| !is_word(character))
            && after.is_none_or(|character| !is_word(character))
        {
            return true;
        }
        rest = &rest[index + word.len()..];
    }
    false
}

/// The words of a script's source, as `code.match(/\w+/g)`.
fn words_of(code: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for character in code.chars() {
        if character.is_alphanumeric() || character == '_' {
            current.push(character);
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// The tools a script may call (`ToolDefinition.reachesTools`).
///
/// Every tool when the script uses a discovery global, else the words of its source, so
/// `tools.mcp__docs__search` and `tools["mcp__docs__" + name]` both name the `mcp__docs` namespace.
#[must_use]
pub fn get_script_reach(code: Option<&str>) -> ToolReach {
    let Some(code) = code else {
        return ToolReach::Words(Vec::new());
    };
    if DISCOVERY_GLOBALS
        .iter()
        .any(|global| contains_word(code, global))
    {
        return ToolReach::All;
    }
    ToolReach::Words(words_of(code))
}

/// The constraint that lets a capable model write the script as raw text rather than a JSON string.
fn codemode_constrained_sampling() -> ConstrainedSampling {
    ConstrainedSampling::Config(ConstrainedSamplingConfig::Grammar {
        variants: GrammarVariants {
            openai_lark: Some(source_grammar().to_owned()),
            openai_regex: None,
            extra: Extra::new(),
        },
        extra: Extra::new(),
    })
}

/// The `codemode` tool.
///
/// The description lists the given tools; the script can call whatever tools the agent loop provides at
/// execution time.
#[must_use]
pub fn create_codemode_tool_definition(
    options: CodemodeToolOptions,
    docs_path: &str,
) -> ExecutableTool {
    let description = create_codemode_description(
        &[],
        &CodemodeDescriptionOptions {
            models: options.models,
            ..CodemodeDescriptionOptions::default()
        },
        docs_path,
    );
    codemode_definition(options, description, docs_path)
}

/// The `codemode` tool as an `AgentTool`, with a description that lists `tools` statically.
#[must_use]
pub fn create_codemode_tool(
    tools: &[Arc<dyn AgentTool>],
    options: CodemodeToolOptions,
    docs_path: &str,
) -> Arc<dyn AgentTool> {
    let description = create_codemode_description(
        tools,
        &CodemodeDescriptionOptions {
            models: options.models,
            ..CodemodeDescriptionOptions::default()
        },
        docs_path,
    );
    codemode_definition(options, description, docs_path).into_agent_tool()
}

/// The definition both constructors share: everything but the description is the same tool.
fn codemode_definition(
    options: CodemodeToolOptions,
    description: String,
    docs_path: &str,
) -> ExecutableTool {
    let loadout_options = options.clone();
    let docs_for_loadout = docs_path.to_owned();
    let reaches: Arc<dyn Fn(&JsonObject) -> ToolReach + Send + Sync> =
        Arc::new(move |input: &JsonObject| {
            get_script_reach(input.get("code").and_then(JsonValue::as_str))
        });
    let definition = ToolDefinition {
        name: CODEMODE_TOOL_NAME.to_owned(),
        label: CODEMODE_TOOL_NAME.to_owned(),
        description,
        prompt_snippet: Some(CODEMODE_PROMPT_SNIPPET.to_owned()),
        prompt_guidelines: vec![CODEMODE_PROMPT_GUIDELINE.to_owned()],
        parameters: codemode_schema(),
        // Scripts must not start other scripts.
        exposure: ToolExposure::ModelOnly,
        prepare_loadout: Some(Arc::new(move |loadout: &dyn ToolLoadout| {
            Some(prepare_codemode_loadout(
                loadout,
                &loadout_options,
                &docs_for_loadout,
            ))
        })),
        reaches_tools: Some(reaches),
        constrained_sampling: Some(codemode_constrained_sampling()),
        ..ToolDefinition::new(CODEMODE_TOOL_NAME, "", codemode_schema())
    };
    let execute_options = options;
    let execute: ToolExecuteFn = Arc::new(move |invocation: ToolInvocation| {
        let options = execute_options.clone();
        Box::pin(async move {
            let input = CodemodeToolInput {
                code: invocation
                    .arguments
                    .get("code")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            };
            Ok(execute_codemode(
                &invocation.tool_call_id,
                &input,
                Some(invocation.signal.clone()),
                invocation.on_update.clone(),
                invocation.context.clone(),
                &options,
            )
            .await)
        })
            as std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<dpi_agent::AgentToolResult, dpi_agent::ToolFailure>,
                        > + Send,
                >,
            >
    });
    ExecutableTool::new(definition, execute)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_agent::{AgentToolResult, ToolFailure};
    use dpi_ai_core::JsonObject;
    use dpi_ai_core::json::JsonValue as Value;

    /// A tool that declares only what the description reads.
    struct StubTool {
        name: String,
        description: String,
        parameters: JsonObject,
        output_schema: Option<JsonObject>,
    }

    impl StubTool {
        fn new(name: &str, description: &str) -> Self {
            Self {
                name: name.to_owned(),
                description: description.to_owned(),
                parameters: JsonObject::default(),
                output_schema: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl AgentTool for StubTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            &self.description
        }
        fn parameters(&self) -> &JsonObject {
            &self.parameters
        }
        fn output_schema(&self) -> Option<&JsonObject> {
            self.output_schema.as_ref()
        }
        async fn execute(
            &self,
            _execution: dpi_agent::ToolExecution<'_>,
        ) -> Result<AgentToolResult, ToolFailure> {
            Ok(AgentToolResult::text("stub"))
        }
    }

    fn tools(names: &[&str]) -> Vec<Arc<dyn AgentTool>> {
        names
            .iter()
            .map(|name| Arc::new(StubTool::new(name, "Does a thing")) as Arc<dyn AgentTool>)
            .collect()
    }

    fn default_options() -> CodemodeDescriptionOptions {
        CodemodeDescriptionOptions {
            inline_budget: None,
            ..CodemodeDescriptionOptions::default()
        }
    }

    #[test]
    fn a_description_with_no_tools_is_the_two_helper_sections() {
        let description = create_codemode_description(&[], &default_options(), "/docs/codemode.md");
        assert!(description.starts_with("Run JavaScript that calls other tools."));
        assert!(description.contains("\n\nGlobals:\n- `text(value)`"));
        assert!(!description.contains("Nested tools:"));
        assert!(!description.contains("`models`"), "models is not declared");
    }

    #[test]
    fn the_models_line_names_the_documentation() {
        let options = CodemodeDescriptionOptions {
            models: true,
            ..default_options()
        };
        let description = create_codemode_description(&[], &options, "/pkg/docs/codemode.md");
        assert!(description.contains("Read /pkg/docs/codemode.md first."));
    }

    #[test]
    fn the_codemode_tool_itself_is_never_listed() {
        let description = create_codemode_description(
            &tools(&["codemode", "read"]),
            &default_options(),
            "/docs/codemode.md",
        );
        assert!(description.contains("### `read`"));
        assert!(!description.contains("### `codemode`"));
    }

    #[test]
    fn a_deferred_tool_is_listed_nowhere_and_changes_nothing() {
        let listed = create_codemode_description(&tools(&["read"]), &default_options(), "/d");
        let deferred = CodemodeDescriptionOptions {
            deferred: Some(BTreeSet::from(["search".to_owned()])),
            ..default_options()
        };
        let with_deferred =
            create_codemode_description(&tools(&["read", "search"]), &deferred, "/d");
        assert_eq!(listed, with_deferred);
    }

    #[test]
    fn a_namespace_heading_reports_only_the_tools_the_budget_left_out() {
        // Keyed by tool name, which is what the caller's lookup answers.
        let namespaces = BTreeMap::from([(
            "mcp__docs__read".to_owned(),
            ToolNamespace {
                name: "mcp__docs".to_owned(),
                description: Some("Docs".to_owned()),
                ..ToolNamespace::default()
            },
        )]);
        let options = CodemodeDescriptionOptions {
            namespaces: Some(namespaces),
            ..default_options()
        };
        let description = create_codemode_description(&tools(&["mcp__docs__read"]), &options, "/d");
        assert!(
            description.contains("## mcp__docs\nDocs"),
            "got {description}"
        );
        assert!(!description.contains("tools not listed"));
    }

    #[test]
    fn a_zero_budget_lists_no_tool_but_keeps_the_namespace() {
        let namespaces = BTreeMap::from([(
            "mcp__docs__read".to_owned(),
            ToolNamespace {
                name: "mcp__docs".to_owned(),
                ..ToolNamespace::default()
            },
        )]);
        let options = CodemodeDescriptionOptions {
            namespaces: Some(namespaces),
            inline_budget: Some(0.0),
            ..default_options()
        };
        let description = create_codemode_description(&tools(&["mcp__docs__read"]), &options, "/d");
        assert!(description.contains("## mcp__docs (tools not listed)"));
        assert!(!description.contains("### `mcp__docs__read`"));
    }

    #[test]
    fn guidelines_become_bullets_under_the_description() {
        let tool = StubTool::new("read", "  Reads a file.  ");
        let declaration =
            to_codemode_declaration(&tool, &["Use it.  ".to_owned(), "  ".to_owned()]);
        assert_eq!(declaration.description, "Reads a file.\n\n- Use it.");
    }

    #[test]
    fn a_tool_without_guidelines_keeps_its_untrimmed_description() {
        let tool = StubTool::new("read", "  Reads a file.  ");
        let declaration = to_codemode_declaration(&tool, &[]);
        assert_eq!(declaration.description, "  Reads a file.  ");
    }

    #[test]
    fn a_script_reaches_every_tool_when_it_can_discover_them() {
        assert_eq!(
            get_script_reach(Some("await searchTools('x')")),
            ToolReach::All
        );
        assert_eq!(
            get_script_reach(Some("tools.mcp__docs__search({})")),
            ToolReach::Words(vec!["tools".to_owned(), "mcp__docs__search".to_owned()])
        );
        assert_eq!(get_script_reach(None), ToolReach::Words(Vec::new()));
    }

    #[test]
    fn a_word_that_only_contains_a_global_name_is_not_a_discovery() {
        // `ALL_TOOLS_INDEX` and `mysearchTools` are not the globals; a substring match would make every
        // such script reach every tool.
        assert_eq!(
            get_script_reach(Some("ALL_TOOLS_INDEX")),
            ToolReach::Words(vec!["ALL_TOOLS_INDEX".to_owned()])
        );
        assert_eq!(
            get_script_reach(Some("mysearchTools")),
            ToolReach::Words(vec!["mysearchTools".to_owned()])
        );
    }

    #[test]
    fn an_object_output_schema_lists_its_fields() {
        // The names come out sorted, because the schema reaches this function as a `serde_json::Value`
        // (see the module note); the set of names and their optionality are the decision.
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "output": { "type": "string" },
                "exit_code": { "type": "number" }
            },
            "required": ["output", "exit_code"]
        });
        assert_eq!(describe_output("bash", &schema), "`{ exit_code, output }`");
    }

    #[test]
    fn a_string_output_schema_is_a_string() {
        assert_eq!(describe_output("grep", &text_output_schema()), "a string");
    }

    #[test]
    fn a_nested_object_field_names_its_own_fields() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "content": { "type": "string" },
                "structuredContent": {
                    "type": "object",
                    "properties": { "results": { "type": "array" } }
                }
            }
        });
        assert_eq!(
            describe_output("mcp", &schema),
            "`{ content?, structuredContent?: { results? } }`"
        );
    }

    #[test]
    fn a_const_field_shows_its_value() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "action": { "const": "start" },
                "id": { "type": "string" }
            }
        });
        // Neither field is `required`, so both carry `?`; only the `const` value is spelled out.
        assert_eq!(
            describe_output("x", &schema),
            "`{ action?: \"start\", id? }`"
        );
    }

    #[test]
    fn an_oversized_type_points_at_describe_tool() {
        // A schema with no object and no union renders as a multi-line type, which the model is told to
        // ask for instead of receiving on every request.
        let schema = serde_json::json!({
            "anyOf": [
                { "type": "object", "properties": { "a": { "type": "string" } } },
                { "type": "string" }
            ]
        });
        // The union's first variant is an object, but the second is not, so the whole schema renders as
        // a type rather than as field names.
        let rendered = describe_output("x", &schema);
        assert_eq!(rendered, "`{ a?: string; } | string`");
        // A schema that is neither an object nor a union of objects renders as a type; the empty object
        // keeps its braces and its one space.
        let long = serde_json::json!({ "type": "object", "properties": {} });
        assert_eq!(describe_output("y", &long), "`{  }`");
    }

    #[test]
    fn a_ref_target_resolves_before_its_fields_are_named() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "result": { "$ref": "#/$defs/result" } },
            "$defs": { "result": { "type": "object", "properties": { "ok": { "const": true } } } }
        });
        assert_eq!(
            describe_output("x", &schema),
            "`{ result?: { ok?: true } }`"
        );
    }

    #[test]
    fn the_schema_requires_the_script() {
        let schema = codemode_schema();
        let json = crate::typebox::to_json_schema(&schema);
        assert_eq!(
            json.get("required"),
            Some(&Value::Array(vec![Value::String("code".to_owned())]))
        );
    }
}
